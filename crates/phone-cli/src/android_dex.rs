//! Clean-room MIT resident Android Helper DEX (`android-engine`) NDJSON bridge.
//!
//! Speaks the `com.lusor.agent.LocalDaemon` protocol (`ping`, `version`, `display`, `clock`,
//! `state`/`snapshot`, `tap`, `longTap`, `type`, `clear`, `swipe`, `press`/`key`, `open`,
//! `screenshot`, `shutdown`) over either:
//! - piped `--stdio` (`adb shell CLASSPATH=... /system/bin/app_process /system/bin com.lusor.agent.LocalMain --serve --stdio`, default; private pipe with zero host TCP port exposed), or
//! - `adb forward tcp:<ephemeral> localabstract:<socket>` (explicit opt-in only via `PHONE_CLI_ANDROID_DEX_TRANSPORT=forward` or `PHONE_ANDROID_DEX_TRANSPORT=forward`).
//!
//! Discovers a staged `classes.dex` via absolute `PHONE_CLI_ANDROID_DEX` or trusted user cache /
//! binary-adjacent paths and falls back cleanly to standard `adb` transport whenever `classes.dex`
//! is not staged or the target device does not support `app_process`. Works over Wi-Fi ADB, USB
//! ADB, and Android Emulators.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use lusor_drivers::adb::validate_android_text;
use lusor_drivers::humanize::{
    SwipeCatchOpts, MAX_DEX_HUMANIZED_TYPE_CHARS, SWIPE_CATCH_MAX_AFTER_MS,
    SWIPE_CATCH_MAX_DURATION_MS, SWIPE_CATCH_MAX_HOLD_MS, SWIPE_CATCH_MIN_HOLD_MS,
};
use lusor_drivers::interact::{InteractElement, RawScreen};
use lusor_drivers::uiautomator::{recover_control_names, ScreenSize};
use lusor_format::{
    format_elements, Bounds, FormatOptions, NodeFlags, NodeRange, NodeRow, ScrollAxis,
    StructuredNode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::backend::is_url_target;
use crate::direct_adb::{direct_adb_env_enabled, AdbKeyPair, DirectAdbError, DirectAdbSession};
use crate::output::decode_base64;

/// Environment variable pointing to a staged `android-engine` `classes.dex` file
/// (set to `0`, `off`, `false`, or `none` to explicitly disable DEX acceleration).
pub const ANDROID_DEX_ENV: &str = "PHONE_CLI_ANDROID_DEX";
/// Environment variable selecting the DEX wire transport (`stdio` default, or opt-in `forward`).
pub const ANDROID_DEX_TRANSPORT_ENV: &str = "PHONE_CLI_ANDROID_DEX_TRANSPORT";
/// Alternate environment variable alias selecting the DEX wire transport (`stdio` or `forward`).
pub const ANDROID_DEX_TRANSPORT_ENV_ALT: &str = "PHONE_ANDROID_DEX_TRANSPORT";
/// On-device staging path for `classes.dex` inside `/data/local/tmp`.
pub const DEVICE_DEX_PATH: &str = "/data/local/tmp/lusor-android-engine.dex";
/// Default resident `LocalDaemon` idle timeout in seconds (`300`).
pub const DEFAULT_DEX_IDLE_SECS: u32 = 300;
/// Default resident `LocalDaemon` per-client read timeout in milliseconds (`15_000`).
pub const DEFAULT_DEX_CLIENT_TIMEOUT_MS: u32 = 15_000;
/// Maximum NDJSON request line length accepted by `LocalDaemon` (`64 KiB`).
pub const MAX_DEX_REQUEST_BYTES: usize = 64 * 1024;
/// Maximum NDJSON reply line length read from `LocalDaemon` (`32 MiB`, covers PNG screenshots).
pub const MAX_DEX_REPLY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum text length accepted by `LocalDaemon` `type` (`4096` UTF-16 code units).
pub const MAX_DEX_TYPE_CHARS: usize = 4_096;
/// Maximum UTF-16 code units sent in a single non-humanized Helper DEX `type` RPC.
pub const DEX_PLAIN_TYPE_CHUNK_CHARS: usize = 200;

const DEX_ADB_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const DEX_READY_TIMEOUT: Duration = Duration::from_secs(8);
const DEX_SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(15);
const DEX_TYPE_MS_PER_CHAR: u64 = 50;
const DEX_TYPE_MAX_TIMEOUT: Duration = Duration::from_secs(120);
const DEX_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Computes the I/O reply timeout for a Helper DEX `type` RPC of `utf16_len` code units.
#[must_use]
pub fn dex_type_timeout(utf16_len: usize) -> Duration {
    let extra = Duration::from_millis((utf16_len as u64).saturating_mul(DEX_TYPE_MS_PER_CHAR));
    DEX_SOCKET_IO_TIMEOUT
        .saturating_add(extra)
        .min(DEX_TYPE_MAX_TIMEOUT)
}

/// Splits `text` into UTF-8 slices whose UTF-16 code-unit length does not exceed
/// `max_utf16_units`.
///
/// Always returns at least one slice (a single empty slice for empty input) and never splits
/// inside a Unicode scalar value.
#[must_use]
pub fn split_dex_type_chunks(text: &str, max_utf16_units: usize) -> Vec<&str> {
    if text.is_empty() || max_utf16_units == 0 {
        return vec![text];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut units = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_units = ch.len_utf16();
        if units > 0 && units + ch_units > max_utf16_units {
            chunks.push(&text[start..idx]);
            start = idx;
            units = 0;
        }
        units += ch_units;
    }
    chunks.push(&text[start..]);
    chunks
}

fn adjust_chunked_type_error(
    err: AndroidDexError,
    chunk_idx: usize,
    injected_before: u64,
    total_expected: u64,
) -> AndroidDexError {
    if chunk_idx == 0 {
        return err;
    }
    match err {
        AndroidDexError::PreDispatch(msg) => AndroidDexError::Io(io::Error::other(format!(
            "android-dex transport closed mid-text after {injected_before}/{total_expected} chars: {msg}"
        ))),
        AndroidDexError::Remote {
            op,
            message,
            details,
        } => {
            let mut map = match details {
                Some(Value::Object(m)) => m,
                _ => serde_json::Map::new(),
            };
            let chunk_injected = map.get("injected").and_then(Value::as_u64).unwrap_or(0);
            map.insert(
                "injected".to_string(),
                json!(injected_before.saturating_add(chunk_injected)),
            );
            map.insert("expected".to_string(), json!(total_expected));
            AndroidDexError::Remote {
                op,
                message,
                details: Some(Value::Object(map)),
            }
        }
        other => other,
    }
}

/// Wire transport used to speak NDJSON to `com.lusor.agent.LocalDaemon`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DexTransportMode {
    /// Pipe NDJSON directly over `adb shell ... LocalMain --serve --stdio` (private, zero host TCP port).
    #[default]
    Stdio,
    /// Forward a loopback TCP port to the device's abstract Unix socket (`adb forward`; opt-in only).
    AdbForward,
}

impl DexTransportMode {
    /// Parses a transport env value (`forward` / `adb-forward` opts into `AdbForward`; all other
    /// values default to private `Stdio`).
    #[must_use]
    pub fn parse_env_value(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "forward" | "adb-forward" | "adb_forward" => Self::AdbForward,
            _ => Self::Stdio,
        }
    }

    /// Resolves the transport mode from `PHONE_CLI_ANDROID_DEX_TRANSPORT` (or
    /// `PHONE_ANDROID_DEX_TRANSPORT`), defaulting to private `Stdio`.
    #[must_use]
    pub fn from_env() -> Self {
        let raw = std::env::var(ANDROID_DEX_TRANSPORT_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var(ANDROID_DEX_TRANSPORT_ENV_ALT)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        match raw {
            Some(val) => Self::parse_env_value(&val),
            None => Self::Stdio,
        }
    }

    /// Returns the short canonical transport label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::AdbForward => "adb-forward",
        }
    }
}

/// Errors produced by the resident Android Helper DEX bridge.
#[derive(Debug, Error)]
pub enum AndroidDexError {
    /// `classes.dex` could not be found in env or standard cache paths.
    #[error("android-engine classes.dex not staged")]
    NotStaged,
    /// The `adb` executable is unavailable on `PATH`.
    #[error("adb binary not found on PATH")]
    AdbNotFound,
    /// Invalid request parameter or socket/path validation failure.
    #[error("invalid android-dex parameter: {0}")]
    InvalidInput(String),
    /// The `app_process` helper failed to launch or become ready on the device.
    #[error("android-dex launch failed: {0}")]
    LaunchFailed(String),
    /// The transport was closed or failed before the request was dispatched to `LocalDaemon`.
    #[error("android-dex pre-dispatch transport error: {0}")]
    PreDispatch(String),
    /// An I/O error occurred on the local socket, forwarded TCP stream, or stdio pipe after dispatch.
    #[error("android-dex transport I/O error: {0}")]
    Io(#[from] io::Error),
    /// The daemon did not reply within the configured timeout.
    #[error("android-dex operation timed out: {0}")]
    Timeout(String),
    /// Malformed, truncated, oversized, or mismatched NDJSON reply from `LocalDaemon`.
    #[error("android-dex protocol error: {0}")]
    Protocol(String),
    /// `LocalDaemon` returned `"ok": false` with a structured error message.
    #[error("android-dex remote error ({op}): {message}")]
    Remote {
        /// Operation name that failed.
        op: String,
        /// Remote error message from `LocalDaemon`.
        message: String,
        /// Optional structured error details (for example `injected` / `expected` on `type`).
        details: Option<Value>,
    },
}

impl AndroidDexError {
    /// Returns `true` when the underlying DEX transport is no longer usable and should be dropped.
    #[must_use]
    pub const fn is_transport_broken(&self) -> bool {
        matches!(
            self,
            Self::NotStaged
                | Self::LaunchFailed(_)
                | Self::PreDispatch(_)
                | Self::Io(_)
                | Self::Timeout(_)
                | Self::Protocol(_)
        )
    }

    /// Returns `true` when falling back to standard `adb` is safe for read-only operations.
    #[must_use]
    pub const fn should_fallback_to_adb(&self) -> bool {
        self.is_transport_broken()
    }

    /// Returns `true` ONLY when the request is known not to have been dispatched to `LocalDaemon`,
    /// making a fallback to standard `adb` safe for mutating actions without double-applying them.
    #[must_use]
    pub const fn should_fallback_to_adb_for_mutation(&self) -> bool {
        matches!(
            self,
            Self::NotStaged | Self::LaunchFailed(_) | Self::PreDispatch(_)
        )
    }
}

/// Parsed response from `LocalDaemon` `ping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DexPingInfo {
    /// Remote daemon mode (`"daemon"`).
    pub mode: String,
    /// Remote daemon transport (`"local-socket"` or `"stdio"`).
    pub transport: String,
    /// Abstract Unix socket name when running over `local-socket`.
    pub socket: Option<String>,
    /// Remote `app_process` PID.
    pub pid: i64,
    /// Remote UID (`2000` for ADB shell).
    pub uid: i64,
    /// Remote daemon uptime in milliseconds.
    pub uptime_ms: u64,
    /// Current monotonic screen revision counter.
    pub seq: u64,
    /// Whether `UiAutomation` is already connected and warm.
    pub warm: bool,
    /// Logical display dimensions if reported.
    pub display: Option<ScreenSize>,
}

/// Parsed response from `LocalDaemon` `version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DexVersionInfo {
    /// Engine name (`"lusor-android-engine"`).
    pub engine: String,
    /// Engine semantic version string.
    pub version: String,
    /// Protocol version integer (`1`).
    pub protocol_version: u64,
    /// License identifier (`"MIT"`).
    pub license: String,
    /// Supported operation names advertised by the daemon.
    pub capabilities: Vec<String>,
    /// Whether the daemon explicitly advertises `humanize: true` in its version payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humanize: Option<bool>,
    /// `swipe_catch` wire schema version reported by the daemon (for example `2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_catch_schema: Option<u64>,
    /// Current monotonic screen revision counter.
    pub seq: u64,
}

impl DexVersionInfo {
    /// Returns `true` when the connected Helper DEX advertises on-device `humanize` support.
    #[must_use]
    pub fn supports_humanize(&self) -> bool {
        self.humanize == Some(true) || self.capabilities.iter().any(|cap| cap == "humanize")
    }

    /// Returns `true` when the connected Helper DEX advertises schema v2 `swipe_catch` support.
    #[must_use]
    pub fn supports_swipe_catch(&self) -> bool {
        self.swipe_catch_schema.is_some_and(|v| v >= 2)
            || self.capabilities.iter().any(|cap| cap == "swipe_catch")
    }
}

/// Parsed response from `LocalDaemon` `swipe_catch` (schema v2).
#[derive(Debug, Clone, PartialEq)]
pub struct DexSwipeCatchResult {
    /// Monotonic daemon sequence number after the gesture.
    pub seq: u64,
    /// Measured flick lift time in milliseconds.
    pub lift_ms: Option<u64>,
    /// Measured gap between flick lift and catch touch (`-1` when skipped).
    pub catch_gap_ms: Option<i64>,
    /// Maximum injection schedule lateness in milliseconds.
    pub late_ms: Option<u64>,
    /// Distance in pixels the catch point was shifted off a guarded control.
    pub catch_moved_px: Option<f64>,
    /// Reason the catch touch was skipped (`None` when the catch ran).
    pub skip_reason: Option<String>,
}

/// Parsed response from `LocalDaemon` `state` / `snapshot`.
#[derive(Debug, Clone, PartialEq)]
pub struct DexSnapshotResult {
    /// Monotonic daemon sequence number after capture.
    pub seq: u64,
    /// On-device capture duration in milliseconds.
    pub took_ms: u64,
    /// Converted `InteractEngine`-compatible raw screen with formatted tree.
    pub screen: RawScreen,
}

/// Parsed response from `LocalDaemon` `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DexTypeResult {
    /// Monotonic daemon sequence number after typing.
    pub seq: u64,
    /// Number of characters injected.
    pub injected: u64,
    /// Expected number of characters.
    pub expected: u64,
}

/// Low-level line-oriented NDJSON transport for [`AndroidDexClient`].
pub trait DexLineTransport: Send {
    /// Sends one NDJSON request line (without trailing `\n`) and returns one NDJSON reply line.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on I/O, timeout, framing, or EOF failures.
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError>;

    /// Sends one NDJSON request line with an explicit reply timeout override.
    ///
    /// Transports that do not support per-call timeout overrides fall back to
    /// [`DexLineTransport::roundtrip`].
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on I/O, timeout, framing, or EOF failures.
    fn roundtrip_with_timeout(
        &mut self,
        request_line: &str,
        _timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        self.roundtrip(request_line)
    }

    /// Returns a short diagnostic transport label (`"adb-forward"`, `"stdio"`, `"stream"`).
    fn transport_label(&self) -> &'static str;

    /// Returns `true` when the underlying connection or subprocess appears healthy.
    fn is_alive(&mut self) -> bool;
}

/// Validates an abstract Unix socket name against `LocalDaemon.SOCKET_NAME_PATTERN`
/// (`[A-Za-z0-9._-]{1,64}`).
///
/// # Errors
///
/// Returns [`AndroidDexError::InvalidInput`] if `name` is empty, longer than 64 bytes,
/// or contains disallowed characters.
pub fn validate_dex_socket_name(name: &str) -> Result<(), AndroidDexError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(AndroidDexError::InvalidInput(format!(
            "invalid android-dex socket name \"{name}\": must match [A-Za-z0-9._-]{{1,64}}"
        )));
    }
    Ok(())
}

/// Derives a deterministic, valid abstract Unix socket name for an Android serial.
#[must_use]
pub fn dex_socket_name_for_serial(serial: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in serial.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("lusor-eng-{hash:016x}")
}

/// Discovers a staged `android-engine` `classes.dex` file.
///
/// Search order:
/// 1. `PHONE_CLI_ANDROID_DEX` environment variable (`0`/`off`/`false`/`none` explicitly disables DEX).
/// 2. `$XDG_CACHE_HOME/phone-cli/android-engine/classes.dex`.
/// 3. `~/.cache/phone-cli/android-engine/classes.dex`.
/// 4. `~/.phone-cli/android-engine/classes.dex`.
/// 5. Next to the running `phone` binary (`android-engine/classes.dex` or `classes.dex`).
#[must_use]
pub fn discover_android_dex_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(ANDROID_DEX_ENV) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return discover_android_dex_in_default_locations();
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "none"
        ) {
            return None;
        }
        let candidate = PathBuf::from(trimmed);
        return is_valid_dex_file(&candidate, true).then_some(candidate);
    }
    discover_android_dex_in_default_locations()
}

/// Searches standard cache and binary-relative locations for a staged `classes.dex`.
#[must_use]
pub fn discover_android_dex_in_dirs(
    xdg_cache: Option<&Path>,
    home: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(5);
    if let Some(xdg) = xdg_cache.filter(|p| p.is_absolute()) {
        candidates.push(
            xdg.join("phone-cli")
                .join("android-engine")
                .join("classes.dex"),
        );
    }
    if let Some(h) = home.filter(|p| p.is_absolute()) {
        candidates.push(
            h.join(".cache")
                .join("phone-cli")
                .join("android-engine")
                .join("classes.dex"),
        );
        candidates.push(
            h.join(".phone-cli")
                .join("android-engine")
                .join("classes.dex"),
        );
    }
    if let Some(dir) = exe_dir.filter(|p| p.is_absolute()) {
        candidates.push(dir.join("android-engine").join("classes.dex"));
        candidates.push(dir.join("classes.dex"));
    }
    candidates
        .into_iter()
        .find(|path| is_valid_dex_file(path, true))
}

fn discover_android_dex_in_default_locations() -> Option<PathBuf> {
    let xdg_cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .filter(|p| p.is_absolute());
    discover_android_dex_in_dirs(xdg_cache.as_deref(), home.as_deref(), exe_dir.as_deref())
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

fn is_valid_dex_file(path: &Path, reject_symlink: bool) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut cur = PathBuf::new();
    let components: Vec<_> = path.components().collect();
    for (idx, component) in components.iter().enumerate() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                cur.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return false,
            std::path::Component::Normal(part) => {
                cur.push(part);
                let is_last = idx + 1 == components.len();
                let Ok(meta) = fs::symlink_metadata(&cur) else {
                    return false;
                };
                if meta.file_type().is_symlink()
                    && ((is_last && reject_symlink) || (!is_last && !is_macos_system_symlink(&cur)))
                {
                    return false;
                }
                #[cfg(unix)]
                if !is_last && meta.is_dir() {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = meta.permissions().mode();
                    let is_immediate_parent = idx + 2 == components.len();
                    let is_sticky = mode & 0o1000 != 0;
                    if (mode & 0o002 != 0) && (is_immediate_parent || !is_sticky) {
                        return false;
                    }
                }
            }
        }
    }
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if reject_symlink && sym_meta.file_type().is_symlink() {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o002 != 0 {
            return false;
        }
    }
    meta.is_file() && meta.len() > 0
}

/// Reads a single newline-terminated UTF-8 line with a hard byte bound.
///
/// # Errors
///
/// Returns [`AndroidDexError::Protocol`] if the line exceeds `max_bytes` or is invalid UTF-8,
/// or [`AndroidDexError::Io`] on underlying read errors.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, AndroidDexError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(AndroidDexError::Timeout(
                    "timed out reading NDJSON reply from android-engine".to_string(),
                ));
            }
            Err(err) => return Err(AndroidDexError::Io(err)),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..pos];
            total = total.saturating_add(chunk.len());
            if total > max_bytes {
                reader.consume(pos + 1);
                return Err(AndroidDexError::Protocol(format!(
                    "reply line exceeds maximum length of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(chunk);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        total = total.saturating_add(len);
        if total > max_bytes {
            reader.consume(len);
            drain_until_newline(reader);
            return Err(AndroidDexError::Protocol(format!(
                "reply line exceeds maximum length of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| AndroidDexError::Protocol("non-UTF-8 reply from android-engine".to_string()))
}

fn drain_until_newline<R: BufRead>(reader: &mut R) {
    let mut drained = 0usize;
    while drained < MAX_DEX_REPLY_BYTES {
        let Ok(available) = reader.fill_buf() else {
            return;
        };
        if available.is_empty() {
            return;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return;
        }
        let len = available.len();
        drained = drained.saturating_add(len);
        reader.consume(len);
    }
}

/// Generic synchronous stream transport over any `Read + Write + Send` stream (e.g. `TcpStream`
/// or an in-memory mock duplex channel in tests).
pub struct StreamDexTransport<R: Read + Send, W: Write + Send> {
    reader: BufReader<R>,
    writer: W,
    label: &'static str,
    closed: bool,
}

impl<R: Read + Send, W: Write + Send> StreamDexTransport<R, W> {
    /// Creates a new line-oriented NDJSON transport wrapping `reader` and `writer`.
    #[must_use]
    pub fn new(reader: R, writer: W, label: &'static str) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            label,
            closed: false,
        }
    }
}

impl<R: Read + Send, W: Write + Send> DexLineTransport for StreamDexTransport<R, W> {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        if self.closed {
            return Err(AndroidDexError::PreDispatch(
                "android-dex stream is closed".to_string(),
            ));
        }
        if let Err(err) = self
            .writer
            .write_all(request_line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
        {
            self.closed = true;
            return Err(AndroidDexError::Io(err));
        }
        match read_bounded_line(&mut self.reader, MAX_DEX_REPLY_BYTES) {
            Ok(Some(line)) => Ok(line),
            Ok(None) => {
                self.closed = true;
                Err(AndroidDexError::Protocol(
                    "android-engine closed stream before sending reply".to_string(),
                ))
            }
            Err(err) => {
                self.closed = true;
                Err(err)
            }
        }
    }

    fn transport_label(&self) -> &'static str {
        self.label
    }

    fn is_alive(&mut self) -> bool {
        !self.closed
    }
}

/// Transport speaking NDJSON to `LocalDaemon --serve --socket <name>` through `adb forward`.
struct AdbForwardTransport {
    stream: StreamDexTransport<TcpStream, TcpStream>,
    serial: String,
    forwarded_port: u16,
    child: Option<Child>,
}

impl AdbForwardTransport {
    fn connect(
        serial: &str,
        dex_path: &Path,
        idle_secs: u32,
        client_timeout_ms: u32,
    ) -> Result<Self, AndroidDexError> {
        let socket_name = dex_socket_name_for_serial(serial);
        validate_dex_socket_name(&socket_name)?;

        push_dex_to_device(serial, dex_path)?;

        let remote_cmd = format!(
            "CLASSPATH={DEVICE_DEX_PATH} /system/bin/app_process /system/bin com.lusor.agent.LocalMain --serve --socket {socket_name} --idle-secs {idle_secs} --client-timeout-ms {client_timeout_ms}"
        );
        let mut child = Command::new("adb")
            .args(["-s", serial, "shell", &remote_cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    AndroidDexError::AdbNotFound
                } else {
                    AndroidDexError::LaunchFailed(format!("failed to spawn adb shell: {err}"))
                }
            })?;

        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(AndroidDexError::LaunchFailed(
                "missing stdout pipe from app_process".to_string(),
            ));
        };

        let ready = wait_for_ready_event(stdout, DEX_READY_TIMEOUT);
        if let Err(err) = ready {
            kill_and_reap(&mut child);
            return Err(err);
        }

        let forwarded_port = match setup_adb_forward(serial, &socket_name) {
            Ok(port) => port,
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(err);
            }
        };

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, forwarded_port));
        let tcp = match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => s,
            Err(err) => {
                let _ = remove_adb_forward(serial, forwarded_port);
                kill_and_reap(&mut child);
                return Err(AndroidDexError::LaunchFailed(format!(
                    "failed to connect to forwarded android-engine port {forwarded_port}: {err}"
                )));
            }
        };
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(DEX_SOCKET_IO_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(DEX_SOCKET_IO_TIMEOUT));

        let writer = match tcp.try_clone() {
            Ok(w) => w,
            Err(err) => {
                let _ = remove_adb_forward(serial, forwarded_port);
                kill_and_reap(&mut child);
                return Err(AndroidDexError::Io(err));
            }
        };

        Ok(Self {
            stream: StreamDexTransport::new(tcp, writer, "adb-forward"),
            serial: serial.to_string(),
            forwarded_port,
            child: Some(child),
        })
    }
}

impl StreamDexTransport<TcpStream, TcpStream> {
    fn roundtrip_with_timeout(
        &mut self,
        request_line: &str,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        let _ = self.reader.get_ref().set_read_timeout(Some(timeout));
        let res = self.roundtrip(request_line);
        let _ = self
            .reader
            .get_ref()
            .set_read_timeout(Some(DEX_SOCKET_IO_TIMEOUT));
        res
    }
}

impl DexLineTransport for AdbForwardTransport {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        self.stream.roundtrip(request_line)
    }

    fn roundtrip_with_timeout(
        &mut self,
        request_line: &str,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        self.stream.roundtrip_with_timeout(request_line, timeout)
    }

    fn transport_label(&self) -> &'static str {
        "adb-forward"
    }

    fn is_alive(&mut self) -> bool {
        if !self.stream.is_alive() {
            return false;
        }
        if let Some(child) = &mut self.child {
            if child.try_wait().ok().flatten().is_some() {
                return false;
            }
        }
        true
    }
}

impl Drop for AdbForwardTransport {
    fn drop(&mut self) {
        let _ = self.stream.roundtrip(r#"{"op":"shutdown"}"#);
        let _ = remove_adb_forward(&self.serial, self.forwarded_port);
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + DEX_SHUTDOWN_GRACE;
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            kill_and_reap(&mut child);
        }
    }
}

/// Transport speaking NDJSON directly over `adb shell ... LocalMain --serve --stdio`.
struct StdioDexTransport {
    stdin: Option<ChildStdin>,
    lines: Receiver<Result<Option<String>, AndroidDexError>>,
    child: Child,
    timeout: Duration,
    closed: bool,
}

impl StdioDexTransport {
    fn connect(serial: &str, dex_path: &Path) -> Result<Self, AndroidDexError> {
        push_dex_to_device(serial, dex_path)?;

        let remote_cmd = format!(
            "CLASSPATH={DEVICE_DEX_PATH} /system/bin/app_process /system/bin com.lusor.agent.LocalMain --serve --stdio"
        );
        let mut child = Command::new("adb")
            .args(["-s", serial, "shell", &remote_cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    AndroidDexError::AdbNotFound
                } else {
                    AndroidDexError::LaunchFailed(format!(
                        "failed to spawn adb shell stdio daemon: {err}"
                    ))
                }
            })?;

        let Some(stdin) = child.stdin.take() else {
            kill_and_reap(&mut child);
            return Err(AndroidDexError::LaunchFailed(
                "missing stdin pipe for stdio android-engine".to_string(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(AndroidDexError::LaunchFailed(
                "missing stdout pipe for stdio android-engine".to_string(),
            ));
        };

        let (tx, rx) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("phone-android-dex-stdio".to_string())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let res = read_bounded_line(&mut reader, MAX_DEX_REPLY_BYTES);
                    let done = matches!(res, Ok(None) | Err(_));
                    if tx.send(res).is_err() || done {
                        break;
                    }
                }
            });

        Ok(Self {
            stdin: Some(stdin),
            lines: rx,
            child,
            timeout: DEX_SOCKET_IO_TIMEOUT,
            closed: false,
        })
    }
}

impl StdioDexTransport {
    fn roundtrip_inner(
        &mut self,
        request_line: &str,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        if self.closed {
            return Err(AndroidDexError::PreDispatch(
                "stdio android-dex transport is closed".to_string(),
            ));
        }
        if self.child.try_wait().ok().flatten().is_some() {
            self.closed = true;
            return Err(AndroidDexError::PreDispatch(
                "stdio android-dex process exited before dispatch".to_string(),
            ));
        }
        let Some(stdin) = self.stdin.as_mut() else {
            self.closed = true;
            return Err(AndroidDexError::PreDispatch(
                "stdio android-dex stdin closed".to_string(),
            ));
        };
        if let Err(err) = stdin
            .write_all(request_line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            self.closed = true;
            return Err(AndroidDexError::Io(err));
        }

        match self.lines.recv_timeout(timeout) {
            Ok(Ok(Some(line))) => Ok(line),
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                Err(AndroidDexError::Protocol(
                    "stdio android-engine exited before replying".to_string(),
                ))
            }
            Ok(Err(err)) => {
                self.closed = true;
                Err(err)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.closed = true;
                Err(AndroidDexError::Timeout(
                    "timed out waiting for stdio android-engine reply".to_string(),
                ))
            }
        }
    }
}

impl DexLineTransport for StdioDexTransport {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        self.roundtrip_inner(request_line, self.timeout)
    }

    fn roundtrip_with_timeout(
        &mut self,
        request_line: &str,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        self.roundtrip_inner(request_line, timeout)
    }

    fn transport_label(&self) -> &'static str {
        "stdio"
    }

    fn is_alive(&mut self) -> bool {
        !self.closed && self.child.try_wait().ok().flatten().is_none()
    }
}

impl Drop for StdioDexTransport {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"{\"op\":\"shutdown\"}\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + DEX_SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        kill_and_reap(&mut self.child);
    }
}

/// Transport speaking NDJSON directly over a serverless [`DirectAdbSession`] stream
/// (`shell:CLASSPATH=... LocalMain --serve --stdio` or `localabstract:<socket>`).
struct DirectAdbDexTransport {
    session: DirectAdbSession,
    local_id: u32,
    remote_id: u32,
    rx_buf: VecDeque<u8>,
    label: &'static str,
    closed: bool,
}

impl DirectAdbDexTransport {
    fn connect(
        serial: &str,
        dex_path: &Path,
        mode: DexTransportMode,
    ) -> Result<Self, AndroidDexError> {
        let key = AdbKeyPair::load_or_generate_default()
            .map_err(|err| AndroidDexError::LaunchFailed(err.to_string()))?;
        let mut session = DirectAdbSession::connect_auto(Some(serial), &key)
            .map_err(|err| AndroidDexError::LaunchFailed(err.to_string()))?;
        session
            .push_file(dex_path, DEVICE_DEX_PATH, 0o644)
            .map_err(|err| {
                AndroidDexError::LaunchFailed(format!("direct-adb push failed: {err}"))
            })?;

        let (dest, label) = match mode {
            DexTransportMode::Stdio => (
                format!(
                    "shell:CLASSPATH={DEVICE_DEX_PATH} /system/bin/app_process /system/bin com.lusor.agent.LocalMain --serve --stdio"
                ),
                "direct-adb-stdio",
            ),
            DexTransportMode::AdbForward => {
                let socket_name = dex_socket_name_for_serial(serial);
                validate_dex_socket_name(&socket_name)?;
                (format!("localabstract:{socket_name}"), "direct-adb-localabstract")
            }
        };
        let (local_id, remote_id) = session.open_raw_stream(&dest).map_err(|err| {
            AndroidDexError::LaunchFailed(format!("direct-adb open stream failed: {err}"))
        })?;
        Ok(Self {
            session,
            local_id,
            remote_id,
            rx_buf: VecDeque::new(),
            label,
            closed: false,
        })
    }

    fn read_line_bounded_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        let mut line_bytes = Vec::new();
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(b) = self.rx_buf.pop_front() {
                if b == b'\n' {
                    if line_bytes.last() == Some(&b'\r') {
                        line_bytes.pop();
                    }
                    return String::from_utf8(line_bytes).map_err(|err| {
                        AndroidDexError::Protocol(format!(
                            "android-engine emitted invalid UTF-8 over direct-adb: {err}"
                        ))
                    });
                }
                if line_bytes.len() >= MAX_DEX_REPLY_BYTES {
                    self.closed = true;
                    return Err(AndroidDexError::Protocol(format!(
                        "android-engine reply exceeded {MAX_DEX_REPLY_BYTES}-byte limit"
                    )));
                }
                line_bytes.push(b);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.closed = true;
                return Err(AndroidDexError::Timeout(format!(
                    "direct-adb android-engine reply timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            match self.session.read_raw_stream_chunk_with_timeout(
                self.local_id,
                self.remote_id,
                remaining,
            ) {
                Ok(Some(chunk)) => self.rx_buf.extend(chunk),
                Ok(None) => {
                    self.closed = true;
                    return Err(AndroidDexError::Protocol(
                        "direct-adb android-engine stream closed before replying".to_string(),
                    ));
                }
                Err(DirectAdbError::Timeout(msg)) => {
                    self.closed = true;
                    return Err(AndroidDexError::Timeout(msg));
                }
                Err(DirectAdbError::Io(io_err))
                    if matches!(
                        io_err.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    self.closed = true;
                    return Err(AndroidDexError::Timeout(io_err.to_string()));
                }
                Err(err) => {
                    self.closed = true;
                    return Err(AndroidDexError::Protocol(err.to_string()));
                }
            }
        }
    }
}

impl DexLineTransport for DirectAdbDexTransport {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        self.roundtrip_with_timeout(request_line, DEX_SOCKET_IO_TIMEOUT)
    }

    fn roundtrip_with_timeout(
        &mut self,
        request_line: &str,
        timeout: Duration,
    ) -> Result<String, AndroidDexError> {
        if self.closed {
            return Err(AndroidDexError::PreDispatch(
                "direct-adb android-dex stream is closed".to_string(),
            ));
        }
        let mut payload = Vec::with_capacity(request_line.len() + 1);
        payload.extend_from_slice(request_line.as_bytes());
        payload.push(b'\n');
        if let Err((err, send_attempted)) =
            self.session
                .write_raw_stream(self.local_id, self.remote_id, &payload)
        {
            self.closed = true;
            if !send_attempted {
                return Err(AndroidDexError::PreDispatch(err.to_string()));
            }
            return Err(AndroidDexError::Io(io::Error::other(err.to_string())));
        }
        self.read_line_bounded_with_timeout(timeout)
    }

    fn transport_label(&self) -> &'static str {
        self.label
    }

    fn is_alive(&mut self) -> bool {
        !self.closed
    }
}

impl Drop for DirectAdbDexTransport {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.session.write_raw_stream(
                self.local_id,
                self.remote_id,
                b"{\"op\":\"shutdown\"}\n",
            );
            self.session.close_raw_stream(self.local_id, self.remote_id);
            self.closed = true;
        }
    }
}

/// High-level NDJSON client for `com.lusor.agent.LocalDaemon`.
pub struct AndroidDexClient {
    serial: String,
    transport: Box<dyn DexLineTransport>,
    next_id: u64,
    last_seq: u64,
    version_cache: Option<Box<DexVersionInfo>>,
}

impl AndroidDexClient {
    /// Connects to a resident `android-engine` daemon on `serial` using the auto-discovered
    /// `classes.dex` and configured transport (`PHONE_CLI_ANDROID_DEX_TRANSPORT`).
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError::NotStaged`] if `classes.dex` is absent or disabled, or
    /// launch/protocol errors if the device does not support `app_process`.
    pub fn connect_auto(serial: &str) -> Result<Self, AndroidDexError> {
        Self::connect_auto_with_direct_adb(serial, direct_adb_env_enabled())
    }

    /// Connects to a resident `android-engine` daemon on `serial`, using serverless Direct ADB
    /// when `prefer_direct_adb` is set or when no system `adb` binary is available on `PATH`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError::NotStaged`] if `classes.dex` is absent or disabled, or
    /// launch/protocol errors if the device does not support `app_process`.
    pub fn connect_auto_with_direct_adb(
        serial: &str,
        prefer_direct_adb: bool,
    ) -> Result<Self, AndroidDexError> {
        let dex_path = discover_android_dex_path().ok_or(AndroidDexError::NotStaged)?;
        let mode = DexTransportMode::from_env();
        if prefer_direct_adb {
            return Self::connect_direct_adb(serial, &dex_path, mode);
        }
        match Self::connect_with_path(serial, &dex_path, mode) {
            Ok(client) => Ok(client),
            Err(AndroidDexError::AdbNotFound) => Self::connect_direct_adb(serial, &dex_path, mode),
            Err(err) => Err(err),
        }
    }

    /// Connects to `LocalDaemon` over a pure-Rust serverless [`DirectAdbSession`] with zero
    /// external `adb` binary required.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if `dex_path` is invalid or Direct ADB streaming fails.
    pub fn connect_direct_adb(
        serial: &str,
        dex_path: &Path,
        mode: DexTransportMode,
    ) -> Result<Self, AndroidDexError> {
        if !is_valid_dex_file(dex_path, true) {
            return Err(AndroidDexError::NotStaged);
        }
        let transport: Box<dyn DexLineTransport> =
            Box::new(DirectAdbDexTransport::connect(serial, dex_path, mode)?);
        let mut client = Self::from_transport(serial.to_string(), transport);
        let _ = client.ping()?;
        Ok(client)
    }

    /// Connects to a resident `android-engine` daemon on `serial` using an explicit `dex_path`
    /// and [`DexTransportMode`].
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if pushing, starting, forwarding, or verifying `ping` fails.
    pub fn connect_with_path(
        serial: &str,
        dex_path: &Path,
        mode: DexTransportMode,
    ) -> Result<Self, AndroidDexError> {
        if !is_valid_dex_file(dex_path, true) {
            return Err(AndroidDexError::NotStaged);
        }
        let transport: Box<dyn DexLineTransport> = match mode {
            DexTransportMode::AdbForward => Box::new(AdbForwardTransport::connect(
                serial,
                dex_path,
                DEFAULT_DEX_IDLE_SECS,
                DEFAULT_DEX_CLIENT_TIMEOUT_MS,
            )?),
            DexTransportMode::Stdio => Box::new(StdioDexTransport::connect(serial, dex_path)?),
        };
        let mut client = Self::from_transport(serial.to_string(), transport);
        let _ = client.ping()?;
        Ok(client)
    }

    /// Creates an [`AndroidDexClient`] over any custom [`DexLineTransport`] (used by tests).
    #[must_use]
    pub fn from_transport(serial: String, transport: Box<dyn DexLineTransport>) -> Self {
        Self {
            serial,
            transport,
            next_id: 1,
            last_seq: 0,
            version_cache: None,
        }
    }

    /// Returns the Android device serial bound to this client.
    #[must_use]
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Returns the active transport label (`"adb-forward"`, `"stdio"`, ...).
    #[must_use]
    pub fn transport_label(&self) -> &'static str {
        self.transport.transport_label()
    }

    /// Returns the last monotonic `seq` observed from `LocalDaemon`.
    #[must_use]
    pub const fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Returns `true` when the underlying daemon connection appears alive.
    pub fn is_alive(&mut self) -> bool {
        self.transport.is_alive()
    }

    /// Executes one raw `LocalDaemon` NDJSON op and validates its `id` and `ok` envelope.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on serialization, framing, timeout, protocol mismatch,
    /// or remote `"ok": false` errors.
    pub fn call(&mut self, op: &str, args: Option<Value>) -> Result<(u64, Value), AndroidDexError> {
        self.call_inner(op, args, None)
    }

    fn call_with_timeout(
        &mut self,
        op: &str,
        args: Option<Value>,
        timeout: Duration,
    ) -> Result<(u64, Value), AndroidDexError> {
        self.call_inner(op, args, Some(timeout))
    }

    fn call_inner(
        &mut self,
        op: &str,
        args: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<(u64, Value), AndroidDexError> {
        let req_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);

        let mut req = serde_json::Map::new();
        req.insert("id".to_string(), json!(req_id));
        req.insert("op".to_string(), json!(op));
        if let Some(a) = args {
            req.insert("args".to_string(), a);
        }
        let encoded = serde_json::to_string(&Value::Object(req))
            .map_err(|err| AndroidDexError::Protocol(format!("failed to encode request: {err}")))?;
        if encoded.len() > MAX_DEX_REQUEST_BYTES {
            return Err(AndroidDexError::InvalidInput(format!(
                "request exceeds {MAX_DEX_REQUEST_BYTES}-byte LocalDaemon line limit"
            )));
        }

        let reply_line = match timeout {
            Some(t) => self.transport.roundtrip_with_timeout(&encoded, t)?,
            None => self.transport.roundtrip(&encoded)?,
        };
        let reply: Value = serde_json::from_str(&reply_line).map_err(|err| {
            AndroidDexError::Protocol(format!("invalid JSON reply from android-engine: {err}"))
        })?;
        let Some(obj) = reply.as_object() else {
            return Err(AndroidDexError::Protocol(
                "android-engine reply was not a JSON object".to_string(),
            ));
        };

        if let Some(resp_id) = obj.get("id") {
            if resp_id.as_u64() != Some(req_id) {
                return Err(AndroidDexError::Protocol(format!(
                    "mismatched reply id (expected {req_id}, got {resp_id})"
                )));
            }
        }

        let ok = obj.get("ok").and_then(Value::as_bool).ok_or_else(|| {
            AndroidDexError::Protocol("android-engine reply missing boolean 'ok'".to_string())
        })?;
        if !ok {
            let message = obj
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown remote error")
                .to_string();
            let details = obj.get("details").cloned();
            return Err(AndroidDexError::Remote {
                op: op.to_string(),
                message,
                details,
            });
        }

        let seq = obj
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or(self.last_seq);
        self.last_seq = seq;
        let data = obj.get("data").cloned().unwrap_or(Value::Null);
        Ok((seq, data))
    }

    /// Calls `ping` on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or protocol errors.
    pub fn ping(&mut self) -> Result<DexPingInfo, AndroidDexError> {
        let (seq, data) = self.call("ping", None)?;
        let display = data.get("display").and_then(parse_screen_size_value);
        Ok(DexPingInfo {
            mode: data
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("daemon")
                .to_string(),
            transport: data
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or(self.transport_label())
                .to_string(),
            socket: data
                .get("socket")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            pid: data.get("pid").and_then(Value::as_i64).unwrap_or(-1),
            uid: data.get("uid").and_then(Value::as_i64).unwrap_or(-1),
            uptime_ms: data.get("uptime_ms").and_then(Value::as_u64).unwrap_or(0),
            seq: data.get("seq").and_then(Value::as_u64).unwrap_or(seq),
            warm: data.get("warm").and_then(Value::as_bool).unwrap_or(false),
            display,
        })
    }

    /// Calls `version` on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or protocol errors.
    pub fn version(&mut self) -> Result<DexVersionInfo, AndroidDexError> {
        let (seq, data) = self.call("version", None)?;
        let capabilities = data
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let info = DexVersionInfo {
            engine: data
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("lusor-android-engine")
                .to_string(),
            version: data
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("0.0.0")
                .to_string(),
            protocol_version: data
                .get("protocol_version")
                .and_then(Value::as_u64)
                .unwrap_or(1),
            license: data
                .get("license")
                .and_then(Value::as_str)
                .unwrap_or("MIT")
                .to_string(),
            capabilities,
            humanize: data.get("humanize").and_then(Value::as_bool),
            swipe_catch_schema: data.get("swipe_catch_schema").and_then(Value::as_u64),
            seq: data.get("seq").and_then(Value::as_u64).unwrap_or(seq),
        };
        self.version_cache = Some(Box::new(info.clone()));
        Ok(info)
    }

    /// Returns cached [`DexVersionInfo`], querying `version` once if not yet cached.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or protocol errors.
    pub fn cached_version(&mut self) -> Result<DexVersionInfo, AndroidDexError> {
        if let Some(cached) = &self.version_cache {
            return Ok((**cached).clone());
        }
        self.version()
    }

    /// Returns `true` when the connected Helper DEX advertises on-device `humanize` support.
    pub fn supports_humanize(&mut self) -> bool {
        self.cached_version()
            .is_ok_and(|info| info.supports_humanize())
    }

    /// Returns `true` when the connected Helper DEX advertises schema v2 `swipe_catch` support.
    pub fn supports_swipe_catch(&mut self) -> bool {
        self.cached_version()
            .is_ok_and(|info| info.supports_swipe_catch())
    }

    /// Calls `display` on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if dimensions are unavailable or transport fails.
    pub fn display(&mut self) -> Result<ScreenSize, AndroidDexError> {
        let (_, data) = self.call("display", None)?;
        parse_screen_size_value(&data).ok_or_else(|| {
            AndroidDexError::Protocol("display reply missing positive width/height".to_string())
        })
    }

    /// Calls `snapshot` (`state`) on `LocalDaemon` and parses the UI tree into a [`RawScreen`].
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport, remote, or capture parsing errors.
    pub fn snapshot(&mut self) -> Result<DexSnapshotResult, AndroidDexError> {
        let (seq, data) = self.call("snapshot", Some(json!({ "ime_window": true })))?;
        let took_ms = data.get("took_ms").and_then(Value::as_u64).unwrap_or(0);
        let capture = data.get("capture").ok_or_else(|| {
            AndroidDexError::Protocol("snapshot reply missing 'data.capture'".to_string())
        })?;
        let screen = parse_dex_capture_to_raw_screen(capture)?;
        Ok(DexSnapshotResult {
            seq: data.get("seq").and_then(Value::as_u64).unwrap_or(seq),
            took_ms,
            screen,
        })
    }

    /// Dispatches a tap at non-negative `(x, y)` coordinates.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on negative coordinates, transport failure, or remote error.
    pub fn tap(&mut self, x: i32, y: i32) -> Result<u64, AndroidDexError> {
        if x < 0 || y < 0 {
            return Err(AndroidDexError::InvalidInput(format!(
                "tap coordinates must be non-negative (got ({x}, {y}))"
            )));
        }
        let (seq, _) = self.call("tap", Some(json!({ "x": x, "y": y })))?;
        Ok(seq)
    }

    /// Dispatches an on-device humanized tap at `(x, y)` without combining `count > 1` or `hold_ms`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on negative coordinates, transport failure, or remote error.
    pub fn tap_humanized(&mut self, x: i32, y: i32) -> Result<u64, AndroidDexError> {
        if x < 0 || y < 0 {
            return Err(AndroidDexError::InvalidInput(format!(
                "tap coordinates must be non-negative (got ({x}, {y}))"
            )));
        }
        let (seq, _) = self.call("tap", Some(json!({ "x": x, "y": y, "humanize": true })))?;
        Ok(seq)
    }

    /// Dispatches a long tap at `(x, y)` with an optional `duration_ms` (`300..=3000`).
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on invalid coordinates/duration or transport failure.
    pub fn long_tap(
        &mut self,
        x: i32,
        y: i32,
        duration_ms: Option<u64>,
    ) -> Result<u64, AndroidDexError> {
        if x < 0 || y < 0 {
            return Err(AndroidDexError::InvalidInput(format!(
                "longTap coordinates must be non-negative (got ({x}, {y}))"
            )));
        }
        let mut args = serde_json::Map::new();
        args.insert("x".to_string(), json!(x));
        args.insert("y".to_string(), json!(y));
        if let Some(ms) = duration_ms {
            args.insert("duration_ms".to_string(), json!(ms.clamp(300, 3_000)));
        }
        let (seq, _) = self.call("longTap", Some(Value::Object(args)))?;
        Ok(seq)
    }

    /// Dispatches a swipe from `(x1, y1)` to `(x2, y2)` over `duration_ms` (`1..=5000`).
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on negative coordinates or transport failure.
    pub fn swipe(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    ) -> Result<u64, AndroidDexError> {
        self.swipe_with_options(x1, y1, x2, y2, duration_ms, false)
    }

    /// Dispatches an on-device humanized curved swipe from `(x1, y1)` to `(x2, y2)`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on negative coordinates or transport failure.
    pub fn swipe_humanized(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    ) -> Result<u64, AndroidDexError> {
        self.swipe_with_options(x1, y1, x2, y2, duration_ms, true)
    }

    fn swipe_with_options(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
        humanize: bool,
    ) -> Result<u64, AndroidDexError> {
        if x1 < 0 || y1 < 0 || x2 < 0 || y2 < 0 {
            return Err(AndroidDexError::InvalidInput(
                "swipe coordinates must be non-negative".to_string(),
            ));
        }
        let mut args = serde_json::Map::new();
        args.insert("x1".to_string(), json!(x1));
        args.insert("y1".to_string(), json!(y1));
        args.insert("x2".to_string(), json!(x2));
        args.insert("y2".to_string(), json!(y2));
        args.insert(
            "duration_ms".to_string(),
            json!(duration_ms.clamp(1, 5_000)),
        );
        if humanize {
            args.insert("humanize".to_string(), json!(true));
        }
        let (seq, _) = self.call("swipe", Some(Value::Object(args)))?;
        Ok(seq)
    }

    /// Dispatches a guarded flick-catch (`swipe_catch`, schema v2) on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on negative coordinates, transport failure, or remote error.
    pub fn swipe_catch(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        opts: SwipeCatchOpts,
    ) -> Result<DexSwipeCatchResult, AndroidDexError> {
        if x1 < 0 || y1 < 0 || x2 < 0 || y2 < 0 {
            return Err(AndroidDexError::InvalidInput(
                "swipe_catch coordinates must be non-negative".to_string(),
            ));
        }
        let norm = opts.clamped();
        let (seq, data) = self.call(
            "swipe_catch",
            Some(json!({
                "x1": x1,
                "y1": y1,
                "x2": x2,
                "y2": y2,
                "duration_ms": norm.duration_ms.clamp(1, SWIPE_CATCH_MAX_DURATION_MS),
                "catch_after_ms": norm.catch_after_ms.min(SWIPE_CATCH_MAX_AFTER_MS),
                "catch_hold_ms": norm.catch_hold_ms.clamp(SWIPE_CATCH_MIN_HOLD_MS, SWIPE_CATCH_MAX_HOLD_MS),
                "catch_back_px": norm.catch_back_px,
            })),
        )?;
        Ok(DexSwipeCatchResult {
            seq,
            lift_ms: data.get("lift_ms").and_then(Value::as_u64),
            catch_gap_ms: data.get("catch_gap_ms").and_then(Value::as_i64),
            late_ms: data.get("late_ms").and_then(Value::as_u64),
            catch_moved_px: data.get("catch_moved_px").and_then(Value::as_f64),
            skip_reason: data
                .get("skip_reason")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }

    /// Types `text` into the currently focused field, optionally clearing first.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if text exceeds `MAX_DEX_TYPE_CHARS` or remote injection fails.
    pub fn type_text(&mut self, text: &str, clear: bool) -> Result<DexTypeResult, AndroidDexError> {
        self.type_text_with_options(text, clear, false, false)
    }

    /// Types `text` into the currently focused field with optional `humanize` and `secret` flags.
    ///
    /// Enforces [`validate_android_text`] and `MAX_DEX_HUMANIZED_TYPE_CHARS` (`750` UTF-16 code units)
    /// when `humanize` is true to match `LocalDaemon` limits cleanly before dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError::InvalidInput`] when `text` fails validation or exceeds daemon
    /// limits, or transport / remote errors on injection failure.
    pub fn type_text_with_options(
        &mut self,
        text: &str,
        clear: bool,
        humanize: bool,
        secret: bool,
    ) -> Result<DexTypeResult, AndroidDexError> {
        validate_android_text(text)
            .map_err(|err| AndroidDexError::InvalidInput(err.to_string()))?;
        let utf16_len = text.encode_utf16().count();
        if utf16_len > MAX_DEX_TYPE_CHARS {
            return Err(AndroidDexError::InvalidInput(format!(
                "text exceeds LocalDaemon {MAX_DEX_TYPE_CHARS}-character limit"
            )));
        }
        if humanize && utf16_len > MAX_DEX_HUMANIZED_TYPE_CHARS {
            return Err(AndroidDexError::InvalidInput(format!(
                "humanized text exceeds LocalDaemon {MAX_DEX_HUMANIZED_TYPE_CHARS}-character limit"
            )));
        }
        if humanize {
            let mut args = serde_json::Map::new();
            args.insert("text".to_string(), json!(text));
            args.insert("clear".to_string(), json!(clear));
            args.insert("humanize".to_string(), json!(true));
            if secret {
                args.insert("secret".to_string(), json!(true));
            }
            let (seq, data) = self.call_with_timeout(
                "type",
                Some(Value::Object(args)),
                dex_type_timeout(utf16_len),
            )?;
            let injected = data.get("injected").and_then(Value::as_u64).unwrap_or(0);
            let expected = data.get("expected").and_then(Value::as_u64).unwrap_or(0);
            return Ok(DexTypeResult {
                seq,
                injected,
                expected,
            });
        }

        let chunks = split_dex_type_chunks(text, DEX_PLAIN_TYPE_CHUNK_CHARS);
        let total_expected = utf16_len as u64;
        let mut total_injected = 0u64;
        let mut final_seq = self.last_seq;
        for (idx, chunk) in chunks.iter().enumerate() {
            let chunk_utf16 = chunk.encode_utf16().count();
            let mut args = serde_json::Map::new();
            args.insert("text".to_string(), json!(chunk));
            args.insert("clear".to_string(), json!(clear && idx == 0));
            if secret {
                args.insert("secret".to_string(), json!(true));
            }
            let timeout = dex_type_timeout(chunk_utf16);
            match self.call_with_timeout("type", Some(Value::Object(args)), timeout) {
                Ok((seq, data)) => {
                    final_seq = seq;
                    total_injected = total_injected
                        .saturating_add(data.get("injected").and_then(Value::as_u64).unwrap_or(0));
                }
                Err(err) => {
                    return Err(adjust_chunked_type_error(
                        err,
                        idx,
                        total_injected,
                        total_expected,
                    ));
                }
            }
        }
        Ok(DexTypeResult {
            seq: final_seq,
            injected: total_injected,
            expected: total_expected,
        })
    }

    /// Clears the currently focused input field.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or remote errors.
    pub fn clear(&mut self) -> Result<u64, AndroidDexError> {
        let (seq, _) = self.call("clear", None)?;
        Ok(seq)
    }

    /// Presses a named key (`back`, `home`, `enter`, `dpad_center`, ...) on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or remote errors.
    pub fn press_key(&mut self, key: &str) -> Result<u64, AndroidDexError> {
        let (seq, _) = self.call("press", Some(json!({ "key": key })))?;
        Ok(seq)
    }

    /// Presses a numeric Android `KeyEvent` keycode (`0..=1000`) on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if `key_code > 1000` or transport fails.
    pub fn press_key_code(&mut self, key_code: u32) -> Result<u64, AndroidDexError> {
        if key_code > 1000 {
            return Err(AndroidDexError::InvalidInput(format!(
                "Android key_code {key_code} out of range (0..=1000)"
            )));
        }
        let (seq, _) = self.call("key", Some(json!({ "key_code": key_code })))?;
        Ok(seq)
    }

    /// Opens an Android package (with optional activity) or URI via `LocalDaemon` `open`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or remote launch errors.
    pub fn open(&mut self, target: &str, activity: Option<&str>) -> Result<u64, AndroidDexError> {
        let mut args = serde_json::Map::new();
        if is_url_target(target) {
            args.insert("url".to_string(), json!(target));
        } else {
            args.insert("package".to_string(), json!(target));
            if let Some(act) = activity {
                args.insert("activity".to_string(), json!(act));
            }
        }
        let (seq, _) = self.call("open", Some(Value::Object(args)))?;
        Ok(seq)
    }

    /// Captures a PNG screenshot directly via `UiAutomation.takeScreenshot()` on `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] if capture fails, base64 decoding fails, or PNG magic is invalid.
    pub fn screenshot_png(&mut self, max_width: Option<u32>) -> Result<Vec<u8>, AndroidDexError> {
        let mut args = serde_json::Map::new();
        args.insert("format".to_string(), json!("png"));
        if let Some(mw) = max_width {
            args.insert("max_width".to_string(), json!(mw.clamp(64, 8192)));
        }
        let (_, data) = self.call("screenshot", Some(Value::Object(args)))?;
        let b64 = data
            .get("data_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AndroidDexError::Protocol("screenshot reply missing 'data.data_base64'".to_string())
            })?;
        let bytes = decode_base64(b64).map_err(|err| {
            AndroidDexError::Protocol(format!(
                "invalid base64 screenshot from android-engine: {err}"
            ))
        })?;
        if bytes.len() < PNG_SIGNATURE.len() || bytes[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
            return Err(AndroidDexError::Protocol(
                "android-engine screenshot payload is not a valid PNG".to_string(),
            ));
        }
        Ok(bytes)
    }

    /// Requests graceful shutdown of the resident `LocalDaemon`.
    ///
    /// # Errors
    ///
    /// Returns [`AndroidDexError`] on transport or protocol failure.
    pub fn shutdown(&mut self) -> Result<(), AndroidDexError> {
        let _ = self.call("shutdown", None)?;
        Ok(())
    }
}

/// Converts a `UiCapture` JSON object from `LocalDaemon` (`data.capture`) into a [`RawScreen`]
/// with `lusor-format` tree formatting and `InteractElement`s.
///
/// # Errors
///
/// Returns [`AndroidDexError::Protocol`] if `capture` does not contain a `nodes` array.
#[allow(clippy::too_many_lines)]
pub fn parse_dex_capture_to_raw_screen(capture: &Value) -> Result<RawScreen, AndroidDexError> {
    let Some(obj) = capture.as_object() else {
        return Err(AndroidDexError::Protocol(
            "capture payload must be a JSON object".to_string(),
        ));
    };
    let size = obj
        .get("screen_dimensions")
        .and_then(parse_screen_size_value);
    let raw_nodes = obj.get("nodes").and_then(Value::as_array).ok_or_else(|| {
        AndroidDexError::Protocol("capture payload missing 'nodes' array".to_string())
    })?;

    let mut structured_nodes: Vec<StructuredNode> = Vec::with_capacity(raw_nodes.len());
    let mut pkg_counts: HashMap<String, usize> = HashMap::new();

    for (idx, raw) in raw_nodes.iter().enumerate() {
        let Some(node_obj) = raw.as_object() else {
            continue;
        };
        let stable_id = node_obj
            .get("stable_id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("node_{:03}", idx + 1), ToString::to_string);
        let class_name = node_obj
            .get("class_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let resource_id = node_obj
            .get("resource_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(res) = resource_id.as_deref() {
            if let Some((pkg, _)) = res.split_once(":id/") {
                if !pkg.is_empty() && pkg != "android" {
                    *pkg_counts.entry(pkg.to_string()).or_insert(0) += 1;
                }
            }
        }
        let text = node_obj
            .get("text")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let content_desc = node_obj
            .get("content_desc")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let bounds = node_obj
            .get("bounds")
            .and_then(Value::as_object)
            .map_or_else(Bounds::default, |b| Bounds {
                left: json_i32(b.get("left")),
                top: json_i32(b.get("top")),
                right: json_i32(b.get("right")),
                bottom: json_i32(b.get("bottom")),
            });
        let depth = node_obj
            .get("depth")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);
        let visibility_pct = node_obj
            .get("visibility_pct")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(100.0);

        let flags_obj = node_obj.get("flags").and_then(Value::as_object);
        let checkable = json_bool(flags_obj.and_then(|f| f.get("checkable")));
        let checked_raw = json_bool(flags_obj.and_then(|f| f.get("checked")));
        let selected_raw = json_bool(flags_obj.and_then(|f| f.get("selected")));
        let password_flag = node_obj
            .get("password")
            .and_then(Value::as_bool)
            .or_else(|| {
                flags_obj
                    .and_then(|f| f.get("password"))
                    .and_then(Value::as_bool)
            })
            .filter(|&v| v);

        let flags = NodeFlags {
            clickable: json_bool(flags_obj.and_then(|f| f.get("clickable"))),
            focusable: json_bool(flags_obj.and_then(|f| f.get("focusable"))),
            checkable,
            scrollable: json_bool(flags_obj.and_then(|f| f.get("scrollable"))),
            long_clickable: json_bool(flags_obj.and_then(|f| f.get("long_clickable"))),
            focused: json_bool(flags_obj.and_then(|f| f.get("focused"))),
            enabled: flags_obj
                .and_then(|f| f.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
            checked: (checkable || checked_raw).then_some(checked_raw),
            selected: selected_raw.then_some(true),
            password: password_flag,
        };

        let range =
            node_obj
                .get("range")
                .and_then(Value::as_object)
                .and_then(|r| {
                    let current = r.get("current").and_then(Value::as_f64)?;
                    let min = r.get("min").and_then(Value::as_f64)?;
                    let max = r.get("max").and_then(Value::as_f64)?;
                    (current.is_finite() && min.is_finite() && max.is_finite())
                        .then_some(NodeRange { current, min, max })
                });

        let row = node_obj
            .get("row")
            .and_then(Value::as_object)
            .and_then(|r| {
                let list = r.get("list").and_then(Value::as_str)?.to_string();
                Some(NodeRow {
                    index: json_i32(r.get("index")),
                    count: json_i32(r.get("count")),
                    list,
                })
            });

        let scroll_axis = node_obj
            .get("scroll_axis")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "horizontal" => Some(ScrollAxis::Horizontal),
                "vertical" => Some(ScrollAxis::Vertical),
                _ => None,
            });

        structured_nodes.push(StructuredNode {
            stable_id,
            class_name,
            resource_id,
            text,
            content_desc,
            bounds,
            depth,
            visibility_pct,
            flags,
            range,
            offscreen: node_obj
                .get("offscreen")
                .and_then(Value::as_bool)
                .filter(|&v| v),
            row,
            can_scroll_forward: node_obj.get("can_scroll_forward").and_then(Value::as_bool),
            can_scroll_backward: node_obj.get("can_scroll_backward").and_then(Value::as_bool),
            scroll_axis,
            drawing_order: node_obj
                .get("drawing_order")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            item_count: node_obj
                .get("item_count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            from_index: node_obj
                .get("from_index")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            to_index: node_obj
                .get("to_index")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            input_method: node_obj
                .get("input_method")
                .and_then(Value::as_bool)
                .filter(|&v| v),
        });
    }

    let app = obj
        .get("package_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            pkg_counts
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(pkg, _)| pkg)
        });

    // As in `parse_uiautomator_snapshot`: selectors keep the original elements, and
    // recovered names go only into the display tree.
    let elements = structured_nodes
        .iter()
        .map(InteractElement::from_structured_node)
        .collect();
    recover_control_names(&mut structured_nodes, size);
    let formatted = format_elements(&structured_nodes, &FormatOptions::default());

    Ok(RawScreen {
        size,
        app,
        elements,
        formatted: Some(formatted.elements),
    })
}

fn parse_screen_size_value(val: &Value) -> Option<ScreenSize> {
    let obj = val.as_object()?;
    let width = u32::try_from(obj.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(obj.get("height")?.as_u64()?).ok()?;
    (width > 0 && height > 0).then_some(ScreenSize { width, height })
}

fn json_i32(val: Option<&Value>) -> i32 {
    val.and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0)
}

fn json_bool(val: Option<&Value>) -> bool {
    val.and_then(Value::as_bool).unwrap_or(false)
}

fn wait_for_ready_event<R: Read + Send + 'static>(
    stdout: R,
    timeout: Duration,
) -> Result<(), AndroidDexError> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("phone-android-dex-ready".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let res = read_bounded_line(&mut reader, MAX_DEX_REQUEST_BYTES);
            let _ = tx.send(res);
            let mut sink = [0u8; 1024];
            while let Ok(n) = reader.read(&mut sink) {
                if n == 0 {
                    break;
                }
            }
        });

    let line = match rx.recv_timeout(timeout) {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
            return Err(AndroidDexError::LaunchFailed(
                "android-engine exited before emitting ready event".to_string(),
            ));
        }
        Ok(Err(err)) => return Err(err),
        Err(RecvTimeoutError::Timeout) => {
            return Err(AndroidDexError::Timeout(
                "timed out waiting for android-engine ready event".to_string(),
            ));
        }
    };

    let parsed: Value = serde_json::from_str(&line).map_err(|err| {
        AndroidDexError::LaunchFailed(format!("invalid ready event from android-engine: {err}"))
    })?;
    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let event = parsed.get("event").and_then(Value::as_str);
    if !ok || event != Some("ready") {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unexpected startup output from android-engine");
        return Err(AndroidDexError::LaunchFailed(msg.to_string()));
    }
    Ok(())
}

fn push_dex_to_device(serial: &str, dex_path: &Path) -> Result<(), AndroidDexError> {
    let dex_str = dex_path.to_str().ok_or_else(|| {
        AndroidDexError::InvalidInput("android-engine DEX path is not valid UTF-8".to_string())
    })?;
    let output = run_adb_bounded(
        &["-s", serial, "push", dex_str, DEVICE_DEX_PATH],
        DEX_ADB_CMD_TIMEOUT,
    )?;
    if !output.status.success() {
        let detail = first_diagnostic_line(&output);
        return Err(AndroidDexError::LaunchFailed(format!(
            "adb push classes.dex failed: {detail}"
        )));
    }
    Ok(())
}

fn setup_adb_forward(serial: &str, socket_name: &str) -> Result<u16, AndroidDexError> {
    let remote = format!("localabstract:{socket_name}");
    if let Ok(output) = run_adb_bounded(
        &["-s", serial, "forward", "tcp:0", &remote],
        DEX_ADB_CMD_TIMEOUT,
    ) {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Ok(port) = text.trim().parse::<u16>() {
                if port > 0 {
                    return Ok(port);
                }
            }
        }
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let local = format!("tcp:{port}");
    let output = run_adb_bounded(
        &["-s", serial, "forward", &local, &remote],
        DEX_ADB_CMD_TIMEOUT,
    )?;
    if !output.status.success() {
        let detail = first_diagnostic_line(&output);
        return Err(AndroidDexError::LaunchFailed(format!(
            "adb forward {local} {remote} failed: {detail}"
        )));
    }
    Ok(port)
}

fn remove_adb_forward(serial: &str, port: u16) -> Result<(), AndroidDexError> {
    let local = format!("tcp:{port}");
    let _ = run_adb_bounded(
        &["-s", serial, "forward", "--remove", &local],
        Duration::from_secs(3),
    )?;
    Ok(())
}

fn run_adb_bounded(args: &[&str], timeout: Duration) -> Result<Output, AndroidDexError> {
    let mut child = Command::new("adb")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                AndroidDexError::AdbNotFound
            } else {
                AndroidDexError::Io(err)
            }
        })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout_pipe {
            let _ = s.take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr_pipe {
            let _ = s.take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(&mut child);
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(AndroidDexError::Timeout(format!(
                        "adb {} timed out after {}ms",
                        args.join(" "),
                        timeout.as_millis()
                    )));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                kill_and_reap(&mut child);
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(AndroidDexError::Io(err));
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn first_diagnostic_line(output: &Output) -> String {
    for raw in [&output.stderr, &output.stdout] {
        let text = String::from_utf8_lossy(raw);
        if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
            return line.to_string();
        }
    }
    format!("exit status {}", output.status)
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_adb::{
        AdbKeyPair, AdbPacket, AdbPacketTransport, DirectAdbError, DirectAdbSession,
        DirectAdbTransportKind, A_CNXN, A_OPEN, A_VERSION_SKIP_CHECKSUM, A_WRTE,
    };

    struct FailOnFirstWrteTransport {
        replies: std::collections::VecDeque<AdbPacket>,
    }

    impl AdbPacketTransport for FailOnFirstWrteTransport {
        fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
            match packet.command {
                A_CNXN => {
                    self.replies.push_back(AdbPacket::cnxn(
                        A_VERSION_SKIP_CHECKSUM,
                        65536,
                        "device::ro.product.model=Test",
                    ));
                    Ok(())
                }
                A_OPEN => {
                    self.replies.push_back(AdbPacket::okay(99, packet.arg0));
                    Ok(())
                }
                A_WRTE => Err(DirectAdbError::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "flush failed after partial write",
                ))),
                _ => Ok(()),
            }
        }

        fn recv_packet(&mut self, _verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
            self.replies
                .pop_front()
                .ok_or_else(|| DirectAdbError::Io(io::Error::from(io::ErrorKind::UnexpectedEof)))
        }

        fn transport_kind(&self) -> DirectAdbTransportKind {
            DirectAdbTransportKind::Mock
        }
    }

    #[test]
    fn direct_adb_first_frame_send_error_is_post_dispatch_and_blocks_mutation_fallback() {
        let key = AdbKeyPair::generate_in_memory().expect("key");
        let transport = FailOnFirstWrteTransport {
            replies: std::collections::VecDeque::new(),
        };
        let mut session = DirectAdbSession::handshake(Box::new(transport), "mock-1".into(), &key)
            .expect("handshake");
        let (local_id, remote_id) = session
            .open_raw_stream("localabstract:lusor_local_daemon")
            .expect("open stream");

        let mut dex_transport = DirectAdbDexTransport {
            session,
            local_id,
            remote_id,
            rx_buf: std::collections::VecDeque::new(),
            label: "direct-adb-local-socket",
            closed: false,
        };
        let err = dex_transport
            .roundtrip(r#"{"id":1,"op":"tap","x":100,"y":200}"#)
            .expect_err("first-frame send failure must error");
        assert!(
            matches!(err, AndroidDexError::Io(_)),
            "attempted first-frame send failure must be post-dispatch Io, got: {err:?}"
        );
        assert!(
            !err.should_fallback_to_adb_for_mutation(),
            "mutations must never fall back after an attempted send"
        );
        assert!(
            err.should_fallback_to_adb(),
            "read-only operations may still fall back to adb"
        );
    }

    struct RecordingTimeoutAdbTransport {
        replies: std::collections::VecDeque<AdbPacket>,
        observed_timeouts: std::sync::Arc<std::sync::Mutex<Vec<Duration>>>,
        timeout_on_wrte_reply: bool,
    }

    impl AdbPacketTransport for RecordingTimeoutAdbTransport {
        fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
            match packet.command {
                A_CNXN => {
                    self.replies.push_back(AdbPacket::cnxn(
                        A_VERSION_SKIP_CHECKSUM,
                        65536,
                        "device::ro.product.model=MockPixel",
                    ));
                }
                A_OPEN => {
                    self.replies.push_back(AdbPacket::okay(99, packet.arg0));
                }
                A_WRTE => {
                    self.replies.push_back(AdbPacket::okay(99, packet.arg0));
                    if !self.timeout_on_wrte_reply {
                        self.replies.push_back(AdbPacket::wrte(
                            99,
                            packet.arg0,
                            b"{\"id\":1,\"ok\":true,\"seq\":1,\"data\":{}}\n".to_vec(),
                        ));
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn recv_packet(&mut self, _verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
            self.replies
                .pop_front()
                .ok_or_else(|| DirectAdbError::Io(io::Error::from(io::ErrorKind::UnexpectedEof)))
        }

        fn recv_packet_with_timeout(
            &mut self,
            _verify_checksum: bool,
            timeout: Duration,
        ) -> Result<AdbPacket, DirectAdbError> {
            self.observed_timeouts
                .lock()
                .expect("timeouts")
                .push(timeout);
            self.replies
                .pop_front()
                .ok_or_else(|| DirectAdbError::Timeout("mock stream timed out".to_string()))
        }

        fn transport_kind(&self) -> DirectAdbTransportKind {
            DirectAdbTransportKind::Mock
        }
    }

    #[test]
    fn direct_adb_dex_transport_honors_roundtrip_with_timeout_override() {
        let key = AdbKeyPair::generate_in_memory().expect("key");
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
        let transport = RecordingTimeoutAdbTransport {
            replies: std::collections::VecDeque::new(),
            observed_timeouts: std::sync::Arc::clone(&observed),
            timeout_on_wrte_reply: false,
        };
        let mut session = DirectAdbSession::handshake(Box::new(transport), "mock-1".into(), &key)
            .expect("handshake");
        let (local_id, remote_id) = session
            .open_raw_stream("localabstract:lusor_local_daemon")
            .expect("open stream");

        let mut dex_transport = DirectAdbDexTransport {
            session,
            local_id,
            remote_id,
            rx_buf: std::collections::VecDeque::new(),
            label: "direct-adb-local-socket",
            closed: false,
        };
        let scaled = Duration::from_secs(45);
        let reply = dex_transport
            .roundtrip_with_timeout(r#"{"id":1,"op":"type","args":{"text":"hello"}}"#, scaled)
            .expect("roundtrip_with_timeout succeeds");
        assert!(reply.contains("\"ok\":true"), "{reply}");
        assert!(dex_transport.is_alive());
        let recorded = observed.lock().expect("timeouts");
        assert!(
            recorded
                .iter()
                .any(|d| *d > Duration::from_secs(40) && *d <= scaled),
            "expected scaled ~45s timeout passed to direct-adb recv_packet_with_timeout, got {recorded:?}"
        );

        let observed_timeout = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
        let transport_timeout = RecordingTimeoutAdbTransport {
            replies: std::collections::VecDeque::new(),
            observed_timeouts: std::sync::Arc::clone(&observed_timeout),
            timeout_on_wrte_reply: true,
        };
        let mut session_timeout =
            DirectAdbSession::handshake(Box::new(transport_timeout), "mock-2".into(), &key)
                .expect("handshake");
        let (local_id2, remote_id2) = session_timeout
            .open_raw_stream("localabstract:lusor_local_daemon")
            .expect("open stream");
        let mut dex_timeout = DirectAdbDexTransport {
            session: session_timeout,
            local_id: local_id2,
            remote_id: remote_id2,
            rx_buf: std::collections::VecDeque::new(),
            label: "direct-adb-local-socket",
            closed: false,
        };
        let err = dex_timeout
            .roundtrip_with_timeout(
                r#"{"id":1,"op":"type","args":{"text":"hello"}}"#,
                Duration::from_secs(30),
            )
            .expect_err("timeout must surface as AndroidDexError::Timeout");
        assert!(
            matches!(err, AndroidDexError::Timeout(_)),
            "expected Timeout, got: {err:?}"
        );
        assert!(!dex_timeout.is_alive());
    }

    struct PanicDexTransport;

    impl DexLineTransport for PanicDexTransport {
        fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
            panic!("transport must not be called for invalid text: {request_line}");
        }

        fn transport_label(&self) -> &'static str {
            "mock-panic"
        }

        fn is_alive(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn android_dex_type_refuses_tab_without_sending_rpc() {
        let mut client = AndroidDexClient {
            serial: "emulator-5554".to_string(),
            transport: Box::new(PanicDexTransport),
            next_id: 1,
            last_seq: 0,
            version_cache: None,
        };
        let err = client
            .type_text("hello\tworld", true)
            .expect_err("tab must be rejected before RPC");
        assert!(matches!(err, AndroidDexError::InvalidInput(_)));
        assert!(err.to_string().contains("phone press tab"), "{err}");

        let err = client
            .type_text_with_options("\t", false, true, false)
            .expect_err("humanized tab must be rejected before RPC");
        assert!(matches!(err, AndroidDexError::InvalidInput(_)));
        assert!(err.to_string().contains("phone press tab"), "{err}");
    }

    #[test]
    fn direct_adb_session_text_refuses_tab_without_opening_shell() {
        let key = AdbKeyPair::generate_in_memory().expect("key");
        let transport = FailOnFirstWrteTransport {
            replies: std::collections::VecDeque::new(),
        };
        let mut session = DirectAdbSession::handshake(Box::new(transport), "mock-1".into(), &key)
            .expect("handshake");
        let err = session
            .text("hello\tworld")
            .expect_err("tab must be rejected before opening shell");
        assert!(matches!(err, DirectAdbError::InvalidInput(_)));
        assert!(err.to_string().contains("phone press tab"), "{err}");
    }

    struct RecordingTimeoutTransport {
        tx: Option<mpsc::Sender<(Value, Duration)>>,
        scripted_errors: VecDeque<Option<AndroidDexError>>,
        seq: u64,
    }

    impl RecordingTimeoutTransport {
        fn new() -> Self {
            Self {
                tx: None,
                scripted_errors: VecDeque::new(),
                seq: 0,
            }
        }

        fn with_channel() -> (Self, Receiver<(Value, Duration)>) {
            let (tx, rx) = mpsc::channel();
            (
                Self {
                    tx: Some(tx),
                    scripted_errors: VecDeque::new(),
                    seq: 0,
                },
                rx,
            )
        }
    }

    impl DexLineTransport for RecordingTimeoutTransport {
        fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
            self.roundtrip_with_timeout(request_line, DEX_SOCKET_IO_TIMEOUT)
        }

        fn roundtrip_with_timeout(
            &mut self,
            request_line: &str,
            timeout: Duration,
        ) -> Result<String, AndroidDexError> {
            let parsed: Value = serde_json::from_str(request_line).expect("valid request json");
            if let Some(tx) = &self.tx {
                let _ = tx.send((parsed.clone(), timeout));
            }
            if let Some(Some(err)) = self.scripted_errors.pop_front() {
                return Err(err);
            }
            self.seq += 1;
            let id = parsed.get("id").and_then(Value::as_u64).unwrap_or(1);
            let text_len = parsed
                .get("args")
                .and_then(|a| a.get("text"))
                .and_then(Value::as_str)
                .map_or(0, |s| s.encode_utf16().count());
            Ok(json!({
                "id": id,
                "ok": true,
                "seq": self.seq,
                "data": { "injected": text_len, "expected": text_len }
            })
            .to_string())
        }

        fn transport_label(&self) -> &'static str {
            "mock-recording"
        }

        fn is_alive(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn dex_type_timeout_scales_with_length_and_caps() {
        assert_eq!(dex_type_timeout(0), DEX_SOCKET_IO_TIMEOUT);
        assert_eq!(dex_type_timeout(200), Duration::from_secs(25));
        assert_eq!(dex_type_timeout(750), Duration::from_millis(52_500));
        assert_eq!(dex_type_timeout(MAX_DEX_TYPE_CHARS), DEX_TYPE_MAX_TIMEOUT);
    }

    #[test]
    fn split_dex_type_chunks_preserves_utf16_bounds_and_empty_input() {
        assert_eq!(
            split_dex_type_chunks("", DEX_PLAIN_TYPE_CHUNK_CHARS),
            vec![""]
        );
        assert_eq!(
            split_dex_type_chunks("hello", DEX_PLAIN_TYPE_CHUNK_CHARS),
            vec!["hello"]
        );

        let long = "a".repeat(1_199);
        let chunks = split_dex_type_chunks(&long, DEX_PLAIN_TYPE_CHUNK_CHARS);
        let lens: Vec<usize> = chunks.iter().map(|c| c.encode_utf16().count()).collect();
        assert_eq!(lens, vec![200, 200, 200, 200, 200, 199]);
        assert_eq!(chunks.concat(), long);

        let mut boundary = "a".repeat(199);
        boundary.push('😀');
        boundary.push('b');
        let emoji_chunks = split_dex_type_chunks(&boundary, DEX_PLAIN_TYPE_CHUNK_CHARS);
        assert_eq!(emoji_chunks.len(), 2);
        assert_eq!(emoji_chunks[0].encode_utf16().count(), 199);
        assert_eq!(emoji_chunks[1], "😀b");
        assert_eq!(emoji_chunks.concat(), boundary);
    }

    #[test]
    fn android_dex_type_chunks_long_plain_text_with_scaled_timeout_and_clear_only_first() {
        let (transport, rx) = RecordingTimeoutTransport::with_channel();
        let mut client =
            AndroidDexClient::from_transport("emulator-5554".to_string(), Box::new(transport));
        let text = "x".repeat(1_199);

        let res = client
            .type_text(&text, true)
            .expect("chunked type succeeds");
        assert_eq!(res.injected, 1_199);
        assert_eq!(res.expected, 1_199);
        assert_eq!(res.seq, 6);

        let recorded: Vec<(Value, Duration)> = rx.try_iter().collect();
        assert_eq!(recorded.len(), 6);
        let mut reconstructed = String::new();
        for (idx, (req, timeout)) in recorded.iter().enumerate() {
            assert_eq!(req.get("op").and_then(Value::as_str), Some("type"));
            let args = req.get("args").and_then(Value::as_object).expect("args");
            let chunk = args.get("text").and_then(Value::as_str).expect("text");
            let clear = args.get("clear").and_then(Value::as_bool).expect("clear");
            assert_eq!(clear, idx == 0, "only first chunk may clear");
            assert_eq!(*timeout, dex_type_timeout(chunk.encode_utf16().count()));
            assert!(*timeout > DEX_SOCKET_IO_TIMEOUT);
            reconstructed.push_str(chunk);
        }
        assert_eq!(reconstructed, text);
    }

    #[test]
    fn android_dex_type_humanized_uses_single_rpc_with_scaled_timeout() {
        let (transport, rx) = RecordingTimeoutTransport::with_channel();
        let mut client =
            AndroidDexClient::from_transport("emulator-5554".to_string(), Box::new(transport));
        let text = "b".repeat(500);
        let res = client
            .type_text_with_options(&text, false, true, false)
            .expect("humanized type succeeds");
        assert_eq!(res.injected, 500);
        assert_eq!(res.expected, 500);

        let recorded: Vec<(Value, Duration)> = rx.try_iter().collect();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].1, dex_type_timeout(500));
        assert_eq!(
            recorded[0].0["args"]["humanize"].as_bool(),
            Some(true),
            "humanize flag must be forwarded"
        );
    }

    #[test]
    fn android_dex_type_chunk_two_errors_never_allow_adb_mutation_fallback() {
        let text = "z".repeat(400);

        let mut t1 = RecordingTimeoutTransport::new();
        t1.scripted_errors.push_back(None);
        t1.scripted_errors
            .push_back(Some(AndroidDexError::PreDispatch(
                "pipe closed".to_string(),
            )));
        let mut client1 =
            AndroidDexClient::from_transport("emulator-5554".to_string(), Box::new(t1));
        let err1 = client1
            .type_text(&text, false)
            .expect_err("chunk 2 pre-dispatch must fail");
        assert!(
            matches!(err1, AndroidDexError::Io(_)),
            "mid-text pre-dispatch must be promoted to post-dispatch Io, got: {err1:?}"
        );
        assert!(
            !err1.should_fallback_to_adb_for_mutation(),
            "mid-text failure must never allow adb mutation fallback"
        );

        let mut t2 = RecordingTimeoutTransport::new();
        t2.scripted_errors.push_back(None);
        t2.scripted_errors.push_back(Some(AndroidDexError::Remote {
            op: "type".to_string(),
            message: "injection failed".to_string(),
            details: Some(json!({ "injected": 0, "expected": 200 })),
        }));
        let mut client2 =
            AndroidDexClient::from_transport("emulator-5554".to_string(), Box::new(t2));
        let err2 = client2
            .type_text(&text, false)
            .expect_err("chunk 2 remote error must fail");
        match err2 {
            AndroidDexError::Remote {
                details: Some(d), ..
            } => {
                assert_eq!(d.get("injected").and_then(Value::as_u64), Some(200));
                assert_eq!(d.get("expected").and_then(Value::as_u64), Some(400));
            }
            other => panic!("expected Remote with accumulated injected count, got: {other:?}"),
        }
    }

    struct ScriptedDexCaptureTransport {
        capture: Value,
        taps: std::sync::Arc<std::sync::Mutex<Vec<(i64, i64)>>>,
        seq: u64,
    }

    impl DexLineTransport for ScriptedDexCaptureTransport {
        fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
            let req: Value = serde_json::from_str(request_line).expect("valid request json");
            let id = req.get("id").and_then(Value::as_u64).unwrap_or(1);
            let op = req.get("op").and_then(Value::as_str).unwrap_or("");
            self.seq += 1;
            match op {
                "snapshot" => Ok(json!({
                    "id": id,
                    "ok": true,
                    "op": "snapshot",
                    "seq": self.seq,
                    "data": {
                        "seq": self.seq,
                        "took_ms": 12,
                        "capture": self.capture,
                    }
                })
                .to_string()),
                "tap" => {
                    let x = req["args"]["x"].as_i64().expect("tap x");
                    let y = req["args"]["y"].as_i64().expect("tap y");
                    self.taps.lock().expect("taps").push((x, y));
                    Ok(json!({
                        "id": id,
                        "ok": true,
                        "op": "tap",
                        "seq": self.seq,
                        "data": { "x": x, "y": y }
                    })
                    .to_string())
                }
                other => panic!("unexpected op in test transport: {other}"),
            }
        }

        fn transport_label(&self) -> &'static str {
            "mock-capture"
        }

        fn is_alive(&mut self) -> bool {
            true
        }
    }

    struct DexInteractTestBackend {
        client: AndroidDexClient,
    }

    impl lusor_drivers::interact::InteractBackend for DexInteractTestBackend {
        fn platform(&self) -> lusor_format::Platform {
            lusor_format::Platform::Android
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            self.client
                .snapshot()
                .map(|res| res.screen)
                .map_err(|err| err.to_string())
        }

        fn tap(&mut self, point: lusor_drivers::interact::Point) -> Result<(), String> {
            self.client
                .tap(point.x, point.y)
                .map(|_| ())
                .map_err(|err| err.to_string())
        }

        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
            Ok(())
        }

        fn set_value(
            &mut self,
            _frame: lusor_drivers::interact::Frame,
            _value: &str,
        ) -> Result<(), String> {
            Ok(())
        }

        fn swipe(
            &mut self,
            _start: lusor_drivers::interact::Point,
            _end: lusor_drivers::interact::Point,
            _duration_ms: u32,
        ) -> Result<(), String> {
            Ok(())
        }

        fn key(&mut self, _key: Option<&str>, _key_code: Option<u32>) -> Result<(), String> {
            Ok(())
        }

        fn back(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn home(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn recent(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn open_app(&mut self, _app: &str, _activity: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn dex_spinner_dropdown_snapshot_preserves_physical_display_size_and_tap_text_succeeds() {
        let capture = json!({
            "screen_dimensions": { "width": 1080, "height": 2400 },
            "nodes": [
                {
                    "stable_id": "node_001",
                    "class_name": "android.widget.FrameLayout",
                    "resource_id": "com.example.video:id/dropdown_root",
                    "text": null,
                    "content_desc": null,
                    "bounds": { "left": 420, "top": 978, "right": 888, "bottom": 1266 },
                    "depth": 0,
                    "visibility_pct": 100,
                    "flags": { "enabled": true }
                },
                {
                    "stable_id": "node_002",
                    "class_name": "android.widget.CheckedTextView",
                    "resource_id": "android:id/text1",
                    "text": "Auto",
                    "content_desc": null,
                    "bounds": { "left": 420, "top": 978, "right": 888, "bottom": 1122 },
                    "depth": 1,
                    "visibility_pct": 100,
                    "flags": { "clickable": true, "enabled": true }
                },
                {
                    "stable_id": "node_003",
                    "class_name": "android.widget.CheckedTextView",
                    "resource_id": "android:id/text1",
                    "text": "Higher picture quality",
                    "content_desc": null,
                    "bounds": { "left": 420, "top": 1122, "right": 888, "bottom": 1266 },
                    "depth": 1,
                    "visibility_pct": 100,
                    "flags": { "clickable": true, "enabled": true }
                },
                {
                    "stable_id": "node_004",
                    "class_name": "android.widget.CheckedTextView",
                    "resource_id": "android:id/text1",
                    "text": "Data saver",
                    "content_desc": null,
                    "bounds": { "left": 420, "top": 1266, "right": 960, "bottom": 1410 },
                    "depth": 1,
                    "visibility_pct": 100,
                    "flags": { "clickable": true, "enabled": true }
                }
            ]
        });

        let raw = parse_dex_capture_to_raw_screen(&capture).expect("parse dropdown capture");
        assert_eq!(raw.size, Some(ScreenSize::new(1080, 2400)));
        assert_eq!(
            raw.elements[3].frame_center(Some(ScreenSize::new(888, 1266))),
            None,
            "distorted popup screen size would reject dropdown item as invalid_frame"
        );
        assert_eq!(
            raw.elements[3].frame_center(raw.size),
            Some(lusor_drivers::interact::Point { x: 690, y: 1338 })
        );

        let taps = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = ScriptedDexCaptureTransport {
            capture,
            taps: std::sync::Arc::clone(&taps),
            seq: 0,
        };
        let client = AndroidDexClient::from_transport("device-1".to_string(), Box::new(transport));
        let mut engine =
            lusor_drivers::interact::InteractEngine::new(DexInteractTestBackend { client });

        let first = engine
            .tap(&lusor_drivers::interact::Target::Selector(
                lusor_drivers::interact::Selector::text("Higher picture quality"),
            ))
            .expect("tap --text inside Spinner dropdown succeeds");
        assert_eq!(
            first.point,
            lusor_drivers::interact::Point { x: 654, y: 1194 }
        );

        let second = engine
            .tap(&lusor_drivers::interact::Target::Selector(
                lusor_drivers::interact::Selector::text("Data saver"),
            ))
            .expect("tap --text below popup root extent succeeds on physical display size");
        assert_eq!(
            second.point,
            lusor_drivers::interact::Point { x: 690, y: 1338 }
        );
        assert_eq!(*taps.lock().expect("taps"), vec![(654, 1194), (690, 1338)]);
    }

    #[test]
    fn dex_tall_scroll_landscape_and_zero_screen_dimensions_handled_cleanly() {
        let tall_capture = json!({
            "screen_dimensions": { "width": 1080, "height": 2400 },
            "nodes": [
                {
                    "stable_id": "node_001",
                    "class_name": "androidx.recyclerview.widget.RecyclerView",
                    "resource_id": "com.example.video:id/results",
                    "bounds": { "left": 0, "top": 0, "right": 1080, "bottom": 4642 },
                    "depth": 0,
                    "visibility_pct": 51,
                    "flags": { "scrollable": true, "enabled": true }
                },
                {
                    "stable_id": "node_002",
                    "class_name": "android.widget.LinearLayout",
                    "bounds": { "left": 0, "top": 300, "right": 1080, "bottom": 500 },
                    "depth": 1,
                    "visibility_pct": 100,
                    "flags": { "clickable": true, "enabled": true }
                },
                {
                    "stable_id": "node_003",
                    "class_name": "android.widget.TextView",
                    "text": "Watch later",
                    "bounds": { "left": 48, "top": 340, "right": 600, "bottom": 440 },
                    "depth": 2,
                    "visibility_pct": 100,
                    "flags": { "enabled": true }
                }
            ]
        });
        let tall = parse_dex_capture_to_raw_screen(&tall_capture).expect("tall list capture");
        assert_eq!(tall.size, Some(ScreenSize::new(1080, 2400)));
        assert!(
            tall.formatted
                .as_deref()
                .unwrap_or("")
                .contains("\"Watch later\""),
            "formatted tree keeps visible row under tall scroll container"
        );

        let landscape_capture = json!({
            "screen_dimensions": { "width": 2400, "height": 1080 },
            "nodes": [
                {
                    "stable_id": "node_001",
                    "class_name": "android.widget.FrameLayout",
                    "bounds": { "left": 1600, "top": 200, "right": 2200, "bottom": 600 },
                    "depth": 0,
                    "visibility_pct": 100,
                    "flags": { "enabled": true }
                },
                {
                    "stable_id": "node_002",
                    "class_name": "android.widget.Button",
                    "text": "Quality",
                    "bounds": { "left": 1600, "top": 300, "right": 2200, "bottom": 420 },
                    "depth": 1,
                    "visibility_pct": 100,
                    "flags": { "clickable": true, "enabled": true }
                }
            ]
        });
        let landscape =
            parse_dex_capture_to_raw_screen(&landscape_capture).expect("landscape capture");
        assert_eq!(landscape.size, Some(ScreenSize::new(2400, 1080)));
        assert_eq!(
            landscape.elements[1].frame_center(landscape.size),
            Some(lusor_drivers::interact::Point { x: 1900, y: 360 })
        );

        let zero_dims = json!({
            "screen_dimensions": { "width": 0, "height": 2400 },
            "nodes": []
        });
        let parsed_zero = parse_dex_capture_to_raw_screen(&zero_dims).expect("zero dims capture");
        assert_eq!(parsed_zero.size, None);
    }
}
