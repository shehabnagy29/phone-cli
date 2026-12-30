//! Cross-process per-device TTL leases (`phone lease`) with OS advisory file locking.
//!
//! Stores per-device lease records in `~/.phone-cli/leases.json` (overrideable via
//! `PHONE_CLI_LEASES_FILE`). Every read-reap-mutate-write cycle runs under an exclusive
//! OS `File::try_lock()` on a sibling `.lock` file (never unlinked), writes atomically via a
//! `0o600` temp file + rename inside a `0o700` directory, refuses symbolic links along all
//! non-system ancestors and target files, assigns strictly monotonic fencing tokens alongside
//! 256-bit random lease tokens, and automatically reaps expired leases and dead-PID owners.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::{resolve_auto_local_device_id, resolve_local_device_id};
use crate::cli::{GlobalOptions, LeaseAction, OutputFormat};
use crate::device_aliases::{canonical_device_key, load_default_device_registry_best_effort};
use crate::live::{constant_time_eq, generate_csrf_token};
use crate::output::{CliError, CommandOutput};

/// Environment variable overriding the default `~/.phone-cli/leases.json` path.
pub const LEASES_FILE_ENV: &str = "PHONE_CLI_LEASES_FILE";
/// Optional environment variable specifying a default bound owner PID for `phone lease acquire`.
pub const LEASE_PID_ENV: &str = "PHONE_CLI_LEASE_PID";
/// Schema version written to `leases.json`.
pub const LEASES_FILE_VERSION: u32 = 1;
/// Default lease TTL in seconds (`120`).
pub const DEFAULT_LEASE_TTL_SECS: u64 = 120;
/// Minimum allowed lease TTL in seconds (`1`).
pub const MIN_LEASE_TTL_SECS: u64 = 1;
/// Maximum allowed lease TTL in seconds (`86_400`, 24 hours).
pub const MAX_LEASE_TTL_SECS: u64 = 86_400;
/// Maximum allowed `--wait-secs` duration in seconds (`3_600`, 1 hour).
pub const MAX_WAIT_SECS: u64 = 3_600;
/// Maximum allowed length of a `--holder` label in Unicode scalar values.
pub const MAX_HOLDER_CHARS: usize = 128;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const STORE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const STORE_LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

const fn default_version() -> u32 {
    LEASES_FILE_VERSION
}

/// One persisted exclusive device lease stored in `~/.phone-cli/leases.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseRecord {
    /// Original device identifier (UDID, Android serial, WDA URL, vphone ID, or cloud ID).
    pub device: String,
    /// Canonical key matching `canonical_device_key(&device)`.
    pub device_key: String,
    /// Opaque 256-bit random lease token (`lease_<64hex>`).
    pub token: String,
    /// Strictly monotonic cross-acquisition fencing token (`1, 2, 3, ...`).
    pub fencing_token: u64,
    /// Optional human/agent label provided via `--holder`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// Optional bound owner process ID for automatic dead-PID reaping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    /// Process ID that executed `acquire` (diagnostic metadata).
    pub acquired_by_pid: u32,
    /// Requested TTL in seconds.
    pub ttl_secs: u64,
    /// Unix timestamp in milliseconds when the lease was first acquired.
    pub acquired_at_ms: u64,
    /// Unix timestamp in milliseconds when the lease was last acquired or renewed.
    pub renewed_at_ms: u64,
    /// Wall-clock Unix expiry timestamp in milliseconds.
    pub expires_at_ms: u64,
    /// Optional cross-process monotonic expiry timestamp in milliseconds (Linux `/proc/uptime`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_mono_ms: Option<u64>,
    /// Optional host boot ID matching `expires_mono_ms` so reboots invalidate stale leases immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

impl LeaseRecord {
    /// Returns remaining milliseconds until expiry using monotonic time when available.
    #[must_use]
    pub fn remaining_ms(
        &self,
        now_wall_ms: u64,
        now_mono_ms: Option<u64>,
        cur_boot: Option<&str>,
    ) -> u64 {
        if let (Some(saved_boot), Some(boot)) = (self.boot_id.as_deref(), cur_boot) {
            if saved_boot != boot {
                return 0;
            }
        }
        if let (Some(exp_mono), Some(cur_mono)) = (self.expires_mono_ms, now_mono_ms) {
            return exp_mono.saturating_sub(cur_mono);
        }
        self.expires_at_ms.saturating_sub(now_wall_ms)
    }

    /// Returns `true` if the lease TTL has expired or the host has rebooted since acquisition.
    #[must_use]
    pub fn is_expired(
        &self,
        now_wall_ms: u64,
        now_mono_ms: Option<u64>,
        cur_boot: Option<&str>,
    ) -> bool {
        self.remaining_ms(now_wall_ms, now_mono_ms, cur_boot) == 0
    }

    /// Serializes a full lease response (including the secret `token`) for `acquire` and `renew`.
    #[must_use]
    pub fn to_owned_json(
        &self,
        now_wall_ms: u64,
        now_mono_ms: Option<u64>,
        cur_boot: Option<&str>,
    ) -> Value {
        let remaining_ms = self.remaining_ms(now_wall_ms, now_mono_ms, cur_boot);
        let mut obj = serde_json::Map::new();
        obj.insert("device".to_string(), json!(self.device));
        obj.insert("deviceKey".to_string(), json!(self.device_key));
        obj.insert("token".to_string(), json!(self.token));
        obj.insert("fencingToken".to_string(), json!(self.fencing_token));
        if let Some(holder) = &self.holder {
            obj.insert("holder".to_string(), json!(holder));
        }
        if let Some(pid) = self.owner_pid {
            obj.insert("ownerPid".to_string(), json!(pid));
        }
        obj.insert("acquiredByPid".to_string(), json!(self.acquired_by_pid));
        obj.insert("ttlSecs".to_string(), json!(self.ttl_secs));
        obj.insert("acquiredAtMs".to_string(), json!(self.acquired_at_ms));
        obj.insert("renewedAtMs".to_string(), json!(self.renewed_at_ms));
        obj.insert("expiresAtMs".to_string(), json!(self.expires_at_ms));
        obj.insert("remainingMs".to_string(), json!(remaining_ms));
        Value::Object(obj)
    }

    /// Serializes sanitized status metadata without exposing the secret `token`.
    #[must_use]
    pub fn to_status_json(
        &self,
        now_wall_ms: u64,
        now_mono_ms: Option<u64>,
        cur_boot: Option<&str>,
    ) -> Value {
        let remaining_ms = self.remaining_ms(now_wall_ms, now_mono_ms, cur_boot);
        let mut obj = serde_json::Map::new();
        obj.insert("device".to_string(), json!(self.device));
        obj.insert("deviceKey".to_string(), json!(self.device_key));
        obj.insert("fencingToken".to_string(), json!(self.fencing_token));
        if let Some(holder) = &self.holder {
            obj.insert("holder".to_string(), json!(holder));
        }
        if let Some(pid) = self.owner_pid {
            obj.insert("ownerPid".to_string(), json!(pid));
        }
        obj.insert("acquiredByPid".to_string(), json!(self.acquired_by_pid));
        obj.insert("ttlSecs".to_string(), json!(self.ttl_secs));
        obj.insert("acquiredAtMs".to_string(), json!(self.acquired_at_ms));
        obj.insert("renewedAtMs".to_string(), json!(self.renewed_at_ms));
        obj.insert("expiresAtMs".to_string(), json!(self.expires_at_ms));
        obj.insert("remainingMs".to_string(), json!(remaining_ms));
        Value::Object(obj)
    }
}

/// Persistent lease table stored at `~/.phone-cli/leases.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseStore {
    /// Schema version (`1`).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Next monotonic fencing token to issue (`>= 1`).
    #[serde(default = "default_next_fencing_token")]
    pub next_fencing_token: u64,
    /// Map from canonical device key to active lease record.
    #[serde(default)]
    pub leases: BTreeMap<String, LeaseRecord>,
}

const fn default_next_fencing_token() -> u64 {
    1
}

impl Default for LeaseStore {
    fn default() -> Self {
        Self {
            version: LEASES_FILE_VERSION,
            next_fencing_token: 1,
            leases: BTreeMap::new(),
        }
    }
}

/// Request parameters for acquiring a device lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireRequest {
    /// Target device identifier.
    pub device: String,
    /// Requested TTL in seconds (`1..=86_400`).
    pub ttl_secs: u64,
    /// Optional holder label (`1..=128` printable chars).
    pub holder: Option<String>,
    /// Optional owner PID bound for dead-PID reaping.
    pub owner_pid: Option<u32>,
    /// Maximum seconds to wait if another active lease holds the device (`0..=3_600`).
    pub wait_secs: u64,
}

/// Request parameters for renewing an existing lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRenewRequest {
    /// Optional device identifier (when omitted, looked up by `token`).
    pub device: Option<String>,
    /// Active lease token returned by `acquire`.
    pub token: String,
    /// Optional replacement TTL in seconds (preserves current TTL when `None`).
    pub ttl_secs: Option<u64>,
}

/// Request parameters for releasing an existing lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseReleaseRequest {
    /// Optional device identifier (required when `force == true`).
    pub device: Option<String>,
    /// Active lease token returned by `acquire` (optional only when `force == true`).
    pub token: Option<String>,
    /// Force-clear the device lease without verifying the token.
    pub force: bool,
}

/// Result of `lease_status_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseStatusReport {
    /// Queried device filter if one was supplied.
    pub queried_device: Option<String>,
    /// Active leases matching the query (or all active leases when unfiltered).
    pub leases: Vec<LeaseRecord>,
    /// Number of expired or dead-PID leases reaped during this inspection.
    pub reaped: usize,
}

/// Validates a lease TTL in seconds (`1..=86_400`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] when `ttl_secs` is outside `1..=86_400`.
pub fn validate_ttl_secs(ttl_secs: u64) -> Result<u64, CliError> {
    if !(MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&ttl_secs) {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "--ttl-secs must be between {MIN_LEASE_TTL_SECS} and {MAX_LEASE_TTL_SECS} (got {ttl_secs})"
            ),
        ));
    }
    Ok(ttl_secs)
}

/// Validates a wait timeout in seconds (`0..=3_600`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] when `wait_secs` exceeds `3_600`.
pub fn validate_wait_secs(wait_secs: u64) -> Result<u64, CliError> {
    if wait_secs > MAX_WAIT_SECS {
        return Err(CliError::bad_request(
            "bad_request",
            format!("--wait-secs must be between 0 and {MAX_WAIT_SECS} (got {wait_secs})"),
        ));
    }
    Ok(wait_secs)
}

/// Validates an optional `--holder` label (`1..=128` trimmed chars, no control characters).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if empty, too long, or containing control characters.
pub fn validate_holder_label(raw: &str) -> Result<String, CliError> {
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(CliError::bad_request(
            "bad_request",
            "--holder must not contain NUL, newline, or control characters",
        ));
    }
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 || count > MAX_HOLDER_CHARS {
        return Err(CliError::bad_request(
            "bad_request",
            format!("--holder must be 1 to {MAX_HOLDER_CHARS} characters after trimming"),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validates a non-empty device identifier for leasing.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] when the device identifier is empty or contains control characters.
pub fn validate_lease_device(raw: &str) -> Result<String, CliError> {
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(CliError::bad_request(
            "bad_request",
            "device identifier must not contain NUL or control characters",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "device identifier must be non-empty",
        ));
    }
    Ok(trimmed.to_string())
}

/// Resolves the default leases file path (`PHONE_CLI_LEASES_FILE` or `~/.phone-cli/leases.json`).
#[must_use]
pub fn default_leases_file() -> PathBuf {
    if let Ok(override_path) = std::env::var(LEASES_FILE_ENV) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return resolve_path(Path::new(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        );
    home.join(".phone-cli").join("leases.json")
}

/// Checks whether a process with `pid` is currently alive (cross-platform, zero `unsafe`).
///
/// On Linux, reads `/proc/<pid>/stat` directly and treats zombie (`Z`) and dead (`X`) tasks as
/// dead. On macOS and other Unix platforms, probes `kill -0 <pid>`. On Windows, queries
/// `tasklist`. Returns `false` for PID `0`.
#[must_use]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        let proc_root = Path::new("/proc");
        if proc_root.is_dir() {
            let stat_path = proc_root.join(pid.to_string()).join("stat");
            match fs::read_to_string(&stat_path) {
                Ok(contents) => {
                    if let Some(after_comm) =
                        contents.rfind(')').and_then(|i| contents.get(i + 1..))
                    {
                        if let Some(state_ch) = after_comm.trim_start().chars().next() {
                            return !matches!(state_ch, 'Z' | 'X' | 'x');
                        }
                    }
                    return true;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return true,
                Err(_) => {}
            }
        }
        probe_pid_with_kill_zero(pid)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        probe_pid_with_kill_zero(pid)
    }

    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};
        let Ok(output) = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .output()
        else {
            return true;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let needle = format!("\"{pid}\"");
        stdout.lines().any(|line| line.contains(&needle))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(unix)]
fn probe_pid_with_kill_zero(pid: u32) -> bool {
    use std::process::{Command, Stdio};
    let Ok(output) = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
    else {
        return true;
    };
    if output.status.success() {
        return true;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("operation not permitted") || stderr.contains("eperm")
}

fn now_wall_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

#[cfg(target_os = "linux")]
fn now_monotonic_ms() -> Option<u64> {
    let raw = fs::read_to_string("/proc/uptime").ok()?;
    let secs_str = raw.split_whitespace().next()?;
    let (whole_str, frac_str) = secs_str.split_once('.').unwrap_or((secs_str, ""));
    let whole: u64 = whole_str.parse().ok()?;
    let mut frac_ms: u64 = 0;
    let mut scale: u64 = 100;
    for b in frac_str.bytes().take(3) {
        if !b.is_ascii_digit() {
            return None;
        }
        frac_ms += u64::from(b - b'0') * scale;
        scale /= 10;
    }
    whole.checked_mul(1_000)?.checked_add(frac_ms)
}

#[cfg(not(target_os = "linux"))]
const fn now_monotonic_ms() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn current_boot_id() -> Option<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(not(target_os = "linux"))]
const fn current_boot_id() -> Option<String> {
    None
}

fn reap_stale_leases(
    store: &mut LeaseStore,
    now_wall: u64,
    now_mono: Option<u64>,
    boot_id: Option<&str>,
) -> usize {
    let before = store.leases.len();
    store.leases.retain(|_, rec| {
        if rec.is_expired(now_wall, now_mono, boot_id) {
            return false;
        }
        if let Some(pid) = rec.owner_pid {
            if !is_pid_alive(pid) {
                return false;
            }
        }
        true
    });
    before.saturating_sub(store.leases.len())
}

fn format_holder_summary(rec: &LeaseRecord, remaining_ms: u64) -> String {
    let rem_secs = remaining_ms.div_ceil(1_000);
    let mut parts = Vec::new();
    if let Some(holder) = &rec.holder {
        parts.push(format!("holder \"{holder}\""));
    }
    let pid = rec.owner_pid.unwrap_or(rec.acquired_by_pid);
    parts.push(format!("pid {pid}"));
    parts.push(format!("fencing #{}", rec.fencing_token));
    parts.push(format!("{rem_secs}s remaining"));
    parts.join(", ")
}

fn generate_lease_token() -> Result<String, CliError> {
    let hex = generate_csrf_token()?;
    Ok(format!("lease_{hex}"))
}

/// Acquires an exclusive TTL lease for `req.device` in the lease store at `path`.
///
/// Automatically reaps expired and dead-PID leases. When another active lease holds the device,
/// fails fast if `req.wait_secs == 0`, or polls cleanly until acquired or `req.wait_secs` elapses.
///
/// # Errors
///
/// Returns [`CliError`] on invalid arguments, lease conflict (`device_leased` / `lease_timeout`),
/// symlink violation, or filesystem error.
pub fn acquire_lease_at(path: &Path, req: &LeaseAcquireRequest) -> Result<LeaseRecord, CliError> {
    acquire_lease_inner(path, req, false, "lease_timeout", false)
}

/// Claims an exclusive local single-driver lease for `req.device` in the lease store at `path`
/// (`phone claim`), backed by the exact same `~/.phone-cli/leases.json` store and OS advisory lock
/// as [`acquire_lease_at`].
///
/// When `force` is `true`, atomically replaces any existing lease on the target device with a
/// fresh 256-bit token and strictly monotonic fencing token. When `force` is `false` and another
/// live holder owns the device (immediately or after `req.wait_secs` expires), returns
/// `device_leased` naming the current holder, PID, fencing token, and remaining TTL.
///
/// # Errors
///
/// Returns [`CliError`] on invalid arguments, lease conflict (`device_leased`), symlink violation,
/// or filesystem error.
pub fn claim_lease_at(
    path: &Path,
    req: &LeaseAcquireRequest,
    force: bool,
) -> Result<LeaseRecord, CliError> {
    acquire_lease_inner(path, req, force, "device_leased", true)
}

fn acquire_lease_inner(
    path: &Path,
    req: &LeaseAcquireRequest,
    force: bool,
    timeout_code: &'static str,
    claim_verb: bool,
) -> Result<LeaseRecord, CliError> {
    let device = validate_lease_device(&req.device)?;
    let ttl_secs = validate_ttl_secs(req.ttl_secs)?;
    let wait_secs = validate_wait_secs(req.wait_secs)?;
    let holder = match &req.holder {
        Some(h) => Some(validate_holder_label(h)?),
        None => None,
    };
    if let Some(pid) = req.owner_pid {
        if pid == 0 {
            return Err(CliError::bad_request(
                "bad_request",
                "--pid must be a positive process ID",
            ));
        }
    }

    let device_key = canonical_device_key(&device);
    let wait_deadline = Instant::now() + Duration::from_secs(wait_secs);

    loop {
        let outcome = update_lease_store(path, |store| {
            let now_wall = now_wall_ms();
            let now_mono = now_monotonic_ms();
            let boot_id = current_boot_id();
            let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());
            if !force {
                if let Some(existing) = store.leases.get(&device_key) {
                    let remaining_ms =
                        existing.remaining_ms(now_wall, now_mono, boot_id.as_deref());
                    return Ok((Err((existing.clone(), remaining_ms)), reaped > 0));
                }
            }

            let token = generate_lease_token()?;
            let fencing_token = store.next_fencing_token.max(1);
            store.next_fencing_token = fencing_token.saturating_add(1);
            let ttl_ms = ttl_secs.saturating_mul(1_000);
            let record = LeaseRecord {
                device: device.clone(),
                device_key: device_key.clone(),
                token,
                fencing_token,
                holder: holder.clone(),
                owner_pid: req.owner_pid,
                acquired_by_pid: std::process::id(),
                ttl_secs,
                acquired_at_ms: now_wall,
                renewed_at_ms: now_wall,
                expires_at_ms: now_wall.saturating_add(ttl_ms),
                expires_mono_ms: now_mono.map(|m| m.saturating_add(ttl_ms)),
                boot_id,
            };
            store.leases.insert(device_key.clone(), record.clone());
            Ok((Ok(record), true))
        })?;

        match outcome {
            Ok(record) => return Ok(record),
            Err((existing, remaining_ms)) => {
                let summary = format_holder_summary(&existing, remaining_ms);
                if wait_secs == 0 {
                    let hint = if claim_verb {
                        "pass --wait-secs <N> to wait for release/expiry, --force to replace the lease, or inspect with `phone lease status`"
                    } else {
                        "pass --wait-secs <N> to wait for release/expiry, or inspect with `phone lease status`"
                    };
                    return Err(CliError::runtime(
                        "device_leased",
                        format!("device \"{device}\" is currently leased ({summary})"),
                    )
                    .with_hint(hint));
                }
                let now_inst = Instant::now();
                if now_inst >= wait_deadline {
                    let action_verb = if claim_verb { "claim" } else { "lease" };
                    let hint = if claim_verb {
                        "wait longer with --wait-secs, pass --force to take over, or check the current holder via `phone lease status`"
                    } else {
                        "wait longer with --wait-secs, or check the current holder via `phone lease status`"
                    };
                    return Err(CliError::runtime(
                        timeout_code,
                        format!(
                            "timed out after {wait_secs}s waiting to {action_verb} device \"{device}\" ({summary})"
                        ),
                    )
                    .with_hint(hint));
                }
                let sleep_for =
                    WAIT_POLL_INTERVAL.min(wait_deadline.saturating_duration_since(now_inst));
                thread::sleep(sleep_for);
            }
        }
    }
}

/// Renews an active lease in the lease store at `path`, verifying `req.token` in constant time.
///
/// # Errors
///
/// Returns [`CliError`] if the lease is missing/expired (`lease_not_found`), the token does not
/// match (`lease_mismatch`), or persistence fails.
pub fn renew_lease_at(path: &Path, req: &LeaseRenewRequest) -> Result<LeaseRecord, CliError> {
    let token = req.token.trim();
    if token.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "--lease <token> is required to renew a lease",
        ));
    }
    let requested_ttl = match req.ttl_secs {
        Some(t) => Some(validate_ttl_secs(t)?),
        None => None,
    };
    let explicit_key = match &req.device {
        Some(dev) => Some(canonical_device_key(&validate_lease_device(dev)?)),
        None => None,
    };

    let outcome = update_lease_store(path, |store| {
        let now_wall = now_wall_ms();
        let now_mono = now_monotonic_ms();
        let boot_id = current_boot_id();
        let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());

        let target_key = if let Some(key) = &explicit_key {
            let Some(existing) = store.leases.get(key) else {
                return Ok((
                    Err(CliError::runtime(
                        "lease_not_found",
                        format!(
                            "no active lease found for device \"{}\"",
                            req.device.as_deref().unwrap_or(key)
                        ),
                    )),
                    reaped > 0,
                ));
            };
            if !constant_time_eq(existing.token.as_bytes(), token.as_bytes()) {
                return Ok((
                    Err(CliError::runtime(
                        "lease_mismatch",
                        format!(
                            "lease token does not match active lease for device \"{}\" (fencing #{})",
                            existing.device, existing.fencing_token
                        ),
                    )),
                    reaped > 0,
                ));
            }
            key.clone()
        } else {
            let found = store
                .leases
                .iter()
                .find(|(_, rec)| constant_time_eq(rec.token.as_bytes(), token.as_bytes()))
                .map(|(k, _)| k.clone());
            let Some(key) = found else {
                return Ok((
                    Err(CliError::runtime(
                        "lease_not_found",
                        "no active lease matches the provided --lease token (expired or released)",
                    )),
                    reaped > 0,
                ));
            };
            key
        };

        let Some(rec) = store.leases.get_mut(&target_key) else {
            return Ok((
                Err(CliError::runtime("lease_not_found", "lease not found")),
                reaped > 0,
            ));
        };
        let ttl_secs = requested_ttl.unwrap_or(rec.ttl_secs);
        let ttl_ms = ttl_secs.saturating_mul(1_000);
        rec.ttl_secs = ttl_secs;
        rec.renewed_at_ms = now_wall;
        rec.expires_at_ms = now_wall.saturating_add(ttl_ms);
        rec.expires_mono_ms = now_mono.map(|m| m.saturating_add(ttl_ms));
        rec.boot_id = boot_id;
        Ok((Ok(rec.clone()), true))
    })?;

    outcome
}

/// Releases an active lease in the lease store at `path`.
///
/// Requires constant-time `token` verification unless `req.force` is `true` with an explicit
/// `req.device`.
///
/// # Errors
///
/// Returns [`CliError`] if arguments are invalid, no matching lease exists (`lease_not_found`),
/// or the token does not match (`lease_mismatch`).
pub fn release_lease_at(path: &Path, req: &LeaseReleaseRequest) -> Result<LeaseRecord, CliError> {
    let explicit_key = match &req.device {
        Some(dev) => Some(canonical_device_key(&validate_lease_device(dev)?)),
        None => None,
    };
    let token_opt = req
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if req.force {
        if explicit_key.is_none() {
            return Err(CliError::bad_request(
                "bad_request",
                "--force release requires --device <id-or-name>",
            ));
        }
    } else if token_opt.is_none() {
        return Err(CliError::bad_request(
            "bad_request",
            "phone lease release requires --lease <token> (or --device <id> --force)",
        ));
    }

    let outcome = update_lease_store(path, |store| {
        let now_wall = now_wall_ms();
        let now_mono = now_monotonic_ms();
        let boot_id = current_boot_id();
        let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());

        let target_key = if let Some(key) = &explicit_key {
            let Some(existing) = store.leases.get(key) else {
                return Ok((
                    Err(CliError::runtime(
                        "lease_not_found",
                        format!(
                            "no active lease found for device \"{}\"",
                            req.device.as_deref().unwrap_or(key)
                        ),
                    )),
                    reaped > 0,
                ));
            };
            if !req.force {
                let tok = token_opt.unwrap_or("");
                if !constant_time_eq(existing.token.as_bytes(), tok.as_bytes()) {
                    return Ok((
                        Err(CliError::runtime(
                            "lease_mismatch",
                            format!(
                                "lease token does not match active lease for device \"{}\" (fencing #{})",
                                existing.device, existing.fencing_token
                            ),
                        )),
                        reaped > 0,
                    ));
                }
            }
            key.clone()
        } else {
            let tok = token_opt.unwrap_or("");
            let found = store
                .leases
                .iter()
                .find(|(_, rec)| constant_time_eq(rec.token.as_bytes(), tok.as_bytes()))
                .map(|(k, _)| k.clone());
            let Some(key) = found else {
                return Ok((
                    Err(CliError::runtime(
                        "lease_not_found",
                        "no active lease matches the provided --lease token (already expired or released)",
                    )),
                    reaped > 0,
                ));
            };
            key
        };

        let Some(removed) = store.leases.remove(&target_key) else {
            return Ok((
                Err(CliError::runtime("lease_not_found", "lease not found")),
                reaped > 0,
            ));
        };
        Ok((Ok(removed), true))
    })?;

    outcome
}

/// Inspects active leases in `path` after automatically reaping expired and dead-PID leases.
///
/// # Errors
///
/// Returns [`CliError`] on invalid device query or store I/O error.
pub fn lease_status_at(path: &Path, device: Option<&str>) -> Result<LeaseStatusReport, CliError> {
    let queried_device = match device {
        Some(raw) => Some(validate_lease_device(raw)?),
        None => None,
    };
    let filter_key = queried_device.as_deref().map(canonical_device_key);

    let (leases, reaped) = update_lease_store(path, |store| {
        let now_wall = now_wall_ms();
        let now_mono = now_monotonic_ms();
        let boot_id = current_boot_id();
        let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());
        let active: Vec<LeaseRecord> = match &filter_key {
            Some(key) => store.leases.get(key).cloned().into_iter().collect(),
            None => store.leases.values().cloned().collect(),
        };
        Ok(((active, reaped), reaped > 0))
    })?;

    Ok(LeaseStatusReport {
        queried_device,
        leases,
        reaped,
    })
}

/// Enforces device lease ownership before a targeting command touches `device_id`.
///
/// Semantics:
/// - Unleased device + `provided_lease == None`: passes immediately (zero-config UX unchanged).
/// - Unleased device + `provided_lease == Some(_)`: fails with `lease_not_found` (fencing safety).
/// - Leased device + matching `provided_lease`: passes immediately.
/// - Leased device + mismatching `provided_lease`: fails fast with `lease_mismatch`.
/// - Leased device + `provided_lease == None`: fails fast with `device_leased` when
///   `wait_secs == 0`, or waits up to `wait_secs` for the lease to clear/expire/reap.
///
/// # Errors
///
/// Returns [`CliError`] on lease conflict, timeout, mismatch, or store error.
pub fn enforce_device_lease_at(
    path: &Path,
    device_id: &str,
    provided_lease: Option<&str>,
    wait_secs: u64,
) -> Result<(), CliError> {
    enforce_device_lease_inner(
        path,
        device_id,
        provided_lease,
        wait_secs,
        STORE_LOCK_TIMEOUT,
        None,
    )
}

/// Immediate non-blocking lease check against `path`: uses a single non-blocking store lock
/// attempt (never waits on store lock contention or lease holders) and fails closed with `busy`
/// if the store lock is currently held.
///
/// # Errors
///
/// Returns [`CliError`] if the lease store is busy, the lease expired/released, or another holder
/// owns the device.
pub fn enforce_device_lease_nonblocking_at(
    path: &Path,
    device_id: &str,
    provided_lease: Option<&str>,
) -> Result<(), CliError> {
    enforce_device_lease_inner(path, device_id, provided_lease, 0, Duration::ZERO, None)
}

/// Enforces device lease ownership against `path`, bounding both store-lock acquisition and any
/// lease wait by `deadline`.
///
/// # Errors
///
/// Returns [`CliError`] on lease conflict, mismatch, timeout, busy store lock, or store error.
pub fn enforce_device_lease_bounded_at(
    path: &Path,
    device_id: &str,
    provided_lease: Option<&str>,
    wait_secs: u64,
    deadline: Instant,
) -> Result<(), CliError> {
    enforce_device_lease_inner(
        path,
        device_id,
        provided_lease,
        wait_secs,
        STORE_LOCK_TIMEOUT,
        Some(deadline),
    )
}

fn enforce_device_lease_inner(
    path: &Path,
    device_id: &str,
    provided_lease: Option<&str>,
    wait_secs: u64,
    lock_timeout_cap: Duration,
    hard_deadline: Option<Instant>,
) -> Result<(), CliError> {
    let trimmed_dev = device_id.trim();
    if trimmed_dev.is_empty() {
        return Ok(());
    }
    let wait_secs = validate_wait_secs(wait_secs)?;
    let provided = provided_lease.map(str::trim).filter(|s| !s.is_empty());
    let device_key = canonical_device_key(trimmed_dev);

    let resolved_path = resolve_path(path);
    if provided.is_none() && !resolved_path.exists() && !lease_lock_path(&resolved_path).exists() {
        return Ok(());
    }

    let wait_deadline = match hard_deadline {
        Some(dl) => (Instant::now() + Duration::from_secs(wait_secs)).min(dl),
        None => Instant::now() + Duration::from_secs(wait_secs),
    };

    loop {
        let lock_timeout = match hard_deadline {
            Some(dl) => lock_timeout_cap.min(dl.saturating_duration_since(Instant::now())),
            None => lock_timeout_cap,
        };
        let existing_opt = update_lease_store_with_timeout(path, lock_timeout, |store| {
            let now_wall = now_wall_ms();
            let now_mono = now_monotonic_ms();
            let boot_id = current_boot_id();
            let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());
            let found = store.leases.get(&device_key).cloned().map(|rec| {
                let rem = rec.remaining_ms(now_wall, now_mono, boot_id.as_deref());
                (rec, rem)
            });
            Ok((found, reaped > 0))
        })?;

        match (existing_opt, provided) {
            (None, None) => return Ok(()),
            (None, Some(_)) => {
                return Err(CliError::runtime(
                    "lease_not_found",
                    format!(
                        "provided --lease token is not active for device \"{trimmed_dev}\" (expired or released)"
                    ),
                )
                .with_hint(
                    "re-acquire with `phone lease acquire -d <device>` before retrying",
                ));
            }
            (Some((active, rem)), Some(tok)) => {
                if constant_time_eq(active.token.as_bytes(), tok.as_bytes()) {
                    return Ok(());
                }
                let summary = format_holder_summary(&active, rem);
                return Err(CliError::runtime(
                    "lease_mismatch",
                    format!(
                        "device \"{trimmed_dev}\" is leased by another holder ({summary}); provided --lease token does not match"
                    ),
                )
                .with_hint("acquire a new lease with `phone lease acquire -d <device> --wait-secs <N>`"));
            }
            (Some((active, rem)), None) => {
                let summary = format_holder_summary(&active, rem);
                if wait_secs == 0 {
                    return Err(CliError::runtime(
                        "device_leased",
                        format!("device \"{trimmed_dev}\" is currently leased ({summary})"),
                    )
                    .with_hint(
                        "pass --lease <token> if you own this lease, or --wait-secs <N> to wait until it clears",
                    ));
                }
                let now_inst = Instant::now();
                if now_inst >= wait_deadline {
                    return Err(CliError::runtime(
                        "lease_timeout",
                        format!(
                            "timed out after {wait_secs}s waiting for lease on device \"{trimmed_dev}\" ({summary})"
                        ),
                    ));
                }
                let sleep_for =
                    WAIT_POLL_INTERVAL.min(wait_deadline.saturating_duration_since(now_inst));
                thread::sleep(sleep_for);
            }
        }
    }
}

/// Resolves the concrete device ID owning an active lease matching `provided_lease` in `path`.
///
/// # Errors
///
/// Returns [`CliError`] on lease store I/O or lock failure.
pub(crate) fn resolve_device_for_lease_token_at(
    path: &Path,
    provided_lease: &str,
) -> Result<Option<String>, CliError> {
    let tok = provided_lease.trim();
    if tok.is_empty() {
        return Ok(None);
    }
    let resolved_path = resolve_path(path);
    if !resolved_path.exists() && !lease_lock_path(&resolved_path).exists() {
        return Ok(None);
    }
    update_lease_store(path, |store| {
        let now_wall = now_wall_ms();
        let now_mono = now_monotonic_ms();
        let boot_id = current_boot_id();
        let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());
        let found = store
            .leases
            .values()
            .find(|rec| constant_time_eq(rec.token.as_bytes(), tok.as_bytes()))
            .map(|rec| rec.device.clone());
        Ok((found, reaped > 0))
    })
}

/// Resolves any stored alias in `~/.phone-cli/devices.json` best-effort and enforces the default
/// lease store for `device_query` with `global.lease` / `global.wait_secs`.
///
/// # Errors
///
/// Returns [`CliError`] on lease conflict, mismatch, timeout, or store error.
pub fn enforce_default_device_lease(
    device_query: &str,
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let resolved_id = resolve_device_id_for_lease_best_effort(device_query);
    enforce_device_lease_at(
        &default_leases_file(),
        &resolved_id,
        global.lease.as_deref(),
        global.wait_secs.unwrap_or(0),
    )
}

/// Resolves any stored alias in `~/.phone-cli/devices.json` best-effort and enforces the default
/// lease store bounded by `deadline` (bounding both store-lock acquisition and lease waits).
///
/// # Errors
///
/// Returns [`CliError`] on lease conflict, mismatch, timeout, busy store lock, or store error.
pub fn enforce_default_device_lease_bounded(
    device_query: &str,
    global: &GlobalOptions,
    deadline: Instant,
) -> Result<(), CliError> {
    let resolved_id = resolve_device_id_for_lease_best_effort(device_query);
    enforce_device_lease_bounded_at(
        &default_leases_file(),
        &resolved_id,
        global.lease.as_deref(),
        global.wait_secs.unwrap_or(0),
        deadline,
    )
}

/// Non-blocking lease recheck against the default lease store (single non-blocking lock attempt,
/// zero wait) used immediately before device operations during long-lived flows (`phone walk`,
/// `phone live`).
///
/// # Errors
///
/// Returns [`CliError`] if the store lock is busy, or the lease expired, was released, or belongs
/// to another holder.
pub fn enforce_default_device_lease_nonblocking(
    device_id: &str,
    lease_token: Option<&str>,
) -> Result<(), CliError> {
    let resolved_id = resolve_device_id_for_lease_best_effort(device_id);
    enforce_device_lease_nonblocking_at(&default_leases_file(), &resolved_id, lease_token)
}

/// Pre-checks the device lease before opening drivers whenever `global.device` is explicitly set.
///
/// Returns the canonical key that was checked (if any) so callers can avoid double-checking when
/// the resolved target matches the same canonical key. When `global.lease` is set and the query is
/// not a stored alias and has no direct entry in the lease store, precheck defers token validation
/// (`Ok(None)`) until backend resolution maps any live display name to its canonical device ID.
///
/// # Errors
///
/// Returns [`CliError`] on lease conflict, mismatch, or timeout.
pub fn precheck_explicit_device_lease(global: &GlobalOptions) -> Result<Option<String>, CliError> {
    let Some(raw) = global.device.as_deref() else {
        return Ok(None);
    };
    let (resolved_id, from_stored_alias) = resolve_device_id_and_alias_flag(raw);
    precheck_device_lease_at(
        &default_leases_file(),
        &resolved_id,
        from_stored_alias,
        global.lease.as_deref(),
        global.wait_secs.unwrap_or(0),
    )
}

pub(crate) fn precheck_device_lease_at(
    path: &Path,
    device_id: &str,
    known_canonical_id: bool,
    provided_lease: Option<&str>,
    wait_secs: u64,
) -> Result<Option<String>, CliError> {
    let trimmed_dev = device_id.trim();
    if trimmed_dev.is_empty() {
        return Ok(None);
    }
    let provided = provided_lease.map(str::trim).filter(|s| !s.is_empty());
    let device_key = canonical_device_key(trimmed_dev);

    if provided.is_some() && !known_canonical_id {
        let resolved_path = resolve_path(path);
        if !resolved_path.exists() && !lease_lock_path(&resolved_path).exists() {
            return Ok(None);
        }
        let has_direct_entry = update_lease_store(path, |store| {
            let now_wall = now_wall_ms();
            let now_mono = now_monotonic_ms();
            let boot_id = current_boot_id();
            let reaped = reap_stale_leases(store, now_wall, now_mono, boot_id.as_deref());
            Ok((store.leases.contains_key(&device_key), reaped > 0))
        })?;
        if !has_direct_entry {
            return Ok(None);
        }
    }

    enforce_device_lease_at(path, trimmed_dev, provided, wait_secs)?;
    Ok(Some(device_key))
}

fn resolve_device_id_for_lease_best_effort(raw: &str) -> String {
    resolve_device_id_and_alias_flag(raw).0
}

fn resolve_device_id_and_alias_flag(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let registry = load_default_device_registry_best_effort();
    if let Some(entry) = registry.resolve_alias(trimmed) {
        return (entry.id.clone(), true);
    }
    (trimmed.to_string(), false)
}

fn resolve_cli_lease_device(
    global: &GlobalOptions,
    positional: Option<&str>,
    required: bool,
) -> Result<Option<String>, CliError> {
    let raw_opt = match (global.device.as_deref(), positional) {
        (Some(a), Some(b)) if a.trim() != b.trim() => {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "conflicting device arguments: --device \"{a}\" and positional \"{b}\"; pass only one"
                ),
            ));
        }
        (Some(a), _) => Some(a.trim().to_string()),
        (None, Some(b)) => Some(b.trim().to_string()),
        (None, None) => None,
    };

    if let Some(raw) = raw_opt {
        let validated = validate_lease_device(&raw)?;
        let registry = load_default_device_registry_best_effort();
        if let Some(entry) = registry.resolve_alias(&validated) {
            return Ok(Some(entry.id.clone()));
        }
        if !global.cloud {
            if let Ok(resolved) = resolve_local_device_id(&validated, global.platform) {
                if !resolved.trim().is_empty() {
                    return Ok(Some(resolved));
                }
            }
        }
        return Ok(Some(validated));
    }

    if !required {
        return Ok(None);
    }

    Err(CliError::bad_request(
        "bad_request",
        "phone lease acquire requires --device <id-or-name> (or a positional device ID)",
    ))
}

fn default_owner_pid_from_env() -> Result<Option<u32>, CliError> {
    let Ok(raw) = std::env::var(LEASE_PID_ENV) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let pid = trimmed.parse::<u32>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("{LEASE_PID_ENV} must be a positive integer PID (got \"{trimmed}\")"),
        )
    })?;
    if pid == 0 {
        return Err(CliError::bad_request(
            "bad_request",
            format!("{LEASE_PID_ENV} must be a positive integer PID"),
        ));
    }
    Ok(Some(pid))
}

fn merge_lease_token(
    explicit_token: Option<&str>,
    global_lease: Option<&str>,
) -> Result<Option<String>, CliError> {
    let tok = explicit_token.map(str::trim).filter(|s| !s.is_empty());
    let glob = global_lease.map(str::trim).filter(|s| !s.is_empty());
    match (tok, glob) {
        (Some(a), Some(b)) if a != b => Err(CliError::bad_request(
            "bad_request",
            "conflicting lease tokens: --token and --lease differ; pass only one",
        )),
        (Some(a), _) => Ok(Some(a.to_string())),
        (None, Some(b)) => Ok(Some(b.to_string())),
        (None, None) => Ok(None),
    }
}

/// Executes `phone claim`, `phone release`, and `phone lease <acquire|renew|release|status>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid arguments, lease conflict, missing/mismatched lease, or I/O error.
#[allow(clippy::too_many_lines)]
pub fn run_lease(global: &GlobalOptions, action: &LeaseAction) -> Result<CommandOutput, CliError> {
    let path = default_leases_file();
    let now_wall = now_wall_ms();
    let now_mono = now_monotonic_ms();
    let boot_id = current_boot_id();

    match action {
        LeaseAction::Claim {
            device,
            ttl_secs,
            holder,
            pid,
            force,
        } => {
            if global.lease.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "cannot pass --lease to `phone claim`; use `phone lease renew --lease <token>` to extend an active lease",
                ));
            }
            let target_device = match resolve_cli_lease_device(global, device.as_deref(), false)? {
                Some(dev) => dev,
                None if !global.cloud => resolve_auto_local_device_id(global).map_err(|err| {
                    CliError::bad_request(
                        "bad_request",
                        format!(
                            "phone claim requires a device (pass <device>, --device <id-or-name>, or connect a single ready local device): {}",
                            err.message
                        ),
                    )
                })?,
                None => {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "phone claim requires a device (pass <device> or --device <id-or-name>)",
                    ));
                }
            };
            let owner_pid = match pid {
                Some(p) => Some(*p),
                None => default_owner_pid_from_env()?,
            };
            let req = LeaseAcquireRequest {
                device: target_device,
                ttl_secs: *ttl_secs,
                holder: holder.clone(),
                owner_pid,
                wait_secs: global.wait_secs.unwrap_or(0),
            };
            let record = claim_lease_at(&path, &req, *force)?;
            let mut payload =
                record.to_owned_json(now_wall_ms(), now_monotonic_ms(), boot_id.as_deref());
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("action".to_string(), json!("claim"));
                if *force {
                    obj.insert("forced".to_string(), json!(true));
                }
            }
            let text = format_owned_lease_text("claimed", &record, global.output_format());
            Ok(CommandOutput::ok(text, payload))
        }
        LeaseAction::Acquire {
            device,
            ttl_secs,
            holder,
            pid,
        } => {
            if global.lease.is_some() {
                return Err(CliError::bad_request(
                    "bad_request",
                    "cannot pass --lease to `phone lease acquire`; use `phone lease renew --lease <token>` to extend an active lease",
                ));
            }
            let target_device = resolve_cli_lease_device(global, device.as_deref(), true)?
                .ok_or_else(|| CliError::bad_request("bad_request", "missing device identifier"))?;
            let owner_pid = match pid {
                Some(p) => Some(*p),
                None => default_owner_pid_from_env()?,
            };
            let req = LeaseAcquireRequest {
                device: target_device,
                ttl_secs: *ttl_secs,
                holder: holder.clone(),
                owner_pid,
                wait_secs: global.wait_secs.unwrap_or(0),
            };
            let record = acquire_lease_at(&path, &req)?;
            let mut payload =
                record.to_owned_json(now_wall_ms(), now_monotonic_ms(), boot_id.as_deref());
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("action".to_string(), json!("acquire"));
            }
            let text = format_owned_lease_text("acquired", &record, global.output_format());
            Ok(CommandOutput::ok(text, payload))
        }
        LeaseAction::Renew {
            device,
            token,
            ttl_secs,
        } => {
            let resolved_device = resolve_cli_lease_device(global, device.as_deref(), false)?;
            let effective_token = merge_lease_token(token.as_deref(), global.lease.as_deref())?
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "phone lease renew requires --lease <token>",
                    )
                })?;
            let req = LeaseRenewRequest {
                device: resolved_device,
                token: effective_token,
                ttl_secs: *ttl_secs,
            };
            let record = renew_lease_at(&path, &req)?;
            let mut payload =
                record.to_owned_json(now_wall_ms(), now_monotonic_ms(), boot_id.as_deref());
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("action".to_string(), json!("renew"));
            }
            let text = format_owned_lease_text("renewed", &record, global.output_format());
            Ok(CommandOutput::ok(text, payload))
        }
        LeaseAction::Release {
            device,
            token,
            force,
        } => {
            let resolved_device = resolve_cli_lease_device(global, device.as_deref(), false)?;
            let effective_token = merge_lease_token(token.as_deref(), global.lease.as_deref())?;
            let req = LeaseReleaseRequest {
                device: resolved_device,
                token: effective_token,
                force: *force,
            };
            let removed = release_lease_at(&path, &req)?;
            let payload = json!({
                "action": "release",
                "released": true,
                "device": removed.device,
                "deviceKey": removed.device_key,
                "fencingToken": removed.fencing_token,
                "forced": *force,
            });
            let text = format_released_lease_text(&removed, global.output_format());
            Ok(CommandOutput::ok(text, payload))
        }
        LeaseAction::Status { device } => {
            let resolved_device = resolve_cli_lease_device(global, device.as_deref(), false)?;
            let report = lease_status_at(&path, resolved_device.as_deref())?;
            let items: Vec<Value> = report
                .leases
                .iter()
                .map(|r| r.to_status_json(now_wall, now_mono, boot_id.as_deref()))
                .collect();

            let payload = if let Some(q) = &report.queried_device {
                json!({
                    "action": "status",
                    "device": q,
                    "leased": !report.leases.is_empty(),
                    "lease": items.first().cloned().unwrap_or(Value::Null),
                    "reaped": report.reaped,
                })
            } else {
                json!({
                    "action": "status",
                    "count": items.len(),
                    "leases": items,
                    "reaped": report.reaped,
                })
            };

            let text = format_status_text(
                &report,
                now_wall,
                now_mono,
                boot_id.as_deref(),
                global.output_format(),
            );
            Ok(CommandOutput::ok(text, payload))
        }
    }
}

fn format_released_lease_text(rec: &LeaseRecord, fmt: OutputFormat) -> String {
    if fmt == OutputFormat::Markdown {
        format!(
            "### Lease released\n\n- **Device:** `{}`\n- **Fencing Token:** `{}`",
            rec.device, rec.fencing_token
        )
    } else {
        format!(
            "released lease for {} (fencing #{})",
            rec.device, rec.fencing_token
        )
    }
}

fn format_owned_lease_text(verb: &str, rec: &LeaseRecord, fmt: OutputFormat) -> String {
    let mut extra = String::new();
    if let Some(holder) = &rec.holder {
        let _ = write!(extra, " holder={holder}");
    }
    if let Some(pid) = rec.owner_pid {
        let _ = write!(extra, " pid={pid}");
    }
    if fmt == OutputFormat::Markdown {
        format!(
            "### Lease {verb}\n\n- **Device:** `{}`\n- **Token:** `{}`\n- **Fencing Token:** `{}`\n- **TTL:** {}s{}",
            rec.device,
            rec.token,
            rec.fencing_token,
            rec.ttl_secs,
            if extra.is_empty() {
                String::new()
            } else {
                format!("\n- **Owner:** {}", extra.trim())
            }
        )
    } else {
        format!(
            "{verb} lease for {} token={} fencing={} ttl={}s{extra}",
            rec.device, rec.token, rec.fencing_token, rec.ttl_secs
        )
    }
}

fn format_status_text(
    report: &LeaseStatusReport,
    now_wall: u64,
    now_mono: Option<u64>,
    boot_id: Option<&str>,
    fmt: OutputFormat,
) -> String {
    if report.leases.is_empty() {
        return match &report.queried_device {
            Some(dev) => format!("no active lease for {dev}"),
            None => "no active leases".to_string(),
        };
    }

    let mut out = String::new();
    if fmt == OutputFormat::Markdown {
        out.push_str(
            "| Device | Fencing | Holder | PID | Remaining |\n| --- | --- | --- | --- | --- |\n",
        );
        for rec in &report.leases {
            let rem_s = rec
                .remaining_ms(now_wall, now_mono, boot_id)
                .div_ceil(1_000);
            let holder = rec.holder.as_deref().unwrap_or("-");
            let pid = rec
                .owner_pid
                .map_or_else(|| "-".to_string(), |p| p.to_string());
            let _ = writeln!(
                out,
                "| `{}` | #{} | {} | {} | {}s |",
                rec.device, rec.fencing_token, holder, pid, rem_s
            );
        }
        return out.trim_end().to_string();
    }

    for (idx, rec) in report.leases.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let rem_s = rec
            .remaining_ms(now_wall, now_mono, boot_id)
            .div_ceil(1_000);
        let _ = write!(
            out,
            "{}  fencing=#{}  remaining={}s",
            rec.device, rec.fencing_token, rem_s
        );
        if let Some(holder) = &rec.holder {
            let _ = write!(out, "  holder={holder}");
        }
        if let Some(pid) = rec.owner_pid {
            let _ = write!(out, "  pid={pid}");
        }
    }
    out
}

fn resolve_path(raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| raw.to_path_buf(), |cwd| cwd.join(raw))
    }
}

fn is_macos_system_symlink(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let expected = match path.to_str() {
            Some("/var") => "private/var",
            Some("/tmp") => "private/tmp",
            Some("/etc") => "private/etc",
            _ => return false,
        };
        fs::read_link(path).is_ok_and(|target| {
            let s = target.to_string_lossy();
            s == expected || s == format!("/{expected}")
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

fn check_no_symlink_components(path: &Path, label: &str) -> Result<(), CliError> {
    let mut cur = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                cur.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                cur.push("..");
            }
            Component::Normal(part) => {
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !is_macos_system_symlink(&cur) {
                            return Err(CliError::bad_request(
                                "unsafe_path",
                                format!("refusing symbolic link at {label}: {}", cur.display()),
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(CliError::runtime(
                            "io_error",
                            format!("failed to inspect {label}: {err}"),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn check_not_symlink(path: &Path, label: &str) -> Result<Option<fs::Metadata>, CliError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!("refusing symbolic link at {label}: {}", path.display()),
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!("failed to inspect {label}: {err}"),
        )),
    }
}

fn check_not_symlink_dir(path: &Path, label: &str) -> Result<Option<fs::Metadata>, CliError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                if is_macos_system_symlink(path) {
                    return fs::metadata(path).map(Some).map_err(|err| {
                        CliError::runtime("io_error", format!("failed to inspect {label}: {err}"))
                    });
                }
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!("refusing symbolic link at {label}: {}", path.display()),
                ));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!("failed to inspect {label}: {err}"),
        )),
    }
}

fn set_private_dir_mode(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn ensure_private_parent_dir(dir: &Path) -> Result<(), CliError> {
    let resolved = resolve_path(dir);
    check_no_symlink_components(&resolved, "leases directory")?;

    let mut to_create = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        to_create.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }

    if let Some(meta) = check_not_symlink_dir(&cur, "leases ancestor")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "leases directory ancestor is not a directory: {}",
                    cur.display()
                ),
            ));
        }
    }

    for sub in to_create.into_iter().rev() {
        check_not_symlink(&sub, "leases directory")?;
        match fs::create_dir(&sub) {
            Ok(()) => {
                set_private_dir_mode(&sub).map_err(|err| {
                    CliError::runtime(
                        "io_error",
                        format!("failed to set 0700 on {}: {err}", sub.display()),
                    )
                })?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", sub.display()),
                ));
            }
        }
    }

    if let Some(meta) = check_not_symlink_dir(&resolved, "leases directory")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "leases parent path is not a directory: {}",
                    resolved.display()
                ),
            ));
        }
    }
    Ok(())
}

fn lease_lock_path(resolved_store: &Path) -> PathBuf {
    let mut lock_os = resolved_store.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

fn open_verified_lock_file(lock_path: &Path) -> Result<File, CliError> {
    if let Some(meta) = check_not_symlink(lock_path, "leases lock")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("leases lock is not a regular file: {}", lock_path.display()),
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let file = opts.open(lock_path).map_err(|err| {
        CliError::runtime("io_error", format!("failed to open leases lock: {err}"))
    })?;

    let file_meta = file.metadata().map_err(|err| {
        CliError::runtime("io_error", format!("failed to inspect leases lock: {err}"))
    })?;
    if !file_meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("leases lock is not a regular file: {}", lock_path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path_meta = fs::symlink_metadata(lock_path).map_err(|err| {
            CliError::bad_request(
                "unsafe_path",
                format!("leases lock changed during open: {err}"),
            )
        })?;
        if path_meta.file_type().is_symlink()
            || !path_meta.is_file()
            || path_meta.dev() != file_meta.dev()
            || path_meta.ino() != file_meta.ino()
        {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "leases lock target changed during open: {}",
                    lock_path.display()
                ),
            ));
        }
    }
    Ok(file)
}

struct LeaseStoreLock {
    // INVARIANT: holding the open file descriptor retains the OS advisory lock; never unlink the lockfile.
    _file: File,
}

impl LeaseStoreLock {
    fn acquire_with_timeout(store_path: &Path, timeout: Duration) -> Result<Self, CliError> {
        let resolved = resolve_path(store_path);
        check_no_symlink_components(&resolved, "leases file")?;

        let parent = resolved
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "leases file has no parent directory: {}",
                        resolved.display()
                    ),
                )
            })?;
        ensure_private_parent_dir(parent)?;

        let lock_path = lease_lock_path(&resolved);
        let mut file = open_verified_lock_file(&lock_path)?;

        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    let _ = file
                        .set_len(0)
                        .and_then(|()| file.seek(SeekFrom::Start(0)))
                        .and_then(|_| writeln!(file, "{}", std::process::id()))
                        .and_then(|()| file.flush());
                    return Ok(Self { _file: file });
                }
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if timeout.is_zero() || now >= deadline {
                        return Err(CliError::runtime(
                            "busy",
                            format!(
                                "leases store lock {} is busy; retry shortly",
                                lock_path.display()
                            ),
                        ));
                    }
                    let sleep_for =
                        STORE_LOCK_RETRY_DELAY.min(deadline.saturating_duration_since(now));
                    thread::sleep(sleep_for);
                }
                Err(TryLockError::Error(err)) => {
                    return Err(CliError::runtime(
                        "io_error",
                        format!("failed to acquire leases lock: {err}"),
                    ));
                }
            }
        }
    }
}

/// Loads a [`LeaseStore`] from `path`, returning an empty store if `path` does not exist.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations, I/O errors, or corrupt JSON.
pub fn load_lease_store(path: &Path) -> Result<LeaseStore, CliError> {
    let resolved = resolve_path(path);
    check_no_symlink_components(&resolved, "leases file")?;
    let Some(meta) = check_not_symlink(&resolved, "leases file")? else {
        return Ok(LeaseStore::default());
    };
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("leases path is not a regular file: {}", resolved.display()),
        ));
    }
    let raw = fs::read_to_string(&resolved).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to read {}: {err}", resolved.display()),
        )
    })?;
    serde_json::from_str(&raw).map_err(|err| {
        CliError::bad_request(
            "invalid_leases_file",
            format!("corrupt leases file {}: {err}", resolved.display()),
        )
    })
}

/// Atomically writes `store` to `path` with `0o700` parent directory, `0o600` temp file + rename,
/// and symlink refusal.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations, serialization errors, or filesystem failures.
pub fn save_lease_store(path: &Path, store: &LeaseStore) -> Result<(), CliError> {
    let resolved = resolve_path(path);
    check_no_symlink_components(&resolved, "leases file")?;

    let parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            CliError::bad_request(
                "unsafe_path",
                format!(
                    "leases file has no parent directory: {}",
                    resolved.display()
                ),
            )
        })?;
    ensure_private_parent_dir(parent)?;

    if let Some(meta) = check_not_symlink(&resolved, "leases file")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("leases path is not a regular file: {}", resolved.display()),
            ));
        }
    }

    let encoded = serde_json::to_string_pretty(store).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to encode leases store: {err}"),
        )
    })?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("leases.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp_path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to open temp leases file: {err}"),
        )
    })?;

    if let Err(err) = file
        .write_all(encoded.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to write temp leases file: {err}"),
        ));
    }
    drop(file);

    if let Err(err) = check_not_symlink(&resolved, "leases file") {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &resolved) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to replace leases file: {err}"),
        ));
    }
    Ok(())
}

fn update_lease_store<T, F>(path: &Path, mutate: F) -> Result<T, CliError>
where
    F: FnOnce(&mut LeaseStore) -> Result<(T, bool), CliError>,
{
    update_lease_store_with_timeout(path, STORE_LOCK_TIMEOUT, mutate)
}

fn update_lease_store_with_timeout<T, F>(
    path: &Path,
    lock_timeout: Duration,
    mutate: F,
) -> Result<T, CliError>
where
    F: FnOnce(&mut LeaseStore) -> Result<(T, bool), CliError>,
{
    let _lock = LeaseStoreLock::acquire_with_timeout(path, lock_timeout)?;
    let mut store = load_lease_store(path)?;
    let (result, changed) = mutate(&mut store)?;
    if changed {
        save_lease_store(path, &store)?;
    }
    Ok(result)
}
