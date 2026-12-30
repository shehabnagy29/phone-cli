//! macOS Xcode `WebDriverAgent` auto-setup, launcher, and lifecycle manager (`phone wda`).
//!
//! Enables pre-iOS 27 iPhones (for example iOS 26) and booted iOS Simulators to work out of
//! the box on macOS with zero manual Xcode configuration and zero external `iproxy` binary:
//! - Physical devices: auto-detects `DEVELOPMENT_TEAM` from Xcode accounts and macOS Keychain
//!   certificate subject OU DER, derives unique per-team bundle IDs, builds once into a
//!   cached `DerivedData` tree with automatic provisioning, launches `xcodebuild
//!   test-without-building`, and forwards `127.0.0.1:<port>` over in-process `usbmuxd`.
//! - Booted iOS Simulators (`--simulator`): builds unsigned (`CODE_SIGNING_ALLOWED=NO`) with
//!   zero Apple ID required and launches directly on `127.0.0.1:<port>` via `USE_PORT` and
//!   `USE_IP=127.0.0.1`.
//!
//! State, logs, sparse source checkouts, and `DerivedData` caches live under
//! `~/.phone-cli/wda/` (overrideable via `PHONE_CLI_WDA_DIR`) with `0o700` directories,
//! `0o600` atomic files, and symlink refusal.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lusor_drivers::wda::WdaStatus;
use lusor_ios_native::{same_udid, start_usbmux_forward, UsbmuxForwardHandle};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cli::{
    GlobalOptions, OutputFormat, WdaAction, WdaServeSpec, WdaSetupSpec, WdaStartSpec,
    WdaStatusSpec, WdaStopSpec,
};
use crate::device_aliases::{
    load_default_device_registry_best_effort, resolve_device_query, DeviceLookup, ResolvableDevice,
};
use crate::ios_native::{
    auto_enable_ios_wifi_best_effort, find_executable_on_path, probe_wda_ready,
};
use crate::output::{
    emit_interactive_notice, write_json_stdout, write_stdout_line, CliError, CommandOutput, EXIT_OK,
};

/// Default loopback TCP port bound by `phone wda`.
pub const DEFAULT_WDA_PORT: u16 = 8100;
/// Default on-device `WebDriverAgent` TCP port forwarded over `usbmuxd` for physical iPhones.
pub const DEFAULT_WDA_REMOTE_PORT: u16 = 8100;
/// Default reverse-DNS bundle identifier prefix used for physical-device signing.
pub const DEFAULT_WDA_BUNDLE_PREFIX: &str = "ai.lusor.wda";
/// Default readiness timeout in seconds for `phone wda start`.
pub const DEFAULT_WDA_TIMEOUT_S: u64 = 120;
/// Minimum allowed `--timeout-s` value in seconds.
pub const MIN_WDA_TIMEOUT_S: u64 = 5;
/// Maximum allowed `--timeout-s` value in seconds.
pub const MAX_WDA_TIMEOUT_S: u64 = 600;
/// Xcode scheme name inside `WebDriverAgent.xcodeproj`.
pub const WDA_SCHEME_NAME: &str = "WebDriverAgentRunner";
/// Upstream open-source repository cloned sparsely when no local WDA source is present.
pub const WDA_UPSTREAM_REPO: &str = "https://github.com/lusor-ai/lusor";
/// Environment variable overriding the `apps/ios-wda` source directory.
pub const WDA_ENV_SOURCE: &str = "PHONE_CLI_WDA_SOURCE";
/// Environment variable overriding the `~/.phone-cli/wda` state and cache directory.
pub const WDA_ENV_DIR: &str = "PHONE_CLI_WDA_DIR";

const RUNNER_TARGET: &str = "WebDriverAgentRunner";
const BROADCAST_TARGET: &str = "WebDriverAgentBroadcast";
const BUILD_STAMP_FILE: &str = ".phone-cli-wda-build.json";
const XCODE_TEAM_KEYS: [&str; 2] = ["IDEProvisioningTeamByIdentifier", "IDEProvisioningTeams"];
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(400);
const BUILD_TIMEOUT_POLL: Duration = Duration::from_millis(50);
const STOP_GRACE_MAX: Duration = Duration::from_secs(10);
const TERM_WAIT: Duration = Duration::from_secs(3);

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Booted Apple Simulator discovered via `xcrun simctl list devices booted -j`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulatorDevice {
    /// Simulator UDID.
    pub udid: String,
    /// Human-readable simulator name (for example `iPhone 16 Pro`).
    pub name: String,
    /// Formatted runtime label (for example `iOS 18.2`).
    pub runtime: String,
    /// Raw `CoreSimulator` runtime identifier key (for example `com.apple.CoreSimulator.SimRuntime.tvOS-18-2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_identifier: Option<String>,
    /// Simulator state (`Booted`).
    pub state: String,
    /// `CoreSimulator` device type identifier (for example `com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type_identifier: Option<String>,
}

/// Candidate Apple development signing team discovered on macOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigningTeam {
    /// Apple Team ID (ASCII alphanumeric, for example `AB12CD34EF`).
    pub id: String,
    /// Optional human-readable team name from Xcode preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional team type label from Xcode preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Whether Xcode marks this team as a free personal provisioning team.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
}

/// Outcome of resolving the Apple development team for physical-device WDA builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamResolution {
    /// Exactly one team selected (explicit `--team` or unique auto-detected candidate).
    One(SigningTeam),
    /// No signed-in Xcode team and no valid Apple Development Keychain identity.
    None,
    /// Multiple candidate teams found; caller must disambiguate with `--team`.
    Ambiguous(Vec<SigningTeam>),
}

/// Per-team bundle identifiers assigned to `WebDriverAgentRunner` and its broadcast extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WdaBundleIds {
    /// `PRODUCT_BUNDLE_IDENTIFIER` assigned to the `WebDriverAgentRunner` UI-test target.
    pub test_bundle_id: String,
    /// `CFBundleIdentifier` Xcode generates for `WebDriverAgentRunner-Runner.app`.
    pub runner_bundle_id: String,
    /// `PRODUCT_BUNDLE_IDENTIFIER` assigned to the `WebDriverAgentBroadcast` appex target.
    pub broadcast_bundle_id: String,
}

/// Deterministic `xcodebuild` invocation arguments and environment overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XcodeBuildPlan {
    /// Exact argument list passed to `xcodebuild` without shell interpolation.
    pub args: Vec<String>,
    /// Environment variables applied to `xcodebuild`.
    pub envs: Vec<(String, String)>,
}

/// Persisted state for one managed `phone wda` supervisor bound to `127.0.0.1:<port>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedWdaState {
    /// Unique per-launch instance token verified in `stop` and process checks.
    pub instance_id: String,
    /// OS process ID of the `phone wda` supervisor (`__serve` or `--foreground`).
    pub supervisor_pid: u32,
    /// Canonical `ps -o lstart=` start-time identity token for `supervisor_pid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_started_at: Option<String>,
    /// OS process ID of the supervised `xcodebuild test-without-building` child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xcodebuild_pid: Option<u32>,
    /// Canonical `ps -o lstart=` start-time identity token for `xcodebuild_pid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xcodebuild_started_at: Option<String>,
    /// Unique `runnerInstanceId` reported by WDA `GET /status` once launch readiness is verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_instance_id: Option<String>,
    /// Target mode (`"device"` or `"simulator"`).
    pub mode: String,
    /// Target physical iPhone or iOS Simulator UDID.
    pub udid: String,
    /// Local loopback TCP port on `127.0.0.1`.
    pub port: u16,
    /// Target WDA HTTP port (on-device port for physical iPhones, or `port` for simulators).
    pub remote_port: u16,
    /// Loopback URL (`http://127.0.0.1:<port>`).
    pub wda_url: String,
    /// Signing team ID used for physical-device launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Runner bundle identifier built for this launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// `DerivedData` directory used by `xcodebuild`.
    pub derived_data: String,
    /// Log file capturing supervisor and `xcodebuild` output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    /// Launch timestamp in Unix milliseconds.
    pub started_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WdaBuildStamp {
    pub(crate) mode: String,
    pub(crate) source_path: String,
    pub(crate) source_stamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) team: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bundle_prefix: Option<String>,
    pub(crate) runner_bundle_id: String,
}

/// Process command line paired with its canonical `ps -o lstart=` start-time token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// Full command line reported by `ps`.
    pub command: String,
    /// Normalized start-time token reported by `ps -o lstart=`.
    pub started_at: Option<String>,
}

/// Local TCP listener discovered on a loopback WDA port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortListener {
    /// Listening OS process ID.
    pub pid: u32,
    /// Full command line of the listening process.
    pub command: String,
    /// Optional iOS Simulator UDID inferred from the process path or environment.
    pub simulator_udid: Option<String>,
}

/// Failure modes for [`run_command_output_with_timeout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimedCommandError {
    /// Spawning the child process failed.
    Spawn(String),
    /// Polling or waiting on the child process failed.
    Wait(String),
    /// Child process exceeded `timeout` and was terminated cleanly.
    TimedOut {
        /// Configured deadline duration.
        timeout: Duration,
        /// Captured standard output prior to termination.
        stdout: Vec<u8>,
        /// Captured standard error prior to termination.
        stderr: Vec<u8>,
    },
}

/// Exclusive per-port launch lock under `~/.phone-cli/wda/` held across port check, build,
/// launch, readiness verification, and state-file persistence.
#[must_use]
#[derive(Debug)]
pub struct WdaPortLock {
    path: PathBuf,
    // INVARIANT: holding the open file descriptor retains the OS advisory lock; never unlink the lockfile.
    _file: File,
}

impl WdaPortLock {
    /// Acquires an exclusive `0o600` symlink-safe lock file for `port` under `wda_dir`.
    ///
    /// Fails fast with code `port_busy` if another active `phone wda start` already holds
    /// the lock for `port`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] with code `port_busy`, `unsafe_path`, or `io_error`.
    pub fn acquire(wda_dir: &Path, port: u16) -> Result<Self, CliError> {
        let resolved = resolve_path(wda_dir);
        ensure_private_dir(&resolved, "wda directory")?;
        let lock_path = wda_port_lock_path(&resolved, port);

        if let Some(meta) = check_not_symlink(&lock_path, "wda port lock")? {
            if !meta.is_file() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "wda port lock is not a regular file: {}",
                        lock_path.display()
                    ),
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

        let mut file = opts.open(&lock_path).map_err(|err| {
            CliError::runtime("io_error", format!("failed to open wda port lock: {err}"))
        })?;

        let file_meta = file.metadata().map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to inspect wda port lock: {err}"),
            )
        })?;
        if !file_meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "wda port lock is not a regular file: {}",
                    lock_path.display()
                ),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path_meta = fs::symlink_metadata(&lock_path).map_err(|err| {
                CliError::bad_request(
                    "unsafe_path",
                    format!("wda port lock changed during open: {err}"),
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
                        "wda port lock target changed during open: {}",
                        lock_path.display()
                    ),
                ));
            }
        }

        match file.try_lock() {
            Ok(()) => {
                let _ = file
                    .set_len(0)
                    .and_then(|()| file.seek(SeekFrom::Start(0)))
                    .and_then(|_| {
                        writeln!(file, "{{\"pid\":{},\"port\":{port}}}", std::process::id())
                    })
                    .and_then(|()| file.flush());
                Ok(Self {
                    path: lock_path,
                    _file: file,
                })
            }
            Err(TryLockError::WouldBlock) => Err(CliError::runtime(
                "port_busy",
                format!(
                    "another `phone wda start` is already in progress for port {port} (lock: {}); wait for it to finish or pass another --port",
                    lock_path.display()
                ),
            )),
            Err(TryLockError::Error(err)) => Err(CliError::runtime(
                "io_error",
                format!("failed to acquire wda port lock: {err}"),
            )),
        }
    }

    /// Returns the filesystem path of the acquired lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Validates a `phone wda` TCP port (`1..=65535`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `port == 0`.
pub fn validate_wda_port(port: u16) -> Result<u16, CliError> {
    if port == 0 {
        return Err(CliError::bad_request(
            "bad_request",
            "--port must be an integer between 1 and 65535",
        ));
    }
    Ok(port)
}

/// Validates a `phone wda` readiness timeout in seconds (`5..=600`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `secs` is outside `5..=600`.
pub fn validate_wda_timeout_s(secs: u64) -> Result<u64, CliError> {
    if !(MIN_WDA_TIMEOUT_S..=MAX_WDA_TIMEOUT_S).contains(&secs) {
        return Err(CliError::bad_request(
            "bad_request",
            format!("--timeout-s must be an integer between {MIN_WDA_TIMEOUT_S} and {MAX_WDA_TIMEOUT_S}"),
        ));
    }
    Ok(secs)
}

/// Validates an Apple development team identifier (strict ASCII alphanumeric, 1..=32 chars).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `raw` is empty, longer than 32 characters, or contains
/// non-alphanumeric characters.
pub fn validate_team_id(raw: &str) -> Result<String, CliError> {
    if raw.is_empty() || raw.len() > 32 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid --team \"{raw}\": expected 1 to 32 ASCII letters or digits with no spaces or punctuation"
            ),
        ));
    }
    Ok(raw.to_string())
}

/// Validates a reverse-DNS bundle identifier prefix (for example `ai.lusor.wda`).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `raw` is not a valid reverse-DNS identifier with at least
/// two dot-separated segments.
pub fn validate_bundle_prefix(raw: &str) -> Result<String, CliError> {
    if raw.len() < 3 || raw.len() > 128 || raw.starts_with('.') || raw.ends_with('.') {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid --bundle-prefix \"{raw}\": expected a reverse-DNS identifier like ai.lusor.wda"
            ),
        ));
    }
    let segments: Vec<&str> = raw.split('.').collect();
    if segments.len() < 2 {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid --bundle-prefix \"{raw}\": expected at least two dot-separated segments (for example ai.lusor.wda)"
            ),
        ));
    }
    for (idx, seg) in segments.iter().enumerate() {
        let valid_chars = seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let starts_ok = if idx == 0 {
            seg.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        } else {
            seg.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
        };
        let ends_ok = seg.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric);
        if seg.is_empty() || !valid_chars || !starts_ok || !ends_ok {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "invalid --bundle-prefix \"{raw}\": segments must contain only ASCII letters, digits, or hyphens"
                ),
            ));
        }
    }
    Ok(raw.to_string())
}

/// Validates an internal supervisor instance token.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `raw` is empty, longer than 64 chars, or contains invalid chars.
pub fn validate_instance_id(raw: &str) -> Result<String, CliError> {
    if raw.is_empty()
        || raw.len() > 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(CliError::bad_request(
            "bad_request",
            "invalid --instance-id: expected 1 to 64 ASCII letters, digits, hyphens, or underscores",
        ));
    }
    Ok(raw.to_string())
}

/// Computes unique per-team bundle identifiers for `WebDriverAgentRunner` and
/// `WebDriverAgentBroadcast` from a validated prefix and Apple team ID.
#[must_use]
pub fn derive_wda_bundle_ids(bundle_prefix: &str, team: &str) -> WdaBundleIds {
    let test_bundle_id = format!("{bundle_prefix}.{team}.UITests");
    let runner_bundle_id = format!("{test_bundle_id}.xctrunner");
    let broadcast_bundle_id = format!("{runner_bundle_id}.broadcast");
    WdaBundleIds {
        test_bundle_id,
        runner_bundle_id,
        broadcast_bundle_id,
    }
}

/// Resolves the WDA state and cache directory (`PHONE_CLI_WDA_DIR` or `~/.phone-cli/wda`).
#[must_use]
pub fn default_wda_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var(WDA_ENV_DIR) {
        let trimmed = override_dir.trim();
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
    home.join(".phone-cli").join("wda")
}

/// Returns the state JSON file path for a given loopback port under `wda_dir`.
#[must_use]
pub fn wda_state_path(wda_dir: &Path, port: u16) -> PathBuf {
    wda_dir.join(format!("state-{port}.json"))
}

/// Returns the per-port exclusive launch lock path under `wda_dir`.
#[must_use]
pub fn wda_port_lock_path(wda_dir: &Path, port: u16) -> PathBuf {
    wda_dir.join(format!("start-{port}.lock"))
}

/// Returns the transient stop marker path for a given loopback port under `wda_dir`.
#[must_use]
pub fn wda_stop_path(wda_dir: &Path, port: u16) -> PathBuf {
    wda_dir.join(format!("stop-{port}"))
}

/// Returns the log file path for a given loopback port under `wda_dir`.
#[must_use]
pub fn wda_log_path(wda_dir: &Path, port: u16) -> PathBuf {
    wda_dir.join("logs").join(format!("wda-{port}.log"))
}

/// Returns the cached `DerivedData` directory for either simulator or physical-device builds.
#[must_use]
pub fn wda_derived_data_dir(
    wda_dir: &Path,
    simulator: bool,
    team: Option<&str>,
    bundle_prefix: &str,
) -> PathBuf {
    if simulator {
        wda_dir.join("derived").join("simulator")
    } else {
        let team_slug = team.unwrap_or("default");
        let prefix_slug: String = bundle_prefix
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        wda_dir
            .join("derived")
            .join(format!("device-{team_slug}-{prefix_slug}"))
    }
}

/// Classifies the path printed by `xcode-select -p`, rejecting Command Line Tools-only setups.
///
/// # Errors
///
/// Returns [`CliError`] with code `xcode_missing` or `xcode_clt_only`.
pub fn classify_xcode_developer_dir(raw_path: &str) -> Result<PathBuf, CliError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(CliError::runtime(
            "xcode_missing",
            "Xcode developer directory is not configured; install full Xcode from the App Store and run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`",
        ));
    }
    let path = PathBuf::from(trimmed);
    let is_clt = path.components().any(|comp| {
        matches!(
            comp,
            Component::Normal(part) if part.to_string_lossy().eq_ignore_ascii_case("CommandLineTools")
        )
    });
    if is_clt {
        return Err(CliError::runtime(
            "xcode_clt_only",
            format!(
                "Command Line Tools only detected at {trimmed}; full Xcode is required to build WebDriverAgent. Install Xcode from the App Store and run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`."
            ),
        ));
    }
    Ok(path)
}

/// Verifies `xcodebuild -version` output and extracts the Xcode version line.
///
/// # Errors
///
/// Returns [`CliError`] with code `xcode_clt_only` or `xcode_unavailable`.
pub fn verify_xcodebuild_version_output(
    stdout: &str,
    stderr: &str,
    success: bool,
) -> Result<String, CliError> {
    let combined = format!("{stdout}\n{stderr}");
    let lower = combined.to_ascii_lowercase();
    if !success {
        if lower.contains("commandlinetools") || lower.contains("requires xcode") {
            return Err(CliError::runtime(
                "xcode_clt_only",
                "xcodebuild requires full Xcode (Command Line Tools only is selected). Run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`.",
            ));
        }
        if lower.contains("license") {
            return Err(CliError::runtime(
                "xcode_unavailable",
                "Xcode license has not been accepted; run `sudo xcodebuild -license accept` and retry",
            ));
        }
        let detail = tail_lines(&combined, 10);
        return Err(CliError::runtime(
            "xcode_unavailable",
            format!("`xcodebuild -version` failed: {detail}"),
        ));
    }
    let first_line = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if !first_line.starts_with("Xcode ") {
        return Err(CliError::runtime(
            "xcode_unavailable",
            format!(
                "unexpected `xcodebuild -version` output \"{first_line}\"; install full Xcode and select it with `xcode-select`"
            ),
        ));
    }
    Ok(first_line.to_string())
}

/// Returns `true` when building `wda_source` requires `cargo` because the matching prebuilt
/// `liblusor_ios_runner.a` archive will not be used by `Scripts/build-ios-runner-lib.sh`.
#[must_use]
pub fn needs_cargo_for_wda_source(wda_source: &Path, simulator: bool) -> bool {
    let vendor = wda_source.join("Lusor").join("Vendor").join("ios-runner");
    let prebuilt_device = vendor.join("device").join("liblusor_ios_runner.a");
    let prebuilt_sim = vendor.join("simulator").join("liblusor_ios_runner.a");
    let crate_manifest = wda_source
        .join("..")
        .join("..")
        .join("crates")
        .join("lusor-ios-runner")
        .join("Cargo.toml");
    let has_content_hash = wda_source
        .join("..")
        .join("..")
        .join("CONTENT_HASH")
        .is_file()
        || wda_source.join("..").join("CONTENT_HASH").is_file();

    if simulator {
        !prebuilt_sim.is_file() || crate_manifest.is_file()
    } else {
        !prebuilt_device.is_file() || (!has_content_hash && crate_manifest.is_file())
    }
}

/// Locates `cargo`, preferring `$HOME/.cargo/bin/cargo` before scanning `PATH`.
#[must_use]
pub fn find_cargo_binary() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        let rustup_cargo = PathBuf::from(home).join(".cargo").join("bin").join("cargo");
        if rustup_cargo.is_file() {
            return Some(rustup_cargo);
        }
    }
    find_executable_on_path("cargo")
}

/// Resolves a `WebDriverAgent.xcodeproj` directory from `dir`, `dir/apps/ios-wda`, or
/// `dir/public/apps/ios-wda`.
#[must_use]
pub fn resolve_wda_source_candidate(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("WebDriverAgent.xcodeproj");
    if direct.is_dir() {
        return Some(dir.to_path_buf());
    }
    let oss_layout = dir.join("apps").join("ios-wda");
    if oss_layout.join("WebDriverAgent.xcodeproj").is_dir() {
        return Some(oss_layout);
    }
    let monorepo_layout = dir.join("public").join("apps").join("ios-wda");
    if monorepo_layout.join("WebDriverAgent.xcodeproj").is_dir() {
        return Some(monorepo_layout);
    }
    None
}

/// Walks ancestors of `start` looking for an enclosing checkout containing `apps/ios-wda`.
#[must_use]
pub fn find_enclosing_wda_source(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        if let Some(found) = resolve_wda_source_candidate(ancestor) {
            return Some(found);
        }
    }
    None
}

/// Parses `xcrun simctl list devices booted -j` JSON output into sorted [`SimulatorDevice`] rows.
///
/// # Errors
///
/// Returns an error message if `raw` is not valid JSON.
pub fn parse_booted_simulators(raw: &[u8]) -> Result<Vec<SimulatorDevice>, String> {
    let json: Value =
        serde_json::from_slice(raw).map_err(|err| format!("failed to parse simctl JSON: {err}"))?;
    let mut booted = Vec::new();
    if let Some(runtimes) = json.get("devices").and_then(Value::as_object) {
        for (runtime_key, devices) in runtimes {
            let trimmed_runtime_key = runtime_key.trim();
            let Some(list) = devices.as_array() else {
                continue;
            };
            for item in list {
                let state = item.get("state").and_then(Value::as_str).unwrap_or("");
                if !state.eq_ignore_ascii_case("booted") {
                    continue;
                }
                if item.get("isAvailable").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                let Some(udid) = item
                    .get("udid")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("iOS Simulator");
                let raw_runtime_id = if trimmed_runtime_key.is_empty() {
                    item.get("runtime")
                        .or_else(|| item.get("runtimeIdentifier"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                } else {
                    Some(trimmed_runtime_key)
                };
                let runtime_identifier = raw_runtime_id.map(ToString::to_string);
                let runtime = raw_runtime_id.map_or_else(String::new, format_sim_runtime);
                let device_type_identifier = item
                    .get("deviceTypeIdentifier")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                booted.push(SimulatorDevice {
                    udid: udid.to_string(),
                    name: name.to_string(),
                    runtime,
                    runtime_identifier,
                    state: "Booted".to_string(),
                    device_type_identifier,
                });
            }
        }
    }
    booted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.udid.cmp(&b.udid)));
    Ok(booted)
}

pub(crate) fn format_sim_runtime(key: &str) -> String {
    let tail = key
        .strip_prefix("com.apple.CoreSimulator.SimRuntime.")
        .unwrap_or(key);
    let mut parts = tail.split('-');
    let Some(os) = parts.next() else {
        return tail.to_string();
    };
    let ver: Vec<&str> = parts.collect();
    if ver.is_empty() {
        os.to_string()
    } else {
        format!("{os} {}", ver.join("."))
    }
}

/// Lists booted iOS Simulators on macOS via `xcrun simctl list devices booted -j`.
///
/// Returns an empty list on non-macOS hosts or when `xcrun` / `simctl` is unavailable.
#[must_use]
pub fn list_booted_simulators() -> Vec<SimulatorDevice> {
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = Command::new("xcrun")
            .args(["simctl", "list", "devices", "booted", "-j"])
            .stdin(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_booted_simulators(&output.stdout).unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Extracts Apple signing teams from JSON produced by `plutil -convert json` or `plutil -extract`.
#[must_use]
pub fn parse_xcode_teams_json(value: &Value) -> Vec<SigningTeam> {
    let mut teams = Vec::new();
    if let Some(obj) = value.as_object() {
        let mut matched_root_key = false;
        for key in XCODE_TEAM_KEYS {
            if let Some(sub) = obj.get(key) {
                matched_root_key = true;
                collect_teams_json(sub, &mut teams);
            }
        }
        if !matched_root_key {
            collect_teams_json(value, &mut teams);
        }
    } else {
        collect_teams_json(value, &mut teams);
    }
    teams
}

fn collect_teams_json(value: &Value, teams: &mut Vec<SigningTeam>) {
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get("teamID").and_then(Value::as_str).map(str::trim) {
                if validate_team_id(id).is_ok() {
                    let free = map.get("isFreeProvisioningTeam").and_then(json_bool);
                    let name = map
                        .get("teamName")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let kind = map
                        .get("teamType")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    merge_signing_team(
                        teams,
                        SigningTeam {
                            id: id.to_string(),
                            name,
                            kind,
                            free,
                        },
                    );
                }
                return;
            }
            for child in map.values() {
                collect_teams_json(child, teams);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_teams_json(child, teams);
            }
        }
        _ => {}
    }
}

fn json_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n
            .as_u64()
            .map(|v| v != 0)
            .or_else(|| n.as_i64().map(|v| v != 0)),
        Value::String(s) => match s.trim() {
            "1" | "YES" | "true" | "TRUE" => Some(true),
            "0" | "NO" | "false" | "FALSE" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn merge_signing_team(teams: &mut Vec<SigningTeam>, candidate: SigningTeam) {
    if let Some(existing) = teams.iter_mut().find(|t| t.id == candidate.id) {
        existing.free = existing.free.or(candidate.free);
        if existing.name.is_none() {
            existing.name = candidate.name;
        }
        if existing.kind.is_none() {
            existing.kind = candidate.kind;
        }
    } else {
        teams.push(candidate);
    }
}

/// Fallback XML plist parser for `defaults export com.apple.dt.Xcode -` when `plutil` rejects
/// `<date>` or `<data>` values inside Xcode's preferences plist.
#[must_use]
pub fn parse_xcode_teams_xml(xml: &str) -> Vec<SigningTeam> {
    let mut teams = Vec::new();
    let mut pos = 0usize;
    let bytes = xml.as_bytes();
    while let Some(rel) = xml[pos..].find("<dict>") {
        let start = pos + rel;
        let Some(end) = find_matching_dict_end(xml, start) else {
            break;
        };
        let block = &xml[start..end];
        if has_direct_team_id_key(block) {
            if let Some(team) = parse_team_xml_dict(block) {
                merge_signing_team(&mut teams, team);
            }
            pos = end;
        } else {
            pos = start + 6;
        }
        if pos >= bytes.len() {
            break;
        }
    }
    teams
}

fn has_direct_team_id_key(dict_xml: &str) -> bool {
    let inner = &dict_xml[6..];
    let mut depth = 0usize;
    let mut idx = 0usize;
    while idx < inner.len() {
        let rest = &inner[idx..];
        if depth == 0 && rest.starts_with("<key>teamID</key>") {
            return true;
        }
        if rest.starts_with("<dict>") {
            depth += 1;
            idx += 6;
        } else if rest.starts_with("</dict>") {
            if depth == 0 {
                return false;
            }
            depth -= 1;
            idx += 7;
        } else {
            let next = rest[1..].find('<').map_or(rest.len(), |n| n + 1);
            idx += next;
        }
    }
    false
}

fn find_matching_dict_end(xml: &str, open_pos: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut idx = open_pos;
    while idx < xml.len() {
        let rest = &xml[idx..];
        let next_open = rest.find("<dict>");
        let next_close = rest.find("</dict>");
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                idx += o + 6;
            }
            (_, Some(c)) => {
                depth = depth.saturating_sub(1);
                idx += c + 7;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => return None,
        }
    }
    None
}

fn parse_team_xml_dict(dict_xml: &str) -> Option<SigningTeam> {
    let id = extract_xml_plist_string(dict_xml, "teamID")?;
    if validate_team_id(&id).is_err() {
        return None;
    }
    let name = extract_xml_plist_string(dict_xml, "teamName");
    let kind = extract_xml_plist_string(dict_xml, "teamType");
    let free = extract_xml_plist_bool(dict_xml, "isFreeProvisioningTeam");
    Some(SigningTeam {
        id,
        name,
        kind,
        free,
    })
}

fn after_xml_key<'a>(dict_xml: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("<key>{key}</key>");
    let start = dict_xml.find(&needle)? + needle.len();
    Some(dict_xml[start..].trim_start())
}

fn extract_xml_plist_string(dict_xml: &str, key: &str) -> Option<String> {
    let after = after_xml_key(dict_xml, key)?;
    let rest = after.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    let val = rest[..end].trim();
    (!val.is_empty()).then(|| unescape_xml_entities(val))
}

fn extract_xml_plist_bool(dict_xml: &str, key: &str) -> Option<bool> {
    let after = after_xml_key(dict_xml, key)?;
    if after.starts_with("<true/>") {
        return Some(true);
    }
    if after.starts_with("<false/>") {
        return Some(false);
    }
    if let Some(rest) = after.strip_prefix("<integer>") {
        let end = rest.find("</integer>")?;
        return rest[..end].trim().parse::<i64>().ok().map(|v| v != 0);
    }
    if let Some(rest) = after.strip_prefix("<string>") {
        let end = rest.find("</string>")?;
        return match rest[..end].trim() {
            "1" | "YES" | "true" | "TRUE" => Some(true),
            "0" | "NO" | "false" | "FALSE" => Some(false),
            _ => None,
        };
    }
    None
}

fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Extracts uppercase SHA-1 hashes of valid `Apple Development:` identities from
/// `security find-identity -v -p codesigning` output.
#[must_use]
pub fn valid_development_hashes(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.contains("\"Apple Development:"))
        .filter_map(|line| {
            let hash = line.split_whitespace().nth(1)?;
            (hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| hash.to_ascii_uppercase())
        })
        .collect()
}

/// Extracts unique Apple team IDs from `security find-certificate -a -Z -c "Apple Development:"`
/// output restricted to hashes present in `valid_hashes`.
#[must_use]
pub fn teams_from_certificates(text: &str, valid_hashes: &[String]) -> Vec<String> {
    let mut teams = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(hash) = trimmed.strip_prefix("SHA-1 hash:") {
            current = Some(hash.trim().to_ascii_uppercase());
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("\"subj\"<blob>=0x") else {
            continue;
        };
        if !current.as_ref().is_some_and(|h| valid_hashes.contains(h)) {
            continue;
        }
        let hex: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
        if let Some(team) = decode_hex(&hex).as_deref().and_then(subject_ou_from_der) {
            teams.push(team);
        }
    }
    teams.sort();
    teams.dedup();
    teams
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

/// Reads the first `organizationalUnitName` (OID `2.5.4.11`) from an X.509 subject Name DER
/// blob when it is a valid ASCII alphanumeric Apple team identifier.
#[must_use]
pub fn subject_ou_from_der(der: &[u8]) -> Option<String> {
    const OU_OID: [u8; 5] = [0x06, 0x03, 0x55, 0x04, 0x0B];
    let at = der.windows(OU_OID.len()).position(|w| w == OU_OID)? + OU_OID.len();
    let (&_tag, rest) = der.get(at..)?.split_first()?;
    let (&len, rest) = rest.split_first()?;
    if len > 0x7F {
        return None;
    }
    let value = rest.get(..usize::from(len))?;
    let team = std::str::from_utf8(value).ok()?.trim();
    (validate_team_id(team).is_ok()).then(|| team.to_string())
}

/// Resolves a signing team from an optional explicit `--team`, Xcode account teams, and
/// macOS Keychain certificate subject OU team IDs.
#[must_use]
pub fn choose_signing_team(
    explicit: Option<&str>,
    accounts: &[SigningTeam],
    keychain_ids: &[String],
) -> TeamResolution {
    if let Some(team) = explicit {
        if let Some(found) = accounts.iter().find(|t| t.id == team) {
            return TeamResolution::One(found.clone());
        }
        return TeamResolution::One(SigningTeam {
            id: team.to_string(),
            name: None,
            kind: None,
            free: None,
        });
    }

    let mut candidates: Vec<SigningTeam> = Vec::with_capacity(accounts.len() + keychain_ids.len());
    for team in accounts {
        merge_signing_team(&mut candidates, team.clone());
    }
    for id in keychain_ids {
        if validate_team_id(id).is_ok() {
            merge_signing_team(
                &mut candidates,
                SigningTeam {
                    id: id.clone(),
                    name: None,
                    kind: None,
                    free: None,
                },
            );
        }
    }

    match candidates.len() {
        0 => TeamResolution::None,
        1 => TeamResolution::One(candidates.remove(0)),
        _ => TeamResolution::Ambiguous(candidates),
    }
}

/// Builds exact `xcodebuild build-for-testing` arguments and environment overrides.
#[must_use]
pub fn build_for_testing_plan(
    wda_source: &Path,
    derived_data: &Path,
    simulator: bool,
    udid: Option<&str>,
    team: Option<&str>,
    bundle_prefix: &str,
    sim_arch: &str,
) -> XcodeBuildPlan {
    let project = wda_source.join("WebDriverAgent.xcodeproj");
    let mut args = vec![
        "build-for-testing".to_string(),
        "-project".to_string(),
        project.to_string_lossy().into_owned(),
        "-scheme".to_string(),
        WDA_SCHEME_NAME.to_string(),
    ];

    if simulator {
        args.extend([
            "-sdk".to_string(),
            "iphonesimulator".to_string(),
            "-destination".to_string(),
            "generic/platform=iOS Simulator".to_string(),
            "-derivedDataPath".to_string(),
            derived_data.to_string_lossy().into_owned(),
            "CODE_SIGNING_ALLOWED=NO".to_string(),
            "ONLY_ACTIVE_ARCH=YES".to_string(),
            format!("ARCHS={sim_arch}"),
            "USE_IP=127.0.0.1".to_string(),
        ]);
    } else {
        let dest = udid.map_or_else(
            || "generic/platform=iOS".to_string(),
            |id| format!("id={id}"),
        );
        args.extend([
            "-destination".to_string(),
            dest,
            "-derivedDataPath".to_string(),
            derived_data.to_string_lossy().into_owned(),
            "-allowProvisioningUpdates".to_string(),
            "-allowProvisioningDeviceRegistration".to_string(),
            "USE_IP=127.0.0.1".to_string(),
        ]);
        append_device_signing_args(&mut args, team, bundle_prefix);
    }

    XcodeBuildPlan {
        args,
        envs: Vec::new(),
    }
}

/// Builds exact `xcodebuild test-without-building` arguments and environment overrides.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn test_without_building_plan(
    wda_source: &Path,
    derived_data: &Path,
    simulator: bool,
    udid: &str,
    remote_port: u16,
    team: Option<&str>,
    bundle_prefix: &str,
    sim_arch: &str,
) -> XcodeBuildPlan {
    let project = wda_source.join("WebDriverAgent.xcodeproj");
    let port_str = remote_port.to_string();
    let mut args = vec![
        "test-without-building".to_string(),
        "-project".to_string(),
        project.to_string_lossy().into_owned(),
        "-scheme".to_string(),
        WDA_SCHEME_NAME.to_string(),
    ];
    let mut envs = vec![
        ("TEST_RUNNER_USE_PORT".to_string(), port_str.clone()),
        ("USE_PORT".to_string(), port_str),
        ("TEST_RUNNER_USE_IP".to_string(), "127.0.0.1".to_string()),
        ("USE_IP".to_string(), "127.0.0.1".to_string()),
    ];

    if simulator {
        args.extend([
            "-destination".to_string(),
            format!("platform=iOS Simulator,id={udid}"),
            "-derivedDataPath".to_string(),
            derived_data.to_string_lossy().into_owned(),
            "CODE_SIGNING_ALLOWED=NO".to_string(),
            "ONLY_ACTIVE_ARCH=YES".to_string(),
            format!("ARCHS={sim_arch}"),
        ]);
    } else {
        args.extend([
            "-destination".to_string(),
            format!("id={udid}"),
            "-derivedDataPath".to_string(),
            derived_data.to_string_lossy().into_owned(),
            "-allowProvisioningUpdates".to_string(),
            "-allowProvisioningDeviceRegistration".to_string(),
        ]);
        append_device_signing_args(&mut args, team, bundle_prefix);
        if let Some(team_id) = team {
            let ids = derive_wda_bundle_ids(bundle_prefix, team_id);
            envs.push((
                "TEST_RUNNER_WDA_PRODUCT_BUNDLE_IDENTIFIER".to_string(),
                ids.runner_bundle_id.clone(),
            ));
            envs.push((
                "WDA_PRODUCT_BUNDLE_IDENTIFIER".to_string(),
                ids.runner_bundle_id,
            ));
        }
    }

    XcodeBuildPlan { args, envs }
}

fn append_device_signing_args(args: &mut Vec<String>, team: Option<&str>, bundle_prefix: &str) {
    if let Some(team_id) = team {
        let ids = derive_wda_bundle_ids(bundle_prefix, team_id);
        args.push(format!("DEVELOPMENT_TEAM={team_id}"));
        args.push("CODE_SIGN_STYLE=Automatic".to_string());
        args.push(
            "PRODUCT_BUNDLE_IDENTIFIER=$(PHONE_WDA_ID_$(TARGET_NAME):default=$(inherited))"
                .to_string(),
        );
        args.push(format!(
            "PHONE_WDA_ID_{RUNNER_TARGET}={}",
            ids.test_bundle_id
        ));
        args.push(format!(
            "PHONE_WDA_ID_{BROADCAST_TARGET}={}",
            ids.broadcast_bundle_id
        ));
    }
}

/// Checks whether a `ps -o command=` line matches the recorded managed `phone wda` supervisor.
#[must_use]
pub fn is_verified_supervisor_command(command_line: &str, state: &ManagedWdaState) -> bool {
    let tokens: Vec<&str> = command_line.split_whitespace().collect();
    if !tokens.contains(&"wda") {
        return false;
    }
    if is_verified_serve_command(&tokens, &state.instance_id) {
        return true;
    }
    let port_str = state.port.to_string();
    let eq_port = format!("--port={port_str}");
    let has_any_port = tokens
        .iter()
        .any(|t| *t == "--port" || t.starts_with("--port="));
    let port_matches = tokens.contains(&eq_port.as_str())
        || tokens
            .windows(2)
            .any(|w| w[0] == "--port" && w[1] == port_str)
        || (state.port == DEFAULT_WDA_PORT && !has_any_port);
    tokens.contains(&"start") && tokens.contains(&"--foreground") && port_matches
}

fn is_verified_serve_command(tokens: &[&str], instance_id: &str) -> bool {
    let eq_instance = format!("--instance-id={instance_id}");
    tokens.contains(&"__serve")
        && (tokens.contains(&instance_id) || tokens.contains(&eq_instance.as_str()))
}

/// Checks whether a live supervisor process matches both argv and its recorded start-time
/// identity, preventing stale-state signaling after OS PID reuse.
#[must_use]
pub fn is_verified_supervisor_identity(
    command_line: &str,
    live_started_at: Option<&str>,
    state: &ManagedWdaState,
) -> bool {
    if !is_verified_supervisor_command(command_line, state) {
        return false;
    }
    let tokens: Vec<&str> = command_line.split_whitespace().collect();
    let is_serve = is_verified_serve_command(&tokens, &state.instance_id);
    match state.supervisor_started_at.as_deref() {
        Some(expected) => process_start_time_matches(live_started_at, expected),
        // INVARIANT: foreground argv has no unique instance token, so require a recorded start time.
        None => is_serve,
    }
}

/// Checks whether a `ps -o command=` line matches the recorded `xcodebuild` child process.
#[must_use]
pub fn is_verified_xcodebuild_command(command_line: &str, state: &ManagedWdaState) -> bool {
    let tokens: Vec<&str> = command_line.split_whitespace().collect();
    let has_xcodebuild = tokens
        .first()
        .is_some_and(|bin| *bin == "xcodebuild" || bin.ends_with("/xcodebuild"));
    let has_action = tokens.contains(&"test-without-building");
    let has_target = command_line.contains(&state.derived_data)
        || tokens.iter().any(|t| {
            *t == format!("id={}", state.udid) || t.ends_with(&format!(",id={}", state.udid))
        });
    has_xcodebuild && has_action && has_target
}

/// Checks whether a live `xcodebuild` process matches both argv and its recorded start-time
/// identity, preventing stale-state signaling after OS PID reuse.
#[must_use]
pub fn is_verified_xcodebuild_identity(
    command_line: &str,
    live_started_at: Option<&str>,
    state: &ManagedWdaState,
) -> bool {
    if !is_verified_xcodebuild_command(command_line, state) {
        return false;
    }
    state
        .xcodebuild_started_at
        .as_deref()
        .is_some_and(|expected| process_start_time_matches(live_started_at, expected))
}

/// Extracts an iOS Simulator UDID from a `CoreSimulator/Devices/<UDID>/...` executable path.
#[must_use]
pub fn extract_simulator_udid_from_command(command: &str) -> Option<String> {
    const MARKER: &str = "CoreSimulator/Devices/";
    let start = command.find(MARKER)? + MARKER.len();
    let rest = &command[start..];
    let end = rest
        .find(|c: char| c == '/' || c.is_whitespace())
        .unwrap_or(rest.len());
    let candidate = rest[..end].trim();
    if candidate.is_empty()
        || !candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some(candidate.to_string())
}

/// Extracts `SIMULATOR_UDID=<UDID>` from a `ps eww` command+environment line.
#[must_use]
pub fn extract_simulator_udid_from_env_line(line: &str) -> Option<String> {
    for token in line.split_whitespace() {
        if let Some(val) = token.strip_prefix("SIMULATOR_UDID=") {
            let trimmed = val.trim();
            if !trimmed.is_empty()
                && trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Infers whether a `GET /status` response came from an iOS Simulator (`Some(true)`),
/// a physical iOS device (`Some(false)`), or an indeterminate responder (`None`).
#[must_use]
pub fn status_indicates_simulator(status: &WdaStatus) -> Option<bool> {
    let ios = status
        .raw
        .get("value")
        .and_then(|v| v.get("ios"))
        .and_then(Value::as_object);
    if ios
        .and_then(|o| o.get("simulatorVersion"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Some(true);
    }
    if status
        .model
        .as_deref()
        .is_some_and(|m| m.to_ascii_lowercase().contains("simulator"))
    {
        return Some(true);
    }
    if ios
        .and_then(|o| o.get("runnerInstanceId"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Some(false);
    }
    None
}

fn status_product_bundle_id(status: &WdaStatus) -> Option<&str> {
    status
        .raw
        .get("value")
        .and_then(|v| v.get("build"))
        .and_then(|b| b.get("productBundleIdentifier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Verifies that a live WDA `/status` responder matches the expected launch target identity.
///
/// # Errors
///
/// Returns an explanatory mismatch string if the responder is not ready, reports a different
/// UDID, disagrees on simulator vs physical-device mode, reports a different `runnerInstanceId`,
/// or reports a different physical-device runner bundle identifier.
pub fn verify_wda_status_matches_target(
    status: &WdaStatus,
    expected_udid: &str,
    expected_simulator: bool,
    expected_runner_instance_id: Option<&str>,
    expected_bundle_id: Option<&str>,
) -> Result<(), String> {
    if !status.ready {
        return Err("WDA responder is not ready".to_string());
    }
    if let Some(live_udid) = status.udid.as_deref() {
        if !same_udid(live_udid, expected_udid) {
            return Err(format!(
                "WDA responder reported UDID {live_udid}, expected {expected_udid}"
            ));
        }
    }
    if let Some(live_sim) = status_indicates_simulator(status) {
        if live_sim != expected_simulator {
            let live_label = if live_sim { "simulator" } else { "device" };
            let want_label = if expected_simulator {
                "simulator"
            } else {
                "device"
            };
            return Err(format!(
                "WDA responder is running on a {live_label}, expected {want_label}"
            ));
        }
    }
    if let Some(want_rid) = expected_runner_instance_id {
        match status.runner_instance_id.as_deref() {
            Some(live_rid) if live_rid == want_rid => {}
            Some(live_rid) => {
                return Err(format!(
                    "WDA responder runnerInstanceId {live_rid} does not match managed launch {want_rid}"
                ));
            }
            None => {
                return Err(format!(
                    "WDA responder omitted runnerInstanceId, expected {want_rid}"
                ));
            }
        }
    }
    if !expected_simulator {
        if let Some(want_bid) = expected_bundle_id {
            if let Some(live_bid) = status_product_bundle_id(status) {
                if live_bid != want_bid {
                    return Err(format!(
                        "WDA responder bundle {live_bid} does not match expected {want_bid}"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Verifies that local TCP listeners on `state.port` belong to this managed WDA launch.
///
/// # Errors
///
/// Returns an explanatory ownership error if no process is listening, a different PID owns a
/// physical-device forwarder port, a different iOS Simulator UDID owns the port, or an unrelated
/// process owns the port.
pub fn verify_port_listeners(
    state: &ManagedWdaState,
    listeners: &[PortListener],
) -> Result<(), String> {
    if listeners.is_empty() {
        return Err(format!(
            "no local process is listening on 127.0.0.1:{}",
            state.port
        ));
    }
    if state.mode != "simulator" {
        if listeners.iter().any(|l| l.pid == state.supervisor_pid) {
            return Ok(());
        }
        return Err(format!(
            "port {} is owned by pid {} instead of managed WDA supervisor pid {}",
            state.port, listeners[0].pid, state.supervisor_pid
        ));
    }

    if listeners
        .iter()
        .any(|l| l.pid == state.supervisor_pid || Some(l.pid) == state.xcodebuild_pid)
    {
        return Ok(());
    }
    if listeners.iter().any(|l| {
        l.simulator_udid
            .as_deref()
            .is_some_and(|u| same_udid(u, &state.udid))
    }) {
        return Ok(());
    }
    if let Some(other_udid) = listeners.iter().find_map(|l| l.simulator_udid.as_deref()) {
        return Err(format!(
            "port {} is owned by simulator {other_udid}, expected {}",
            state.port, state.udid
        ));
    }
    if listeners.iter().any(|l| {
        l.command.contains("WebDriverAgentRunner")
            || (!state.derived_data.is_empty() && l.command.contains(&state.derived_data))
    }) {
        return Ok(());
    }
    Err(format!(
        "port {} is owned by unrelated process pid {} ({})",
        state.port, listeners[0].pid, listeners[0].command
    ))
}

/// Verifies that `state`'s managed supervisor and child processes are still alive, own `state.port`,
/// and match the live `/status` responder identity.
///
/// # Errors
///
/// Returns an explanatory mismatch string if process liveness, port ownership, or responder
/// identity checks fail.
pub fn verify_managed_wda_ready(state: &ManagedWdaState, status: &WdaStatus) -> Result<(), String> {
    if !is_supervisor_alive(state) {
        return Err(format!(
            "managed WDA supervisor pid {} is not running",
            state.supervisor_pid
        ));
    }
    if let Some(xb_pid) = state.xcodebuild_pid {
        if !is_xcodebuild_alive(state) {
            return Err(format!(
                "managed xcodebuild child pid {xb_pid} is not running"
            ));
        }
    }
    verify_wda_status_matches_target(
        status,
        &state.udid,
        state.mode == "simulator",
        state.runner_instance_id.as_deref(),
        state.team.as_ref().and(state.bundle_id.as_deref()),
    )?;
    if let Some(listeners) = probe_listening_pids_on_port(state.port) {
        verify_port_listeners(state, &listeners)?;
    }
    Ok(())
}

/// Returns `true` when `xcodebuild` output indicates a stale provisioning profile cache.
#[must_use]
pub fn is_stale_provisioning_profile_error(output: &str) -> bool {
    output.lines().any(|line| {
        line.contains("Provisioning profile")
            && (line.contains("doesn't include") || line.contains("doesn't match"))
    })
}

/// Executes `phone wda <setup|start|stop|status>` (plus internal `__serve`).
///
/// # Errors
///
/// Returns [`CliError`] on invalid mode, non-macOS host, missing Xcode or `cargo`,
/// device/team ambiguity, build failures, or startup timeouts.
pub fn run_wda(global: &GlobalOptions, action: &WdaAction) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "unsupported_mode",
            "phone wda manages local macOS Xcode WebDriverAgent; do not combine it with --cloud",
        ));
    }
    if global.platform == Some(crate::cli::TargetPlatform::Android)
        || global.platform == Some(crate::cli::TargetPlatform::MacOs)
    {
        return Err(CliError::bad_request(
            "unsupported_platform",
            "phone wda only supports iOS devices and booted iOS Simulators, not Android or macOS desktop",
        ));
    }

    if !cfg!(target_os = "macos") {
        return Err(CliError::runtime(
            "unsupported_platform",
            "phone wda requires macOS with full Xcode installed; on Linux or Windows use the built-in zero-Xcode iOS 27+ driver, pass --wda-url <url> to a Mac running WebDriverAgent, or pass --cloud",
        ));
    }

    match action {
        WdaAction::Setup(spec) => run_wda_setup(global, spec),
        WdaAction::Start(spec) => run_wda_start(global, spec),
        WdaAction::Stop(spec) => run_wda_stop(spec),
        WdaAction::Status(spec) => run_wda_status(spec),
        WdaAction::Serve(spec) => run_wda_serve(global, spec),
    }
}

/// Lists currently running managed `phone wda` instances discovered under `default_wda_dir()`.
///
/// Never creates directories or probes the network; returns an empty list on non-macOS hosts.
#[must_use]
pub fn list_active_managed_wda() -> Vec<ManagedWdaState> {
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
    #[cfg(target_os = "macos")]
    {
        let wda_dir = default_wda_dir();
        if !wda_dir.is_dir() || check_no_symlink_components(&wda_dir, "wda directory").is_err() {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(&wda_dir) else {
            return Vec::new();
        };
        let mut active = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !(name_str.starts_with("state-") && name_str.ends_with(".json")) {
                continue;
            }
            if let Ok(Some(state)) = load_wda_state_file(&entry.path()) {
                let child_ok = state.xcodebuild_pid.is_none() || is_xcodebuild_alive(&state);
                if is_supervisor_alive(&state) && child_ok {
                    active.push(state);
                }
            }
        }
        active.sort_by_key(|s| s.port);
        active
    }
}

/// Loads a persisted [`ManagedWdaState`] from `<wda_dir>/state-<port>.json`, returning `Ok(None)`
/// if the file does not exist.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations, I/O errors, or corrupt JSON.
pub fn load_wda_state(wda_dir: &Path, port: u16) -> Result<Option<ManagedWdaState>, CliError> {
    let resolved = resolve_path(wda_dir);
    check_no_symlink_components(&resolved, "wda directory")?;
    load_wda_state_file(&wda_state_path(&resolved, port))
}

fn load_wda_state_file(path: &Path) -> Result<Option<ManagedWdaState>, CliError> {
    let Some(meta) = check_not_symlink(path, "wda state file")? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("wda state path is not a regular file: {}", path.display()),
        ));
    }
    let raw = fs::read_to_string(path).map_err(|err| {
        CliError::runtime("io_error", format!("failed to read wda state file: {err}"))
    })?;
    let state: ManagedWdaState = serde_json::from_str(&raw).map_err(|err| {
        CliError::runtime("invalid_state", format!("corrupt wda state file: {err}"))
    })?;
    Ok(Some(state))
}

/// Atomically saves a [`ManagedWdaState`] to `<wda_dir>/state-<port>.json` with `0o700`/`0o600`
/// permissions and symlink refusal.
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations or filesystem errors.
pub fn save_wda_state(wda_dir: &Path, state: &ManagedWdaState) -> Result<(), CliError> {
    let resolved = resolve_path(wda_dir);
    ensure_private_dir(&resolved, "wda directory")?;
    let encoded = serde_json::to_string_pretty(state).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to encode wda state: {err}"),
        )
    })?;
    let path = wda_state_path(&resolved, state.port);
    write_private_file_atomic(&path, format!("{encoded}\n").as_bytes(), "wda state file")
}

/// Removes `<wda_dir>/state-<port>.json` when its `instance_id` matches `expected_instance_id`
/// (or unconditionally when `expected_instance_id` is `None`).
///
/// # Errors
///
/// Returns [`CliError`] on symlink violations or unexpected removal failures.
pub fn remove_wda_state(
    wda_dir: &Path,
    port: u16,
    expected_instance_id: Option<&str>,
) -> Result<(), CliError> {
    let resolved = resolve_path(wda_dir);
    check_no_symlink_components(&resolved, "wda directory")?;
    let path = wda_state_path(&resolved, port);
    if let Some(want) = expected_instance_id {
        if let Ok(Some(current)) = load_wda_state_file(&path) {
            if current.instance_id != want {
                return Ok(());
            }
        }
    }
    remove_regular_file_if_exists(&path, "wda state file")
}

struct PreparedBuild {
    xcode_version: String,
    wda_source: PathBuf,
    derived_data: PathBuf,
    target_udid: Option<String>,
    team: Option<SigningTeam>,
    runner_bundle_id: String,
    reused_cache: bool,
}

fn run_wda_setup(global: &GlobalOptions, spec: &WdaSetupSpec) -> Result<CommandOutput, CliError> {
    let wda_dir = default_wda_dir();
    ensure_private_dir(&wda_dir, "wda directory")?;
    let prepared = prepare_and_build(
        &wda_dir,
        global.device.as_deref(),
        spec.simulator,
        spec.team.as_deref(),
        &spec.bundle_prefix,
        spec.wda_source.as_deref(),
        spec.rebuild,
        false,
        Some(Duration::from_secs(spec.timeout_s)),
    )?;

    let mode = if spec.simulator {
        "simulator"
    } else {
        "device"
    };
    let cache_note = if prepared.reused_cache {
        "cached"
    } else {
        "built"
    };
    let next_cmd = if spec.simulator {
        "phone wda start --simulator"
    } else {
        "phone wda start"
    };

    let mut text = format!(
        "wda setup ok ({mode}, {cache_note}, {})\nsource: {}\nderivedData: {}\nbundleId: {}",
        prepared.xcode_version,
        prepared.wda_source.display(),
        prepared.derived_data.display(),
        prepared.runner_bundle_id
    );
    if let Some(team) = &prepared.team {
        let _ = write!(text, "\nteam: {}", team.id);
    }
    if let Some(udid) = &prepared.target_udid {
        let _ = write!(text, "\ndevice: {udid}");
    }
    let _ = write!(text, "\nnext: {next_cmd}");

    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "setup",
            "mode": mode,
            "reusedCache": prepared.reused_cache,
            "xcode": prepared.xcode_version,
            "wdaSource": prepared.wda_source,
            "derivedData": prepared.derived_data,
            "udid": prepared.target_udid,
            "team": prepared.team.as_ref().map(|t| &t.id),
            "bundleId": prepared.runner_bundle_id,
            "next": next_cmd,
        }),
    ))
}

#[allow(clippy::too_many_lines)]
fn run_wda_start(global: &GlobalOptions, spec: &WdaStartSpec) -> Result<CommandOutput, CliError> {
    let wda_dir = default_wda_dir();
    ensure_private_dir(&wda_dir, "wda directory")?;
    let logs_dir = wda_dir.join("logs");
    ensure_private_dir(&logs_dir, "wda logs directory")?;

    // INVARIANT: hold an exclusive per-port lock across existing-state checks, port bind check,
    // build, supervisor spawn, readiness/identity verification, and state-file write so concurrent
    // starts for different targets on the same port cannot race.
    let port_lock = WdaPortLock::acquire(&wda_dir, spec.port)?;

    let mode = if spec.simulator {
        "simulator"
    } else {
        "device"
    };
    let wda_url = format!("http://127.0.0.1:{}", spec.port);

    if let Some(existing) = load_wda_state(&wda_dir, spec.port)? {
        if is_supervisor_alive(&existing) {
            let registry = load_default_device_registry_best_effort();
            let same_target = existing.mode == mode
                && global.device.as_deref().is_none_or(|want| {
                    same_udid(&existing.udid, want)
                        || registry
                            .resolve_alias(want)
                            .is_some_and(|e| same_udid(&existing.udid, &e.id))
                });
            if !spec.rebuild && !spec.foreground && same_target {
                if let Some(status) = probe_wda_ready(&wda_url) {
                    if verify_managed_wda_ready(&existing, &status).is_ok() {
                        let resolved_udid =
                            status.udid.as_deref().unwrap_or(existing.udid.as_str());
                        let text = format!(
                            "wda already running and ready at {wda_url} ({}, udid={resolved_udid}, pid={})",
                            existing.mode, existing.supervisor_pid
                        );
                        return Ok(CommandOutput::ok(
                            text,
                            json!({
                                "action": "start",
                                "alreadyRunning": true,
                                "mode": existing.mode,
                                "udid": resolved_udid,
                                "port": existing.port,
                                "wdaUrl": wda_url,
                                "supervisorPid": existing.supervisor_pid,
                                "xcodebuildPid": existing.xcodebuild_pid,
                                "logPath": existing.log_path,
                                "iosVersion": status.ios_version,
                                "model": status.model,
                            }),
                        ));
                    }
                }
            }
            if spec.rebuild {
                let _ = stop_managed_state(&wda_dir, &existing, Duration::from_secs(10));
            } else {
                return Err(CliError::runtime(
                    "already_running",
                    format!(
                        "a managed WDA supervisor (pid {}) is already running on port {} for {}; run `phone wda stop --port {}` first or pass another --port",
                        existing.supervisor_pid, existing.port, existing.udid, existing.port
                    ),
                ));
            }
        } else {
            cleanup_stale_state(&wda_dir, &existing);
        }
    }

    ensure_loopback_port_free(spec.port)?;

    let prepared = prepare_and_build(
        &wda_dir,
        global.device.as_deref(),
        spec.simulator,
        spec.team.as_deref(),
        &spec.bundle_prefix,
        spec.wda_source.as_deref(),
        spec.rebuild,
        true,
        None,
    )?;

    ensure_loopback_port_free(spec.port)?;

    let udid = prepared.target_udid.clone().ok_or_else(|| {
        CliError::runtime(
            "device_unavailable",
            "no target iOS device or simulator resolved for WDA start",
        )
    })?;
    if !spec.simulator {
        auto_enable_ios_wifi_best_effort(&udid);
    }
    let remote_port = if spec.simulator {
        spec.port
    } else {
        DEFAULT_WDA_REMOTE_PORT
    };
    let instance_id = generate_instance_id();
    let log_path = wda_log_path(&wda_dir, spec.port);

    let serve_spec = WdaServeSpec {
        port: spec.port,
        remote_port,
        simulator: spec.simulator,
        team: prepared.team.as_ref().map(|t| t.id.clone()),
        bundle_prefix: spec.bundle_prefix.clone(),
        wda_source: prepared.wda_source.to_string_lossy().into_owned(),
        derived_data: prepared.derived_data.to_string_lossy().into_owned(),
        instance_id: instance_id.clone(),
        log_path: Some(log_path.to_string_lossy().into_owned()),
        timeout_s: spec.timeout_s,
    };

    if spec.foreground {
        let mut fg_global = global.clone();
        fg_global.device = Some(udid);
        return run_wda_serve_inner(&fg_global, &serve_spec, true, Some(port_lock));
    }

    let mut child = spawn_background_supervisor(&udid, &serve_spec, &log_path)?;
    let deadline = Instant::now() + Duration::from_secs(spec.timeout_s);
    loop {
        if let Some(exit_status) = child.try_wait().map_err(|err| {
            CliError::runtime(
                "wda_start_failed",
                format!("failed to poll WDA supervisor process: {err}"),
            )
        })? {
            let _ = remove_wda_state(&wda_dir, spec.port, Some(&instance_id));
            let tail = read_log_tail(&log_path, 40);
            let code = if tail.contains("wda_identity_mismatch")
                || tail.contains("refusing WDA responder")
            {
                "wda_identity_mismatch"
            } else {
                "wda_start_failed"
            };
            let mut err = CliError::runtime(
                code,
                format!("WebDriverAgent supervisor exited early ({exit_status}):\n{tail}"),
            );
            if let Some(hint) = wda_launch_failure_hint(&tail, spec.simulator) {
                err = err.with_hint(hint);
            }
            return Err(err);
        }

        if let Some(state) = load_wda_state(&wda_dir, spec.port)? {
            if state.instance_id == instance_id && state.supervisor_pid == child.id() {
                if let Some(status) = probe_wda_ready(&wda_url) {
                    if !matches!(child.try_wait(), Ok(None)) {
                        continue;
                    }
                    if let Err(reason) = verify_managed_wda_ready(&state, &status) {
                        stop_spawned_supervisor(&wda_dir, spec.port, &instance_id, &mut child);
                        return Err(CliError::runtime(
                            "wda_identity_mismatch",
                            format!(
                                "WebDriverAgent at {wda_url} failed target identity or ownership check: {reason}"
                            ),
                        ));
                    }
                    let resolved_udid = status.udid.as_deref().unwrap_or(udid.as_str());
                    let next_cmd = if spec.port == DEFAULT_WDA_PORT {
                        "phone snapshot".to_string()
                    } else {
                        format!("phone --wda-url {wda_url} snapshot")
                    };
                    let mut text = format!(
                        "wda ready at {wda_url} ({mode}, udid={resolved_udid}, pid={})\nlog: {}\nnext: {next_cmd}",
                        state.supervisor_pid,
                        log_path.display()
                    );
                    if let Some(ver) = status.ios_version.as_deref() {
                        let _ = write!(text, "\nios: {ver}");
                    }
                    drop(port_lock);
                    return Ok(CommandOutput::ok(
                        text,
                        json!({
                            "action": "start",
                            "alreadyRunning": false,
                            "mode": mode,
                            "udid": resolved_udid,
                            "port": spec.port,
                            "remotePort": remote_port,
                            "wdaUrl": wda_url,
                            "supervisorPid": state.supervisor_pid,
                            "xcodebuildPid": state.xcodebuild_pid,
                            "team": serve_spec.team,
                            "bundleId": prepared.runner_bundle_id,
                            "reusedCache": prepared.reused_cache,
                            "logPath": log_path,
                            "iosVersion": status.ios_version,
                            "model": status.model,
                            "next": next_cmd,
                        }),
                    ));
                }
            }
        }

        if Instant::now() >= deadline {
            stop_spawned_supervisor(&wda_dir, spec.port, &instance_id, &mut child);
            let tail = read_log_tail(&log_path, 40);
            let mut err = CliError::runtime(
                "wda_timeout",
                format!(
                    "WebDriverAgent did not become ready at {wda_url} within {}s (log: {})\n{tail}",
                    spec.timeout_s,
                    log_path.display()
                ),
            );
            let hint = wda_launch_failure_hint(&tail, spec.simulator).unwrap_or_else(|| {
                if spec.simulator {
                    "Verify the simulator is booted and responsive, then inspect the log path or rerun with --foreground."
                        .to_string()
                } else {
                    "Unlock the iPhone, trust the Developer App profile in Settings > General > VPN & Device Management if prompted, and rerun `phone wda start`."
                        .to_string()
                }
            });
            err = err.with_hint(hint);
            return Err(err);
        }

        thread::sleep(READY_POLL_INTERVAL);
    }
}

fn run_wda_stop(spec: &WdaStopSpec) -> Result<CommandOutput, CliError> {
    let wda_dir = default_wda_dir();
    let wda_url = format!("http://127.0.0.1:{}", spec.port);
    let Some(state) = load_wda_state(&wda_dir, spec.port)? else {
        let unmanaged = probe_wda_ready(&wda_url).is_some();
        let text = if unmanaged {
            format!(
                "no managed WDA state for port {}, though an unmanaged server is responding at {wda_url}",
                spec.port
            )
        } else {
            format!("wda is not running on port {}", spec.port)
        };
        return Ok(CommandOutput::ok(
            text,
            json!({
                "action": "stop",
                "port": spec.port,
                "wdaUrl": wda_url,
                "wasRunning": false,
                "stopped": false,
                "unmanagedResponding": unmanaged,
            }),
        ));
    };

    let grace = Duration::from_secs(spec.timeout_s).min(STOP_GRACE_MAX);
    let was_running = stop_managed_state(&wda_dir, &state, grace)?;
    let text = if was_running {
        format!(
            "stopped wda on port {} (udid={}, pid={})",
            spec.port, state.udid, state.supervisor_pid
        )
    } else {
        format!(
            "cleaned up stale wda state on port {} (udid={})",
            spec.port, state.udid
        )
    };
    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "stop",
            "port": spec.port,
            "wdaUrl": wda_url,
            "udid": state.udid,
            "mode": state.mode,
            "supervisorPid": state.supervisor_pid,
            "wasRunning": was_running,
            "stopped": true,
        }),
    ))
}

fn run_wda_status(spec: &WdaStatusSpec) -> Result<CommandOutput, CliError> {
    let wda_dir = default_wda_dir();
    let wda_url = format!("http://127.0.0.1:{}", spec.port);
    let state = load_wda_state(&wda_dir, spec.port)?;
    let supervisor_alive = state.as_ref().is_some_and(is_supervisor_alive);
    let xcodebuild_alive = state.as_ref().is_some_and(is_xcodebuild_alive);
    let probe = probe_wda_ready(&wda_url);
    let ready = probe.is_some();
    let managed = state.as_ref().is_some_and(|st| {
        supervisor_alive
            && probe
                .as_ref()
                .is_none_or(|p| verify_managed_wda_ready(st, p).is_ok())
    });
    let running = supervisor_alive || ready;
    let stale_state = state.is_some() && !supervisor_alive && !ready;

    let text = if ready {
        if let Some(st) = state.as_ref().filter(|_| managed) {
            let live_udid = probe
                .as_ref()
                .and_then(|p| p.udid.as_deref())
                .unwrap_or(st.udid.as_str());
            format!(
                "wda ready at {wda_url} ({}, udid={live_udid}, managed=true, pid={})",
                st.mode, st.supervisor_pid
            )
        } else {
            format!("wda ready at {wda_url} (unmanaged)")
        }
    } else if supervisor_alive {
        let pid = state.as_ref().map_or(0, |s| s.supervisor_pid);
        format!("wda starting on {wda_url} (pid={pid}, not ready yet)")
    } else if stale_state {
        format!(
            "wda stopped on port {} (stale state file present)",
            spec.port
        )
    } else {
        format!("wda stopped on port {}", spec.port)
    };

    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "status",
            "port": spec.port,
            "wdaUrl": wda_url,
            "running": running,
            "managed": managed,
            "ready": ready,
            "staleState": stale_state,
            "supervisorAlive": supervisor_alive,
            "xcodebuildAlive": xcodebuild_alive,
            "state": state,
            "wdaStatus": probe.as_ref().map(|p| json!({
                "ready": p.ready,
                "udid": p.udid,
                "model": p.model,
                "iosVersion": p.ios_version,
                "sessionId": p.session_id,
            })),
        }),
    ))
}

fn run_wda_serve(global: &GlobalOptions, spec: &WdaServeSpec) -> Result<CommandOutput, CliError> {
    run_wda_serve_inner(global, spec, false, None)
}

#[allow(clippy::too_many_lines)]
fn run_wda_serve_inner(
    global: &GlobalOptions,
    spec: &WdaServeSpec,
    foreground: bool,
    mut port_lock: Option<WdaPortLock>,
) -> Result<CommandOutput, CliError> {
    let udid = global.device.as_deref().ok_or_else(|| {
        CliError::bad_request("bad_request", "wda supervisor requires --device <udid>")
    })?;
    let wda_dir = default_wda_dir();
    ensure_private_dir(&wda_dir, "wda directory")?;
    let wda_source = resolve_path(Path::new(&spec.wda_source));
    let derived_data = resolve_path(Path::new(&spec.derived_data));
    let mode = if spec.simulator {
        "simulator"
    } else {
        "device"
    };
    let wda_url = format!("http://127.0.0.1:{}", spec.port);
    let stop_path = wda_stop_path(&wda_dir, spec.port);
    let _ = remove_regular_file_if_exists(&stop_path, "wda stop marker");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| {
            CliError::runtime(
                "runtime_error",
                format!("failed to create Tokio runtime: {err}"),
            )
        })?;

    let mut forward_handle: Option<UsbmuxForwardHandle> = if spec.simulator {
        None
    } else {
        let handle = rt
            .block_on(start_usbmux_forward(udid, spec.port, spec.remote_port))
            .map_err(|err| {
                CliError::runtime(
                    err.code,
                    format!("failed to start usbmuxd port forward: {}", err.message),
                )
            })?;
        Some(handle)
    };

    let plan = test_without_building_plan(
        &wda_source,
        &derived_data,
        spec.simulator,
        udid,
        spec.remote_port,
        spec.team.as_deref(),
        &spec.bundle_prefix,
        host_simulator_arch(),
    );

    let mut cmd = Command::new("xcodebuild");
    cmd.args(&plan.args).stdin(Stdio::null());
    for (k, v) in &plan.envs {
        cmd.env(k, v);
    }
    if foreground {
        let log_path = spec
            .log_path
            .as_deref()
            .map_or_else(|| wda_log_path(&wda_dir, spec.port), PathBuf::from);
        if let Some(parent) = log_path.parent() {
            ensure_private_dir(parent, "wda logs directory")?;
        }
        let log_out = open_private_log_file(&log_path)?;
        let log_err = log_out.try_clone().map_err(|err| {
            CliError::runtime("io_error", format!("failed to clone log handle: {err}"))
        })?;
        cmd.stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
    } else {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            if let Some(handle) = forward_handle.take() {
                rt.block_on(handle.shutdown());
            }
            return Err(CliError::runtime(
                "xcode_unavailable",
                format!("failed to spawn xcodebuild test-without-building: {err}"),
            ));
        }
    };

    let bundle_id = spec.team.as_deref().map_or_else(
        || "ai.lusor.driver.UITests.xctrunner".to_string(),
        |t| derive_wda_bundle_ids(&spec.bundle_prefix, t).runner_bundle_id,
    );

    let supervisor_pid = std::process::id();
    let xcodebuild_pid = child.id();
    let mut state = ManagedWdaState {
        instance_id: spec.instance_id.clone(),
        supervisor_pid,
        supervisor_started_at: process_start_time(supervisor_pid),
        xcodebuild_pid: Some(xcodebuild_pid),
        xcodebuild_started_at: process_start_time(xcodebuild_pid),
        runner_instance_id: None,
        mode: mode.to_string(),
        udid: udid.to_string(),
        port: spec.port,
        remote_port: spec.remote_port,
        wda_url: wda_url.clone(),
        team: spec.team.clone(),
        bundle_id: Some(bundle_id.clone()),
        derived_data: derived_data.to_string_lossy().into_owned(),
        log_path: spec.log_path.clone(),
        started_at_unix_ms: now_unix_ms(),
    };

    let mut ready_verified = false;
    let ready_deadline = Instant::now() + Duration::from_secs(spec.timeout_s);
    let json_mode = global.output_format() == OutputFormat::Json;

    let final_result = loop {
        if stop_marker_matches(&stop_path, &spec.instance_id) {
            terminate_child_gracefully(&mut child, &state);
            let _ = remove_regular_file_if_exists(&stop_path, "wda stop marker");
            break Ok(CommandOutput::ok(
                format!("wda stopped on port {}", spec.port),
                json!({ "action": "stop", "port": spec.port, "stopped": true }),
            )
            .mark_emitted());
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    break Ok(CommandOutput::ok(
                        format!("wda exited cleanly on port {}", spec.port),
                        json!({ "action": "start", "port": spec.port, "exited": true }),
                    )
                    .mark_emitted());
                }
                let detail = spec
                    .log_path
                    .as_deref()
                    .map(|p| read_log_tail(Path::new(p), 30))
                    .unwrap_or_default();
                let mut err = CliError::runtime(
                    "wda_exited",
                    format!("xcodebuild test-without-building exited with {status}\n{detail}"),
                );
                if let Some(hint) = wda_launch_failure_hint(&detail, spec.simulator) {
                    err = err.with_hint(hint);
                }
                break Err(err);
            }
            Ok(None) => {}
            Err(err) => {
                terminate_child_gracefully(&mut child, &state);
                break Err(CliError::runtime(
                    "io_error",
                    format!("failed to poll xcodebuild process: {err}"),
                ));
            }
        }

        if !ready_verified {
            if let Some(status) = probe_wda_ready(&wda_url) {
                if !matches!(child.try_wait(), Ok(None)) {
                    continue;
                }
                if let Err(reason) = verify_wda_status_matches_target(
                    &status,
                    udid,
                    spec.simulator,
                    None,
                    spec.team.as_ref().and(state.bundle_id.as_deref()),
                ) {
                    terminate_child_gracefully(&mut child, &state);
                    break Err(CliError::runtime(
                        "wda_identity_mismatch",
                        format!("refusing WDA responder on {wda_url}: {reason}"),
                    ));
                }
                let listeners_ok = match probe_listening_pids_on_port(spec.port) {
                    Some(listeners) if listeners.is_empty() => false,
                    Some(listeners) => match verify_port_listeners(&state, &listeners) {
                        Ok(()) => true,
                        Err(reason) => {
                            terminate_child_gracefully(&mut child, &state);
                            break Err(CliError::runtime(
                                "wda_identity_mismatch",
                                format!("refusing WDA responder on {wda_url}: {reason}"),
                            ));
                        }
                    },
                    None => true,
                };

                if listeners_ok {
                    state
                        .runner_instance_id
                        .clone_from(&status.runner_instance_id);
                    // INVARIANT: persist state only after our child is confirmed alive, the port
                    // listener belongs to this launch, and /status identity matches the target.
                    if let Err(err) = save_wda_state(&wda_dir, &state) {
                        terminate_child_gracefully(&mut child, &state);
                        break Err(err);
                    }
                    ready_verified = true;
                    drop(port_lock.take());

                    if foreground {
                        let resolved_udid = status.udid.as_deref().unwrap_or(udid);
                        let payload = json!({
                            "ok": true,
                            "action": "start",
                            "foreground": true,
                            "mode": mode,
                            "udid": resolved_udid,
                            "port": spec.port,
                            "remotePort": spec.remote_port,
                            "wdaUrl": wda_url,
                            "supervisorPid": state.supervisor_pid,
                            "xcodebuildPid": state.xcodebuild_pid,
                            "team": state.team,
                            "bundleId": bundle_id,
                            "logPath": state.log_path,
                            "iosVersion": status.ios_version,
                            "model": status.model,
                        });
                        if json_mode {
                            let _ = write_json_stdout(&payload, EXIT_OK);
                        } else {
                            let _ = write_stdout_line(&format!(
                                "wda ready at {wda_url} ({mode}, udid={resolved_udid}, foreground pid={})",
                                state.supervisor_pid
                            ));
                            if let Some(lp) = &state.log_path {
                                emit_interactive_notice(
                                    &format!(
                                        "serving in foreground (log: {lp}); press Ctrl-C or run `phone wda stop --port {}` to stop",
                                        spec.port
                                    ),
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
            if !ready_verified && Instant::now() >= ready_deadline {
                terminate_child_gracefully(&mut child, &state);
                let tail = spec
                    .log_path
                    .as_deref()
                    .map(|p| read_log_tail(Path::new(p), 40))
                    .unwrap_or_default();
                let mut err = CliError::runtime(
                    "wda_timeout",
                    format!(
                        "WebDriverAgent did not become ready at {wda_url} within {}s\n{tail}",
                        spec.timeout_s
                    ),
                );
                if let Some(hint) = wda_launch_failure_hint(&tail, spec.simulator) {
                    err = err.with_hint(hint);
                }
                break Err(err);
            }
        }

        thread::sleep(POLL_INTERVAL);
    };

    drop(port_lock);
    if let Some(handle) = forward_handle.take() {
        rt.block_on(handle.shutdown());
    }
    let _ = remove_wda_state(&wda_dir, spec.port, Some(&spec.instance_id));
    final_result
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn prepare_and_build(
    wda_dir: &Path,
    explicit_device: Option<&str>,
    simulator: bool,
    explicit_team: Option<&str>,
    bundle_prefix: &str,
    explicit_source: Option<&str>,
    rebuild: bool,
    require_device: bool,
    build_timeout: Option<Duration>,
) -> Result<PreparedBuild, CliError> {
    let xcode_version = preflight_xcode()?;

    let target_udid = if simulator {
        resolve_simulator_target(explicit_device, require_device)?
    } else {
        resolve_physical_device_target(explicit_device, require_device)?
    };

    let team = if simulator {
        None
    } else {
        Some(resolve_signing_team_macos(explicit_team)?)
    };
    let team_id = team.as_ref().map(|t| t.id.as_str());

    let wda_source = resolve_or_fetch_wda_source(wda_dir, explicit_source)?;
    let derived_data = wda_derived_data_dir(wda_dir, simulator, team_id, bundle_prefix);
    let derived_root = wda_dir.join("derived");
    ensure_private_dir(&derived_root, "wda derived root")?;

    let runner_bundle_id = if simulator {
        "ai.lusor.driver.UITests.xctrunner".to_string()
    } else {
        let Some(tid) = team_id else {
            return Err(CliError::runtime(
                "signing_team_missing",
                "development team is required for physical-device WDA builds",
            ));
        };
        derive_wda_bundle_ids(bundle_prefix, tid).runner_bundle_id
    };

    let expected_stamp = WdaBuildStamp {
        mode: if simulator {
            "simulator".to_string()
        } else {
            "device".to_string()
        },
        source_path: fs::canonicalize(&wda_source)
            .unwrap_or_else(|_| wda_source.clone())
            .to_string_lossy()
            .into_owned(),
        source_stamp: compute_source_stamp(&wda_source),
        team: team_id.map(ToString::to_string),
        bundle_prefix: (!simulator).then(|| bundle_prefix.to_string()),
        runner_bundle_id: runner_bundle_id.clone(),
    };

    // INVARIANT: reject symlinked DerivedData directories before checking for a cache hit.
    let cache_hit = if rebuild {
        validate_managed_derived_data_dir(&derived_root, &derived_data)?;
        false
    } else {
        check_derived_data_cache(&derived_root, &derived_data, &expected_stamp)?
    };
    if cache_hit {
        return Ok(PreparedBuild {
            xcode_version,
            wda_source,
            derived_data,
            target_udid,
            team,
            runner_bundle_id,
            reused_cache: true,
        });
    }

    if needs_cargo_for_wda_source(&wda_source, simulator) {
        let crate_manifest = wda_source
            .join("..")
            .join("..")
            .join("crates")
            .join("lusor-ios-runner")
            .join("Cargo.toml");
        if !crate_manifest.is_file() {
            return Err(CliError::runtime(
                "wda_source_incomplete",
                format!(
                    "WDA source at {} has no prebuilt liblusor_ios_runner.a and is missing {}",
                    wda_source.display(),
                    crate_manifest.display()
                ),
            ));
        }
        if find_cargo_binary().is_none() {
            return Err(CliError::runtime(
                "cargo_missing",
                "cargo is required to build the WebDriverAgent runner library (prebuilt liblusor_ios_runner.a not found). Install Rust via https://rustup.rs and rerun `phone wda setup`.",
            ));
        }
    }

    if rebuild && derived_data.exists() {
        remove_managed_derived_data(&derived_root, &derived_data)?;
    }
    ensure_private_dir(&derived_data, "wda derivedData directory")?;

    let plan = build_for_testing_plan(
        &wda_source,
        &derived_data,
        simulator,
        target_udid.as_deref(),
        team_id,
        bundle_prefix,
        host_simulator_arch(),
    );

    let build_deadline = build_timeout.map(|d| Instant::now() + d);
    let first_attempt = run_xcodebuild_build(&plan, build_timeout);
    let build_res = match first_attempt {
        Err(XcodeBuildFailure::Failed(detail))
            if !simulator && is_stale_provisioning_profile_error(&detail) =>
        {
            let retry_timeout =
                build_deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
            if matches!(retry_timeout, Some(Duration::ZERO)) {
                Err(XcodeBuildFailure::TimedOut {
                    timeout: build_timeout.unwrap_or_default(),
                    detail,
                })
            } else {
                remove_managed_derived_data(&derived_root, &derived_data)?;
                ensure_private_dir(&derived_data, "wda derivedData directory")?;
                run_xcodebuild_build(&plan, retry_timeout)
            }
        }
        other => other,
    };

    match build_res {
        Ok(()) => {}
        Err(XcodeBuildFailure::TimedOut { timeout, detail }) => {
            let secs = timeout.as_secs().max(1);
            let mut msg = format!("xcodebuild build-for-testing timed out after {secs}s");
            if !detail.is_empty() {
                let _ = write!(msg, ":\n{detail}");
            }
            return Err(
                CliError::runtime("wda_timeout", msg).with_hint(format!(
                    "Rerun `phone wda setup` with a higher --timeout-s value (up to {MAX_WDA_TIMEOUT_S})."
                )),
            );
        }
        Err(XcodeBuildFailure::Failed(detail)) => {
            let mut err = CliError::runtime(
                "wda_build_failed",
                format!("xcodebuild build-for-testing failed:\n{detail}"),
            );
            if let Some(hint) = wda_launch_failure_hint(&detail, simulator) {
                err = err.with_hint(hint);
            }
            return Err(err);
        }
    }

    let stamp_encoded = serde_json::to_string_pretty(&expected_stamp).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to encode build stamp: {err}"),
        )
    })?;
    write_private_file_atomic(
        &derived_data.join(BUILD_STAMP_FILE),
        format!("{stamp_encoded}\n").as_bytes(),
        "wda build stamp",
    )?;

    Ok(PreparedBuild {
        xcode_version,
        wda_source,
        derived_data,
        target_udid,
        team,
        runner_bundle_id,
        reused_cache: false,
    })
}

fn preflight_xcode() -> Result<String, CliError> {
    let select_out = Command::new("xcode-select")
        .arg("-p")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "xcode_missing",
                format!(
                    "failed to run `xcode-select -p`: {err}; install full Xcode from the App Store"
                ),
            )
        })?;
    if !select_out.status.success() {
        return Err(CliError::runtime(
            "xcode_missing",
            "Xcode developer directory is not configured; install full Xcode from the App Store and run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`",
        ));
    }
    let dev_dir = String::from_utf8_lossy(&select_out.stdout);
    let _ = classify_xcode_developer_dir(&dev_dir)?;

    let ver_out = Command::new("xcodebuild")
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "xcode_unavailable",
                format!("failed to run `xcodebuild -version`: {err}; install full Xcode from the App Store"),
            )
        })?;
    verify_xcodebuild_version_output(
        &String::from_utf8_lossy(&ver_out.stdout),
        &String::from_utf8_lossy(&ver_out.stderr),
        ver_out.status.success(),
    )
}

fn resolve_simulator_target(
    explicit_device: Option<&str>,
    require_booted: bool,
) -> Result<Option<String>, CliError> {
    let booted = list_booted_simulators();
    let registry = load_default_device_registry_best_effort();
    if let Some(want) = explicit_device {
        let resolvable: Vec<ResolvableDevice> = booted
            .iter()
            .map(|s| ResolvableDevice {
                id: s.udid.clone(),
                name: Some(s.name.clone()),
                model: None,
                is_ios: true,
            })
            .collect();
        match resolve_device_query(want, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) => return Ok(Some(id)),
            DeviceLookup::MatchedStoredAlias { alias, id } => {
                if !require_booted {
                    return Ok(Some(id));
                }
                return Err(CliError::runtime(
                    "simulator_not_booted",
                    format!(
                        "iOS Simulator \"{alias}\" ({id}) is not booted; boot it in Simulator.app or run `xcrun simctl boot {id}`"
                    ),
                ));
            }
            DeviceLookup::NotFound => {
                if !require_booted {
                    return Ok(Some(want.to_string()));
                }
                return Err(CliError::runtime(
                    "simulator_not_booted",
                    format!(
                        "iOS Simulator \"{want}\" is not booted; boot it in Simulator.app or run `xcrun simctl boot <udid>`"
                    ),
                ));
            }
        }
    }

    match booted.len() {
        0 => {
            if require_booted {
                Err(CliError::runtime(
                    "no_simulator",
                    "no booted iOS Simulator found; open Simulator.app or run `xcrun simctl boot <udid>`",
                ))
            } else {
                Ok(None)
            }
        }
        1 => Ok(Some(booted[0].udid.clone())),
        n => {
            if !require_booted {
                return Ok(None);
            }
            let choices: Vec<String> = booted
                .iter()
                .map(|s| {
                    if let Some(alias) = registry.alias_for(&s.udid) {
                        format!("{alias} [{}] ({})", s.name, s.udid)
                    } else {
                        format!("{} ({})", s.name, s.udid)
                    }
                })
                .collect();
            Err(CliError::bad_request(
                "device_required",
                format!(
                    "{n} booted iOS Simulators found ({}); pass --device <id-or-name>",
                    choices.join(", ")
                ),
            ))
        }
    }
}

fn format_physical_device_choice(
    d: &lusor_ios_native::DeviceSummary,
    registry: &crate::device_aliases::DeviceRegistry,
) -> String {
    let alias = registry.alias_for(&d.udid);
    let display = d.name.as_deref().or(d.model.as_deref());
    match (alias, display) {
        (Some(a), Some(name)) => format!("{a} [{name}] ({})", d.udid),
        (Some(a), None) => format!("{a} ({})", d.udid),
        (None, Some(name)) => format!("{name} ({})", d.udid),
        (None, None) => d.udid.clone(),
    }
}

fn resolve_physical_device_target(
    explicit_device: Option<&str>,
    require_device: bool,
) -> Result<Option<String>, CliError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            CliError::runtime(
                "runtime_error",
                format!("failed to initialize async runtime: {err}"),
            )
        })?;
    let summaries = rt
        .block_on(lusor_ios_native::list_device_summaries())
        .map_err(|err| {
            CliError::runtime(
                "usbmuxd_unavailable",
                format!("failed to list iOS devices via usbmuxd: {err}"),
            )
        })?;
    let registry = load_default_device_registry_best_effort();

    if let Some(want) = explicit_device {
        let resolvable: Vec<ResolvableDevice> = summaries
            .iter()
            .map(|d| ResolvableDevice {
                id: d.udid.clone(),
                name: d.name.clone(),
                model: d.model.clone(),
                is_ios: true,
            })
            .collect();
        match resolve_device_query(want, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) => return Ok(Some(id)),
            DeviceLookup::MatchedStoredAlias { alias, id } => {
                if !require_device {
                    return Ok(Some(id));
                }
                return Err(CliError::runtime(
                    "device_not_found",
                    format!(
                        "iOS device \"{alias}\" ({id}) is not connected to this Mac; connect it over cable or Wi-Fi and run `phone devices`"
                    ),
                ));
            }
            DeviceLookup::NotFound => {
                if !require_device {
                    return Ok(Some(want.to_string()));
                }
                return Err(CliError::runtime(
                    "device_not_found",
                    format!(
                        "iOS device \"{want}\" is not connected to this Mac; connect it over cable or Wi-Fi and run `phone devices`"
                    ),
                ));
            }
        }
    }

    match summaries.len() {
        0 => {
            if !require_device {
                return Ok(None);
            }
            let booted_sims = list_booted_simulators();
            if !booted_sims.is_empty() {
                return Err(CliError::runtime(
                    "device_unavailable",
                    format!(
                        "no physical iOS device connected; {} booted iOS Simulator(s) found, pass --simulator to launch WDA on a simulator",
                        booted_sims.len()
                    ),
                ));
            }
            Err(CliError::runtime(
                "device_unavailable",
                "no physical iOS device connected; connect your iPhone to this Mac, or pass --simulator for a booted iOS Simulator",
            ))
        }
        1 => Ok(Some(summaries[0].udid.clone())),
        n => {
            if !require_device {
                return Ok(None);
            }
            let choices: Vec<String> = summaries
                .iter()
                .map(|d| format_physical_device_choice(d, &registry))
                .collect();
            Err(CliError::bad_request(
                "device_required",
                format!(
                    "{n} physical iOS devices connected ({}); pass --device <id-or-name>",
                    choices.join(", ")
                ),
            ))
        }
    }
}

fn resolve_signing_team_macos(explicit_team: Option<&str>) -> Result<SigningTeam, CliError> {
    if let Some(team) = explicit_team {
        return Ok(SigningTeam {
            id: team.to_string(),
            name: None,
            kind: None,
            free: None,
        });
    }
    let accounts = probe_xcode_account_teams();
    let keychain = probe_keychain_identity_teams();
    match choose_signing_team(None, &accounts, &keychain) {
        TeamResolution::One(team) => Ok(team),
        TeamResolution::None => Err(CliError::runtime(
            "signing_team_missing",
            "no Apple development signing team found; sign in with an Apple ID (free or paid) in Xcode > Settings > Accounts, or pass --team <TEAM_ID>. For an unsigned iOS Simulator run, pass --simulator.",
        )),
        TeamResolution::Ambiguous(teams) => {
            let formatted: Vec<String> = teams
                .iter()
                .map(|t| match (&t.name, t.free) {
                    (Some(name), Some(true)) => format!("{} ({name}, free)", t.id),
                    (Some(name), Some(false)) => format!("{} ({name}, paid)", t.id),
                    (Some(name), None) => format!("{} ({name})", t.id),
                    (None, Some(true)) => format!("{} (free)", t.id),
                    (None, Some(false)) => format!("{} (paid)", t.id),
                    (None, None) => t.id.clone(),
                })
                .collect();
            Err(CliError::bad_request(
                "signing_team_ambiguous",
                format!(
                    "multiple Apple development teams found ({}); pass --team <TEAM_ID>",
                    formatted.join(", ")
                ),
            ))
        }
    }
}

fn probe_xcode_account_teams() -> Vec<SigningTeam> {
    let Ok(output) = Command::new("defaults")
        .args(["export", "com.apple.dt.Xcode", "-"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() || output.stdout.is_empty() {
        return Vec::new();
    }

    let mut teams = Vec::new();
    for key in XCODE_TEAM_KEYS {
        if let Some(json_bytes) = run_plutil_stdin(
            &["-extract", key, "json", "-o", "-", "--", "-"],
            &output.stdout,
        ) {
            if let Ok(val) = serde_json::from_slice::<Value>(&json_bytes) {
                for team in parse_xcode_teams_json(&val) {
                    merge_signing_team(&mut teams, team);
                }
            }
        }
    }
    if !teams.is_empty() {
        return teams;
    }

    if let Some(json_bytes) =
        run_plutil_stdin(&["-convert", "json", "-o", "-", "--", "-"], &output.stdout)
    {
        if let Ok(val) = serde_json::from_slice::<Value>(&json_bytes) {
            return parse_xcode_teams_json(&val);
        }
    }

    let xml = String::from_utf8_lossy(&output.stdout);
    parse_xcode_teams_xml(&xml)
}

fn run_plutil_stdin(args: &[&str], stdin_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("plutil")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let payload = stdin_bytes.to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });
    let output = child.wait_with_output().ok()?;
    let _ = writer.join();
    output.status.success().then_some(output.stdout)
}

fn probe_keychain_identity_teams() -> Vec<String> {
    let Ok(ident_out) = Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !ident_out.status.success() {
        return Vec::new();
    }
    let valid = valid_development_hashes(&String::from_utf8_lossy(&ident_out.stdout));
    if valid.is_empty() {
        return Vec::new();
    }
    let Ok(cert_out) = Command::new("security")
        .args(["find-certificate", "-a", "-Z", "-c", "Apple Development:"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !cert_out.status.success() {
        return Vec::new();
    }
    teams_from_certificates(&String::from_utf8_lossy(&cert_out.stdout), &valid)
}

fn resolve_or_fetch_wda_source(
    wda_dir: &Path,
    explicit_source: Option<&str>,
) -> Result<PathBuf, CliError> {
    if let Some(raw) = explicit_source {
        let dir = resolve_path(Path::new(raw));
        return resolve_wda_source_candidate(&dir).ok_or_else(|| {
            CliError::bad_request(
                "wda_source_not_found",
                format!(
                    "--wda-source \"{}\" does not contain WebDriverAgent.xcodeproj",
                    dir.display()
                ),
            )
        });
    }

    if let Ok(env_val) = std::env::var(WDA_ENV_SOURCE) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            let dir = resolve_path(Path::new(trimmed));
            return resolve_wda_source_candidate(&dir).ok_or_else(|| {
                CliError::bad_request(
                    "wda_source_not_found",
                    format!(
                        "{WDA_ENV_SOURCE}=\"{}\" does not contain WebDriverAgent.xcodeproj",
                        dir.display()
                    ),
                )
            });
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        if let Some(found) = find_enclosing_wda_source(&cwd) {
            return Ok(found);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            if let Some(found) = find_enclosing_wda_source(parent) {
                return Ok(found);
            }
        }
    }

    let cached_root = wda_dir.join("source");
    if check_not_symlink(&cached_root, "wda source cache")?.is_some() {
        if let Some(found) = resolve_wda_source_candidate(&cached_root) {
            return Ok(found);
        }
        let _ = fs::remove_dir_all(&cached_root);
    }

    if find_executable_on_path("git").is_none() {
        return Err(CliError::runtime(
            "git_missing",
            "git is required to fetch the WebDriverAgent source automatically; install git or pass --wda-source <dir>",
        ));
    }

    fetch_sparse_wda_source(wda_dir, &cached_root)
}

fn fetch_sparse_wda_source(wda_dir: &Path, cached_root: &Path) -> Result<PathBuf, CliError> {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = wda_dir.join(format!(".source-tmp-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);

    let clone_out = Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--filter=blob:none",
            "--sparse",
            WDA_UPSTREAM_REPO,
        ])
        .arg(&staging)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            let _ = fs::remove_dir_all(&staging);
            CliError::runtime(
                "wda_source_fetch_failed",
                format!("failed to run git clone: {err}"),
            )
        })?;
    if !clone_out.status.success() {
        let _ = fs::remove_dir_all(&staging);
        let detail = tail_lines(&String::from_utf8_lossy(&clone_out.stderr), 20);
        return Err(CliError::runtime(
            "wda_source_fetch_failed",
            format!("git clone of {WDA_UPSTREAM_REPO} failed:\n{detail}"),
        ));
    }

    let sparse_out = Command::new("git")
        .arg("-C")
        .arg(&staging)
        .args([
            "sparse-checkout",
            "set",
            "apps/ios-wda",
            "apps/shared-adb-lib",
            "crates",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            let _ = fs::remove_dir_all(&staging);
            CliError::runtime(
                "wda_source_fetch_failed",
                format!("failed to configure git sparse-checkout: {err}"),
            )
        })?;
    if !sparse_out.status.success() {
        let _ = fs::remove_dir_all(&staging);
        let detail = tail_lines(&String::from_utf8_lossy(&sparse_out.stderr), 20);
        return Err(CliError::runtime(
            "wda_source_fetch_failed",
            format!("git sparse-checkout failed:\n{detail}"),
        ));
    }

    if resolve_wda_source_candidate(&staging).is_none() {
        let _ = fs::remove_dir_all(&staging);
        return Err(CliError::runtime(
            "wda_source_fetch_failed",
            "cloned repository did not contain apps/ios-wda/WebDriverAgent.xcodeproj",
        ));
    }

    if cached_root.exists() {
        let _ = fs::remove_dir_all(cached_root);
    }
    fs::rename(&staging, cached_root).map_err(|err| {
        let _ = fs::remove_dir_all(&staging);
        CliError::runtime(
            "io_error",
            format!("failed to move fetched WDA source into cache: {err}"),
        )
    })?;

    resolve_wda_source_candidate(cached_root).ok_or_else(|| {
        CliError::runtime(
            "wda_source_fetch_failed",
            "cached WDA source is missing WebDriverAgent.xcodeproj",
        )
    })
}

enum XcodeBuildFailure {
    Failed(String),
    TimedOut { timeout: Duration, detail: String },
}

/// Runs `cmd` while draining stdout and stderr concurrently, enforcing an optional `timeout`.
///
/// On timeout, terminates the child process (and its Unix process group) cleanly before joining
/// pipe readers and returning [`TimedCommandError::TimedOut`].
///
/// # Errors
///
/// Returns [`TimedCommandError`] if spawning fails, polling fails, or the timeout expires.
pub fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Option<Duration>,
) -> Result<Output, TimedCommandError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| TimedCommandError::Spawn(err.to_string()))?;

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let status = if let Some(limit) = timeout {
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        terminate_timed_out_child(&mut child);
                        break None;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(BUILD_TIMEOUT_POLL.min(remaining));
                }
                Err(err) => {
                    terminate_timed_out_child(&mut child);
                    let _ = stdout_handle.map(thread::JoinHandle::join);
                    let _ = stderr_handle.map(thread::JoinHandle::join);
                    return Err(TimedCommandError::Wait(err.to_string()));
                }
            }
        }
    } else {
        match child.wait() {
            Ok(status) => Some(status),
            Err(err) => {
                let _ = stdout_handle.map(thread::JoinHandle::join);
                let _ = stderr_handle.map(thread::JoinHandle::join);
                return Err(TimedCommandError::Wait(err.to_string()));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if let Some(status) = status {
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    } else {
        Err(TimedCommandError::TimedOut {
            timeout: timeout.unwrap_or_default(),
            stdout,
            stderr,
        })
    }
}

fn terminate_timed_out_child(child: &mut Child) {
    let pid = child.id();
    send_signal_process_group(pid, "-TERM");
    let grace_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < grace_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    send_signal_process_group(pid, "-KILL");
    let _ = child.kill();
    let _ = child.wait();
}

fn send_signal_process_group(pid: u32, signal_flag: &str) {
    if pid == 0 {
        return;
    }
    let _ = Command::new("kill")
        .args([signal_flag, "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    send_signal(pid, signal_flag);
}

fn run_xcodebuild_build(
    plan: &XcodeBuildPlan,
    timeout: Option<Duration>,
) -> Result<(), XcodeBuildFailure> {
    let mut cmd = Command::new("xcodebuild");
    cmd.args(&plan.args);
    for (k, v) in &plan.envs {
        cmd.env(k, v);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cargo_bin = PathBuf::from(home).join(".cargo").join("bin");
        if cargo_bin.is_dir() {
            let current_path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![cargo_bin];
            paths.extend(std::env::split_paths(&current_path));
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }

    match run_command_output_with_timeout(&mut cmd, timeout) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(XcodeBuildFailure::Failed(format_xcodebuild_failure(
            &output,
        ))),
        Err(TimedCommandError::Spawn(err)) => Err(XcodeBuildFailure::Failed(format!(
            "failed to spawn xcodebuild: {err}"
        ))),
        Err(TimedCommandError::Wait(err)) => Err(XcodeBuildFailure::Failed(format!(
            "failed to wait on xcodebuild: {err}"
        ))),
        Err(TimedCommandError::TimedOut {
            timeout,
            stdout,
            stderr,
        }) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
            Err(XcodeBuildFailure::TimedOut {
                timeout,
                detail: tail_lines(&combined, 40),
            })
        }
    }
}

fn format_xcodebuild_failure(output: &Output) -> String {
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut errors = Vec::new();
    for line in combined.lines() {
        if line.contains("error:") && !errors.contains(&line) && errors.len() < 15 {
            errors.push(line);
        }
    }
    let tail = tail_lines(&combined, 40);
    if errors.is_empty() {
        format!("exited {}:\n{tail}", output.status)
    } else {
        format!(
            "exited {}:\n{}\n--- tail ---\n{tail}",
            output.status,
            errors.join("\n")
        )
    }
}

fn compute_source_stamp(wda_source: &Path) -> String {
    let git_head = Command::new("git")
        .arg("-C")
        .arg(wda_source)
        .args(["rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|sha| !sha.is_empty())
        .unwrap_or_else(|| "nogit".to_string());
    let pbx = wda_source
        .join("WebDriverAgent.xcodeproj")
        .join("project.pbxproj");
    let script = wda_source.join("Scripts").join("build-ios-runner-lib.sh");
    format!(
        "git:{git_head}:pbx:{}:script:{}",
        file_mtime_len(&pbx),
        file_mtime_len(&script)
    )
}

fn file_mtime_len(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            format!("{mtime}-{}", meta.len())
        }
        Err(_) => "missing".to_string(),
    }
}

/// Validates that `derived_data` sits directly inside `derived_root` and contains no
/// symbolic links at the directory or its build stamp / products paths.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] with code `unsafe_path` on symlink or path-boundary violations.
pub fn validate_managed_derived_data_dir(
    derived_root: &Path,
    derived_data: &Path,
) -> Result<(), CliError> {
    let resolved_root = resolve_path(derived_root);
    let resolved_data = resolve_path(derived_data);
    if resolved_data.parent() != Some(resolved_root.as_path()) {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing derivedData outside managed root: {}",
                resolved_data.display()
            ),
        ));
    }
    check_no_symlink_components(&resolved_data, "wda derivedData directory")?;
    if let Some(meta) = check_not_symlink(&resolved_data, "wda derivedData directory")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "wda derivedData path is not a directory: {}",
                    resolved_data.display()
                ),
            ));
        }
        let stamp_path = resolved_data.join(BUILD_STAMP_FILE);
        if let Some(stamp_meta) = check_not_symlink(&stamp_path, "wda build stamp")? {
            if !stamp_meta.is_file() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "wda build stamp is not a regular file: {}",
                        stamp_path.display()
                    ),
                ));
            }
        }
        let build_dir = resolved_data.join("Build");
        let _ = check_not_symlink(&build_dir, "wda derivedData Build directory")?;
        let products_dir = build_dir.join("Products");
        let _ = check_not_symlink(&products_dir, "wda derivedData Products directory")?;
    }
    Ok(())
}

pub(crate) fn check_derived_data_cache(
    derived_root: &Path,
    derived_data: &Path,
    expected: &WdaBuildStamp,
) -> Result<bool, CliError> {
    validate_managed_derived_data_dir(derived_root, derived_data)?;
    Ok(is_build_cache_valid(derived_data, expected))
}

fn is_build_cache_valid(derived_data: &Path, expected: &WdaBuildStamp) -> bool {
    let stamp_path = derived_data.join(BUILD_STAMP_FILE);
    let Ok(raw) = fs::read_to_string(stamp_path) else {
        return false;
    };
    let Ok(existing) = serde_json::from_str::<WdaBuildStamp>(&raw) else {
        return false;
    };
    if existing != *expected {
        return false;
    }
    let products = derived_data.join("Build").join("Products");
    has_built_wda_products(&products)
}

fn has_built_wda_products(products: &Path) -> bool {
    let Ok(entries) = fs::read_dir(products) else {
        return false;
    };
    let mut found_xctestrun = false;
    let mut found_runner_app = false;
    let expected_app = format!("{WDA_SCHEME_NAME}-Runner.app");
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".xctestrun") && path.is_file() {
            found_xctestrun = true;
        } else if path.is_dir() && path.join(&expected_app).is_dir() {
            found_runner_app = true;
        }
    }
    found_xctestrun && found_runner_app
}

fn remove_managed_derived_data(derived_root: &Path, target: &Path) -> Result<(), CliError> {
    if target.parent() != Some(derived_root) {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing to remove derivedData outside managed root: {}",
                target.display()
            ),
        ));
    }
    check_not_symlink(target, "wda derivedData directory")?;
    if target.exists() {
        fs::remove_dir_all(target).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to clear derivedData {}: {err}", target.display()),
            )
        })?;
    }
    Ok(())
}

fn spawn_background_supervisor(
    udid: &str,
    spec: &WdaServeSpec,
    log_path: &Path,
) -> Result<Child, CliError> {
    let exe = std::env::current_exe().map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to resolve current executable path: {err}"),
        )
    })?;
    let log_out = open_private_log_file(log_path)?;
    let log_err = log_out.try_clone().map_err(|err| {
        CliError::runtime("io_error", format!("failed to clone log handle: {err}"))
    })?;

    let mut cmd = Command::new(exe);
    cmd.args(["wda", "__serve", "--device", udid])
        .args(["--port", &spec.port.to_string()])
        .args(["--remote-port", &spec.remote_port.to_string()])
        .args(["--bundle-prefix", &spec.bundle_prefix])
        .args(["--wda-source", &spec.wda_source])
        .args(["--derived-data", &spec.derived_data])
        .args(["--instance-id", &spec.instance_id])
        .args(["--timeout-s", &spec.timeout_s.to_string()]);
    if spec.simulator {
        cmd.arg("--simulator");
    }
    if let Some(team) = &spec.team {
        cmd.args(["--team", team]);
    }
    if let Some(lp) = &spec.log_path {
        cmd.args(["--log-path", lp]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn().map_err(|err| {
        CliError::runtime(
            "wda_start_failed",
            format!("failed to spawn background WDA supervisor: {err}"),
        )
    })
}

fn ensure_loopback_port_free(port: u16) -> Result<(), CliError> {
    match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(err) => Err(CliError::runtime(
            "port_in_use",
            format!(
                "127.0.0.1:{port} is already in use ({err}); run `phone wda stop --port {port}` or pass another --port"
            ),
        )),
    }
}

fn normalize_process_start_time(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn process_start_time_matches(live_started_at: Option<&str>, expected: &str) -> bool {
    let want = normalize_process_start_time(expected);
    !want.is_empty()
        && live_started_at.is_some_and(|actual| normalize_process_start_time(actual) == want)
}

/// Parses one line of `LC_ALL=C TZ=UTC ps -p <pid> -o lstart= -o command=` output.
#[must_use]
pub fn parse_ps_lstart_and_command(line: &str) -> Option<ProcessIdentity> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(5);
    let mut rest = trimmed;
    for _ in 0..5 {
        let idx = rest.find(char::is_whitespace)?;
        parts.push(&rest[..idx]);
        rest = rest[idx..].trim_start();
    }
    if rest.is_empty() {
        return None;
    }
    let looks_like_lstart = parts[3].contains(':')
        && parts[4].len() == 4
        && parts[4].bytes().all(|b| b.is_ascii_digit());
    if !looks_like_lstart {
        return None;
    }
    Some(ProcessIdentity {
        command: rest.to_string(),
        started_at: Some(parts.join(" ")),
    })
}

fn process_start_time(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let normalized = normalize_process_start_time(&String::from_utf8_lossy(&output.stdout));
    (!normalized.is_empty()).then_some(normalized)
}

fn process_command_line(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 {
        return None;
    }
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-p", &pid.to_string(), "-o", "lstart=", "-o", "command="])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().find(|l| !l.trim().is_empty())?;
    if let Some(parsed) = parse_ps_lstart_and_command(first_line) {
        return Some(parsed);
    }
    let command = process_command_line(pid)?;
    let started_at = process_start_time(pid);
    Some(ProcessIdentity {
        command,
        started_at,
    })
}

fn process_simulator_udid_env(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if pid == 0 {
            return None;
        }
        let output = Command::new("ps")
            .args(["eww", "-p", &pid.to_string(), "-o", "command="])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        extract_simulator_udid_from_env_line(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

fn probe_listening_pids_on_port(port: u16) -> Option<Vec<PortListener>> {
    let port_spec = format!("-iTCP:{port}");
    let args = ["-nP", port_spec.as_str(), "-sTCP:LISTEN", "-F", "p"];
    let output = Command::new("lsof")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .or_else(|_| {
            Command::new("/usr/sbin/lsof")
                .args(args)
                .stdin(Stdio::null())
                .output()
        })
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        if stdout.trim().is_empty() && output.stderr.is_empty() {
            return Some(Vec::new());
        }
        return None;
    }

    let mut pids = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                if pid > 0 && !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
    }

    let mut listeners = Vec::with_capacity(pids.len());
    for pid in pids {
        let command = process_command_line(pid).unwrap_or_default();
        let simulator_udid = extract_simulator_udid_from_command(&command)
            .or_else(|| process_simulator_udid_env(pid));
        listeners.push(PortListener {
            pid,
            command,
            simulator_udid,
        });
    }
    Some(listeners)
}

fn stop_spawned_supervisor(wda_dir: &Path, port: u16, instance_id: &str, child: &mut Child) {
    let stop_path = wda_stop_path(wda_dir, port);
    let _ = write_private_file_atomic(
        &stop_path,
        format!("{instance_id}\n").as_bytes(),
        "wda stop marker",
    );
    let grace_deadline = Instant::now() + TERM_WAIT;
    while Instant::now() < grace_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if let Ok(Some(state)) = load_wda_state(wda_dir, port) {
        if state.instance_id == instance_id {
            let _ = stop_managed_state(wda_dir, &state, Duration::from_secs(3));
        }
    }
    if matches!(child.try_wait(), Ok(None)) {
        send_signal_process_group(child.id(), "-TERM");
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < kill_deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    if matches!(child.try_wait(), Ok(None)) {
        send_signal_process_group(child.id(), "-KILL");
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = remove_regular_file_if_exists(&stop_path, "wda stop marker");
    let _ = remove_wda_state(wda_dir, port, Some(instance_id));
}

fn is_supervisor_alive(state: &ManagedWdaState) -> bool {
    process_identity(state.supervisor_pid).is_some_and(|ident| {
        is_verified_supervisor_identity(&ident.command, ident.started_at.as_deref(), state)
    })
}

fn is_xcodebuild_alive(state: &ManagedWdaState) -> bool {
    state.xcodebuild_pid.is_some_and(|pid| {
        process_identity(pid).is_some_and(|ident| {
            is_verified_xcodebuild_identity(&ident.command, ident.started_at.as_deref(), state)
        })
    })
}

fn send_signal(pid: u32, signal_flag: &str) {
    let _ = Command::new("kill")
        .args([signal_flag, &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn terminate_child_gracefully(child: &mut Child, state: &ManagedWdaState) {
    let pid = child.id();
    if state.xcodebuild_pid == Some(pid) && is_xcodebuild_alive(state) {
        send_signal(pid, "-TERM");
        let deadline = Instant::now() + TERM_WAIT;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_managed_state(
    wda_dir: &Path,
    state: &ManagedWdaState,
    grace: Duration,
) -> Result<bool, CliError> {
    let stop_path = wda_stop_path(wda_dir, state.port);
    let supervisor_was_alive = is_supervisor_alive(state);
    let mut was_running = supervisor_was_alive;

    if supervisor_was_alive {
        let _ = write_private_file_atomic(
            &stop_path,
            format!("{}\n", state.instance_id).as_bytes(),
            "wda stop marker",
        );
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline && is_supervisor_alive(state) {
            thread::sleep(Duration::from_millis(150));
        }
        if is_supervisor_alive(state) {
            send_signal(state.supervisor_pid, "-TERM");
            if let Some(xb_pid) = state.xcodebuild_pid {
                if is_xcodebuild_alive(state) {
                    send_signal(xb_pid, "-TERM");
                }
            }
            let term_deadline = Instant::now() + TERM_WAIT;
            while Instant::now() < term_deadline
                && (is_supervisor_alive(state) || is_xcodebuild_alive(state))
            {
                thread::sleep(Duration::from_millis(150));
            }
            if is_supervisor_alive(state) {
                send_signal(state.supervisor_pid, "-KILL");
            }
            if let Some(xb_pid) = state.xcodebuild_pid {
                if is_xcodebuild_alive(state) {
                    send_signal(xb_pid, "-KILL");
                }
            }
        }
    } else if let Some(xb_pid) = state.xcodebuild_pid {
        if is_xcodebuild_alive(state) {
            was_running = true;
            send_signal(xb_pid, "-TERM");
            let term_deadline = Instant::now() + TERM_WAIT;
            while Instant::now() < term_deadline && is_xcodebuild_alive(state) {
                thread::sleep(Duration::from_millis(150));
            }
            if is_xcodebuild_alive(state) {
                send_signal(xb_pid, "-KILL");
            }
        }
    }

    let _ = remove_regular_file_if_exists(&stop_path, "wda stop marker");
    remove_wda_state(wda_dir, state.port, Some(&state.instance_id))?;
    Ok(was_running)
}

fn cleanup_stale_state(wda_dir: &Path, state: &ManagedWdaState) {
    let _ = stop_managed_state(wda_dir, state, Duration::from_secs(2));
}

fn stop_marker_matches(stop_path: &Path, instance_id: &str) -> bool {
    let Ok(Some(meta)) = check_not_symlink(stop_path, "wda stop marker") else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    fs::read_to_string(stop_path).is_ok_and(|raw| raw.trim() == instance_id)
}

fn wda_launch_failure_hint(detail: &str, simulator: bool) -> Option<String> {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("verify the developer app certificate")
        || lower.contains("untrusted")
        || lower.contains("code signature has not been explicitly trusted")
    {
        return Some(
            "On the iPhone, open Settings > General > VPN & Device Management, trust your Developer App certificate, and rerun `phone wda start`."
                .to_string(),
        );
    }
    if lower.contains("passcode") || lower.contains("device is locked") {
        return Some("Unlock your iPhone and rerun `phone wda start`.".to_string());
    }
    if lower.contains("developer mode") {
        return Some(
            "Enable Settings > Privacy & Security > Developer Mode on your iPhone, restart it, and rerun `phone wda start`."
                .to_string(),
        );
    }
    if !simulator
        && (lower.contains("requires a development team")
            || lower.contains("no accounts with app store connect")
            || lower.contains("no signing certificate"))
    {
        return Some(
            "Open Xcode > Settings > Accounts, sign in with an Apple ID (free or paid), or pass --team <TEAM_ID>."
                .to_string(),
        );
    }
    None
}

fn host_simulator_arch() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        "arm64"
    }
}

fn generate_instance_id() -> String {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("wda-{}-{seq}-{nanos:x}", std::process::id())
}

fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn read_log_tail(path: &Path, lines: usize) -> String {
    match fs::read_to_string(path) {
        Ok(content) => tail_lines(&content, lines),
        Err(_) => String::new(),
    }
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(max_lines);
    all[start..].join("\n")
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

fn check_no_symlink_components(path: &Path, label: &str) -> Result<(), CliError> {
    let mut cur = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => cur.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => cur.push(".."),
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

fn ensure_private_dir(dir: &Path, label: &str) -> Result<(), CliError> {
    let resolved = resolve_path(dir);
    check_no_symlink_components(&resolved, label)?;
    let mut ancestors = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        ancestors.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    if let Some(meta) = check_not_symlink(&cur, label)? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("{label} ancestor is not a directory: {}", cur.display()),
            ));
        }
    }
    for to_create in ancestors.into_iter().rev() {
        check_not_symlink(&to_create, label)?;
        if let Err(err) = fs::create_dir(&to_create) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", to_create.display()),
                ));
            }
        }
        set_private_dir_mode(&to_create).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", to_create.display()),
            )
        })?;
    }
    if let Some(meta) = check_not_symlink(&resolved, label)? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("{label} is not a directory: {}", resolved.display()),
            ));
        }
        set_private_dir_mode(&resolved).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", resolved.display()),
            )
        })?;
    }
    Ok(())
}

fn open_private_log_file(path: &Path) -> Result<File, CliError> {
    let resolved = resolve_path(path);
    if let Some(parent) = resolved.parent() {
        ensure_private_dir(parent, "wda logs directory")?;
    }
    if let Some(meta) = check_not_symlink(&resolved, "wda log file")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("wda log path is not a regular file: {}", resolved.display()),
            ));
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&resolved).map_err(|err| {
        CliError::runtime("io_error", format!("failed to open wda log file: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&resolved, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn write_private_file_atomic(path: &Path, bytes: &[u8], label: &str) -> Result<(), CliError> {
    let resolved = resolve_path(path);
    let Some(parent) = resolved.parent() else {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("{label} has no parent directory: {}", resolved.display()),
        ));
    };
    ensure_private_dir(parent, label)?;
    if let Some(meta) = check_not_symlink(&resolved, label)? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("{label} is not a regular file: {}", resolved.display()),
            ));
        }
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fname = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wda");
    let tmp_path = parent.join(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path).map_err(|err| {
        CliError::runtime("io_error", format!("failed to create temp {label}: {err}"))
    })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to write temp {label}: {err}"),
        ));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, &resolved) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::runtime(
            "io_error",
            format!("failed to replace {label}: {err}"),
        ));
    }
    Ok(())
}

fn remove_regular_file_if_exists(path: &Path, label: &str) -> Result<(), CliError> {
    let Some(meta) = check_not_symlink(path, label)? else {
        return Ok(());
    };
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("{label} is not a regular file: {}", path.display()),
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!("failed to remove {label}: {err}"),
        )),
    }
}
