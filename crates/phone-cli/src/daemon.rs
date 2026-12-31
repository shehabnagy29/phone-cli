//! Persistent warm local daemon (`phone daemon start|stop|status`) for fast repeat CLI calls.
//!
//! Listens on an owner-only (`0o700` dir / `0o600` socket) Unix domain socket on Unix
//! (defaulting to `$XDG_RUNTIME_DIR/phone-cli/daemon.sock` or `~/.phone-cli/daemon.sock`,
//! overrideable via `--daemon-sock` / `PHONE_CLI_DAEMON_SOCK`) and falls back to loopback
//! TCP (`127.0.0.1:<ephemeral>`) with a per-start 256-bit random bearer token on Windows.
//!
//! Lifecycle safety:
//! - Holds an exclusive OS `File::try_lock()` on a sibling `.lock` file (never unlinked).
//! - Probes any pre-existing socket before unlinking so an active daemon's socket is never stolen.
//! - Bounds incoming request lines (`256 KiB`), enforces per-client read/write timeouts, caps
//!   concurrent clients, and auto-shuts down after `--idle-secs` (default `300`) of inactivity.
//! - Refuses untrusted per-call binary path overrides (`x86simBin`, `adbBin`, `androidDex`, ...)
//!   and enforces per-device TTL leases (`phone lease`) before touching any warm device handle.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[cfg(not(unix))]
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};

use lusor_drivers::interact::{
    Frame, InteractBackend, InteractEngine, Point, RawScreen, Selector, SnapshotScreen, Target,
};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::Platform;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::{
    active_screen_size, attach_snapshot_screenshot, execute_engine_long_tap, execute_engine_open,
    execute_engine_press, finalize_screenshot_output, format_snapshot_output, map_interact_error,
    open_warm_local_target, resolve_warm_local_identity,
};
use crate::cli::{
    Command as CliCommand, DaemonAction, Direction, GlobalOptions, LongTapSpec, OutputFormat,
    SnapshotReadMode, SnapshotScreenshotSpec, SwipeSpec, TapSpec, TargetPlatform, TypeSpec,
};
use crate::lease::{enforce_default_device_lease, precheck_explicit_device_lease};
use crate::live::{
    format_open_action_label, record_live_action_event_best_effort, LiveActionEvent,
};
use crate::output::{decode_base64, encode_base64, CliError, CommandOutput, EXIT_OK, EXIT_RUNTIME};
use crate::session::{
    default_session_key, default_sessions_dir, load_session_optional, save_session,
    PersistedSession, SessionLockGuard,
};
use crate::vision::{
    attach_hybrid_vision_metadata, attach_som_overlay, default_vision_cache_dir,
    render_som_overlay, run_local_hybrid_vision, snapshot_has_vision_elements, HybridVisionSummary,
};

#[cfg(not(unix))]
use crate::live::{constant_time_eq, generate_csrf_token};

/// Environment variable opting in (`1`/`true`/`on`) or opting out (`0`/`false`/`off`) of daemon routing.
pub const DAEMON_ENV: &str = "PHONE_CLI_DAEMON";
/// Environment variable overriding the Unix socket path (or Windows TCP state file path).
pub const DAEMON_SOCK_ENV: &str = "PHONE_CLI_DAEMON_SOCK";
/// Default idle auto-shutdown timeout in seconds (`300`).
pub const DEFAULT_DAEMON_IDLE_SECS: u64 = 300;
/// Maximum allowed `--idle-secs` value (`86_400`, 24 hours; `0` disables idle shutdown).
pub const MAX_DAEMON_IDLE_SECS: u64 = 86_400;
/// Maximum accepted single NDJSON request line in bytes (`256 KiB`).
pub const MAX_DAEMON_REQUEST_BYTES: usize = 256 * 1024;
/// Maximum accepted single NDJSON reply line in bytes (`32 MiB`, covers PNG screenshots).
pub const MAX_DAEMON_REPLY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum Unix socket path length accepted cleanly across macOS and Linux (`100` bytes).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

const MAX_CONCURRENT_CLIENTS: usize = 16;
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_RPC_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(4);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

const FORBIDDEN_BINARY_OVERRIDE_KEYS: &[&str] = &[
    "x86simBin",
    "x86sim_bin",
    "adbBin",
    "adb_bin",
    "androidDex",
    "android_dex",
    "wdaSource",
    "wda_source",
    "binaryPath",
    "binary_path",
    "binPath",
    "bin_path",
];

/// Device backend held warm inside a daemon session actor thread.
pub(crate) trait WarmDeviceBackend: InteractBackend {
    /// Short driver name (`"android-dex"`, `"adb"`, `"native"`, `"wda"`, `"vphone"`, `"x86sim"`).
    fn driver_name(&self) -> &'static str;

    /// Captures a PNG screenshot from the warm device handle.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] on capture failure.
    fn screenshot(&mut self) -> Result<Vec<u8>, CliError>;

    /// Returns `true` when the resident Android Helper DEX bridge is warm on this device.
    fn android_dex_warm(&mut self) -> bool {
        false
    }

    /// Optional native desktop scroll-wheel dispatch (returns `None` on touch mobile backends).
    fn scroll_wheel(
        &mut self,
        _direction: Direction,
        _amount: f64,
        _screen: ScreenSize,
    ) -> Option<Result<(), String>> {
        None
    }
}

/// Newtype adapter implementing [`InteractBackend`] over `Box<dyn WarmDeviceBackend>` with
/// optional zero-key local hybrid vision fusion.
pub(crate) struct BoxedWarmBackend {
    inner: Box<dyn WarmDeviceBackend>,
    hybrid_vision: bool,
    vision_cache_dir: PathBuf,
    last_screenshot_png: Option<Vec<u8>>,
    last_hybrid_summary: Option<HybridVisionSummary>,
}

impl BoxedWarmBackend {
    pub(crate) fn new<B: WarmDeviceBackend + 'static>(backend: B) -> Self {
        Self {
            inner: Box::new(backend),
            hybrid_vision: false,
            vision_cache_dir: default_vision_cache_dir(),
            last_screenshot_png: None,
            last_hybrid_summary: None,
        }
    }

    fn set_hybrid_vision(&mut self, enabled: bool) {
        self.hybrid_vision = enabled;
        self.last_screenshot_png = None;
        self.last_hybrid_summary = None;
    }

    fn take_last_screenshot_png(&mut self) -> Option<Vec<u8>> {
        self.last_screenshot_png.take()
    }

    fn take_last_hybrid_summary(&mut self) -> Option<HybridVisionSummary> {
        self.last_hybrid_summary.take()
    }

    fn driver_name(&self) -> &'static str {
        self.inner.driver_name()
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        self.inner.screenshot()
    }

    fn android_dex_warm(&mut self) -> bool {
        self.inner.android_dex_warm()
    }

    fn scroll_wheel(
        &mut self,
        direction: Direction,
        amount: f64,
        screen: ScreenSize,
    ) -> Option<Result<(), String>> {
        self.inner.scroll_wheel(direction, amount, screen)
    }
}

impl InteractBackend for BoxedWarmBackend {
    fn platform(&self) -> Platform {
        self.inner.platform()
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        self.last_screenshot_png = None;
        self.last_hybrid_summary = None;
        if !self.hybrid_vision {
            return self.inner.read_screen();
        }
        let ax = self.inner.read_screen()?;
        let png = self.inner.screenshot().map_err(|e| e.message)?;
        let hybrid =
            run_local_hybrid_vision(ax, &png, &self.vision_cache_dir).map_err(|e| e.message)?;
        self.last_hybrid_summary = Some(hybrid.summary());
        self.last_screenshot_png = Some(png);
        Ok(hybrid.fusion.screen)
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        self.inner.current_screen_size()
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.inner.tap(point)
    }

    fn tap_with_hold(&mut self, point: Point, hold_ms: u32) -> Result<bool, String> {
        self.inner.tap_with_hold(point, hold_ms)
    }

    fn tap_humanized(
        &mut self,
        point: Point,
        frame: Option<Frame>,
        screen: Option<ScreenSize>,
    ) -> Result<lusor_drivers::humanize::HumanizedTapOutcome, String> {
        self.inner.tap_humanized(point, frame, screen)
    }

    fn check_untargeted_type(&mut self) -> Result<(), String> {
        self.inner.check_untargeted_type()
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.inner.type_text(text, clear)
    }

    fn type_text_humanized(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.inner.type_text_humanized(text, clear)
    }

    fn set_value(&mut self, frame: Frame, value: &str) -> Result<(), String> {
        self.inner.set_value(frame, value)
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.inner.swipe(start, end, duration_ms)
    }

    fn swipe_waypoints(
        &mut self,
        waypoints: &[lusor_drivers::humanize::SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        self.inner.swipe_waypoints(waypoints, fallback_duration_ms)
    }

    fn swipe_humanized(
        &mut self,
        start: Point,
        end: Point,
        duration_ms: u32,
        screen: Option<ScreenSize>,
    ) -> Result<lusor_drivers::humanize::HumanizedSwipeOutcome, String> {
        self.inner.swipe_humanized(start, end, duration_ms, screen)
    }

    fn swipe_catch(
        &mut self,
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
        screen: Option<ScreenSize>,
        humanize: bool,
    ) -> Result<lusor_drivers::humanize::SwipeCatchOutcome, String> {
        self.inner.swipe_catch(start, end, opts, screen, humanize)
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        self.inner.key(key, key_code)
    }

    fn back(&mut self) -> Result<(), String> {
        self.inner.back()
    }

    fn home(&mut self) -> Result<(), String> {
        self.inner.home()
    }

    fn recent(&mut self) -> Result<(), String> {
        self.inner.recent()
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        self.inner.open_app(app, activity)
    }
}

/// Resolved warm target returned by a [`WarmTargetOpener`].
pub(crate) struct OpenedWarmTarget {
    /// Canonical device identifier.
    pub device_id: String,
    /// Target platform (`android`, `ios`, or `macos`).
    pub platform: TargetPlatform,
    /// Resolved transport endpoint identity (for example `wda=http://127.0.0.1:8100`).
    pub endpoint_key: Option<String>,
    /// Warm device backend owned by the daemon session actor thread.
    pub backend: BoxedWarmBackend,
}

/// Factory function opening a warm device handle inside a session actor thread (injectable in tests).
pub(crate) type WarmTargetOpener =
    Arc<dyn Fn(&GlobalOptions) -> Result<OpenedWarmTarget, CliError> + Send + Sync>;

/// Live target identity resolver used before reusing a cached warm actor.
pub(crate) type WarmTargetResolver = Arc<
    dyn Fn(&GlobalOptions) -> Result<(TargetPlatform, String, Option<String>), CliError>
        + Send
        + Sync,
>;

/// Parses `PHONE_CLI_DAEMON`: `Some(true)` for opt-in, `Some(false)` for explicit disable, `None` when unset.
#[must_use]
pub fn daemon_env_opt_in() -> Option<bool> {
    let raw = std::env::var(DAEMON_ENV).ok()?;
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Resolves the daemon Unix socket path (or Windows loopback TCP descriptor file path).
///
/// Precedence:
/// 1. Explicit `--daemon-sock <path>`.
/// 2. `PHONE_CLI_DAEMON_SOCK` environment variable.
/// 3. `$XDG_RUNTIME_DIR/phone-cli/daemon.sock` (Unix when `XDG_RUNTIME_DIR` is a non-symlink dir).
/// 4. `~/.phone-cli/daemon.sock` (or `~/.phone-cli/daemon.tcp.json` on Windows).
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if the path is empty, contains NUL bytes, traverses a symlink,
/// or exceeds Unix `sun_path` length limits.
pub fn resolve_daemon_socket_path(explicit: Option<&str>) -> Result<PathBuf, CliError> {
    let raw = if let Some(p) = explicit {
        Some(p.trim().to_string())
    } else {
        std::env::var(DAEMON_SOCK_ENV)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let path = if let Some(p) = raw {
        if p.is_empty() || p.contains('\0') {
            return Err(CliError::bad_request(
                "bad_request",
                "daemon socket path must be non-empty and contain no NUL bytes",
            ));
        }
        resolve_path(Path::new(&p))
    } else {
        default_daemon_socket_path()
    };

    validate_daemon_socket_path(&path)?;
    Ok(path)
}

fn default_daemon_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let rt = PathBuf::from(runtime_dir);
            if fs::symlink_metadata(&rt).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
                let candidate = rt.join("phone-cli").join("daemon.sock");
                if candidate.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
                    return candidate;
                }
            }
        }
        let home = user_home_dir();
        let candidate = home.join(".phone-cli").join("daemon.sock");
        if candidate.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return candidate;
        }
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in home.to_string_lossy().as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        PathBuf::from(format!("/tmp/phone-cli-{hash:016x}/daemon.sock"))
    }
    #[cfg(not(unix))]
    {
        user_home_dir().join(".phone-cli").join("daemon.tcp.json")
    }
}

fn user_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        )
}

fn resolve_path(raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| raw.to_path_buf(), |cwd| cwd.join(raw))
    }
}

fn validate_daemon_socket_path(path: &Path) -> Result<(), CliError> {
    if path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_none()
        || path.file_name().is_none()
    {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("invalid daemon socket path: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        if path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "daemon socket path exceeds {MAX_UNIX_SOCKET_PATH_BYTES}-byte Unix socket limit: {}",
                    path.display()
                ),
            ));
        }
    }
    check_no_symlink_components(path, "daemon socket")?;
    Ok(())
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
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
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
                    Err(err) if err.kind() == io::ErrorKind::NotFound => break,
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

fn set_private_dir_mode(path: &Path) -> io::Result<()> {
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

#[cfg(unix)]
fn current_effective_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    let out = Command::new("/usr/bin/id").arg("-u").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

fn ensure_private_parent_dir(dir: &Path) -> Result<(), CliError> {
    let resolved = resolve_path(dir);
    check_no_symlink_components(&resolved, "daemon directory")?;
    let mut to_create = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        to_create.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    if let Some(meta) = check_not_symlink(&cur, "daemon ancestor")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "daemon directory ancestor is not a directory: {}",
                    cur.display()
                ),
            ));
        }
    }
    for next_dir in to_create.into_iter().rev() {
        check_not_symlink(&next_dir, "daemon directory")?;
        match fs::create_dir(&next_dir) {
            Ok(()) => {
                set_private_dir_mode(&next_dir).map_err(|err| {
                    CliError::runtime(
                        "io_error",
                        format!("failed to set 0700 on {}: {err}", next_dir.display()),
                    )
                })?;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", next_dir.display()),
                ));
            }
        }
    }
    let Some(meta) = check_not_symlink(&resolved, "daemon directory")? else {
        return Err(CliError::runtime(
            "io_error",
            format!("daemon directory disappeared: {}", resolved.display()),
        ));
    };
    if !meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "daemon parent path is not a directory: {}",
                resolved.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing daemon directory {} with group/other permissions ({:04o}); use an owner-only (0700) directory",
                    resolved.display(),
                    mode & 0o7777
                ),
            ));
        }
        let my_uid = current_effective_uid().ok_or_else(|| {
            CliError::runtime(
                "io_error",
                "unable to determine current user UID to verify daemon directory ownership",
            )
        })?;
        if meta.uid() != my_uid {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing daemon directory {} owned by uid {} (expected {})",
                    resolved.display(),
                    meta.uid(),
                    my_uid
                ),
            ));
        }
    }
    Ok(())
}

fn daemon_lock_path(sock_path: &Path) -> PathBuf {
    let mut name = sock_path
        .file_name()
        .map_or_else(|| std::ffi::OsString::from("daemon"), ToOwned::to_owned);
    name.push(".lock");
    sock_path.with_file_name(name)
}

fn open_verified_lock_file(lock_path: &Path) -> Result<File, CliError> {
    if let Some(meta) = check_not_symlink(lock_path, "daemon lock")? {
        if !meta.is_file() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("daemon lock is not a regular file: {}", lock_path.display()),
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
        CliError::runtime("io_error", format!("failed to open daemon lockfile: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path_meta = fs::symlink_metadata(lock_path).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to verify daemon lockfile: {err}"),
            )
        })?;
        let file_meta = file.metadata().map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to inspect daemon lockfile fd: {err}"),
            )
        })?;
        if path_meta.file_type().is_symlink()
            || !file_meta.is_file()
            || path_meta.dev() != file_meta.dev()
            || path_meta.ino() != file_meta.ino()
        {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "daemon lockfile target changed during open: {}",
                    lock_path.display()
                ),
            ));
        }
    }
    Ok(file)
}

/// Exclusive OS lockfile guard for a running daemon instance (lockfile is never unlinked).
struct DaemonLockGuard {
    // INVARIANT: holding the open descriptor retains the OS advisory lock; never unlink `.lock`.
    _file: File,
}

impl DaemonLockGuard {
    fn try_acquire(sock_path: &Path) -> Result<Option<Self>, CliError> {
        let parent = sock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "daemon socket has no parent directory: {}",
                        sock_path.display()
                    ),
                )
            })?;
        ensure_private_parent_dir(parent)?;
        let lock_path = daemon_lock_path(sock_path);
        let mut file = open_verified_lock_file(&lock_path)?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file
                    .set_len(0)
                    .and_then(|()| file.seek(SeekFrom::Start(0)))
                    .and_then(|_| writeln!(file, "{}", std::process::id()))
                    .and_then(|()| file.flush());
                Ok(Some(Self { _file: file }))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(CliError::runtime(
                "io_error",
                format!("failed to acquire daemon lock: {err}"),
            )),
        }
    }
}

/// Summary of one warm per-device session held in the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionSummary {
    /// Session key (`android-...`, `ios-...`, or custom `--session`).
    pub session_key: String,
    /// Canonical device ID (serial, UDID, WDA URL, vphone ID, or x86sim ID).
    pub device: String,
    /// Platform (`"android"` or `"ios"`).
    pub platform: String,
    /// Active local driver (`"android-dex"`, `"adb"`, `"native"`, `"wda"`, `"vphone"`, `"x86sim"`).
    pub driver: String,
    /// Current cached monotonic snapshot sequence number.
    pub seq: u64,
    /// Whether an active snapshot screen is cached in memory.
    pub has_cached_snapshot: bool,
    /// Number of elements in the cached snapshot, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_element_count: Option<usize>,
    /// Whether the resident Android Helper DEX channel is currently warm.
    pub android_dex_warm: bool,
    /// Milliseconds elapsed since this session last served a request.
    pub last_used_ms_ago: u64,
}

/// Rich structured status returned by `phone daemon status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusPayload {
    /// Whether a daemon is currently running and responsive on `socket`.
    pub running: bool,
    /// Daemon process ID when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Socket path (Unix) or loopback descriptor path (Windows).
    pub socket: String,
    /// Transport (`"unix"` or `"tcp"`).
    pub transport: String,
    /// Daemon uptime in milliseconds (`0` when stopped).
    pub uptime_ms: u64,
    /// Configured idle shutdown timeout in seconds (`0` = disabled).
    pub idle_secs: u64,
    /// Total requests handled by this daemon instance.
    pub requests_served: u64,
    /// Active warm per-device sessions and cached screen sequence numbers.
    pub active_sessions: Vec<DaemonSessionSummary>,
}

/// Validated wire representation of global options accepted over the daemon socket.
///
/// Explicitly excludes binary path overrides (`x86simBin`, `adbBin`, `androidDex`, ...).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
struct DaemonGlobalWire {
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    platform: Option<TargetPlatform>,
    #[serde(default)]
    ios_host: Option<String>,
    #[serde(default)]
    wda_url: Option<String>,
    #[serde(default)]
    vphone_sock: Option<String>,
    #[serde(default)]
    vphone_url: Option<String>,
    #[serde(default)]
    x86sim_url: Option<String>,
    #[serde(default)]
    x86sim_sock: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    lease: Option<String>,
    #[serde(default)]
    wait_secs: Option<u64>,
    #[serde(default)]
    direct_adb: bool,
    #[serde(default)]
    embedded_usbmuxd: bool,
    #[serde(default)]
    humanize: bool,
    #[serde(default)]
    disallow_macos_desktop: bool,
    #[serde(default)]
    json: bool,
    #[serde(default)]
    format: String,
    #[serde(default)]
    format_explicit: bool,
}

impl DaemonGlobalWire {
    fn from_global(global: &GlobalOptions) -> Result<Self, CliError> {
        if global.x86sim_bin.is_some() {
            return Err(CliError::bad_request(
                "forbidden_override",
                "--x86sim-bin cannot be sent over the daemon socket; configure X86SIM_BIN when starting `phone daemon` or omit --daemon",
            ));
        }
        Ok(Self {
            device: global.device.clone(),
            platform: global.platform,
            ios_host: global.ios_host.clone(),
            wda_url: global.wda_url.clone(),
            vphone_sock: global.vphone_sock.clone(),
            vphone_url: global.vphone_url.clone(),
            x86sim_url: global.x86sim_url.clone(),
            x86sim_sock: global.x86sim_sock.clone(),
            session: global.session.clone(),
            lease: global.lease.clone(),
            wait_secs: global.wait_secs,
            direct_adb: global.direct_adb,
            embedded_usbmuxd: global.embedded_usbmuxd,
            humanize: global.effective_humanize(),
            disallow_macos_desktop: global.disallow_macos_desktop,
            json: global.json,
            format: global.format.as_str().to_string(),
            format_explicit: global.format_explicit,
        })
    }

    fn to_global(&self) -> Result<GlobalOptions, CliError> {
        let format = if self.format.is_empty() {
            OutputFormat::Compact
        } else {
            OutputFormat::parse(&self.format)?
        };
        Ok(GlobalOptions {
            device: self.device.clone(),
            platform: self.platform,
            ios_host: self.ios_host.clone(),
            wda_url: self.wda_url.clone(),
            vphone_sock: self.vphone_sock.clone(),
            vphone_url: self.vphone_url.clone(),
            x86sim_bin: None,
            x86sim_url: self.x86sim_url.clone(),
            x86sim_sock: self.x86sim_sock.clone(),
            cloud: false,
            session: self.session.clone(),
            lease: self.lease.clone(),
            wait_secs: self.wait_secs,
            daemon: false,
            daemon_sock: None,
            direct_adb: self.direct_adb,
            embedded_usbmuxd: self.embedded_usbmuxd,
            humanize: Some(self.humanize),
            disallow_macos_desktop: self.disallow_macos_desktop,
            json: self.json,
            format,
            format_explicit: self.format_explicit,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum DaemonTargetWire {
    Ref {
        r#ref: String,
        #[serde(default)]
        seq: Option<u64>,
    },
    Selector {
        selector: Selector,
    },
    Coords {
        point: Point,
    },
}

impl From<&Target> for DaemonTargetWire {
    fn from(target: &Target) -> Self {
        match target {
            Target::Ref { r#ref, seq } => Self::Ref {
                r#ref: r#ref.clone(),
                seq: *seq,
            },
            Target::Selector(sel) => Self::Selector {
                selector: sel.clone(),
            },
            Target::Coords(p) => Self::Coords { point: *p },
        }
    }
}

impl From<DaemonTargetWire> for Target {
    fn from(wire: DaemonTargetWire) -> Self {
        match wire {
            DaemonTargetWire::Ref { r#ref, seq } => Self::Ref { r#ref, seq },
            DaemonTargetWire::Selector { selector } => Self::Selector(selector),
            DaemonTargetWire::Coords { point } => Self::Coords(point),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum DaemonOpWire {
    Ping,
    Status,
    Shutdown,
    Snapshot {
        interactive: bool,
        include_screenshot: bool,
        #[serde(default)]
        read: Option<String>,
        #[serde(default)]
        include_som: bool,
    },
    Read {
        interactive: bool,
        include_screenshot: bool,
        #[serde(default)]
        read: Option<String>,
        #[serde(default)]
        include_som: bool,
    },
    Tap {
        target: DaemonTargetWire,
    },
    LongTap {
        target: DaemonTargetWire,
        duration_ms: u32,
    },
    Type {
        text: String,
        #[serde(default)]
        target: Option<DaemonTargetWire>,
        clear: bool,
        submit: bool,
    },
    SwipeCoords {
        start: Point,
        end: Point,
        duration_ms: u32,
    },
    SwipeDirected {
        direction: String,
        duration_ms: u32,
    },
    SwipeCatchCoords {
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    },
    SwipeCatchDirected {
        direction: String,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    },
    Scroll {
        direction: String,
        amount: f64,
    },
    Press {
        key: String,
    },
    Open {
        target: String,
    },
    Screenshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DaemonRequestWire {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    global: DaemonGlobalWire,
    command: DaemonOpWire,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonErrorWire {
    exit_code: u8,
    code: String,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screen: Option<SnapshotScreen>,
}

impl From<&CliError> for DaemonErrorWire {
    fn from(err: &CliError) -> Self {
        Self {
            exit_code: err.exit_code,
            code: err.code.clone(),
            message: err.message.clone(),
            hint: err.hint.clone(),
            screen: err.screen.as_deref().cloned(),
        }
    }
}

impl From<DaemonErrorWire> for CliError {
    fn from(wire: DaemonErrorWire) -> Self {
        Self {
            exit_code: wire.exit_code,
            code: wire.code,
            message: wire.message,
            screen: wire.screen.map(Box::new),
            hint: wire.hint,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonResponseWire {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screenshot_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    som_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<DaemonStatusPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<DaemonErrorWire>,
}

impl DaemonResponseWire {
    fn from_output(out: CommandOutput) -> Self {
        Self {
            ok: true,
            exit_code: Some(out.exit_code),
            text: Some(out.text),
            json: Some(out.json),
            screenshot_base64: None,
            som_base64: None,
            seq: None,
            status: None,
            error: None,
        }
    }

    fn from_error(err: &CliError) -> Self {
        Self {
            ok: false,
            exit_code: Some(err.exit_code),
            text: None,
            json: None,
            screenshot_base64: None,
            som_base64: None,
            seq: None,
            status: None,
            error: Some(DaemonErrorWire::from(err)),
        }
    }
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowsDaemonEndpointFile {
    host: String,
    port: u16,
    token: String,
    pid: u32,
}

struct WarmSessionMeta {
    session_key: String,
    device: String,
    platform: TargetPlatform,
    driver: String,
    seq: u64,
    has_cached_snapshot: bool,
    cached_element_count: Option<usize>,
    android_dex_warm: bool,
    last_used: Instant,
}

struct WarmSession {
    session_key: String,
    device: String,
    platform: TargetPlatform,
    endpoint_key: Option<String>,
    engine: InteractEngine<BoxedWarmBackend>,
}

struct SessionActorMsg {
    global: GlobalOptions,
    op: DaemonOpWire,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    reply: mpsc::Sender<Result<DaemonResponseWire, CliError>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EndpointIdentity {
    ios_host: Option<String>,
    wda_url: Option<String>,
    vphone_sock: Option<String>,
    vphone_url: Option<String>,
    x86sim_url: Option<String>,
    x86sim_sock: Option<String>,
    direct_adb: bool,
}

impl EndpointIdentity {
    fn from_global(global: &GlobalOptions) -> Self {
        Self {
            ios_host: global.ios_host.clone(),
            wda_url: global.wda_url.clone(),
            vphone_sock: global.vphone_sock.clone(),
            vphone_url: global.vphone_url.clone(),
            x86sim_url: global.x86sim_url.clone(),
            x86sim_sock: global.x86sim_sock.clone(),
            direct_adb: global.direct_adb,
        }
    }

    const fn has_override(&self) -> bool {
        self.ios_host.is_some()
            || self.wda_url.is_some()
            || self.vphone_sock.is_some()
            || self.vphone_url.is_some()
            || self.x86sim_url.is_some()
            || self.x86sim_sock.is_some()
            || self.direct_adb
    }

    fn canonical_key(&self) -> Option<String> {
        crate::session::endpoint_identity_key(
            self.ios_host.as_deref(),
            self.wda_url.as_deref(),
            self.vphone_sock.as_deref(),
            self.vphone_url.as_deref(),
            self.x86sim_url.as_deref(),
            self.x86sim_sock.as_deref(),
            self.direct_adb,
        )
    }
}

struct WarmSessionHandle {
    device: String,
    platform: TargetPlatform,
    endpoint: EndpointIdentity,
    endpoint_key: Option<String>,
    tx: mpsc::Sender<SessionActorMsg>,
    join: Option<thread::JoinHandle<()>>,
}

struct DaemonSharedState {
    socket_display: String,
    transport_label: &'static str,
    idle_secs: u64,
    request_timeout: Duration,
    started_at: Instant,
    sessions_dir: PathBuf,
    opener: WarmTargetOpener,
    resolver: Option<WarmTargetResolver>,
    #[cfg(not(unix))]
    auth_token: String,
    requests_served: AtomicU64,
    active_requests: AtomicUsize,
    active_clients: AtomicUsize,
    shutdown_requested: AtomicBool,
    last_activity_ms: AtomicU64,
    sessions: Mutex<HashMap<String, WarmSessionHandle>>,
    meta: Mutex<HashMap<String, WarmSessionMeta>>,
}

impl DaemonSharedState {
    fn touch_activity(&self) {
        let elapsed = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_activity_ms.store(elapsed, Ordering::Relaxed);
    }

    fn idle_elapsed(&self) -> Duration {
        let now_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    fn status_payload(&self) -> DaemonStatusPayload {
        let now = Instant::now();
        let mut active_sessions = Vec::new();
        if let Ok(guard) = self.meta.lock() {
            for item in guard.values() {
                let last_used_ms_ago =
                    u64::try_from(now.saturating_duration_since(item.last_used).as_millis())
                        .unwrap_or(u64::MAX);
                active_sessions.push(DaemonSessionSummary {
                    session_key: item.session_key.clone(),
                    device: item.device.clone(),
                    platform: item.platform.as_str().to_string(),
                    driver: item.driver.clone(),
                    seq: item.seq,
                    has_cached_snapshot: item.has_cached_snapshot,
                    cached_element_count: item.cached_element_count,
                    android_dex_warm: item.android_dex_warm,
                    last_used_ms_ago,
                });
            }
        }
        active_sessions.sort_by(|a, b| a.session_key.cmp(&b.session_key));
        DaemonStatusPayload {
            running: true,
            pid: Some(std::process::id()),
            socket: self.socket_display.clone(),
            transport: self.transport_label.to_string(),
            uptime_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            idle_secs: self.idle_secs,
            requests_served: self.requests_served.load(Ordering::Relaxed),
            active_sessions,
        }
    }

    fn record_session_meta(&self, session: &mut WarmSession) {
        let snap = session.engine.active_snapshot();
        let has_cached_snapshot = snap.is_some();
        let cached_element_count = snap.map(|s| s.elements.len());
        let driver = session.engine.backend().driver_name().to_string();
        let android_dex_warm = session.engine.backend_mut().android_dex_warm();
        let seq = session.engine.seq();
        let entry = WarmSessionMeta {
            session_key: session.session_key.clone(),
            device: session.device.clone(),
            platform: session.platform,
            driver,
            seq,
            has_cached_snapshot,
            cached_element_count,
            android_dex_warm,
            last_used: Instant::now(),
        };
        if let Ok(mut guard) = self.meta.lock() {
            guard.insert(session.session_key.clone(), entry);
        }
    }
}

/// Configuration for running an in-process or standalone daemon server.
pub struct DaemonServerConfig {
    /// Unix socket path (or Windows loopback TCP descriptor file path).
    pub socket_path: PathBuf,
    /// Idle auto-shutdown duration in seconds (`0` disables idle auto-shutdown).
    pub idle_secs: u64,
    /// Directory storing persisted per-device session JSON files.
    pub sessions_dir: PathBuf,
    /// Optional custom target opener (defaults to local device discovery + Android DEX).
    pub(crate) opener: Option<WarmTargetOpener>,
    /// Optional custom live target identity resolver (defaults to `resolve_warm_local_identity` when `opener` is `None`).
    pub(crate) resolver: Option<WarmTargetResolver>,
}

/// Handle to a running background daemon server thread (for clean lifecycle & tests).
#[cfg(test)]
pub(crate) struct RunningDaemonHandle {
    socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<Result<(), CliError>>>,
}

#[cfg(test)]
impl RunningDaemonHandle {
    /// Requests graceful shutdown and joins the daemon thread.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the server thread exited with an error or panicked.
    pub fn stop_and_join(mut self) -> Result<(), CliError> {
        self.shutdown.store(true, Ordering::SeqCst);
        wake_listener(&self.socket_path);
        if let Some(handle) = self.join.take() {
            return handle
                .join()
                .map_err(|_| CliError::runtime("daemon_error", "daemon server thread panicked"))?;
        }
        Ok(())
    }

    /// Waits for the daemon server thread to exit on its own (e.g., idle shutdown or RPC stop).
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if the server thread exited with an error or panicked.
    pub fn wait_for_exit(mut self) -> Result<(), CliError> {
        if let Some(handle) = self.join.take() {
            return handle
                .join()
                .map_err(|_| CliError::runtime("daemon_error", "daemon server thread panicked"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl Drop for RunningDaemonHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        wake_listener(&self.socket_path);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Starts a daemon server in a background thread inside the current process, returning once
/// the socket is bound and listening.
///
/// # Errors
///
/// Returns [`CliError`] if binding fails, another daemon already owns the socket, or the path is unsafe.
#[cfg(test)]
pub(crate) fn spawn_in_process_daemon(
    config: DaemonServerConfig,
) -> Result<RunningDaemonHandle, CliError> {
    spawn_in_process_daemon_with_timeout(config, CLIENT_RPC_TIMEOUT)
}

#[cfg(test)]
pub(crate) fn spawn_in_process_daemon_with_timeout(
    config: DaemonServerConfig,
    request_timeout: Duration,
) -> Result<RunningDaemonHandle, CliError> {
    let socket_path = config.socket_path.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let join = thread::Builder::new()
        .name("phone-daemon-server".to_string())
        .spawn(move || serve_daemon_inner(config, Some(ready_tx), request_timeout))
        .map_err(|err| {
            CliError::runtime(
                "daemon_error",
                format!("failed to spawn daemon thread: {err}"),
            )
        })?;

    match ready_rx.recv_timeout(STARTUP_WAIT_TIMEOUT) {
        Ok(Ok(shutdown)) => Ok(RunningDaemonHandle {
            socket_path,
            shutdown,
            join: Some(join),
        }),
        Ok(Err(err)) => {
            let _ = join.join();
            Err(err)
        }
        Err(_) => Err(CliError::runtime(
            "daemon_error",
            "timed out waiting for in-process daemon listener to bind",
        )),
    }
}

/// Runs the daemon server loop in the foreground until shutdown or idle expiry.
///
/// # Errors
///
/// Returns [`CliError`] if binding fails, another daemon owns the socket, or an unrecoverable error occurs.
pub fn run_daemon_foreground(config: DaemonServerConfig) -> Result<(), CliError> {
    serve_daemon_inner(config, None, CLIENT_RPC_TIMEOUT)
}

#[cfg(unix)]
struct BoundSocketCleanup {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl Drop for BoundSocketCleanup {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if !meta.file_type().is_symlink() && meta.dev() == self.dev && meta.ino() == self.ino {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(unix)]
fn bind_unix_daemon_socket(
    sock_path: &Path,
) -> Result<(DaemonLockGuard, UnixListener, BoundSocketCleanup), CliError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    validate_daemon_socket_path(sock_path)?;
    let Some(lock_guard) = DaemonLockGuard::try_acquire(sock_path)? else {
        return Err(CliError::runtime(
            "daemon_already_running",
            format!("daemon is already running on {}", sock_path.display()),
        ));
    };

    if let Some(meta) = check_not_symlink(sock_path, "daemon socket")? {
        if !meta.file_type().is_socket() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing to overwrite non-socket file at {}",
                    sock_path.display()
                ),
            ));
        }
        // INVARIANT: only unlink an existing socket when a probe definitively reports ConnectionRefused.
        match UnixStream::connect(sock_path) {
            Ok(_) => {
                return Err(CliError::runtime(
                    "daemon_already_running",
                    format!("active listener already bound at {}", sock_path.display()),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                if let Err(rm_err) = fs::remove_file(sock_path) {
                    if rm_err.kind() != io::ErrorKind::NotFound {
                        return Err(CliError::runtime(
                            "io_error",
                            format!(
                                "failed to remove stale socket {}: {rm_err}",
                                sock_path.display()
                            ),
                        ));
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CliError::runtime(
                    "daemon_bind_failed",
                    format!(
                        "refusing to remove existing socket {} because probe failed ({err})",
                        sock_path.display()
                    ),
                ));
            }
        }
    }

    let listener = UnixListener::bind(sock_path).map_err(|err| {
        CliError::runtime(
            "daemon_bind_failed",
            format!("failed to bind Unix socket {}: {err}", sock_path.display()),
        )
    })?;
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
        let _ = fs::remove_file(sock_path);
        CliError::runtime(
            "io_error",
            format!(
                "failed to set 0600 on socket {}: {err}",
                sock_path.display()
            ),
        )
    })?;

    let bound_meta = fs::symlink_metadata(sock_path).map_err(|err| {
        let _ = fs::remove_file(sock_path);
        CliError::runtime(
            "io_error",
            format!("failed to stat bound socket {}: {err}", sock_path.display()),
        )
    })?;
    let cleanup = BoundSocketCleanup {
        path: sock_path.to_path_buf(),
        dev: bound_meta.dev(),
        ino: bound_meta.ino(),
    };
    Ok((lock_guard, listener, cleanup))
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
fn serve_daemon_inner(
    config: DaemonServerConfig,
    ready_tx: Option<std::sync::mpsc::Sender<Result<Arc<AtomicBool>, CliError>>>,
    request_timeout: Duration,
) -> Result<(), CliError> {
    let (_lock_guard, listener, _cleanup) = match bind_unix_daemon_socket(&config.socket_path) {
        Ok(bound) => bound,
        Err(err) => {
            if let Some(tx) = ready_tx {
                let _ = tx.send(Err(err.clone()));
            }
            return Err(err);
        }
    };

    let (opener, resolver) = match config.opener {
        Some(custom) => (custom, config.resolver),
        None => (
            Arc::new(open_warm_local_target) as WarmTargetOpener,
            Some(
                config
                    .resolver
                    .unwrap_or_else(|| Arc::new(resolve_warm_local_identity)),
            ),
        ),
    };
    let state = Arc::new(DaemonSharedState {
        socket_display: config.socket_path.to_string_lossy().into_owned(),
        transport_label: "unix",
        idle_secs: config.idle_secs,
        request_timeout,
        started_at: Instant::now(),
        sessions_dir: config.sessions_dir,
        opener,
        resolver,
        requests_served: AtomicU64::new(0),
        active_requests: AtomicUsize::new(0),
        active_clients: AtomicUsize::new(0),
        shutdown_requested: AtomicBool::new(false),
        last_activity_ms: AtomicU64::new(0),
        sessions: Mutex::new(HashMap::new()),
        meta: Mutex::new(HashMap::new()),
    });

    let external_shutdown = Arc::new(AtomicBool::new(false));
    let watchdog = spawn_idle_watchdog(
        Arc::clone(&state),
        Arc::clone(&external_shutdown),
        config.socket_path.clone(),
    );

    if let Some(tx) = ready_tx {
        let _ = tx.send(Ok(Arc::clone(&external_shutdown)));
    }

    let worker_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    for incoming in listener.incoming() {
        if state.shutdown_requested.load(Ordering::SeqCst)
            || external_shutdown.load(Ordering::SeqCst)
        {
            break;
        }
        let stream = match incoming {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if state.shutdown_requested.load(Ordering::SeqCst)
                    || external_shutdown.load(Ordering::SeqCst)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        };

        if state.shutdown_requested.load(Ordering::SeqCst)
            || external_shutdown.load(Ordering::SeqCst)
        {
            drop(stream);
            break;
        }

        let prev = state.active_clients.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_CONCURRENT_CLIENTS {
            state.active_clients.fetch_sub(1, Ordering::SeqCst);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut s = stream;
            let resp = DaemonResponseWire::from_error(&CliError::runtime(
                "busy",
                "daemon has too many concurrent client connections",
            ));
            let _ = write_bounded_daemon_response(&mut s, &resp);
            continue;
        }

        let st = Arc::clone(&state);
        let sock_for_wake = config.socket_path.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("phone-daemon-client".to_string())
            .spawn(move || {
                handle_unix_client(stream, &st, &sock_for_wake);
                st.active_clients.fetch_sub(1, Ordering::SeqCst);
            })
        {
            if let Ok(mut list) = worker_handles.lock() {
                list.retain(|h| !h.is_finished());
                list.push(handle);
            }
        } else {
            state.active_clients.fetch_sub(1, Ordering::SeqCst);
        }
    }

    state.shutdown_requested.store(true, Ordering::SeqCst);
    external_shutdown.store(true, Ordering::SeqCst);
    if let Some(wd) = watchdog {
        let _ = wd.join();
    }
    drain_client_threads(&worker_handles);
    shutdown_warm_sessions(&state);
    Ok(())
}

#[cfg(not(unix))]
fn serve_daemon_inner(
    config: DaemonServerConfig,
    ready_tx: Option<std::sync::mpsc::Sender<Result<Arc<AtomicBool>, CliError>>>,
    request_timeout: Duration,
) -> Result<(), CliError> {
    let (_lock_guard, listener, auth_token) = match bind_windows_daemon_socket(&config.socket_path)
    {
        Ok(bound) => bound,
        Err(err) => {
            if let Some(tx) = ready_tx {
                let _ = tx.send(Err(err.clone()));
            }
            return Err(err);
        }
    };

    let (opener, resolver) = match config.opener {
        Some(custom) => (custom, config.resolver),
        None => (
            Arc::new(open_warm_local_target) as WarmTargetOpener,
            Some(
                config
                    .resolver
                    .unwrap_or_else(|| Arc::new(resolve_warm_local_identity)),
            ),
        ),
    };
    let state = Arc::new(DaemonSharedState {
        socket_display: config.socket_path.to_string_lossy().into_owned(),
        transport_label: "tcp",
        idle_secs: config.idle_secs,
        request_timeout,
        started_at: Instant::now(),
        sessions_dir: config.sessions_dir,
        opener,
        resolver,
        auth_token,
        requests_served: AtomicU64::new(0),
        active_requests: AtomicUsize::new(0),
        active_clients: AtomicUsize::new(0),
        shutdown_requested: AtomicBool::new(false),
        last_activity_ms: AtomicU64::new(0),
        sessions: Mutex::new(HashMap::new()),
        meta: Mutex::new(HashMap::new()),
    });

    let external_shutdown = Arc::new(AtomicBool::new(false));
    let watchdog = spawn_idle_watchdog(
        Arc::clone(&state),
        Arc::clone(&external_shutdown),
        config.socket_path.clone(),
    );

    if let Some(tx) = ready_tx {
        let _ = tx.send(Ok(Arc::clone(&external_shutdown)));
    }

    let worker_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    for incoming in listener.incoming() {
        if state.shutdown_requested.load(Ordering::SeqCst)
            || external_shutdown.load(Ordering::SeqCst)
        {
            break;
        }
        let Ok(stream) = incoming else {
            if state.shutdown_requested.load(Ordering::SeqCst)
                || external_shutdown.load(Ordering::SeqCst)
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
            continue;
        };
        if state.shutdown_requested.load(Ordering::SeqCst)
            || external_shutdown.load(Ordering::SeqCst)
        {
            drop(stream);
            break;
        }
        let prev = state.active_clients.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_CONCURRENT_CLIENTS {
            state.active_clients.fetch_sub(1, Ordering::SeqCst);
            let mut s = stream;
            let resp = DaemonResponseWire::from_error(&CliError::runtime(
                "busy",
                "daemon has too many concurrent client connections",
            ));
            let _ = write_bounded_daemon_response(&mut s, &resp);
            continue;
        }
        let st = Arc::clone(&state);
        let sock_for_wake = config.socket_path.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("phone-daemon-client".to_string())
            .spawn(move || {
                handle_tcp_client(stream, &st, &sock_for_wake);
                st.active_clients.fetch_sub(1, Ordering::SeqCst);
            })
        {
            if let Ok(mut list) = worker_handles.lock() {
                list.retain(|h| !h.is_finished());
                list.push(handle);
            }
        } else {
            state.active_clients.fetch_sub(1, Ordering::SeqCst);
        }
    }

    state.shutdown_requested.store(true, Ordering::SeqCst);
    external_shutdown.store(true, Ordering::SeqCst);
    if let Some(wd) = watchdog {
        let _ = wd.join();
    }
    drain_client_threads(&worker_handles);
    if let Ok(token_path) = windows_token_file_path(&config.socket_path) {
        let _ = fs::remove_file(&token_path);
    }
    let _ = fs::remove_file(&config.socket_path);
    shutdown_warm_sessions(&state);
    Ok(())
}

#[cfg(not(unix))]
fn windows_token_file_path(state_path: &Path) -> Result<PathBuf, CliError> {
    let resolved = resolve_path(state_path);
    let parent = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            CliError::bad_request(
                "unsafe_path",
                format!(
                    "daemon endpoint path has no parent directory: {}",
                    state_path.display()
                ),
            )
        })?;
    let stem = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("daemon");
    Ok(parent
        .join(".phone-daemon-auth")
        .join(format!("{stem}.token.json")))
}

#[cfg(any(not(unix), test))]
pub(crate) fn verify_windows_owner(
    actual_owner: &str,
    allowed_principals: &[String],
) -> Result<(), String> {
    let owner = actual_owner.trim();
    if owner.is_empty() {
        return Err("empty Windows owner reported for daemon auth directory".to_string());
    }
    if allowed_principals
        .iter()
        .any(|p| !p.is_empty() && p.eq_ignore_ascii_case(owner))
    {
        return Ok(());
    }
    Err(format!(
        "daemon auth directory owner '{owner}' does not match current user"
    ))
}

#[cfg(any(not(unix), test))]
pub(crate) fn verify_windows_icacls_owner_only(
    path: &Path,
    icacls_stdout: &str,
    allowed_principals: &[String],
) -> Result<(), String> {
    let path_str = path.to_string_lossy();
    let mut saw_any = false;
    let mut ace_count = 0usize;

    for raw_line in icacls_stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if saw_any {
                break;
            }
            continue;
        }
        let ace_part = if saw_any {
            trimmed
        } else {
            saw_any = true;
            if trimmed.len() >= path_str.len()
                && trimmed
                    .get(..path_str.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(path_str.as_ref()))
            {
                trimmed[path_str.len()..].trim()
            } else {
                trimmed
            }
        };

        let Some((principal, perms)) = ace_part.split_once(':') else {
            return Err(format!(
                "unrecognized icacls ACL entry while verifying {}: '{ace_part}'",
                path.display()
            ));
        };
        let principal = principal.trim();
        if principal.is_empty() || perms.trim().is_empty() {
            return Err(format!(
                "malformed icacls ACL entry while verifying {}: '{ace_part}'",
                path.display()
            ));
        }
        if !allowed_principals
            .iter()
            .any(|p| !p.is_empty() && p.eq_ignore_ascii_case(principal))
        {
            return Err(format!(
                "non-owner principal '{principal}' remains in ACL for {}",
                path.display()
            ));
        }
        ace_count += 1;
    }

    if ace_count == 0 {
        return Err(format!(
            "icacls returned no ACE entries for {}",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn resolve_windows_current_principals() -> Result<(String, Vec<String>), CliError> {
    let system_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let whoami = system_root.join("System32").join("whoami.exe");
    let mut allowed = Vec::new();
    let mut primary = None;

    if let Ok(out) = Command::new(&whoami).stdin(Stdio::null()).output() {
        if out.status.success() {
            let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !line.is_empty() {
                primary = Some(line.clone());
                allowed.push(line);
            }
        }
    }

    if let Ok(user) = std::env::var("USERNAME") {
        let user = user.trim().to_string();
        if !user.is_empty() {
            if let Ok(dom) = std::env::var("USERDOMAIN") {
                let dom = dom.trim();
                if !dom.is_empty() {
                    let qualified = format!("{dom}\\{user}");
                    if primary.is_none() {
                        primary = Some(qualified.clone());
                    }
                    if !allowed.iter().any(|p| p.eq_ignore_ascii_case(&qualified)) {
                        allowed.push(qualified);
                    }
                }
            }
            if primary.is_none() {
                primary = Some(user.clone());
            }
            if !allowed.iter().any(|p| p.eq_ignore_ascii_case(&user)) {
                allowed.push(user);
            }
        }
    }

    let grant_principal = primary.ok_or_else(|| {
        CliError::runtime(
            "unsafe_path",
            "unable to determine current Windows user; refusing to publish daemon token without owner-only ACL",
        )
    })?;
    Ok((grant_principal, allowed))
}

#[cfg(not(unix))]
fn ensure_windows_private_token_dir(dir: &Path) -> Result<(), CliError> {
    let resolved = resolve_path(dir);
    check_no_symlink_components(&resolved, "daemon auth directory")?;
    let (principal, allowed_principals) = resolve_windows_current_principals()?;
    if !resolved.exists() {
        fs::create_dir(&resolved).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!(
                    "failed to create private daemon auth directory {}: {err}",
                    resolved.display()
                ),
            )
        })?;
    }
    let Some(meta) = check_not_symlink(&resolved, "daemon auth directory")? else {
        return Err(CliError::runtime(
            "io_error",
            format!("daemon auth directory disappeared: {}", resolved.display()),
        ));
    };
    if !meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "daemon auth path is not a directory: {}",
                resolved.display()
            ),
        ));
    }

    let system_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let owner_out = Command::new(&powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Acl -LiteralPath $env:PHONE_CLI_ACL_PATH).Owner",
        ])
        .env("PHONE_CLI_ACL_PATH", &resolved)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "unsafe_path",
                format!("failed to verify Windows daemon auth directory owner: {err}"),
            )
        })?;
    if !owner_out.status.success() {
        let stderr = String::from_utf8_lossy(&owner_out.stderr);
        return Err(CliError::runtime(
            "unsafe_path",
            format!(
                "failed to query owner of {}: {}",
                resolved.display(),
                stderr.trim()
            ),
        ));
    }
    let actual_owner = String::from_utf8_lossy(&owner_out.stdout);
    verify_windows_owner(&actual_owner, &allowed_principals)
        .map_err(|msg| CliError::runtime("unsafe_path", msg))?;

    let icacls = system_root.join("System32").join("icacls.exe");
    let reset_out = Command::new(&icacls)
        .arg(&resolved)
        .arg("/reset")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "unsafe_path",
                format!("failed to reset Windows daemon auth directory ACL via icacls: {err}"),
            )
        })?;
    if !reset_out.status.success() {
        let stderr = String::from_utf8_lossy(&reset_out.stderr);
        return Err(CliError::runtime(
            "unsafe_path",
            format!(
                "icacls /reset failed on {}: {}",
                resolved.display(),
                stderr.trim()
            ),
        ));
    }

    let grant_arg = format!("{principal}:(OI)(CI)F");
    let out = Command::new(&icacls)
        .arg(&resolved)
        .args(["/inheritance:r", "/grant:r", &grant_arg])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "unsafe_path",
                format!("failed to restrict Windows daemon auth directory ACL via icacls: {err}"),
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CliError::runtime(
            "unsafe_path",
            format!(
                "icacls failed to enforce owner-only ACL on {}: {}",
                resolved.display(),
                stderr.trim()
            ),
        ));
    }

    let verify_out = Command::new(&icacls)
        .arg(&resolved)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            CliError::runtime(
                "unsafe_path",
                format!("failed to inspect final Windows daemon auth directory ACL: {err}"),
            )
        })?;
    if !verify_out.status.success() {
        let stderr = String::from_utf8_lossy(&verify_out.stderr);
        return Err(CliError::runtime(
            "unsafe_path",
            format!(
                "icacls read-back failed on {}: {}",
                resolved.display(),
                stderr.trim()
            ),
        ));
    }
    let icacls_stdout = String::from_utf8_lossy(&verify_out.stdout);
    verify_windows_icacls_owner_only(&resolved, &icacls_stdout, &allowed_principals)
        .map_err(|msg| CliError::runtime("unsafe_path", msg))?;
    Ok(())
}

#[cfg(not(unix))]
fn bind_windows_daemon_socket(
    state_path: &Path,
) -> Result<(DaemonLockGuard, TcpListener, String), CliError> {
    validate_daemon_socket_path(state_path)?;
    let Some(lock_guard) = DaemonLockGuard::try_acquire(state_path)? else {
        return Err(CliError::runtime(
            "daemon_already_running",
            format!("daemon is already running on {}", state_path.display()),
        ));
    };
    let token_path = windows_token_file_path(state_path)?;
    let token_dir = token_path.parent().ok_or_else(|| {
        CliError::bad_request(
            "unsafe_path",
            format!(
                "daemon token path has no parent directory: {}",
                token_path.display()
            ),
        )
    })?;
    ensure_windows_private_token_dir(token_dir)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| {
        CliError::runtime(
            "daemon_bind_failed",
            format!("failed to bind loopback TCP daemon socket: {err}"),
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|err| CliError::runtime("daemon_bind_failed", err.to_string()))?
        .port();
    let token = generate_csrf_token()?;
    let payload = WindowsDaemonEndpointFile {
        host: "127.0.0.1".to_string(),
        port,
        token: token.clone(),
        pid: std::process::id(),
    };
    let encoded = serde_json::to_vec(&payload)
        .map_err(|err| CliError::runtime("serialize_error", err.to_string()))?;
    crate::device_aliases::write_private_file_atomic(&token_path, &encoded)?;
    Ok((lock_guard, listener, token))
}

fn spawn_idle_watchdog(
    state: Arc<DaemonSharedState>,
    external_shutdown: Arc<AtomicBool>,
    sock_path: PathBuf,
) -> Option<thread::JoinHandle<()>> {
    if state.idle_secs == 0 {
        return None;
    }
    let idle_limit = Duration::from_secs(state.idle_secs);
    let poll = Duration::from_millis(if state.idle_secs <= 5 { 50 } else { 250 });
    thread::Builder::new()
        .name("phone-daemon-idle".to_string())
        .spawn(move || {
            while !state.shutdown_requested.load(Ordering::SeqCst)
                && !external_shutdown.load(Ordering::SeqCst)
            {
                thread::sleep(poll);
                if state.shutdown_requested.load(Ordering::SeqCst)
                    || external_shutdown.load(Ordering::SeqCst)
                {
                    return;
                }
                if state.active_requests.load(Ordering::SeqCst) == 0
                    && state.idle_elapsed() >= idle_limit
                {
                    state.shutdown_requested.store(true, Ordering::SeqCst);
                    wake_listener(&sock_path);
                    return;
                }
            }
        })
        .ok()
}

fn drain_client_threads(handles: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>) {
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    let drained: Vec<thread::JoinHandle<()>> = handles
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default();
    for handle in drained {
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

fn wake_listener(sock_path: &Path) {
    #[cfg(unix)]
    {
        let _ = UnixStream::connect(sock_path);
    }
    #[cfg(not(unix))]
    {
        if let Ok(token_path) = windows_token_file_path(sock_path) {
            if let Ok(raw) = fs::read_to_string(&token_path) {
                if let Ok(ep) = serde_json::from_str::<WindowsDaemonEndpointFile>(&raw) {
                    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, ep.port));
                    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
                }
            }
        }
    }
}

#[cfg(unix)]
fn handle_unix_client(stream: UnixStream, state: &Arc<DaemonSharedState>, sock_path: &Path) {
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    handle_client_io(stream, &mut writer, state, sock_path);
}

#[cfg(not(unix))]
fn handle_tcp_client(stream: TcpStream, state: &Arc<DaemonSharedState>, sock_path: &Path) {
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    handle_client_io(stream, &mut writer, state, sock_path);
}

fn shutdown_warm_sessions(state: &DaemonSharedState) {
    let drained: Vec<WarmSessionHandle> = state
        .sessions
        .lock()
        .map(|mut guard| guard.drain().map(|(_, h)| h).collect())
        .unwrap_or_default();
    let mut joins = Vec::with_capacity(drained.len());
    for mut handle in drained {
        drop(handle.tx);
        if let Some(j) = handle.join.take() {
            joins.push(j);
        }
    }
    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    for j in joins {
        while !j.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        if j.is_finished() {
            let _ = j.join();
        }
    }
}

fn handle_client_io<R: Read, W: Write>(
    reader_stream: R,
    writer: &mut W,
    state: &Arc<DaemonSharedState>,
    sock_path: &Path,
) {
    let request_deadline = Instant::now() + state.request_timeout;
    let mut reader = BufReader::new(reader_stream);
    let line = match read_bounded_daemon_line(&mut reader, MAX_DAEMON_REQUEST_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return,
        Err(err) => {
            let _ = write_bounded_daemon_response(writer, &DaemonResponseWire::from_error(&err));
            return;
        }
    };
    if line.trim().is_empty() {
        return;
    }

    state.touch_activity();
    state.active_requests.fetch_add(1, Ordering::SeqCst);
    let (response, should_shutdown) = process_daemon_request_line(&line, state, request_deadline);
    state.requests_served.fetch_add(1, Ordering::Relaxed);
    state.touch_activity();
    let _ = write_bounded_daemon_response(writer, &response);
    state.active_requests.fetch_sub(1, Ordering::SeqCst);

    if should_shutdown {
        state.shutdown_requested.store(true, Ordering::SeqCst);
        wake_listener(sock_path);
    }
}

fn read_bounded_daemon_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, CliError> {
    let mut buf = Vec::new();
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
                return Err(CliError::runtime(
                    "timeout",
                    "timed out waiting for daemon request line",
                ));
            }
            Err(err) => {
                return Err(CliError::runtime(
                    "io_error",
                    format!("daemon socket read failed: {err}"),
                ));
            }
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            total = total.saturating_add(pos);
            if total > max_bytes {
                reader.consume(pos + 1);
                return Err(CliError::bad_request(
                    "request_too_large",
                    format!("daemon request exceeds maximum size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        total = total.saturating_add(len);
        if total > max_bytes {
            reader.consume(len);
            return Err(CliError::bad_request(
                "request_too_large",
                format!("daemon request exceeds maximum size of {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| CliError::bad_request("bad_request", "daemon request is not valid UTF-8"))
}

fn write_bounded_daemon_response<W: Write>(
    writer: &mut W,
    payload: &DaemonResponseWire,
) -> io::Result<()> {
    write_bounded_daemon_response_with_limit(writer, payload, MAX_DAEMON_REPLY_BYTES)
}

struct BoundedVecWriter {
    buf: Vec<u8>,
    max_bytes: usize,
    exceeded: bool,
}

impl BoundedVecWriter {
    const fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
            exceeded: false,
        }
    }
}

impl Write for BoundedVecWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.max_bytes {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "daemon response exceeded maximum byte limit",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn serialize_bounded_reply_peak_len_for_test(
    text: &str,
    max_bytes: usize,
) -> (bool, usize, usize) {
    let payload = DaemonResponseWire::from_output(CommandOutput::ok(text, json!({ "text": text })));
    let mut bounded = BoundedVecWriter::new(max_bytes);
    let _ = serde_json::to_writer(&mut bounded, &payload);
    (bounded.exceeded, bounded.buf.len(), bounded.buf.capacity())
}

#[cfg(test)]
pub(crate) fn write_bounded_daemon_response_with_limit_for_test<W: Write>(
    writer: &mut W,
    text: &str,
    max_bytes: usize,
) -> io::Result<()> {
    let payload = DaemonResponseWire::from_output(CommandOutput::ok(text, json!({ "text": text })));
    write_bounded_daemon_response_with_limit(writer, &payload, max_bytes)
}

fn write_bounded_daemon_response_with_limit<W: Write>(
    writer: &mut W,
    payload: &DaemonResponseWire,
    max_bytes: usize,
) -> io::Result<()> {
    let mut bounded = BoundedVecWriter::new(max_bytes);
    match serde_json::to_writer(&mut bounded, payload) {
        Ok(()) => {
            writer.write_all(&bounded.buf)?;
            writer.write_all(b"\n")?;
            writer.flush()
        }
        Err(_) if bounded.exceeded => {
            let fallback = DaemonResponseWire::from_error(&CliError::runtime(
                "response_too_large",
                format!("daemon response exceeds maximum size of {max_bytes} bytes"),
            ));
            let mut fallback_buf = BoundedVecWriter::new(MAX_DAEMON_REPLY_BYTES);
            serde_json::to_writer(&mut fallback_buf, &fallback)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            writer.write_all(&fallback_buf.buf)?;
            writer.write_all(b"\n")?;
            writer.flush()
        }
        Err(err) => Err(io::Error::new(io::ErrorKind::InvalidData, err)),
    }
}

/// Checks a raw JSON request value recursively for forbidden binary path override keys.
fn find_forbidden_override_key(val: &Value) -> Option<&'static str> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                for &forbidden in FORBIDDEN_BINARY_OVERRIDE_KEYS {
                    if k.eq_ignore_ascii_case(forbidden) {
                        return Some(forbidden);
                    }
                }
                if let Some(hit) = find_forbidden_override_key(v) {
                    return Some(hit);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_forbidden_override_key),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn process_daemon_request_line(
    line: &str,
    state: &Arc<DaemonSharedState>,
    request_deadline: Instant,
) -> (DaemonResponseWire, bool) {
    let raw_value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return (
                DaemonResponseWire::from_error(&CliError::bad_request(
                    "bad_request",
                    format!("invalid daemon JSON request: {err}"),
                )),
                false,
            );
        }
    };

    if let Some(key) = find_forbidden_override_key(&raw_value) {
        return (
            DaemonResponseWire::from_error(&CliError::bad_request(
                "forbidden_override",
                format!(
                    "{key} is not accepted over the daemon socket; configure executable paths when starting `phone daemon` via environment variables or PATH"
                ),
            )),
            false,
        );
    }

    let req: DaemonRequestWire = match serde_json::from_value(raw_value) {
        Ok(r) => r,
        Err(err) => {
            return (
                DaemonResponseWire::from_error(&CliError::bad_request(
                    "bad_request",
                    format!("invalid daemon request schema: {err}"),
                )),
                false,
            );
        }
    };

    #[cfg(not(unix))]
    {
        let supplied = req.token.as_deref().unwrap_or("");
        if !constant_time_eq(supplied.as_bytes(), state.auth_token.as_bytes()) {
            return (
                DaemonResponseWire::from_error(&CliError::runtime(
                    "unauthorized",
                    "missing or invalid daemon bearer token",
                )),
                false,
            );
        }
    }

    match req.command {
        DaemonOpWire::Ping => {
            let status = state.status_payload();
            (
                DaemonResponseWire {
                    ok: true,
                    exit_code: Some(0),
                    text: Some("ok: pong".to_string()),
                    json: Some(
                        json!({ "pong": true, "pid": status.pid, "uptimeMs": status.uptime_ms }),
                    ),
                    screenshot_base64: None,
                    som_base64: None,
                    seq: None,
                    status: Some(status),
                    error: None,
                },
                false,
            )
        }
        DaemonOpWire::Status => {
            let status = state.status_payload();
            (
                DaemonResponseWire {
                    ok: true,
                    exit_code: Some(0),
                    text: Some(format_daemon_status_text(&status)),
                    json: Some(serde_json::to_value(&status).unwrap_or_else(|_| json!({}))),
                    screenshot_base64: None,
                    som_base64: None,
                    seq: None,
                    status: Some(status),
                    error: None,
                },
                false,
            )
        }
        DaemonOpWire::Shutdown => (
            DaemonResponseWire {
                ok: true,
                exit_code: Some(0),
                text: Some("ok: stopping daemon".to_string()),
                json: Some(json!({ "stopping": true, "pid": std::process::id() })),
                screenshot_base64: None,
                som_base64: None,
                seq: None,
                status: None,
                error: None,
            },
            true,
        ),
        other => {
            let global = match req.global.to_global() {
                Ok(g) => g,
                Err(err) => return (DaemonResponseWire::from_error(&err), false),
            };
            match dispatch_warm_device_op(state, &global, other, request_deadline) {
                Ok(resp) => (resp, false),
                Err(err) => (DaemonResponseWire::from_error(&err), false),
            }
        }
    }
}

fn remaining_before(deadline: Instant) -> Result<Duration, CliError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            CliError::runtime(
                "timeout",
                "request deadline expired before warm daemon execution started",
            )
        })
}

fn dispatch_warm_device_op(
    state: &Arc<DaemonSharedState>,
    global: &GlobalOptions,
    op: DaemonOpWire,
    deadline: Instant,
) -> Result<DaemonResponseWire, CliError> {
    let _ = remaining_before(deadline)?;
    let _ = precheck_explicit_device_lease(global)?;
    let _ = remaining_before(deadline)?;
    let tx = acquire_or_open_warm_session(state, global, deadline)?;
    let remaining = remaining_before(deadline)?;
    let (reply_tx, reply_rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    tx.send(SessionActorMsg {
        global: global.clone(),
        op,
        cancelled: Arc::clone(&cancelled),
        deadline,
        reply: reply_tx,
    })
    .map_err(|_| CliError::runtime("daemon_error", "warm session actor stopped unexpectedly"))?;

    if let Ok(result) = reply_rx.recv_timeout(remaining) {
        result
    } else {
        cancelled.store(true, Ordering::SeqCst);
        Err(CliError::runtime(
            "timeout",
            "timed out waiting for warm daemon session response",
        ))
    }
}

fn resolve_warm_target_bounded(
    resolver: &WarmTargetResolver,
    global: &GlobalOptions,
    deadline: Instant,
) -> Result<(TargetPlatform, String, Option<String>), CliError> {
    let resolve_wait = remaining_before(deadline)?;
    let resolver_fn = Arc::clone(resolver);
    let global_for_resolve = global.clone();
    let (res_tx, res_rx) = mpsc::channel();
    thread::Builder::new()
        .name("phone-daemon-resolve".to_string())
        .spawn(move || {
            let _ = res_tx.send(resolver_fn(&global_for_resolve));
        })
        .map_err(|err| {
            CliError::runtime(
                "daemon_error",
                format!("failed to spawn warm session resolver thread: {err}"),
            )
        })?;
    match res_rx.recv_timeout(resolve_wait) {
        Ok(res) => res,
        Err(_) => Err(CliError::runtime(
            "timeout",
            "timed out resolving warm device target",
        )),
    }
}

fn acquire_or_open_warm_session(
    state: &Arc<DaemonSharedState>,
    global: &GlobalOptions,
    deadline: Instant,
) -> Result<mpsc::Sender<SessionActorMsg>, CliError> {
    let want_endpoint = EndpointIdentity::from_global(global);
    if state.resolver.is_none() {
        if let Some(existing_tx) = find_reusable_warm_session(state, global, &want_endpoint) {
            return Ok(existing_tx);
        }
    }

    let _ = remaining_before(deadline)?;
    if let Some(resolver) = &state.resolver {
        let (platform, device_id, resolved_endpoint) =
            resolve_warm_target_bounded(resolver, global, deadline)?;
        let _ = remaining_before(deadline)?;
        let expected_endpoint_key = resolved_endpoint.or_else(|| want_endpoint.canonical_key());
        let session_key = global
            .session
            .clone()
            .unwrap_or_else(|| default_session_key(false, platform, &device_id));
        if let Ok(sessions) = state.sessions.lock() {
            if let Some(existing) = sessions.get(&session_key) {
                if existing.device == device_id
                    && existing.platform == platform
                    && existing.endpoint_key == expected_endpoint_key
                    && existing.endpoint == want_endpoint
                {
                    return Ok(existing.tx.clone());
                }
            }
        }
    }

    let init_wait = remaining_before(deadline)?;
    let (cmd_tx, cmd_rx) = mpsc::channel::<SessionActorMsg>();
    let (init_tx, init_rx) =
        mpsc::channel::<Result<(String, String, TargetPlatform, Option<String>), CliError>>();
    let state_for_actor = Arc::clone(state);
    let global_for_actor = global.clone();

    let join = thread::Builder::new()
        .name("phone-daemon-session".to_string())
        .spawn(move || {
            run_warm_session_actor(&state_for_actor, &global_for_actor, &init_tx, &cmd_rx);
        })
        .map_err(|err| {
            CliError::runtime(
                "daemon_error",
                format!("failed to spawn warm session actor thread: {err}"),
            )
        })?;

    let (session_key, device_id, platform, resolved_endpoint_key) =
        match init_rx.recv_timeout(init_wait) {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(_) => {
                drop(cmd_tx);
                return Err(CliError::runtime(
                    "timeout",
                    "timed out opening warm device session",
                ));
            }
        };

    let _ = remaining_before(deadline)?;
    let replaced = {
        let mut sessions = state.sessions.lock().map_err(|_| {
            CliError::runtime("daemon_error", "daemon session registry mutex poisoned")
        })?;
        if let Some(existing) = sessions.get(&session_key) {
            if existing.device == device_id
                && existing.platform == platform
                && existing.endpoint_key == resolved_endpoint_key
                && existing.endpoint == want_endpoint
            {
                drop(cmd_tx);
                let _ = join.join();
                return Ok(existing.tx.clone());
            }
        }
        let tx_clone = cmd_tx.clone();
        let old = sessions.insert(
            session_key,
            WarmSessionHandle {
                device: device_id,
                platform,
                endpoint: want_endpoint,
                endpoint_key: resolved_endpoint_key,
                tx: cmd_tx,
                join: Some(join),
            },
        );
        (old, tx_clone)
    };
    drop(replaced.0);
    Ok(replaced.1)
}

type SessionActorInitResult = Result<(String, String, TargetPlatform, Option<String>), CliError>;

#[allow(clippy::too_many_lines)]
fn run_warm_session_actor(
    state: &DaemonSharedState,
    initial_global: &GlobalOptions,
    init_tx: &mpsc::Sender<SessionActorInitResult>,
    cmd_rx: &mpsc::Receiver<SessionActorMsg>,
) {
    let opened = match (state.opener)(initial_global) {
        Ok(o) => o,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    if let Err(err) = enforce_default_device_lease(&opened.device_id, initial_global) {
        let _ = init_tx.send(Err(err));
        return;
    }

    let session_key = initial_global
        .session
        .clone()
        .unwrap_or_else(|| default_session_key(false, opened.platform, &opened.device_id));
    let endpoint_key = opened
        .endpoint_key
        .or_else(|| EndpointIdentity::from_global(initial_global).canonical_key());

    let mut engine = InteractEngine::new(opened.backend);
    if let Ok(Some(disk)) = load_session_optional(&state.sessions_dir, &session_key) {
        if !disk.cloud && disk.device == opened.device_id && disk.platform == opened.platform {
            if disk.endpoint == endpoint_key {
                let restore_hybrid = disk
                    .snapshot
                    .as_ref()
                    .is_some_and(snapshot_has_vision_elements);
                engine.backend_mut().set_hybrid_vision(restore_hybrid);
                engine.restore_persisted(disk.seq, disk.snapshot);
            } else {
                engine.restore_persisted(disk.seq, None);
            }
        }
    }

    let mut session = WarmSession {
        session_key: session_key.clone(),
        device: opened.device_id.clone(),
        platform: opened.platform,
        endpoint_key: endpoint_key.clone(),
        engine,
    };
    state.record_session_meta(&mut session);

    if init_tx
        .send(Ok((
            session_key,
            opened.device_id,
            opened.platform,
            endpoint_key,
        )))
        .is_err()
    {
        return;
    }

    while let Ok(msg) = cmd_rx.recv() {
        if msg.cancelled.load(Ordering::SeqCst) || Instant::now() >= msg.deadline {
            let _ = msg.reply.send(Err(CliError::runtime(
                "timeout",
                "request deadline expired before warm daemon execution started",
            )));
            continue;
        }

        // INVARIANT: hold the session OS lock across reload, final deadline/lease checks,
        // execution, and save so concurrent direct CLI calls and daemon calls stay serialized.
        let session_lock =
            match SessionLockGuard::acquire(&state.sessions_dir, &session.session_key) {
                Ok(guard) => guard,
                Err(err) => {
                    let _ = msg.reply.send(Err(err));
                    continue;
                }
            };

        if msg.cancelled.load(Ordering::SeqCst) || Instant::now() >= msg.deadline {
            let _ = msg.reply.send(Err(CliError::runtime(
                "timeout",
                "request deadline expired before warm daemon execution started",
            )));
            continue;
        }

        match load_session_optional(&state.sessions_dir, &session.session_key) {
            Ok(Some(disk))
                if !disk.cloud
                    && disk.device == session.device
                    && disk.platform == session.platform =>
            {
                if disk.endpoint == session.endpoint_key {
                    let disk_newer = disk.seq > session.engine.seq();
                    let disk_invalidated = disk.seq == session.engine.seq()
                        && disk.snapshot.is_none()
                        && session.engine.active_snapshot().is_some();
                    if disk_newer || disk_invalidated {
                        let restore_hybrid = disk
                            .snapshot
                            .as_ref()
                            .is_some_and(snapshot_has_vision_elements);
                        session
                            .engine
                            .backend_mut()
                            .set_hybrid_vision(restore_hybrid);
                        session.engine.restore_persisted(disk.seq, disk.snapshot);
                    }
                } else {
                    let next_seq = disk.seq.max(session.engine.seq());
                    if next_seq > session.engine.seq() || session.engine.active_snapshot().is_some()
                    {
                        session.engine.backend_mut().set_hybrid_vision(false);
                        session.engine.restore_persisted(next_seq, None);
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                let _ = msg.reply.send(Err(err));
                continue;
            }
        }

        if msg.cancelled.load(Ordering::SeqCst) || Instant::now() >= msg.deadline {
            let _ = msg.reply.send(Err(CliError::runtime(
                "timeout",
                "request deadline expired while reloading warm daemon session",
            )));
            continue;
        }

        if let Err(err) = crate::lease::enforce_default_device_lease_bounded(
            &session.device,
            &msg.global,
            msg.deadline,
        ) {
            let _ = msg.reply.send(Err(err));
            continue;
        }

        if msg.cancelled.load(Ordering::SeqCst) || Instant::now() >= msg.deadline {
            let _ = msg.reply.send(Err(CliError::runtime(
                "timeout",
                "request deadline expired before warm daemon execution started",
            )));
            continue;
        }

        // INVARIANT: each CLI command is its own turn. The screen can change between commands, so a
        // snapshot kept in memory needs the same live check as one restored from disk.
        session.engine.begin_turn();
        let response = execute_op_on_warm_session(&mut session, &msg.global, msg.op);

        let persisted = PersistedSession {
            key: session.session_key.clone(),
            platform: session.platform,
            device: session.device.clone(),
            endpoint: session.endpoint_key.clone(),
            cloud: false,
            cloud_task_id: None,
            seq: session.engine.seq(),
            snapshot: session.engine.active_snapshot().cloned(),
            screen_size: session.engine.active_snapshot().and_then(|s| s.size),
        };
        let final_response = match save_session(&state.sessions_dir, &persisted) {
            Ok(()) => response,
            Err(save_err) => Err(save_err),
        };

        drop(session_lock);
        state.record_session_meta(&mut session);
        let _ = msg.reply.send(final_response);
    }
}

fn find_reusable_warm_session(
    state: &DaemonSharedState,
    global: &GlobalOptions,
    want_endpoint: &EndpointIdentity,
) -> Option<mpsc::Sender<SessionActorMsg>> {
    if want_endpoint.has_override() {
        return None;
    }

    // Only bypass live device selection when the caller pinned a concrete device;
    // explicit --session without --device still runs normal live selection / ambiguity checks.
    let want_dev = global.device.as_deref()?;
    let sessions = state.sessions.lock().ok()?;

    if let Some(explicit_session) = global.session.as_deref() {
        let h = sessions.get(explicit_session)?;
        if h.device == want_dev
            && global.platform.is_none_or(|p| h.platform == p)
            && h.endpoint == *want_endpoint
        {
            return Some(h.tx.clone());
        }
        return None;
    }

    let candidates: Vec<&WarmSessionHandle> = sessions
        .iter()
        .filter_map(|(session_key, h)| {
            if h.device == want_dev
                && global.platform.is_none_or(|p| h.platform == p)
                && h.endpoint == *want_endpoint
                && *session_key == default_session_key(false, h.platform, &h.device)
            {
                Some(h)
            } else {
                None
            }
        })
        .collect();
    if candidates.len() == 1 {
        return Some(candidates[0].tx.clone());
    }
    None
}

#[allow(clippy::fn_params_excessive_bools)]
fn execute_warm_snapshot_or_read(
    session: &mut WarmSession,
    interactive: bool,
    include_screenshot: bool,
    read_raw: Option<&str>,
    include_som: bool,
    format: OutputFormat,
    include_markdown_field: bool,
) -> Result<DaemonResponseWire, CliError> {
    let read_mode = if let Some(raw) = read_raw {
        SnapshotReadMode::parse(raw)?
    } else if include_som {
        SnapshotReadMode::Hybrid
    } else {
        SnapshotReadMode::Tree
    };
    let want_hybrid = read_mode == SnapshotReadMode::Hybrid;
    session.engine.backend_mut().set_hybrid_vision(want_hybrid);

    let screen = session.engine.state().map_err(map_interact_error)?;
    let hybrid_summary = if want_hybrid {
        session.engine.backend_mut().take_last_hybrid_summary()
    } else {
        None
    };
    let png_opt = if include_screenshot || include_som {
        if let Some(cached) = session.engine.backend_mut().take_last_screenshot_png() {
            Some(cached)
        } else {
            Some(session.engine.backend_mut().screenshot()?)
        }
    } else {
        let _ = session.engine.backend_mut().take_last_screenshot_png();
        None
    };

    let mut out = format_snapshot_output(&screen, interactive, format, include_markdown_field);
    attach_hybrid_vision_metadata(&mut out, read_mode, hybrid_summary.as_ref());

    let screenshot_base64 = if include_screenshot {
        png_opt.as_deref().map(encode_base64)
    } else {
        None
    };
    let som_base64 = if include_som {
        let png = png_opt.as_deref().ok_or_else(|| {
            CliError::runtime("som_error", "missing screenshot for Set-of-Mark rendering")
        })?;
        let som_png = render_som_overlay(png, &screen)?;
        Some(encode_base64(&som_png))
    } else {
        None
    };

    let mut resp = DaemonResponseWire::from_output(out);
    resp.screenshot_base64 = screenshot_base64;
    resp.som_base64 = som_base64;
    resp.seq = Some(screen.seq);
    Ok(resp)
}

#[allow(clippy::too_many_lines)]
fn execute_op_on_warm_session(
    session: &mut WarmSession,
    global: &GlobalOptions,
    op: DaemonOpWire,
) -> Result<DaemonResponseWire, CliError> {
    match op {
        DaemonOpWire::Snapshot {
            interactive,
            include_screenshot,
            read,
            include_som,
        } => execute_warm_snapshot_or_read(
            session,
            interactive,
            include_screenshot,
            read.as_deref(),
            include_som,
            global.output_format(),
            false,
        ),
        DaemonOpWire::Read {
            interactive,
            include_screenshot,
            read,
            include_som,
        } => execute_warm_snapshot_or_read(
            session,
            interactive,
            include_screenshot,
            read.as_deref(),
            include_som,
            global.read_output_format(),
            true,
        ),
        DaemonOpWire::Tap { target } => {
            let screen = active_screen_size(&session.engine);
            let spec = TapSpec {
                target: target.into(),
            };
            let out = crate::backend::execute_engine_tap_with_humanize(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            if let Some(mobile_plat) = session.platform.as_mobile_platform() {
                if let (Some(x), Some(y)) = (
                    out.json["x"].as_i64().and_then(|v| i32::try_from(v).ok()),
                    out.json["y"].as_i64().and_then(|v| i32::try_from(v).ok()),
                ) {
                    let label = out
                        .text
                        .strip_prefix("ok: tapped ")
                        .map_or_else(|| format!("tap ({x}, {y})"), |rest| format!("tap {rest}"));
                    let event = LiveActionEvent::tap("daemon", label, Point { x, y }, screen);
                    record_live_action_event_best_effort(mobile_plat, &session.device, &event);
                }
            }
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::LongTap {
            target,
            duration_ms,
        } => {
            let spec = LongTapSpec {
                target: target.into(),
                duration_ms,
            };
            let out = execute_engine_long_tap(&mut session.engine, &spec)?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::Type {
            text,
            target,
            clear,
            submit,
        } => {
            let screen = active_screen_size(&session.engine);
            let spec = TypeSpec {
                text,
                target: target.map(Into::into),
                clear,
                submit,
            };
            let out = crate::backend::execute_engine_type_with_humanize(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            if let Some(mobile_plat) = session.platform.as_mobile_platform() {
                let label = out.json["ref"].as_str().map_or_else(
                    || {
                        out.json["label"].as_str().map_or_else(
                            || "type text".to_string(),
                            |lbl| format!("type into \"{lbl}\""),
                        )
                    },
                    |r| format!("type into {r}"),
                );
                let event = LiveActionEvent::type_action("daemon", label, None, screen);
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::SwipeCoords {
            start,
            end,
            duration_ms,
        } => {
            let spec = SwipeSpec::Coords {
                start,
                end,
                duration_ms,
            };
            let out = crate::backend::execute_engine_swipe_with_humanize(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::SwipeDirected {
            direction,
            duration_ms,
        } => {
            let dir = Direction::parse(&direction)?;
            let spec = SwipeSpec::Directed {
                direction: dir,
                duration_ms,
            };
            let out = crate::backend::execute_engine_swipe_with_humanize(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::SwipeCatchCoords { start, end, opts } => {
            let spec = crate::cli::SwipeCatchSpec {
                target: crate::cli::SwipeCatchTarget::Coords { start, end },
                opts,
            };
            let out = crate::backend::execute_engine_swipe_catch(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::SwipeCatchDirected { direction, opts } => {
            let dir = Direction::parse(&direction)?;
            let spec = crate::cli::SwipeCatchSpec {
                target: crate::cli::SwipeCatchTarget::Directed { direction: dir },
                opts,
            };
            let out = crate::backend::execute_engine_swipe_catch(
                &mut session.engine,
                &spec,
                global.effective_humanize(),
            )?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::Scroll { direction, amount } => {
            let dir = Direction::parse(&direction)?;
            // Only the macOS backend has a scroll wheel. Touch backends ignore this size.
            let screen =
                active_screen_size(&session.engine).unwrap_or(crate::macos::DEFAULT_MACOS_SCREEN);
            if let Some(res) = session
                .engine
                .backend_mut()
                .scroll_wheel(dir, amount, screen)
            {
                res.map_err(|e| CliError::runtime("driver_error", e))?;
                session.engine.invalidate();
                let out = CommandOutput::ok(
                    format!("ok: scrolled {}", dir.as_str()),
                    json!({
                        "action": "scroll",
                        "direction": dir.as_str(),
                        "amount": amount,
                    }),
                );
                return Ok(DaemonResponseWire::from_output(out));
            }
            let out = crate::backend::execute_engine_scroll_with_humanize(
                &mut session.engine,
                dir,
                amount,
                global.effective_humanize(),
            )?;
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::Press { key } => {
            let out = execute_engine_press(&mut session.engine, &key)?;
            if let Some(mobile_plat) = session.platform.as_mobile_platform() {
                let event = LiveActionEvent::banner("daemon", "press", format!("press {key}"));
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::Open { target } => {
            let out = if session.platform == TargetPlatform::MacOs {
                let resolved = crate::macos::resolve_macos_app_target(&target);
                session
                    .engine
                    .open_app(&resolved, None)
                    .map_err(map_interact_error)?;
                CommandOutput::ok(
                    format!("ok: opened {resolved}"),
                    json!({
                        "action": "open",
                        "target": resolved,
                    }),
                )
            } else {
                execute_engine_open(&mut session.engine, &target)?
            };
            if let Some(mobile_plat) = session.platform.as_mobile_platform() {
                let event =
                    LiveActionEvent::banner("daemon", "open", format_open_action_label(&target));
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
            Ok(DaemonResponseWire::from_output(out))
        }
        DaemonOpWire::Screenshot => {
            let png = session.engine.backend_mut().screenshot()?;
            Ok(DaemonResponseWire {
                ok: true,
                exit_code: Some(0),
                text: None,
                json: None,
                screenshot_base64: Some(encode_base64(&png)),
                som_base64: None,
                seq: Some(session.engine.seq()),
                status: None,
                error: None,
            })
        }
        DaemonOpWire::Ping | DaemonOpWire::Status | DaemonOpWire::Shutdown => Err(
            CliError::runtime("daemon_error", "control op reached device dispatcher"),
        ),
    }
}

/// Sends one raw JSON line to a running daemon socket and returns the raw response line.
///
/// # Errors
///
/// Returns [`CliError`] if connecting, writing, or reading fails.
pub fn send_raw_daemon_line(sock_path: &Path, raw_json_line: &str) -> Result<String, CliError> {
    validate_daemon_socket_path(sock_path)?;
    #[cfg(unix)]
    {
        let mut stream = UnixStream::connect(sock_path).map_err(|err| {
            CliError::runtime(
                "daemon_unavailable",
                format!(
                    "failed to connect to daemon socket {}: {err}",
                    sock_path.display()
                ),
            )
        })?;
        let _ = stream.set_read_timeout(Some(CLIENT_RPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
        stream
            .write_all(raw_json_line.as_bytes())
            .and_then(|()| stream.write_all(b"\n"))
            .and_then(|()| stream.flush())
            .map_err(|err| CliError::runtime("io_error", format!("daemon write failed: {err}")))?;
        let mut reader = BufReader::new(stream);
        read_bounded_daemon_line(&mut reader, MAX_DAEMON_REPLY_BYTES)?.ok_or_else(|| {
            CliError::runtime("daemon_error", "daemon closed connection without replying")
        })
    }
    #[cfg(not(unix))]
    {
        let ep = read_windows_endpoint(sock_path)?;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, ep.port));
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|err| {
                CliError::runtime(
                    "daemon_unavailable",
                    format!(
                        "failed to connect to daemon at 127.0.0.1:{}: {err}",
                        ep.port
                    ),
                )
            })?;
        let _ = stream.set_read_timeout(Some(CLIENT_RPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
        let _ = stream.set_nodelay(true);
        stream
            .write_all(raw_json_line.as_bytes())
            .and_then(|()| stream.write_all(b"\n"))
            .and_then(|()| stream.flush())
            .map_err(|err| CliError::runtime("io_error", format!("daemon write failed: {err}")))?;
        let mut reader = BufReader::new(stream);
        read_bounded_daemon_line(&mut reader, MAX_DAEMON_REPLY_BYTES)?.ok_or_else(|| {
            CliError::runtime("daemon_error", "daemon closed connection without replying")
        })
    }
}

#[cfg(not(unix))]
fn read_windows_endpoint(state_path: &Path) -> Result<WindowsDaemonEndpointFile, CliError> {
    let token_path = windows_token_file_path(state_path)?;
    check_no_symlink_components(&token_path, "daemon auth token")?;
    let raw = fs::read_to_string(&token_path).map_err(|err| {
        CliError::runtime(
            "daemon_unavailable",
            format!("daemon is not running ({}): {err}", token_path.display()),
        )
    })?;
    serde_json::from_str(&raw).map_err(|err| {
        CliError::runtime(
            "daemon_unavailable",
            format!(
                "corrupt daemon endpoint file {}: {err}",
                token_path.display()
            ),
        )
    })
}

fn send_daemon_request(
    sock_path: &Path,
    mut req: DaemonRequestWire,
) -> Result<DaemonResponseWire, CliError> {
    #[cfg(not(unix))]
    {
        let ep = read_windows_endpoint(sock_path)?;
        req.token = Some(ep.token);
    }
    #[cfg(unix)]
    {
        req.token = None;
    }

    let encoded = serde_json::to_string(&req).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to encode daemon request: {err}"),
        )
    })?;
    let line = send_raw_daemon_line(sock_path, &encoded)?;
    let resp: DaemonResponseWire = serde_json::from_str(&line).map_err(|err| {
        CliError::runtime(
            "daemon_error",
            format!("invalid JSON reply from daemon: {err}"),
        )
    })?;
    if !resp.ok {
        if let Some(err_wire) = resp.error {
            return Err(CliError::from(err_wire));
        }
        return Err(CliError::runtime("daemon_error", "daemon request failed"));
    }
    Ok(resp)
}

/// Probes whether a daemon is currently listening and responsive on `sock_path`.
#[must_use]
pub fn probe_daemon_status(sock_path: &Path) -> Option<DaemonStatusPayload> {
    #[cfg(unix)]
    if !sock_path.exists() {
        return None;
    }
    #[cfg(not(unix))]
    if !windows_token_file_path(sock_path)
        .ok()
        .is_some_and(|p| p.exists())
    {
        return None;
    }
    let req = DaemonRequestWire {
        token: None,
        global: DaemonGlobalWire::default(),
        command: DaemonOpWire::Status,
    };
    send_daemon_request(sock_path, req)
        .ok()
        .and_then(|resp| resp.status)
}

fn spawn_detached_daemon_process(
    sock_path: &Path,
    idle_secs: u64,
    direct_adb: bool,
    embedded_usbmuxd: bool,
) -> Result<(), CliError> {
    let exe = std::env::current_exe().map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to resolve current executable path: {err}"),
        )
    })?;
    let mut cmd = Command::new(exe);
    if direct_adb {
        cmd.arg("--direct-adb");
    }
    if embedded_usbmuxd {
        cmd.arg("--embedded-usbmuxd");
    }
    cmd.args(["daemon", "__serve"])
        .args(["--daemon-sock", &sock_path.to_string_lossy()])
        .args(["--idle-secs", &idle_secs.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|err| {
        CliError::runtime(
            "daemon_start_failed",
            format!("failed to spawn background daemon: {err}"),
        )
    })?;

    let deadline = Instant::now() + STARTUP_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = probe_daemon_status(sock_path) {
            if status.running {
                return Ok(());
            }
        }
        if let Ok(Some(exit)) = child.try_wait() {
            if probe_daemon_status(sock_path).is_some() {
                return Ok(());
            }
            return Err(CliError::runtime(
                "daemon_start_failed",
                format!("daemon process exited immediately with status {exit}"),
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }

    Err(CliError::runtime(
        "daemon_start_failed",
        format!(
            "timed out waiting for daemon to listen on {}",
            sock_path.display()
        ),
    ))
}

fn format_daemon_status_text(status: &DaemonStatusPayload) -> String {
    if !status.running {
        return format!("daemon: stopped (socket: {})", status.socket);
    }
    let pid_str = status
        .pid
        .map_or_else(|| "-".to_string(), |p| p.to_string());
    let mut out = format!(
        "daemon: running pid={pid_str} socket={} transport={} uptime={}ms idle={}s requests={} sessions={}",
        status.socket,
        status.transport,
        status.uptime_ms,
        status.idle_secs,
        status.requests_served,
        status.active_sessions.len(),
    );
    for s in &status.active_sessions {
        let _ = write!(
            out,
            "\n  {}  {}  {}  driver={}  seq={}  cached={}  dex={}",
            s.session_key,
            s.platform,
            s.device,
            s.driver,
            s.seq,
            if s.has_cached_snapshot { "yes" } else { "no" },
            if s.android_dex_warm { "warm" } else { "off" },
        );
    }
    out
}

/// Executes `phone daemon <start|stop|status|__serve>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid socket path, start/stop failure, or server error.
#[allow(clippy::too_many_lines)]
pub fn run_daemon_command(
    global: &GlobalOptions,
    action: &DaemonAction,
) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone daemon` is for local devices only (omit --cloud)",
        ));
    }

    match action {
        DaemonAction::Start {
            idle_secs,
            foreground,
        } => {
            let sock_path = resolve_daemon_socket_path(global.daemon_sock.as_deref())?;
            if *foreground {
                let config = DaemonServerConfig {
                    socket_path: sock_path.clone(),
                    idle_secs: *idle_secs,
                    sessions_dir: default_sessions_dir(),
                    opener: None,
                    resolver: None,
                };
                run_daemon_foreground(config)?;
                return Ok(CommandOutput::ok(
                    format!("ok: daemon stopped ({})", sock_path.display()),
                    json!({
                        "action": "start",
                        "foreground": true,
                        "socket": sock_path.to_string_lossy(),
                        "running": false,
                    }),
                ));
            }

            if let Some(status) = probe_daemon_status(&sock_path) {
                let text = format!(
                    "ok: daemon already running (pid={}, socket={})",
                    status.pid.unwrap_or(0),
                    status.socket
                );
                let mut val = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
                if let Value::Object(map) = &mut val {
                    map.insert("action".to_string(), json!("start"));
                    map.insert("alreadyRunning".to_string(), json!(true));
                }
                return Ok(CommandOutput::ok(text, val));
            }

            spawn_detached_daemon_process(
                &sock_path,
                *idle_secs,
                global.direct_adb,
                global.embedded_usbmuxd,
            )?;
            let status = probe_daemon_status(&sock_path).ok_or_else(|| {
                CliError::runtime(
                    "daemon_start_failed",
                    "daemon started but failed status check",
                )
            })?;
            let text = format!(
                "ok: daemon started (pid={}, socket={}, idle={}s)",
                status.pid.unwrap_or(0),
                status.socket,
                status.idle_secs
            );
            let mut val = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut val {
                map.insert("action".to_string(), json!("start"));
                map.insert("alreadyRunning".to_string(), json!(false));
            }
            Ok(CommandOutput::ok(text, val))
        }
        DaemonAction::Stop => {
            let sock_path = resolve_daemon_socket_path(global.daemon_sock.as_deref())?;
            if probe_daemon_status(&sock_path).is_none() {
                return Ok(CommandOutput::ok(
                    format!("ok: daemon is not running ({})", sock_path.display()),
                    json!({
                        "action": "stop",
                        "stopped": false,
                        "wasRunning": false,
                        "socket": sock_path.to_string_lossy(),
                    }),
                ));
            }
            let req = DaemonRequestWire {
                token: None,
                global: DaemonGlobalWire::default(),
                command: DaemonOpWire::Shutdown,
            };
            let _ = send_daemon_request(&sock_path, req)?;
            let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
            while Instant::now() < deadline {
                if probe_daemon_status(&sock_path).is_none() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Ok(CommandOutput::ok(
                format!("ok: daemon stopped ({})", sock_path.display()),
                json!({
                    "action": "stop",
                    "stopped": true,
                    "wasRunning": true,
                    "socket": sock_path.to_string_lossy(),
                }),
            ))
        }
        DaemonAction::Status => {
            let sock_path = resolve_daemon_socket_path(global.daemon_sock.as_deref())?;
            let status = probe_daemon_status(&sock_path).unwrap_or_else(|| DaemonStatusPayload {
                running: false,
                pid: None,
                socket: sock_path.to_string_lossy().into_owned(),
                transport: if cfg!(unix) { "unix" } else { "tcp" }.to_string(),
                uptime_ms: 0,
                idle_secs: 0,
                requests_served: 0,
                active_sessions: Vec::new(),
            });
            let exit_code = if status.running {
                EXIT_OK
            } else {
                EXIT_RUNTIME
            };
            let text = format_daemon_status_text(&status);
            let mut val = serde_json::to_value(&status).unwrap_or_else(|_| json!({}));
            if let Value::Object(map) = &mut val {
                map.insert("ok".to_string(), json!(true));
            }
            Ok(CommandOutput::ok(text, val).with_exit_code(exit_code))
        }
        DaemonAction::Serve { idle_secs } => {
            let socket_path = resolve_daemon_socket_path(global.daemon_sock.as_deref())?;
            let config = DaemonServerConfig {
                socket_path,
                idle_secs: *idle_secs,
                sessions_dir: default_sessions_dir(),
                opener: None,
                resolver: None,
            };
            run_daemon_foreground(config)?;
            Ok(CommandOutput::ok(
                "ok: daemon exited",
                json!({ "running": false }),
            ))
        }
    }
}

/// Routes an eligible local CLI command through the persistent warm daemon when `--daemon`,
/// `PHONE_CLI_DAEMON=1`, or an already-running daemon socket is active.
///
/// Returns `Ok(None)` when the command should execute through the standard one-shot local path.
///
/// # Errors
///
/// Returns [`CliError`] if `--daemon` conflicts with `--cloud` or `--x86sim-bin`, or if the
/// daemon returns an error (including `stale_ref`, `device_leased`, or driver errors).
pub fn maybe_route_via_daemon(
    global: &GlobalOptions,
    command: &CliCommand,
) -> Result<Option<CommandOutput>, CliError> {
    let Some(op) = command_to_daemon_op(command) else {
        return Ok(None);
    };

    if global.cloud {
        if global.daemon {
            return Err(CliError::bad_request(
                "bad_request",
                "--daemon cannot be combined with --cloud; the warm daemon is for local devices only",
            ));
        }
        return Ok(None);
    }

    let env_opt = daemon_env_opt_in();
    let explicit_opt_in = global.daemon || env_opt == Some(true);
    let explicit_opt_out = !global.daemon && env_opt == Some(false);
    if explicit_opt_out {
        return Ok(None);
    }

    if global.x86sim_bin.is_some() {
        if explicit_opt_in {
            return Err(CliError::bad_request(
                "forbidden_override",
                "--x86sim-bin cannot be sent over the daemon socket; configure X86SIM_BIN when starting `phone daemon` or omit --daemon",
            ));
        }
        return Ok(None);
    }

    let sock_path = resolve_daemon_socket_path(global.daemon_sock.as_deref())?;
    let active = if explicit_opt_in {
        if probe_daemon_status(&sock_path).is_none() {
            spawn_detached_daemon_process(
                &sock_path,
                DEFAULT_DAEMON_IDLE_SECS,
                global.direct_adb,
                global.embedded_usbmuxd,
            )?;
        }
        true
    } else {
        probe_daemon_status(&sock_path).is_some()
    };

    if !active {
        return Ok(None);
    }

    let wire_global = DaemonGlobalWire::from_global(global)?;
    let req = DaemonRequestWire {
        token: None,
        global: wire_global,
        command: op,
    };
    let resp = send_daemon_request(&sock_path, req)?;
    let output = finalize_daemon_client_response(command, resp)?;
    Ok(Some(output))
}

fn command_to_daemon_op(command: &CliCommand) -> Option<DaemonOpWire> {
    match command {
        CliCommand::Snapshot {
            interactive,
            read,
            screenshot,
            diff,
            som,
        } if !*diff => Some(DaemonOpWire::Snapshot {
            interactive: *interactive,
            include_screenshot: screenshot.is_some(),
            read: Some(read.as_str().to_string()),
            include_som: som.is_some(),
        }),
        CliCommand::Read {
            interactive,
            read,
            screenshot,
            som,
        } => Some(DaemonOpWire::Read {
            interactive: *interactive,
            include_screenshot: screenshot.is_some(),
            read: Some(read.as_str().to_string()),
            include_som: som.is_some(),
        }),
        CliCommand::Tap(spec) => Some(DaemonOpWire::Tap {
            target: DaemonTargetWire::from(&spec.target),
        }),
        CliCommand::LongTap(spec) => Some(DaemonOpWire::LongTap {
            target: DaemonTargetWire::from(&spec.target),
            duration_ms: spec.duration_ms,
        }),
        CliCommand::Type(spec) => Some(DaemonOpWire::Type {
            text: spec.text.clone(),
            target: spec.target.as_ref().map(DaemonTargetWire::from),
            clear: spec.clear,
            submit: spec.submit,
        }),
        CliCommand::Swipe(SwipeSpec::Coords {
            start,
            end,
            duration_ms,
        }) => Some(DaemonOpWire::SwipeCoords {
            start: *start,
            end: *end,
            duration_ms: *duration_ms,
        }),
        CliCommand::Swipe(SwipeSpec::Directed {
            direction,
            duration_ms,
        }) => Some(DaemonOpWire::SwipeDirected {
            direction: direction.as_str().to_string(),
            duration_ms: *duration_ms,
        }),
        CliCommand::SwipeCatch(spec) => match &spec.target {
            crate::cli::SwipeCatchTarget::Coords { start, end } => {
                Some(DaemonOpWire::SwipeCatchCoords {
                    start: *start,
                    end: *end,
                    opts: spec.opts,
                })
            }
            crate::cli::SwipeCatchTarget::Directed { direction } => {
                Some(DaemonOpWire::SwipeCatchDirected {
                    direction: direction.as_str().to_string(),
                    opts: spec.opts,
                })
            }
        },
        CliCommand::Scroll { direction, amount } => Some(DaemonOpWire::Scroll {
            direction: direction.as_str().to_string(),
            amount: *amount,
        }),
        CliCommand::Press { key } => Some(DaemonOpWire::Press { key: key.clone() }),
        CliCommand::Open { target } => Some(DaemonOpWire::Open {
            target: target.clone(),
        }),
        CliCommand::Screenshot { .. } => Some(DaemonOpWire::Screenshot),
        _ => None,
    }
}

fn finalize_daemon_client_response(
    command: &CliCommand,
    resp: DaemonResponseWire,
) -> Result<CommandOutput, CliError> {
    match command {
        CliCommand::Screenshot { path, base64 } => {
            let b64 = resp.screenshot_base64.ok_or_else(|| {
                CliError::runtime(
                    "daemon_error",
                    "daemon screenshot reply missing base64 data",
                )
            })?;
            let png = decode_base64(&b64).map_err(|err| {
                CliError::runtime(
                    "screenshot_error",
                    format!("invalid screenshot base64: {err}"),
                )
            })?;
            finalize_screenshot_output(&png, path.as_deref(), *base64)
        }
        CliCommand::Snapshot {
            screenshot, som, ..
        }
        | CliCommand::Read {
            screenshot, som, ..
        } if screenshot.is_some() || som.is_some() => {
            let mut out = CommandOutput {
                text: resp.text.unwrap_or_default(),
                json: resp.json.unwrap_or_else(|| json!({})),
                exit_code: resp.exit_code.unwrap_or(0),
                emitted: false,
            };
            let seq = resp.seq.unwrap_or(0);
            if let Some(shot_spec) = screenshot {
                let b64 = resp.screenshot_base64.ok_or_else(|| {
                    CliError::runtime(
                        "daemon_error",
                        "daemon snapshot reply missing screenshot data",
                    )
                })?;
                let png = decode_base64(&b64).map_err(|err| {
                    CliError::runtime(
                        "screenshot_error",
                        format!("invalid screenshot base64: {err}"),
                    )
                })?;
                attach_snapshot_screenshot_from_client(&mut out, seq, &png, shot_spec)?;
            }
            if let Some(som_spec) = som {
                let b64 = resp.som_base64.ok_or_else(|| {
                    CliError::runtime(
                        "daemon_error",
                        "daemon snapshot reply missing Set-of-Mark image data",
                    )
                })?;
                let som_png = decode_base64(&b64).map_err(|err| {
                    CliError::runtime("som_error", format!("invalid SoM image base64: {err}"))
                })?;
                attach_som_overlay(
                    &mut out,
                    seq,
                    &som_png,
                    som_spec.out_path.as_deref(),
                    som_spec.base64,
                )?;
            }
            Ok(out)
        }
        _ => Ok(CommandOutput {
            text: resp.text.unwrap_or_default(),
            json: resp.json.unwrap_or_else(|| json!({})),
            exit_code: resp.exit_code.unwrap_or(0),
            emitted: false,
        }),
    }
}

fn attach_snapshot_screenshot_from_client(
    out: &mut CommandOutput,
    seq: u64,
    png_bytes: &[u8],
    spec: &SnapshotScreenshotSpec,
) -> Result<(), CliError> {
    attach_snapshot_screenshot(out, seq, png_bytes, spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn daemon_status_exits_one_when_stopped_and_preserves_text_and_json() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("daemon.sock");
        let sock_str = sock_path.to_string_lossy().into_owned();
        let global = GlobalOptions {
            daemon_sock: Some(sock_str.clone()),
            ..GlobalOptions::default()
        };

        let out = run_daemon_command(&global, &DaemonAction::Status)
            .expect("daemon status should return CommandOutput when stopped");
        assert_eq!(out.exit_code, EXIT_RUNTIME);
        assert_eq!(out.text, format!("daemon: stopped (socket: {sock_str})"));
        assert_eq!(out.json["running"], json!(false));
        assert_eq!(out.json["socket"], json!(sock_str));

        let envelope = out.to_json_envelope();
        assert_eq!(envelope["ok"], json!(true));
        assert_eq!(envelope["running"], json!(false));
        assert_eq!(envelope["socket"], json!(sock_str));

        let text_code = crate::run_with_args(&[
            "--daemon-sock".to_string(),
            sock_str.clone(),
            "daemon".to_string(),
            "status".to_string(),
        ]);
        assert_eq!(text_code, EXIT_RUNTIME);

        let json_code = crate::run_with_args(&[
            "--json".to_string(),
            "--daemon-sock".to_string(),
            sock_str,
            "daemon".to_string(),
            "status".to_string(),
        ]);
        assert_eq!(json_code, EXIT_RUNTIME);
    }

    #[test]
    fn daemon_status_exits_zero_when_running_and_one_after_stop() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("run").join("daemon.sock");
        let sessions_dir = dir.path().join("sessions");
        let sock_str = sock_path.to_string_lossy().into_owned();

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: None,
            resolver: None,
        })
        .expect("start in-process daemon");

        let global = GlobalOptions {
            daemon_sock: Some(sock_str.clone()),
            ..GlobalOptions::default()
        };

        let out = run_daemon_command(&global, &DaemonAction::Status)
            .expect("daemon status should succeed while running");
        assert_eq!(out.exit_code, EXIT_OK);
        assert!(out.text.starts_with("daemon: running "));
        assert_eq!(out.json["running"], json!(true));
        assert_eq!(out.json["pid"], json!(std::process::id()));

        let envelope = out.to_json_envelope();
        assert_eq!(envelope["ok"], json!(true));
        assert_eq!(envelope["running"], json!(true));
        assert_eq!(envelope["socket"], json!(sock_str));

        let text_code = crate::run_with_args(&[
            "--daemon-sock".to_string(),
            sock_str.clone(),
            "daemon".to_string(),
            "status".to_string(),
        ]);
        assert_eq!(text_code, EXIT_OK);

        let json_code = crate::run_with_args(&[
            "--json".to_string(),
            "--daemon-sock".to_string(),
            sock_str.clone(),
            "daemon".to_string(),
            "status".to_string(),
        ]);
        assert_eq!(json_code, EXIT_OK);

        handle.stop_and_join().expect("clean daemon shutdown");

        let stopped_out = run_daemon_command(&global, &DaemonAction::Status)
            .expect("daemon status should return CommandOutput after stop");
        assert_eq!(stopped_out.exit_code, EXIT_RUNTIME);
        assert_eq!(
            stopped_out.text,
            format!("daemon: stopped (socket: {sock_str})")
        );
        assert_eq!(stopped_out.json["running"], json!(false));
        let stopped_envelope = stopped_out.to_json_envelope();
        assert_eq!(stopped_envelope["ok"], json!(true));
        assert_eq!(stopped_envelope["running"], json!(false));
        assert_eq!(stopped_envelope["socket"], json!(sock_str));
    }
}
