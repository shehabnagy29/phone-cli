//! Local loopback browser Live View (`phone live`) with element overlays, action overlays, and safe control.
//!
//! Serves a self-contained HTML/CSS/JavaScript developer UI strictly on `127.0.0.1:<port>` with:
//! - `GET /` (self-contained UI embedding a per-launch 256-bit CSRF token)
//! - `GET /info` (device metadata, logical screen dimensions, polling interval, read-only state)
//! - `GET /frame.png` (live raw PNG screenshot frames, always clean without overlays)
//! - `GET /snapshot.json` (generational `seq` + `e0..eN` interactive bounding boxes in logical units)
//! - `GET /events` (recent browser and local CLI/MCP action events for visual overlay rendering)
//! - `POST /action` (tap, type, swipe, scroll, press, open with shell-quoted `phone` commands;
//!   disabled when `--read-only` is active)
//! - `POST /stop` (cleanly shuts down the Live View server)
//!
//! All API endpoints require a valid loopback `Host`, matching `Origin` / `Sec-Fetch-Site` when
//! sent, and constant-time verified `X-Phone-Live-Token`. Device calls run serially on a single
//! dedicated OS thread so native iOS runtimes and Android `adb` calls stay deadlock-free.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lusor_drivers::adb::{
    validate_android_text, validate_open_url, validate_package_name, validate_text,
};
use lusor_drivers::interact::{
    parse_snapshot_ref, FillDispatch, InteractBackend, InteractElement, InteractEngine, Point,
    SnapshotScreen, Target,
};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::Platform;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::{
    active_screen_size, gesture_screen_size, is_url_target, map_interact_error,
    open_local_live_device, resolve_app_target, scroll_points_for_direction, single_quote_sh,
    swipe_points_for_direction,
};
use crate::browser_bridge::is_valid_loopback_host;
use crate::cli::{normalize_press_key_name, Direction, GlobalOptions, LiveSpec, OutputFormat};
use crate::device_aliases::{canonical_device_key, write_private_file_atomic};
use crate::output::{
    emit_interactive_notice, is_snapshot_element_interactive, parse_formatted_interactivity,
    short_role, write_stderr_line, write_stdout_line, CliError, CommandOutput, EXIT_BAD_REQUEST,
};

/// Environment variable overriding `~/.phone-cli/live-events` for per-device action events.
pub const LIVE_EVENTS_DIR_ENV: &str = "PHONE_CLI_LIVE_EVENTS_DIR";
/// Maximum number of recent action events retained per device.
pub const MAX_LIVE_EVENT_LINES: usize = 128;
/// Maximum byte size of a per-device JSONL action event log before compaction (64 KiB).
pub const MAX_LIVE_EVENT_FILE_BYTES: u64 = 64 * 1024;
/// Default frame and snapshot polling interval in milliseconds.
pub const DEFAULT_LIVE_INTERVAL_MS: u64 = 500;
/// Minimum allowed `--interval-ms` value in milliseconds.
pub const MIN_LIVE_INTERVAL_MS: u64 = 100;
/// Maximum allowed `--interval-ms` value in milliseconds.
pub const MAX_LIVE_INTERVAL_MS: u64 = 10_000;
/// Maximum accepted HTTP request header section size in bytes (64 KiB).
pub const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// Maximum accepted HTTP header count per request.
pub const MAX_HTTP_HEADERS: usize = 128;
/// Maximum accepted HTTP request body size in bytes (64 KiB).
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
/// Maximum concurrent active HTTP connection worker threads.
pub const MAX_ACTIVE_CONNECTIONS: usize = 32;

const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_READ_POLL_SLICE: Duration = Duration::from_millis(250);
const BUSY_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const DEVICE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const LIVE_EVENTS_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const LIVE_EVENTS_LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);
const DEFAULT_SWIPE_DURATION_MS: u32 = 300;
const DEFAULT_SCROLL_DURATION_MS: u32 = 350;
const DEFAULT_SWIPE_AMOUNT: f64 = 0.65;
const DEFAULT_SCROLL_AMOUNT: f64 = 0.6;
const LIVE_CSP_HEADER: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src blob: data:; connect-src 'self'; frame-ancestors 'none'";
const MAX_ACTION_LABEL_CHARS: usize = 96;
static LIVE_EVENT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Lightweight visual action event rendered as a browser-only overlay in `phone live`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveActionEvent {
    /// Unique monotonic event identifier used for deduplication and `?since=` polling.
    pub id: String,
    /// Unix timestamp in milliseconds when the action ran.
    pub ts_ms: u64,
    /// Event origin (`"live"` for `POST /action`, `"cli"` for external local CLI/MCP commands).
    pub source: String,
    /// Short canonical action verb (`tap`, `type`, `swipe`, `scroll`, `press`, `open`).
    pub action: String,
    /// Concise banner text shown in the browser overlay.
    pub label: String,
    /// Logical tap X coordinate for `tap` or targeted `type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    /// Logical tap Y coordinate for `tap` or targeted `type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    /// Logical start X coordinate for `swipe` or `scroll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x1: Option<i32>,
    /// Logical start Y coordinate for `swipe` or `scroll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y1: Option<i32>,
    /// Logical end X coordinate for `swipe` or `scroll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x2: Option<i32>,
    /// Logical end Y coordinate for `swipe` or `scroll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y2: Option<i32>,
    /// Logical screen width observed when the action executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_width: Option<u32>,
    /// Logical screen height observed when the action executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_height: Option<u32>,
}

fn now_unix_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn next_live_event_id(ts_ms: u64) -> String {
    let seq = LIVE_EVENT_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{ts_ms}-{}-{seq}", std::process::id())
}

/// Formats an `open` action banner label while redacting URL userinfo, query strings, and
/// fragments so sensitive URL tokens are never persisted to local live-event logs.
#[must_use]
pub fn format_open_action_label(target: &str) -> String {
    format!("open {}", redact_open_target_for_log(target))
}

fn is_rfc3986_scheme(scheme: &str) -> bool {
    !scheme.is_empty()
        && scheme.bytes().enumerate().all(|(i, b)| {
            if i == 0 {
                b.is_ascii_alphabetic()
            } else {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
            }
        })
}

fn redact_open_target_for_log(target: &str) -> String {
    let trimmed = target.trim();
    let Some((scheme, after_colon)) = trimmed.split_once(':') else {
        return trimmed.to_string();
    };
    if !is_rfc3986_scheme(scheme) || after_colon.is_empty() {
        return trimmed.to_string();
    }
    let without_fragment = after_colon
        .split_once('#')
        .map_or(after_colon, |(head, _)| head);
    let without_query = without_fragment
        .split_once('?')
        .map_or(without_fragment, |(head, _)| head);
    if let Some(authority_and_path) = without_query.strip_prefix("//") {
        let (authority, path) = match authority_and_path.find('/') {
            Some(idx) => (&authority_and_path[..idx], &authority_and_path[idx..]),
            None => (authority_and_path, ""),
        };
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host_part)| host_part);
        return format!("{scheme}://{host}{path}");
    }
    format!("{scheme}:{without_query}")
}

fn sanitize_event_label(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_ACTION_LABEL_CHARS));
    for ch in raw.chars() {
        let safe = if ch.is_control() { ' ' } else { ch };
        if cleaned.chars().count() >= MAX_ACTION_LABEL_CHARS {
            cleaned.push_str("...");
            break;
        }
        cleaned.push(safe);
    }
    cleaned.trim().to_string()
}

impl LiveActionEvent {
    /// Creates a tap overlay event at logical coordinates `point`.
    #[must_use]
    pub fn tap(
        source: &str,
        label: impl AsRef<str>,
        point: Point,
        screen: Option<ScreenSize>,
    ) -> Self {
        let ts_ms = now_unix_ms();
        Self {
            id: next_live_event_id(ts_ms),
            ts_ms,
            source: source.to_string(),
            action: "tap".to_string(),
            label: sanitize_event_label(label.as_ref()),
            x: Some(point.x),
            y: Some(point.y),
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            screen_width: screen.filter(|s| s.width > 0).map(|s| s.width),
            screen_height: screen.filter(|s| s.height > 0).map(|s| s.height),
        }
    }

    /// Creates a type overlay event with optional resolved target coordinates.
    #[must_use]
    pub fn type_action(
        source: &str,
        label: impl AsRef<str>,
        point: Option<Point>,
        screen: Option<ScreenSize>,
    ) -> Self {
        let ts_ms = now_unix_ms();
        Self {
            id: next_live_event_id(ts_ms),
            ts_ms,
            source: source.to_string(),
            action: "type".to_string(),
            label: sanitize_event_label(label.as_ref()),
            x: point.map(|p| p.x),
            y: point.map(|p| p.y),
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            screen_width: screen.filter(|s| s.width > 0).map(|s| s.width),
            screen_height: screen.filter(|s| s.height > 0).map(|s| s.height),
        }
    }

    /// Creates a directional swipe or scroll trail event from `start` to `end`.
    #[must_use]
    pub fn gesture(
        source: &str,
        action: &str,
        label: impl AsRef<str>,
        start: Point,
        end: Point,
        screen: Option<ScreenSize>,
    ) -> Self {
        let ts_ms = now_unix_ms();
        Self {
            id: next_live_event_id(ts_ms),
            ts_ms,
            source: source.to_string(),
            action: action.to_string(),
            label: sanitize_event_label(label.as_ref()),
            x: None,
            y: None,
            x1: Some(start.x),
            y1: Some(start.y),
            x2: Some(end.x),
            y2: Some(end.y),
            screen_width: screen.filter(|s| s.width > 0).map(|s| s.width),
            screen_height: screen.filter(|s| s.height > 0).map(|s| s.height),
        }
    }

    /// Creates a banner-only event (for `press` or `open`).
    #[must_use]
    pub fn banner(source: &str, action: &str, label: impl AsRef<str>) -> Self {
        let ts_ms = now_unix_ms();
        Self {
            id: next_live_event_id(ts_ms),
            ts_ms,
            source: source.to_string(),
            action: action.to_string(),
            label: sanitize_event_label(label.as_ref()),
            x: None,
            y: None,
            x1: None,
            y1: None,
            x2: None,
            y2: None,
            screen_width: None,
            screen_height: None,
        }
    }
}

/// Resolves the directory used for per-device JSONL live action events
/// (`PHONE_CLI_LIVE_EVENTS_DIR` or `~/.phone-cli/live-events`).
#[must_use]
pub fn default_live_events_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var(LIVE_EVENTS_DIR_ENV) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return resolve_live_events_path(Path::new(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        );
    home.join(".phone-cli").join("live-events")
}

fn resolve_live_events_path(raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| raw.to_path_buf(), |cwd| cwd.join(raw))
    }
}

/// Computes the deterministic per-device JSONL event log path inside `dir`.
#[must_use]
pub fn live_event_file_path(dir: &Path, platform: Platform, device_id: &str) -> PathBuf {
    let prefix = match platform {
        Platform::Ios => "ios",
        Platform::Android => "android",
    };
    let canonical = canonical_device_key(device_id);
    let mut sanitized = String::with_capacity(canonical.len().min(48));
    for b in canonical.bytes() {
        if sanitized.len() >= 48 {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
            sanitized.push(char::from(b));
        } else {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches('_');
    let label = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    let digest = crate::map::sha256_digest(format!("{prefix}\0{canonical}").as_bytes());
    let hash_hex = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    dir.join(format!("{prefix}-{label}-{hash_hex}.jsonl"))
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

fn check_no_event_symlink_components(path: &Path, label: &str) -> Result<(), CliError> {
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

fn set_private_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn ensure_private_events_dir(dir: &Path) -> Result<PathBuf, CliError> {
    let resolved = resolve_live_events_path(dir);
    check_no_event_symlink_components(&resolved, "live events directory")?;
    let mut missing = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        missing.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&cur) {
        if meta.file_type().is_symlink() && !is_macos_system_symlink(&cur) {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing symbolic link at live events ancestor: {}",
                    cur.display()
                ),
            ));
        }
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!("live events ancestor is not a directory: {}", cur.display()),
            ));
        }
    }
    for to_create in missing.into_iter().rev() {
        if let Ok(meta) = fs::symlink_metadata(&to_create) {
            if meta.file_type().is_symlink() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing symbolic link at live events directory: {}",
                        to_create.display()
                    ),
                ));
            }
        }
        if let Err(err) = fs::create_dir(&to_create) {
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", to_create.display()),
                ));
            }
        }
        set_private_mode(&to_create, 0o700).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", to_create.display()),
            )
        })?;
    }
    let meta = fs::symlink_metadata(&resolved).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to inspect {}: {err}", resolved.display()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "live events path must be a real directory: {}",
                resolved.display()
            ),
        ));
    }
    set_private_mode(&resolved, 0o700).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to set 0700 on {}: {err}", resolved.display()),
        )
    })?;
    Ok(resolved)
}

pub(crate) fn live_event_lock_path(jsonl_path: &Path) -> PathBuf {
    let mut lock_os = jsonl_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

fn open_verified_live_event_lock_file(lock_path: &Path) -> Result<File, CliError> {
    match fs::symlink_metadata(lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing non-regular live events lock file: {}",
                        lock_path.display()
                    ),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::runtime(
                "io_error",
                format!("failed to inspect live events lock: {err}"),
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
        CliError::runtime(
            "io_error",
            format!("failed to open live events lock: {err}"),
        )
    })?;

    let file_meta = file.metadata().map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to inspect live events lock: {err}"),
        )
    })?;
    if !file_meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "live events lock is not a regular file: {}",
                lock_path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path_meta = fs::symlink_metadata(lock_path).map_err(|err| {
            CliError::bad_request(
                "unsafe_path",
                format!("live events lock changed during open: {err}"),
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
                    "live events lock target changed during open: {}",
                    lock_path.display()
                ),
            ));
        }
    }
    let _ = set_private_mode(lock_path, 0o600);
    Ok(file)
}

#[derive(Debug)]
pub(crate) struct LiveEventsLock {
    // INVARIANT: holding the open file descriptor retains the OS advisory lock; never unlink the lockfile.
    _file: File,
}

impl LiveEventsLock {
    pub(crate) fn acquire(jsonl_path: &Path) -> Result<Self, CliError> {
        Self::acquire_with_timeout(jsonl_path, LIVE_EVENTS_LOCK_TIMEOUT)
    }

    pub(crate) fn acquire_with_timeout(
        jsonl_path: &Path,
        timeout: Duration,
    ) -> Result<Self, CliError> {
        let lock_path = live_event_lock_path(jsonl_path);
        let mut file = open_verified_live_event_lock_file(&lock_path)?;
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
                    if Instant::now() >= deadline {
                        return Err(CliError::runtime(
                            "busy",
                            format!(
                                "live events lock {} is busy; retry shortly",
                                lock_path.display()
                            ),
                        ));
                    }
                    thread::sleep(LIVE_EVENTS_LOCK_RETRY_DELAY);
                }
                Err(TryLockError::Error(err)) => {
                    return Err(CliError::runtime(
                        "io_error",
                        format!("failed to acquire live events lock: {err}"),
                    ));
                }
            }
        }
    }
}

/// Appends one [`LiveActionEvent`] to the symlink-safe, `0700`/`0600`, bounded JSONL event log
/// for `(platform, device_id)` under `dir`.
///
/// # Errors
///
/// Returns [`CliError`] if `dir` or the target file is a symbolic link, non-regular file, or
/// cannot be written.
pub fn append_live_event_to_dir(
    dir: &Path,
    platform: Platform,
    device_id: &str,
    event: &LiveActionEvent,
) -> Result<(), CliError> {
    let resolved_dir = ensure_private_events_dir(dir)?;
    let path = live_event_file_path(&resolved_dir, platform, device_id);
    let _lock = LiveEventsLock::acquire(&path)?;
    let existing_len = match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!("refusing non-regular live events file: {}", path.display()),
                ));
            }
            meta.len()
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
        Err(err) => {
            return Err(CliError::runtime(
                "io_error",
                format!("failed to inspect {}: {err}", path.display()),
            ));
        }
    };

    let mut line = serde_json::to_string(event).map_err(|err| {
        CliError::runtime("io_error", format!("failed to serialize live event: {err}"))
    })?;
    line.push('\n');

    let compact_threshold = MAX_LIVE_EVENT_FILE_BYTES / 2;
    if existing_len.saturating_add(line.len() as u64) > compact_threshold {
        let mut events = read_live_events_from_dir(&resolved_dir, platform, device_id);
        events.push(event.clone());
        let keep_from = events.len().saturating_sub(MAX_LIVE_EVENT_LINES);
        let mut encoded = String::new();
        for ev in &events[keep_from..] {
            if let Ok(row) = serde_json::to_string(ev) {
                let next_bytes = encoded.len().saturating_add(row.len());
                if (next_bytes as u64) < MAX_LIVE_EVENT_FILE_BYTES {
                    encoded.push_str(&row);
                    encoded.push('\n');
                }
            }
        }
        return write_private_file_atomic(&path, encoded.as_bytes());
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to open {}: {err}", path.display()),
        )
    })?;
    let meta = fs::symlink_metadata(&path).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to verify {}: {err}", path.display()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!("refusing symbolic link at {}", path.display()),
        ));
    }
    let _ = set_private_mode(&path, 0o600);
    file.write_all(line.as_bytes()).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to write {}: {err}", path.display()),
        )
    })?;
    let _ = file.flush();
    Ok(())
}

/// Best-effort helper for CLI/MCP actions to emit a visual overlay event without ever failing or
/// blocking the underlying device action.
pub fn record_live_action_event_best_effort(
    platform: Platform,
    device_id: &str,
    event: &LiveActionEvent,
) {
    let dir = default_live_events_dir();
    let _ = append_live_event_to_dir(&dir, platform, device_id, event);
}

/// Reads recent valid [`LiveActionEvent`] entries from the per-device JSONL file under `dir`.
/// Returns an empty list if the file is absent, unreadable, or a symbolic link.
#[must_use]
pub fn read_live_events_from_dir(
    dir: &Path,
    platform: Platform,
    device_id: &str,
) -> Vec<LiveActionEvent> {
    let resolved_dir = resolve_live_events_path(dir);
    if check_no_event_symlink_components(&resolved_dir, "live events directory").is_err() {
        return Vec::new();
    }
    let path = live_event_file_path(&resolved_dir, platform, device_id);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(&path) else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    let cap = MAX_LIVE_EVENT_FILE_BYTES.saturating_mul(2);
    if file.take(cap).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&raw);
    let mut events = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<LiveActionEvent>(trimmed) {
            events.push(ev);
        }
    }
    if events.len() > MAX_LIVE_EVENT_LINES {
        let drop_n = events.len() - MAX_LIVE_EVENT_LINES;
        events.drain(..drop_n);
    }
    events
}

/// Configuration for [`LiveServer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveServerConfig {
    /// Optional loopback port (`None` or `Some(0)` binds an ephemeral port).
    pub port: Option<u16>,
    /// Polling interval in milliseconds (`100..=10000`).
    pub interval_ms: u64,
    /// Disable `POST /action` when `true`.
    pub read_only: bool,
}

impl Default for LiveServerConfig {
    fn default() -> Self {
        Self {
            port: None,
            interval_ms: DEFAULT_LIVE_INTERVAL_MS,
            read_only: false,
        }
    }
}

/// Ready-state metadata emitted when [`LiveServer`] binds to loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveServerInfo {
    /// Target mobile platform (`"android"` or `"ios"`).
    pub platform: &'static str,
    /// Connected device serial, UDID, or endpoint identifier.
    pub device: String,
    /// Active driver label (`"adb"`, `"native"`, `"wda"`, or test driver).
    pub driver: String,
    /// Bound loopback TCP port.
    pub port: u16,
    /// Loopback URL (`http://127.0.0.1:<port>/`).
    pub url: String,
    /// Whether interactive controls are disabled.
    pub read_only: bool,
    /// Polling interval in milliseconds.
    pub interval_ms: u64,
    /// Per-launch 64-character hex CSRF token.
    pub token: String,
}

impl LiveServerInfo {
    /// Serializes the ready metadata into the canonical `--json` line payload.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "ok": true,
            "mode": "local",
            "platform": self.platform,
            "device": self.device,
            "driver": self.driver,
            "port": self.port,
            "url": self.url,
            "readOnly": self.read_only,
            "intervalMs": self.interval_ms,
            "token": self.token,
        })
    }
}

/// Validated interactive action dispatched by `POST /action`.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveAction {
    /// Tap a generational snapshot ref or logical screen coordinates.
    Tap {
        /// Resolved tap target (`Ref` or `Coords`).
        target: Target,
    },
    /// Type text into the focused field or an optional snapshot ref target.
    Type {
        /// Text to type.
        text: String,
        /// Optional snapshot ref target to tap/fill first.
        target: Option<Target>,
        /// Clear the target field before typing.
        clear: bool,
        /// Press Enter after typing.
        submit: bool,
    },
    /// Swipe by direction and fraction of screen size.
    SwipeDirected {
        /// Finger travel direction.
        direction: Direction,
        /// Fraction of screen dimension in `(0.0, 1.0]`.
        amount: f64,
        /// Swipe duration in milliseconds.
        duration_ms: u32,
    },
    /// Swipe between explicit logical coordinates.
    SwipeCoords {
        /// Starting logical point.
        start: Point,
        /// Ending logical point.
        end: Point,
        /// Swipe duration in milliseconds.
        duration_ms: u32,
    },
    /// Scroll content in a cardinal direction.
    Scroll {
        /// Scroll content direction.
        direction: Direction,
        /// Fraction of screen dimension in `(0.0, 1.0]`.
        amount: f64,
    },
    /// Press a canonical hardware or keyboard key (`back`, `home`, `enter`, ...).
    Press {
        /// Canonical key name.
        key: String,
    },
    /// Launch an app alias, package/bundle ID, or URL.
    Open {
        /// Raw validated open target string.
        target: String,
    },
}

/// Outcome returned by [`LiveDevice::perform_action`].
#[derive(Debug, Clone, PartialEq)]
pub struct LiveActionOutcome {
    /// Short canonical action verb (`tap`, `type`, `swipe`, `scroll`, `press`, `open`).
    pub action: &'static str,
    /// Copyable, shell-quoted `phone ...` CLI command reproducing this action.
    pub command: String,
    /// Optional updated snapshot screen if returned by the device.
    pub screen: Option<SnapshotScreen>,
    /// Optional visual action overlay event for this action.
    pub event: Option<LiveActionEvent>,
}

/// Device abstraction backing [`LiveServer`] for real local devices and deterministic tests.
pub trait LiveDevice {
    /// Returns the target mobile platform (`Android` or `Ios`).
    fn platform(&self) -> Platform;

    /// Returns the connected device serial, UDID, or synthetic test ID.
    fn device_id(&self) -> &str;

    /// Returns the active driver name (`"adb"`, `"native"`, `"wda"`, ...).
    fn driver_name(&self) -> &str;

    /// Returns the most recently observed logical screen size if known.
    fn screen_size(&self) -> Option<ScreenSize>;

    /// Captures raw PNG screenshot bytes from the device.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when capturing the frame fails.
    fn capture_frame(&mut self) -> Result<Vec<u8>, CliError>;

    /// Captures a fresh stamped UI hierarchy snapshot (`seq` + `e0..eN` refs).
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when reading the UI tree fails.
    fn snapshot(&mut self) -> Result<SnapshotScreen, CliError>;

    /// Executes one validated [`LiveAction`] against the device.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] on `stale_ref`, validation error, or driver failure.
    fn perform_action(&mut self, action: &LiveAction) -> Result<LiveActionOutcome, CliError>;
}

/// Thread-safe handle that stops a running [`LiveServer`].
#[derive(Debug, Clone)]
pub struct LiveShutdown {
    addr: SocketAddr,
    flag: Arc<AtomicBool>,
}

impl LiveShutdown {
    /// Signals the accept loop to stop and wakes any blocking `accept()` call on loopback.
    pub fn stop(&self) {
        self.flag.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

struct DeviceMeta {
    platform_enum: Platform,
    platform: &'static str,
    device_id: String,
    driver_name: String,
    screen_size: Option<ScreenSize>,
}

enum DeviceCommand {
    CaptureFrame {
        reply: mpsc::SyncSender<Result<Vec<u8>, CliError>>,
    },
    Snapshot {
        reply: mpsc::SyncSender<Result<SnapshotScreen, CliError>>,
    },
    PerformAction {
        action: LiveAction,
        reply: mpsc::SyncSender<Result<LiveActionOutcome, CliError>>,
    },
}

struct DeviceClient {
    tx: Mutex<Option<mpsc::SyncSender<DeviceCommand>>>,
}

impl DeviceClient {
    fn send_command<T>(
        &self,
        build: impl FnOnce(mpsc::SyncSender<Result<T, CliError>>) -> DeviceCommand,
    ) -> Result<T, CliError> {
        let sender = {
            let guard = self
                .tx
                .lock()
                .map_err(|_| CliError::runtime("device_unavailable", "device channel locked"))?;
            guard.clone()
        };
        let Some(tx) = sender else {
            return Err(CliError::runtime(
                "device_unavailable",
                "Live View device actor has stopped",
            ));
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        match tx.try_send(build(reply_tx)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                return Err(CliError::runtime(
                    "server_busy",
                    "device request queue is full; retry shortly",
                ));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(CliError::runtime(
                    "device_unavailable",
                    "Live View device actor disconnected",
                ));
            }
        }
        match reply_rx.recv_timeout(DEVICE_REPLY_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(CliError::runtime(
                "device_timeout",
                "timed out waiting for device response",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(CliError::runtime(
                "device_unavailable",
                "Live View device actor exited while handling request",
            )),
        }
    }

    fn close(&self) {
        if let Ok(mut guard) = self.tx.lock() {
            let _ = guard.take();
        }
    }
}

struct LiveState {
    device: DeviceClient,
    platform_enum: Platform,
    platform: &'static str,
    device_id: String,
    driver_name: String,
    port: u16,
    read_only: bool,
    interval_ms: u64,
    token: String,
    html_page: String,
    events_dir: PathBuf,
    recent_events: Mutex<VecDeque<LiveActionEvent>>,
    screen_size: Mutex<Option<ScreenSize>>,
    shutdown: Arc<AtomicBool>,
    active_connections: Arc<AtomicUsize>,
}

impl LiveState {
    fn update_screen_size(&self, size: Option<ScreenSize>) {
        if let Some(sz) = size {
            if sz.width > 0 && sz.height > 0 {
                if let Ok(mut guard) = self.screen_size.lock() {
                    *guard = Some(sz);
                }
            }
        }
    }

    fn current_screen_size(&self) -> Option<ScreenSize> {
        self.screen_size.lock().ok().and_then(|g| *g)
    }

    fn record_action_event(&self, event: LiveActionEvent) {
        let _ = append_live_event_to_dir(
            &self.events_dir,
            self.platform_enum,
            &self.device_id,
            &event,
        );
        if let Ok(mut guard) = self.recent_events.lock() {
            guard.push_back(event);
            while guard.len() > MAX_LIVE_EVENT_LINES {
                guard.pop_front();
            }
        }
    }

    fn collect_events(&self, since_id: Option<&str>) -> Vec<LiveActionEvent> {
        let mut combined =
            read_live_events_from_dir(&self.events_dir, self.platform_enum, &self.device_id);
        let mut seen: HashSet<String> = combined.iter().map(|e| e.id.clone()).collect();
        if let Ok(guard) = self.recent_events.lock() {
            for ev in guard.iter() {
                if seen.insert(ev.id.clone()) {
                    combined.push(ev.clone());
                }
            }
        }
        combined.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then_with(|| a.id.cmp(&b.id)));
        if combined.len() > MAX_LIVE_EVENT_LINES {
            let drop_n = combined.len() - MAX_LIVE_EVENT_LINES;
            combined.drain(..drop_n);
        }
        let Some(since) = since_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return combined;
        };
        if let Some(pos) = combined.iter().position(|e| e.id == since) {
            return combined[pos + 1..].to_vec();
        }
        if let Some(since_ts) = since
            .split('-')
            .next()
            .and_then(|raw| raw.parse::<u64>().ok())
        {
            return combined
                .into_iter()
                .filter(|e| (e.ts_ms, e.id.as_str()) > (since_ts, since))
                .collect();
        }
        combined
    }
}

/// Loopback-only HTTP Live View server backed by a single serialized [`LiveDevice`] actor thread.
pub struct LiveServer {
    listener: TcpListener,
    state: Arc<LiveState>,
    info: LiveServerInfo,
    actor_handle: Option<JoinHandle<()>>,
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.state.shutdown.store(true, Ordering::Release);
        self.state.device.close();
        if let Some(handle) = self.actor_handle.take() {
            let _ = handle.join();
        }
    }
}

impl LiveServer {
    /// Binds strictly to `127.0.0.1:<port>` using a `Send` [`LiveDevice`] instance.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if `config.interval_ms` is out of range, CSRF entropy fails,
    /// binding loopback fails, or spawning the device actor fails.
    pub fn bind<D>(device: D, config: LiveServerConfig) -> Result<Self, CliError>
    where
        D: LiveDevice + Send + 'static,
    {
        Self::bind_with_factory(move || Ok(device), config)
    }

    /// Binds strictly to `127.0.0.1:<port>`, constructing the [`LiveDevice`] inside a dedicated
    /// OS thread so non-`Send` native iOS sessions and their runtimes stay owned by one thread.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if validation, device setup, CSRF token generation, or TCP bind fails.
    pub fn bind_with_factory<D, F>(factory: F, config: LiveServerConfig) -> Result<Self, CliError>
    where
        D: LiveDevice + 'static,
        F: FnOnce() -> Result<D, CliError> + Send + 'static,
    {
        validate_live_interval_ms(config.interval_ms)?;
        let token = generate_csrf_token()?;
        let (meta, cmd_tx, actor_handle) = spawn_device_actor(factory)?;

        let bind_addr = SocketAddr::from(([127, 0, 0, 1], config.port.unwrap_or(0)));
        let listener = match TcpListener::bind(bind_addr) {
            Ok(l) => l,
            Err(err) => {
                drop(cmd_tx);
                let _ = actor_handle.join();
                return Err(CliError::runtime(
                    "live_error",
                    format!("failed to bind loopback Live View on {bind_addr}: {err}"),
                ));
            }
        };
        let local_addr = match listener.local_addr() {
            Ok(a) => a,
            Err(err) => {
                drop(cmd_tx);
                let _ = actor_handle.join();
                return Err(CliError::runtime(
                    "live_error",
                    format!("failed to read Live View socket address: {err}"),
                ));
            }
        };
        let port = local_addr.port();
        let url = format!("http://127.0.0.1:{port}/");
        let html_page = render_live_html(&token);

        let info = LiveServerInfo {
            platform: meta.platform,
            device: meta.device_id.clone(),
            driver: meta.driver_name.clone(),
            port,
            url,
            read_only: config.read_only,
            interval_ms: config.interval_ms,
            token: token.clone(),
        };

        let state = Arc::new(LiveState {
            device: DeviceClient {
                tx: Mutex::new(Some(cmd_tx)),
            },
            platform_enum: meta.platform_enum,
            platform: meta.platform,
            device_id: meta.device_id,
            driver_name: meta.driver_name,
            port,
            read_only: config.read_only,
            interval_ms: config.interval_ms,
            token,
            html_page,
            events_dir: default_live_events_dir(),
            recent_events: Mutex::new(VecDeque::new()),
            screen_size: Mutex::new(meta.screen_size),
            shutdown: Arc::new(AtomicBool::new(false)),
            active_connections: Arc::new(AtomicUsize::new(0)),
        });

        Ok(Self {
            listener,
            state,
            info,
            actor_handle: Some(actor_handle),
        })
    }

    /// Returns ready-state metadata for this Live View server.
    #[must_use]
    pub const fn info(&self) -> &LiveServerInfo {
        &self.info
    }

    /// Returns a cloneable handle capable of stopping [`Self::serve`].
    #[must_use]
    pub fn shutdown_handle(&self) -> LiveShutdown {
        LiveShutdown {
            addr: SocketAddr::from(([127, 0, 0, 1], self.info.port)),
            flag: Arc::clone(&self.state.shutdown),
        }
    }

    /// Serves incoming loopback HTTP requests until stopped via [`LiveShutdown::stop`].
    pub fn serve(mut self) {
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        loop {
            if self.state.shutdown.load(Ordering::Acquire) {
                break;
            }
            match self.listener.accept() {
                Ok((mut stream, _peer)) => {
                    if self.state.shutdown.load(Ordering::Acquire) {
                        drop(stream);
                        break;
                    }
                    workers.retain(|h| !h.is_finished());
                    if !try_acquire_connection_slot(&self.state.active_connections) {
                        let _ = stream.set_write_timeout(Some(BUSY_WRITE_TIMEOUT));
                        write_http_json(
                            &mut stream,
                            "503 Service Unavailable",
                            &json!({
                                "ok": false,
                                "code": "server_busy",
                                "error": "too many concurrent Live View connections",
                            }),
                        );
                        continue;
                    }
                    let state = Arc::clone(&self.state);
                    let guard = ActiveConnectionGuard {
                        counter: Arc::clone(&self.state.active_connections),
                    };
                    match thread::Builder::new()
                        .name("phone-live-http".to_string())
                        .spawn(move || {
                            let _slot = guard;
                            handle_connection(stream, &state);
                        }) {
                        Ok(handle) => workers.push(handle),
                        Err(_) => {
                            write_stderr_line("warning: failed to spawn Live View worker thread");
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    if self.state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
        for handle in workers {
            let _ = handle.join();
        }
        self.state.device.close();
        if let Some(handle) = self.actor_handle.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveConnectionGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

fn try_acquire_connection_slot(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= MAX_ACTIVE_CONNECTIONS {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn spawn_device_actor<D, F>(
    factory: F,
) -> Result<(DeviceMeta, mpsc::SyncSender<DeviceCommand>, JoinHandle<()>), CliError>
where
    D: LiveDevice + 'static,
    F: FnOnce() -> Result<D, CliError> + Send + 'static,
{
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<DeviceMeta, CliError>>(1);
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<DeviceCommand>(MAX_ACTIVE_CONNECTIONS + 4);

    let actor_handle = thread::Builder::new()
        .name("phone-live-device".to_string())
        .spawn(move || {
            let mut device = match factory() {
                Ok(dev) => dev,
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };
            let platform_enum = device.platform();
            let platform = match platform_enum {
                Platform::Android => "android",
                Platform::Ios => "ios",
            };
            let meta = DeviceMeta {
                platform_enum,
                platform,
                device_id: device.device_id().to_string(),
                driver_name: device.driver_name().to_string(),
                screen_size: device.screen_size(),
            };
            if init_tx.send(Ok(meta)).is_err() {
                return;
            }
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    DeviceCommand::CaptureFrame { reply } => {
                        let _ = reply.send(device.capture_frame());
                    }
                    DeviceCommand::Snapshot { reply } => {
                        let _ = reply.send(device.snapshot());
                    }
                    DeviceCommand::PerformAction { action, reply } => {
                        let _ = reply.send(device.perform_action(&action));
                    }
                }
            }
        })
        .map_err(|err| {
            CliError::runtime(
                "live_error",
                format!("failed to start Live View device thread: {err}"),
            )
        })?;

    match init_rx.recv() {
        Ok(Ok(meta)) => Ok((meta, cmd_tx, actor_handle)),
        Ok(Err(err)) => {
            drop(cmd_tx);
            let _ = actor_handle.join();
            Err(err)
        }
        Err(_) => {
            drop(cmd_tx);
            let _ = actor_handle.join();
            Err(CliError::runtime(
                "device_unavailable",
                "Live View device thread exited during initialization",
            ))
        }
    }
}

/// Validates `--interval-ms` is within [`MIN_LIVE_INTERVAL_MS`]..=[`MAX_LIVE_INTERVAL_MS`].
///
/// # Errors
///
/// Returns exit-2 [`CliError`] (`bad_request`) when outside `100..=10000`.
pub fn validate_live_interval_ms(interval_ms: u64) -> Result<(), CliError> {
    if (MIN_LIVE_INTERVAL_MS..=MAX_LIVE_INTERVAL_MS).contains(&interval_ms) {
        Ok(())
    } else {
        Err(CliError::bad_request(
            "bad_request",
            format!(
                "--interval-ms must be an integer between {MIN_LIVE_INTERVAL_MS} and {MAX_LIVE_INTERVAL_MS}"
            ),
        ))
    }
}

/// Executes `phone live`, rejecting `--cloud`, binding loopback, flushing the ready line,
/// optionally launching the browser, and serving until interrupted.
///
/// # Errors
///
/// Returns [`CliError`] if `--cloud` is set, options are invalid, or device/bind setup fails.
pub fn run_live(global: &GlobalOptions, spec: &LiveSpec) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "unsupported_mode",
            "`phone live` serves a local loopback Live View for connected iOS and Android devices; for Lusor Cloud Phones, use the hosted Cloud Live View in the Lusor dashboard",
        ));
    }

    validate_live_interval_ms(spec.interval_ms)?;

    let global_owned = global.clone();
    let config = LiveServerConfig {
        port: spec.port,
        interval_ms: spec.interval_ms,
        read_only: spec.read_only,
    };

    let server =
        LiveServer::bind_with_factory(move || open_local_live_device(&global_owned), config)?;
    let info = server.info().clone();
    let payload = info.to_json_value();

    if global.output_format() == OutputFormat::Json {
        let ready_line = serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string());
        let _ = write_stdout_line(&ready_line);
    } else {
        let _ = write_stdout_line(&info.url);
        let mode_note = if info.read_only { " (read-only)" } else { "" };
        emit_interactive_notice(
            &format!(
                "Live View{mode_note} for {} {} ({}) at {}. Press Ctrl-C to stop.",
                info.platform, info.device, info.driver, info.url
            ),
            false,
            false,
        );
    }

    if spec.open {
        if let Err(err) = open_in_default_browser(&info.url) {
            write_stderr_line(&format!("warning: could not open browser: {err}"));
        }
    }

    server.serve();
    Ok(CommandOutput::ok(info.url, payload).mark_emitted())
}

fn open_in_default_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/c", "start", "", url]);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// Generates a 256-bit (64 lowercase hex character) random CSRF token.
///
/// # Errors
///
/// On Unix, returns [`CliError`] if `/dev/urandom` cannot be opened or read.
pub fn generate_csrf_token() -> Result<String, CliError> {
    let bytes = generate_random_bytes()?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(unix)]
fn generate_random_bytes() -> Result<[u8; 32], CliError> {
    let mut file = std::fs::File::open("/dev/urandom").map_err(|err| {
        CliError::runtime(
            "entropy_error",
            format!("failed to open /dev/urandom for Live View CSRF token: {err}"),
        )
    })?;
    let mut buf = [0u8; 32];
    file.read_exact(&mut buf).map_err(|err| {
        CliError::runtime(
            "entropy_error",
            format!("failed to read /dev/urandom for Live View CSRF token: {err}"),
        )
    })?;
    Ok(buf)
}

#[cfg(not(unix))]
fn generate_random_bytes() -> Result<[u8; 32], CliError> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut seed = Vec::with_capacity(96);
    for i in 0u64..4 {
        let rs = RandomState::new();
        let mut h1 = rs.build_hasher();
        h1.write_u64(i);
        seed.extend_from_slice(&h1.finish().to_le_bytes());
        let mut h2 = rs.build_hasher();
        h2.write_u64(i.wrapping_add(0x9E37_79B9_7F4A_7C15));
        seed.extend_from_slice(&h2.finish().to_le_bytes());
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    Ok(crate::map::sha256_digest(&seed))
}

/// Compares two byte slices in constant time with respect to their contents.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Quotes one CLI argument for safe copy-paste in POSIX shells.
#[must_use]
pub fn shell_quote_arg(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@')
        })
    {
        value.to_string()
    } else {
        single_quote_sh(value)
    }
}

/// Executes a [`LiveAction`] against any [`InteractEngine`] and builds a shell-quoted
/// `phone ...` command string.
///
/// # Errors
///
/// Returns [`CliError`] on invalid target/params, `stale_ref`, or driver failure.
pub fn execute_live_action_on_engine<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    action: &LiveAction,
) -> Result<LiveActionOutcome, CliError> {
    match action {
        LiveAction::Tap { target } => execute_live_tap(engine, target),
        LiveAction::Type {
            text,
            target,
            clear,
            submit,
        } => execute_live_type(engine, text, target.as_ref(), *clear, *submit),
        LiveAction::SwipeDirected {
            direction,
            amount,
            duration_ms,
        } => execute_live_swipe_directed(engine, *direction, *amount, *duration_ms),
        LiveAction::SwipeCoords {
            start,
            end,
            duration_ms,
        } => execute_live_swipe_coords(engine, *start, *end, *duration_ms),
        LiveAction::Scroll { direction, amount } => {
            let screen = gesture_screen_size(engine);
            let (start, end) = scroll_points_for_direction(*direction, screen, *amount);
            engine
                .swipe(start, end, DEFAULT_SCROLL_DURATION_MS)
                .map_err(map_interact_error)?;
            let command = if (*amount - DEFAULT_SCROLL_AMOUNT).abs() < 1e-6 {
                format!("phone scroll {}", direction.as_str())
            } else {
                format!(
                    "phone scroll {} --amount {}",
                    direction.as_str(),
                    format_amount(*amount)
                )
            };
            let event = LiveActionEvent::gesture(
                "live",
                "scroll",
                format!("scroll {}", direction.as_str()),
                start,
                end,
                Some(screen),
            );
            Ok(LiveActionOutcome {
                action: "scroll",
                command,
                screen: None,
                event: Some(event),
            })
        }
        LiveAction::Press { key } => {
            match key.as_str() {
                "home" => engine.home().map_err(map_interact_error)?,
                "back" => engine.back().map_err(map_interact_error)?,
                "recent" => engine.recent().map_err(map_interact_error)?,
                other => engine.key(Some(other), None).map_err(map_interact_error)?,
            }
            let event = LiveActionEvent::banner("live", "press", format!("press {key}"));
            Ok(LiveActionOutcome {
                action: "press",
                command: format!("phone press {key}"),
                screen: None,
                event: Some(event),
            })
        }
        LiveAction::Open { target } => {
            let resolved = validate_live_open_target(target, engine.platform())?;
            engine
                .open_app(&resolved, None)
                .map_err(map_interact_error)?;
            let cmd_target = shell_quote_arg(target.trim());
            let event = LiveActionEvent::banner("live", "open", format_open_action_label(target));
            Ok(LiveActionOutcome {
                action: "open",
                command: format!("phone open {cmd_target}"),
                screen: None,
                event: Some(event),
            })
        }
    }
}

fn execute_live_tap<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    target: &Target,
) -> Result<LiveActionOutcome, CliError> {
    let screen = active_screen_size(engine);
    let resolved = engine.tap(target).map_err(map_interact_error)?;
    let (command, label) = match target {
        Target::Ref { r#ref, seq } => {
            let tok = resolved.r#ref.as_deref().unwrap_or(r#ref.as_str());
            let cmd = if let Some(s) = seq {
                format!("phone tap {tok} --seq {s}")
            } else {
                format!("phone tap {tok}")
            };
            let lbl = match resolved.semantic_label.as_deref() {
                Some(sem) if !sem.is_empty() => format!("tap {tok} \"{sem}\""),
                _ => format!("tap {tok}"),
            };
            (cmd, lbl)
        }
        Target::Coords(p) => (
            format!("phone tap {} {}", p.x, p.y),
            format!("tap ({}, {})", p.x, p.y),
        ),
        Target::Selector(_) => (
            format!("phone tap {} {}", resolved.point.x, resolved.point.y),
            format!("tap ({}, {})", resolved.point.x, resolved.point.y),
        ),
    };
    let event = LiveActionEvent::tap("live", label, resolved.point, screen);
    Ok(LiveActionOutcome {
        action: "tap",
        command,
        screen: None,
        event: Some(event),
    })
}

fn execute_live_type<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    text: &str,
    target: Option<&Target>,
    clear: bool,
    submit: bool,
) -> Result<LiveActionOutcome, CliError> {
    let validation = match engine.platform() {
        Platform::Android => validate_android_text(text),
        Platform::Ios => validate_text(text),
    };
    validation.map_err(|err| CliError::bad_request("bad_request", err.to_string()))?;
    let screen = active_screen_size(engine);
    let mut ref_tok: Option<String> = None;
    let mut ref_seq: Option<u64> = None;
    let mut target_point: Option<Point> = None;

    if let Some(t) = target {
        if let Target::Ref { seq, .. } = t {
            ref_seq = *seq;
        }
        let dispatch = engine.fill(t, text, clear).map_err(map_interact_error)?;
        let resolved = match dispatch {
            FillDispatch::SetValue { resolved, .. } | FillDispatch::TapAndType { resolved } => {
                resolved
            }
        };
        target_point = Some(resolved.point);
        ref_tok = resolved.r#ref.or_else(|| match t {
            Target::Ref { r#ref, .. } => Some(r#ref.clone()),
            _ => None,
        });
    } else {
        engine.type_text(text, clear).map_err(map_interact_error)?;
    }

    if submit {
        engine
            .key(Some("Enter"), None)
            .map_err(map_interact_error)?;
    }

    let command = format_type_command(text, ref_tok.as_deref(), ref_seq, clear, submit);
    let label = ref_tok
        .as_deref()
        .map_or_else(|| "type text".to_string(), |r| format!("type into {r}"));
    let event = LiveActionEvent::type_action("live", label, target_point, screen);
    Ok(LiveActionOutcome {
        action: "type",
        command,
        screen: None,
        event: Some(event),
    })
}

fn execute_live_swipe_directed<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    direction: Direction,
    amount: f64,
    duration_ms: u32,
) -> Result<LiveActionOutcome, CliError> {
    let screen = gesture_screen_size(engine);
    let (start, end) = swipe_points_for_direction(direction, screen, amount);
    engine
        .swipe(start, end, duration_ms)
        .map_err(map_interact_error)?;
    let command = if (amount - DEFAULT_SWIPE_AMOUNT).abs() < 1e-6 {
        if duration_ms == DEFAULT_SWIPE_DURATION_MS {
            format!("phone swipe {}", direction.as_str())
        } else {
            format!("phone swipe {} --ms {duration_ms}", direction.as_str())
        }
    } else if duration_ms == DEFAULT_SWIPE_DURATION_MS {
        format!("phone swipe {} {} {} {}", start.x, start.y, end.x, end.y)
    } else {
        format!(
            "phone swipe {} {} {} {} --ms {duration_ms}",
            start.x, start.y, end.x, end.y
        )
    };
    let event = LiveActionEvent::gesture(
        "live",
        "swipe",
        format!("swipe {}", direction.as_str()),
        start,
        end,
        Some(screen),
    );
    Ok(LiveActionOutcome {
        action: "swipe",
        command,
        screen: None,
        event: Some(event),
    })
}

fn execute_live_swipe_coords<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    start: Point,
    end: Point,
    duration_ms: u32,
) -> Result<LiveActionOutcome, CliError> {
    let screen = active_screen_size(engine);
    engine
        .swipe(start, end, duration_ms)
        .map_err(map_interact_error)?;
    let command = if duration_ms == DEFAULT_SWIPE_DURATION_MS {
        format!("phone swipe {} {} {} {}", start.x, start.y, end.x, end.y)
    } else {
        format!(
            "phone swipe {} {} {} {} --ms {duration_ms}",
            start.x, start.y, end.x, end.y
        )
    };
    let event = LiveActionEvent::gesture(
        "live",
        "swipe",
        format!("swipe ({},{})->({},{})", start.x, start.y, end.x, end.y),
        start,
        end,
        screen,
    );
    Ok(LiveActionOutcome {
        action: "swipe",
        command,
        screen: None,
        event: Some(event),
    })
}

fn format_type_command(
    text: &str,
    ref_tok: Option<&str>,
    seq: Option<u64>,
    clear: bool,
    submit: bool,
) -> String {
    let mut parts = vec!["phone".to_string(), "type".to_string()];
    let quoted_text = shell_quote_arg(text);
    if let Some(r) = ref_tok {
        parts.push("--ref".to_string());
        parts.push(r.to_string());
        if let Some(s) = seq {
            parts.push("--seq".to_string());
            parts.push(s.to_string());
        }
    }
    if clear {
        parts.push("--clear".to_string());
    }
    if submit {
        parts.push("--submit".to_string());
    }
    if text.starts_with('-') {
        parts.push("--".to_string());
        parts.push(quoted_text);
    } else {
        parts.insert(2, quoted_text);
    }
    parts.join(" ")
}

fn format_amount(amount: f64) -> String {
    let formatted = format!("{amount:.2}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

/// Validates an `open` target for `POST /action` using the platform's safe URL or app-ID checks.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] when `target` is empty, contains control characters, fails RFC 3986
/// URL validation, or does not resolve to a valid Android package ID or iOS bundle ID.
pub fn validate_live_open_target(target: &str, platform: Platform) -> Result<String, CliError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "open target must not be empty",
        ));
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err(CliError::bad_request(
            "bad_request",
            "open target must not contain NUL or control characters",
        ));
    }

    if is_url_target(trimmed) {
        validate_open_url(trimmed)
            .map_err(|err| CliError::bad_request("bad_request", err.to_string()))?;
        if platform == Platform::Ios {
            let lower = trimmed.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!(
                        "iOS open supports app aliases, bundle IDs, and http(s):// URLs (got \"{trimmed}\")"
                    ),
                ));
            }
        }
        return Ok(trimmed.to_string());
    }

    let resolved = resolve_app_target(trimmed, platform);
    match platform {
        Platform::Android => {
            validate_package_name(&resolved).map_err(|_| {
                CliError::bad_request(
                    "bad_request",
                    format!(
                        "invalid Android open target \"{trimmed}\": expected a known app alias, reverse-DNS package ID, or valid URL"
                    ),
                )
            })?;
        }
        Platform::Ios => {
            if !is_valid_ios_bundle_id(&resolved) {
                return Err(CliError::bad_request(
                    "bad_request",
                    format!(
                        "invalid iOS open target \"{trimmed}\": expected a known app alias, reverse-DNS bundle ID, or http(s):// URL"
                    ),
                ));
            }
        }
    }
    Ok(resolved)
}

fn is_valid_ios_bundle_id(bundle_id: &str) -> bool {
    if bundle_id.is_empty() || bundle_id.len() > 255 {
        return false;
    }
    let mut count = 0usize;
    for seg in bundle_id.split('.') {
        count += 1;
        let Some(&first) = seg.as_bytes().first() else {
            return false;
        };
        if !(first.is_ascii_alphanumeric() || first == b'_') {
            return false;
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return false;
        }
    }
    count >= 2
}

/// Formats a [`SnapshotScreen`] into the `/snapshot.json` (and `409 stale_ref`) JSON envelope.
#[must_use]
pub fn live_snapshot_to_json(screen: &SnapshotScreen) -> Value {
    let native_flags = parse_formatted_interactivity(screen);
    let mut elements = Vec::with_capacity(screen.elements.len());
    let mut interactive_count = 0usize;

    for (idx, element) in
        crate::output::display_elements(screen, native_flags.is_some()).enumerate()
    {
        let el = element.as_ref();
        let interactive = is_snapshot_element_interactive(el, idx, native_flags.as_deref());
        if interactive {
            interactive_count += 1;
        }
        elements.push(live_element_to_json(el, idx, interactive));
    }

    let (screen_width, screen_height) = match screen.size {
        Some(sz) if sz.width > 0 && sz.height > 0 => (Some(sz.width), Some(sz.height)),
        _ => (None, None),
    };

    json!({
        "ok": true,
        "seq": screen.seq,
        "app": screen.app,
        "screenWidth": screen_width,
        "screenHeight": screen_height,
        "elements": elements,
        "interactiveCount": interactive_count,
        "totalCount": screen.elements.len(),
    })
}

fn live_element_to_json(el: &InteractElement, idx: usize, interactive: bool) -> Value {
    let ref_str = el.r#ref.clone().unwrap_or_else(|| format!("e{idx}"));
    let mut obj = serde_json::Map::new();
    obj.insert("ref".to_string(), json!(ref_str));
    obj.insert("role".to_string(), json!(short_role(&el.class)));
    obj.insert("class".to_string(), json!(el.class));
    obj.insert("frame".to_string(), json!(el.frame));
    obj.insert("interactive".to_string(), json!(interactive));
    if let Some(label) = el.semantic_label() {
        obj.insert("label".to_string(), json!(label));
    }
    if let Some(t) = &el.text {
        obj.insert("text".to_string(), json!(t));
    }
    if let Some(d) = &el.desc {
        obj.insert("desc".to_string(), json!(d));
    }
    if let Some(id) = &el.id {
        obj.insert("res".to_string(), json!(id));
    }
    if let Some(v) = &el.value {
        obj.insert("value".to_string(), json!(v));
    }
    if let Some(c) = el.checked {
        obj.insert("checked".to_string(), json!(c));
    }
    if let Some(s) = el.selected {
        obj.insert("selected".to_string(), json!(s));
    }
    if let Some(d) = el.disabled {
        obj.insert("disabled".to_string(), json!(d));
    }
    Value::Object(obj)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawActionRequest {
    action: String,
    r#ref: Option<String>,
    seq: Option<u64>,
    x: Option<i32>,
    y: Option<i32>,
    text: Option<String>,
    clear: Option<bool>,
    submit: Option<bool>,
    direction: Option<String>,
    amount: Option<f64>,
    x1: Option<i32>,
    y1: Option<i32>,
    x2: Option<i32>,
    y2: Option<i32>,
    duration_ms: Option<u32>,
    key: Option<String>,
    target: Option<String>,
}

#[allow(clippy::too_many_lines)]
fn parse_action_request(body: &[u8]) -> Result<LiveAction, CliError> {
    let raw: RawActionRequest = serde_json::from_slice(body).map_err(|err| {
        CliError::bad_request("bad_request", format!("invalid JSON action body: {err}"))
    })?;
    let action_name = raw.action.trim().to_ascii_lowercase();
    match action_name.as_str() {
        "tap" => {
            if raw.text.is_some()
                || raw.clear.is_some()
                || raw.submit.is_some()
                || raw.direction.is_some()
                || raw.amount.is_some()
                || raw.x1.is_some()
                || raw.y1.is_some()
                || raw.x2.is_some()
                || raw.y2.is_some()
                || raw.duration_ms.is_some()
                || raw.key.is_some()
                || raw.target.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "tap only accepts ref (+ optional seq) or x and y",
                ));
            }
            if let Some(r) = raw.r#ref {
                if raw.x.is_some() || raw.y.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "tap cannot combine ref with x/y coordinates",
                    ));
                }
                parse_snapshot_ref(&r, raw.seq)
                    .map_err(|err| CliError::bad_request("invalid_ref", err.to_string()))?;
                Ok(LiveAction::Tap {
                    target: Target::Ref {
                        r#ref: r,
                        seq: raw.seq,
                    },
                })
            } else if let (Some(x), Some(y)) = (raw.x, raw.y) {
                if raw.seq.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "tap cannot combine seq with x/y coordinates",
                    ));
                }
                if x < 0 || y < 0 {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "tap coordinates x and y must be non-negative",
                    ));
                }
                Ok(LiveAction::Tap {
                    target: Target::Coords(Point { x, y }),
                })
            } else {
                Err(CliError::bad_request(
                    "bad_request",
                    "tap requires ref or both x and y coordinates",
                ))
            }
        }
        "type" => {
            if raw.x.is_some()
                || raw.y.is_some()
                || raw.direction.is_some()
                || raw.amount.is_some()
                || raw.x1.is_some()
                || raw.y1.is_some()
                || raw.x2.is_some()
                || raw.y2.is_some()
                || raw.duration_ms.is_some()
                || raw.key.is_some()
                || raw.target.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "type only accepts text and optional ref, seq, clear, and submit",
                ));
            }
            let text = raw
                .text
                .ok_or_else(|| CliError::bad_request("bad_request", "type requires text"))?;
            validate_text(&text)
                .map_err(|err| CliError::bad_request("bad_request", err.to_string()))?;
            let target = if let Some(r) = raw.r#ref {
                parse_snapshot_ref(&r, raw.seq)
                    .map_err(|err| CliError::bad_request("invalid_ref", err.to_string()))?;
                Some(Target::Ref {
                    r#ref: r,
                    seq: raw.seq,
                })
            } else {
                if raw.seq.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "type seq requires ref",
                    ));
                }
                None
            };
            Ok(LiveAction::Type {
                text,
                target,
                clear: raw.clear.unwrap_or(false),
                submit: raw.submit.unwrap_or(false),
            })
        }
        "swipe" => {
            if raw.r#ref.is_some()
                || raw.seq.is_some()
                || raw.x.is_some()
                || raw.y.is_some()
                || raw.text.is_some()
                || raw.clear.is_some()
                || raw.submit.is_some()
                || raw.key.is_some()
                || raw.target.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "swipe only accepts direction (+ optional amount/durationMs) or x1,y1,x2,y2 (+ optional durationMs)",
                ));
            }
            let duration_ms = raw.duration_ms.unwrap_or(DEFAULT_SWIPE_DURATION_MS);
            if !(1..=60_000).contains(&duration_ms) {
                return Err(CliError::bad_request(
                    "bad_request",
                    "durationMs must be an integer between 1 and 60000",
                ));
            }
            if let Some(dir_raw) = raw.direction {
                if raw.x1.is_some() || raw.y1.is_some() || raw.x2.is_some() || raw.y2.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "swipe cannot combine direction with x1,y1,x2,y2",
                    ));
                }
                let direction = Direction::parse(&dir_raw)?;
                let amount = raw.amount.unwrap_or(DEFAULT_SWIPE_AMOUNT);
                if !(amount.is_finite() && amount > 0.0 && amount <= 1.0) {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "amount must be a finite number in (0.0, 1.0]",
                    ));
                }
                Ok(LiveAction::SwipeDirected {
                    direction,
                    amount,
                    duration_ms,
                })
            } else if let (Some(x1), Some(y1), Some(x2), Some(y2)) =
                (raw.x1, raw.y1, raw.x2, raw.y2)
            {
                if raw.amount.is_some() {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "swipe cannot combine amount with explicit coordinates",
                    ));
                }
                if x1 < 0 || y1 < 0 || x2 < 0 || y2 < 0 {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "swipe coordinates must be non-negative",
                    ));
                }
                Ok(LiveAction::SwipeCoords {
                    start: Point { x: x1, y: y1 },
                    end: Point { x: x2, y: y2 },
                    duration_ms,
                })
            } else {
                Err(CliError::bad_request(
                    "bad_request",
                    "swipe requires direction or x1, y1, x2, and y2",
                ))
            }
        }
        "scroll" => {
            if raw.r#ref.is_some()
                || raw.seq.is_some()
                || raw.x.is_some()
                || raw.y.is_some()
                || raw.text.is_some()
                || raw.clear.is_some()
                || raw.submit.is_some()
                || raw.x1.is_some()
                || raw.y1.is_some()
                || raw.x2.is_some()
                || raw.y2.is_some()
                || raw.duration_ms.is_some()
                || raw.key.is_some()
                || raw.target.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "scroll only accepts direction and optional amount",
                ));
            }
            let dir_raw = raw
                .direction
                .ok_or_else(|| CliError::bad_request("bad_request", "scroll requires direction"))?;
            let direction = Direction::parse(&dir_raw)?;
            let amount = raw.amount.unwrap_or(DEFAULT_SCROLL_AMOUNT);
            if !(amount.is_finite() && amount > 0.0 && amount <= 1.0) {
                return Err(CliError::bad_request(
                    "bad_request",
                    "amount must be a finite number in (0.0, 1.0]",
                ));
            }
            Ok(LiveAction::Scroll { direction, amount })
        }
        "press" => {
            if raw.r#ref.is_some()
                || raw.seq.is_some()
                || raw.x.is_some()
                || raw.y.is_some()
                || raw.text.is_some()
                || raw.clear.is_some()
                || raw.submit.is_some()
                || raw.direction.is_some()
                || raw.amount.is_some()
                || raw.x1.is_some()
                || raw.y1.is_some()
                || raw.x2.is_some()
                || raw.y2.is_some()
                || raw.duration_ms.is_some()
                || raw.target.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "press only accepts key",
                ));
            }
            let key_raw = raw
                .key
                .ok_or_else(|| CliError::bad_request("bad_request", "press requires key"))?;
            let key = normalize_press_key_name(&key_raw)?;
            Ok(LiveAction::Press { key })
        }
        "open" => {
            if raw.r#ref.is_some()
                || raw.seq.is_some()
                || raw.x.is_some()
                || raw.y.is_some()
                || raw.text.is_some()
                || raw.clear.is_some()
                || raw.submit.is_some()
                || raw.direction.is_some()
                || raw.amount.is_some()
                || raw.x1.is_some()
                || raw.y1.is_some()
                || raw.x2.is_some()
                || raw.y2.is_some()
                || raw.duration_ms.is_some()
                || raw.key.is_some()
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "open only accepts target",
                ));
            }
            let target = raw
                .target
                .ok_or_else(|| CliError::bad_request("bad_request", "open requires target"))?;
            let trimmed = target.trim();
            if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control)
            {
                return Err(CliError::bad_request(
                    "bad_request",
                    "open target must be non-empty and contain no control characters",
                ));
            }
            Ok(LiveAction::Open {
                target: trimmed.to_string(),
            })
        }
        other => Err(CliError::bad_request(
            "bad_request",
            format!(
                "unknown action \"{other}\": expected tap, type, swipe, scroll, press, or open"
            ),
        )),
    }
}

struct ParsedHttpHead {
    method: String,
    path: String,
    query: Option<String>,
    headers: HashMap<String, Vec<String>>,
    body_prefix: Vec<u8>,
}

enum HeadReadError {
    Closed,
    HeaderTooLarge,
    BadRequest(&'static str),
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n");
    let lf = buf.windows(2).position(|w| w == b"\n\n");
    match (crlf, lf) {
        (Some(a), Some(b)) => {
            if a <= b {
                Some((a, 4))
            } else {
                Some((b, 2))
            }
        }
        (Some(a), None) => Some((a, 4)),
        (None, Some(b)) => Some((b, 2)),
        (None, None) => None,
    }
}

fn read_http_head(
    stream: &mut TcpStream,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<ParsedHttpHead, HeadReadError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let (head_end, sep_len) = loop {
        if let Some(found) = find_header_end(&buf) {
            if found.0 > MAX_HTTP_HEADER_BYTES {
                return Err(HeadReadError::HeaderTooLarge);
            }
            break found;
        }
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(HeadReadError::Closed);
        }
        let budget = (MAX_HTTP_HEADER_BYTES + 4).saturating_sub(buf.len());
        if budget == 0 {
            return Err(HeadReadError::HeaderTooLarge);
        }
        let to_read = budget.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(HeadReadError::Closed);
                }
                return Err(HeadReadError::BadRequest("truncated HTTP request headers"));
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Err(HeadReadError::Closed),
        }
    };

    parse_http_head_bytes(&buf[..head_end], buf[head_end + sep_len..].to_vec())
}

fn parse_http_head_bytes(
    head_bytes: &[u8],
    body_prefix: Vec<u8>,
) -> Result<ParsedHttpHead, HeadReadError> {
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| HeadReadError::BadRequest("HTTP headers must be valid UTF-8"))?;

    let mut lines = head_str.split('\n');
    let Some(first_raw) = lines.next() else {
        return Err(HeadReadError::BadRequest("missing HTTP request line"));
    };
    let first = first_raw.strip_suffix('\r').unwrap_or(first_raw);
    let mut parts = first.split_whitespace();
    let (Some(method), Some(raw_target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadReadError::BadRequest("malformed HTTP request line"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HeadReadError::BadRequest("unsupported HTTP version"));
    }
    let (path_raw, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (raw_target, None),
    };
    let path = path_raw.to_string();
    if !path.starts_with('/') {
        return Err(HeadReadError::BadRequest("request path must start with /"));
    }

    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    let mut header_count = 0usize;
    for raw_line in lines {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        header_count += 1;
        if header_count > MAX_HTTP_HEADERS {
            return Err(HeadReadError::HeaderTooLarge);
        }
        if line.starts_with([' ', '\t']) {
            return Err(HeadReadError::BadRequest("obsolete folded HTTP header"));
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HeadReadError::BadRequest("malformed HTTP header line"));
        };
        let trimmed_name = name.trim();
        if trimmed_name.is_empty()
            || !trimmed_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(HeadReadError::BadRequest("invalid HTTP header name"));
        }
        let trimmed_val = val.trim();
        if trimmed_val
            .bytes()
            .any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            return Err(HeadReadError::BadRequest(
                "HTTP header contains control characters",
            ));
        }
        headers
            .entry(trimmed_name.to_ascii_lowercase())
            .or_default()
            .push(trimmed_val.to_string());
    }

    Ok(ParsedHttpHead {
        method: method.to_string(),
        path,
        query,
        headers,
        body_prefix,
    })
}

fn parse_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == key && !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

fn single_header<'a>(
    headers: &'a HashMap<String, Vec<String>>,
    key: &str,
) -> Result<Option<&'a str>, ()> {
    match headers.get(key) {
        None => Ok(None),
        Some(vals) if vals.len() == 1 => Ok(Some(vals[0].as_str())),
        Some(_) => Err(()),
    }
}

fn parse_framing(
    headers: &HashMap<String, Vec<String>>,
) -> Result<usize, (&'static str, &'static str, &'static str)> {
    let has_te = headers.contains_key("transfer-encoding");
    let has_cl = headers.contains_key("content-length");
    if has_te && has_cl {
        return Err((
            "400 Bad Request",
            "bad_request",
            "cannot combine Transfer-Encoding and Content-Length",
        ));
    }
    if has_te {
        return Err((
            "411 Length Required",
            "unsupported_transfer_encoding",
            "Transfer-Encoding is not supported; send an explicit Content-Length",
        ));
    }
    match single_header(headers, "content-length") {
        Ok(None) => Ok(0),
        Err(()) => Err((
            "400 Bad Request",
            "invalid_content_length",
            "duplicate Content-Length header",
        )),
        Ok(Some(raw)) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err((
                    "400 Bad Request",
                    "invalid_content_length",
                    "Content-Length must be a non-negative integer",
                ));
            }
            let Ok(len) = raw.parse::<usize>() else {
                return Err((
                    "413 Payload Too Large",
                    "payload_too_large",
                    "Content-Length exceeds maximum body size",
                ));
            };
            if len > MAX_HTTP_BODY_BYTES {
                return Err((
                    "413 Payload Too Large",
                    "payload_too_large",
                    "request body exceeds 64 KiB limit",
                ));
            }
            Ok(len)
        }
    }
}

fn read_exact_body(
    stream: &mut TcpStream,
    mut prefix: Vec<u8>,
    content_length: usize,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
    if content_length == 0 {
        return Ok(Vec::new());
    }
    if prefix.len() >= content_length {
        prefix.truncate(content_length);
        return Ok(prefix);
    }
    let remaining = content_length - prefix.len();
    let start = prefix.len();
    prefix.resize(content_length, 0);
    let mut read_total = 0usize;
    while read_total < remaining {
        if shutdown.load(Ordering::Acquire) {
            return Err("server shutting down while reading request body");
        }
        if Instant::now() >= deadline {
            return Err("timed out reading HTTP request body");
        }
        match stream.read(&mut prefix[start + read_total..]) {
            Ok(0) => return Err("request body truncated before Content-Length"),
            Ok(n) => read_total += n,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Err("failed to read HTTP request body"),
        }
    }
    Ok(prefix)
}

fn is_allowed_live_origin(origin: &str, port: u16) -> bool {
    let trimmed = origin.trim();
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port_str)) = rest.rsplit_once(':') else {
        return false;
    };
    if !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]") {
        return false;
    }
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && !(port_str.len() > 1 && port_str.starts_with('0'))
        && port_str.parse::<u16>().ok() == Some(port)
}

fn is_allowed_fetch_site(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.eq_ignore_ascii_case("same-origin") || trimmed.eq_ignore_ascii_case("none")
}

fn check_origin_header(
    headers: &HashMap<String, Vec<String>>,
    port: u16,
) -> Result<(), (&'static str, &'static str)> {
    match single_header(headers, "origin") {
        Ok(None) => Ok(()),
        Ok(Some(origin)) if is_allowed_live_origin(origin, port) => Ok(()),
        _ => Err((
            "forbidden_origin",
            "Origin header does not match this loopback Live View server",
        )),
    }
}

fn check_protected_headers(
    headers: &HashMap<String, Vec<String>>,
    state: &LiveState,
) -> Result<(), (&'static str, &'static str)> {
    check_origin_header(headers, state.port)?;

    match single_header(headers, "sec-fetch-site") {
        Ok(None) => {}
        Ok(Some(site)) if is_allowed_fetch_site(site) => {}
        _ => {
            return Err((
                "forbidden_origin",
                "Sec-Fetch-Site must be same-origin or none",
            ));
        }
    }

    match single_header(headers, "x-phone-live-token") {
        Ok(Some(tok)) if constant_time_eq(tok.trim().as_bytes(), state.token.as_bytes()) => Ok(()),
        _ => Err((
            "forbidden_token",
            "missing or invalid X-Phone-Live-Token header",
        )),
    }
}

#[allow(clippy::too_many_lines)]
fn handle_connection(mut stream: TcpStream, state: &LiveState) {
    let deadline = Instant::now() + HTTP_IO_TIMEOUT;
    let _ = stream.set_read_timeout(Some(HTTP_READ_POLL_SLICE));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let req = match read_http_head(&mut stream, &state.shutdown, deadline) {
        Ok(r) => r,
        Err(HeadReadError::Closed) => return,
        Err(HeadReadError::HeaderTooLarge) => {
            write_http_json(
                &mut stream,
                "431 Request Header Fields Too Large",
                &json!({
                    "ok": false,
                    "code": "header_too_large",
                    "error": "HTTP request headers exceed safety bounds",
                }),
            );
            return;
        }
        Err(HeadReadError::BadRequest(msg)) => {
            write_http_json(
                &mut stream,
                "400 Bad Request",
                &json!({
                    "ok": false,
                    "code": "bad_request",
                    "error": msg,
                }),
            );
            return;
        }
    };

    // INVARIANT: every request validates Host against loopback and the bound port to block DNS rebinding.
    let host_ok = match single_header(&req.headers, "host") {
        Ok(Some(host)) => is_valid_loopback_host(Some(host), state.port),
        _ => false,
    };
    if !host_ok {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "ok": false,
                "code": "forbidden_host",
                "error": "Host header must match loopback address and bound port",
            }),
        );
        return;
    }

    // INVARIANT: every endpoint (including GET /) rejects unexpected or cross-origin Origin headers.
    if let Err((code, msg)) = check_origin_header(&req.headers, state.port) {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "ok": false,
                "code": code,
                "error": msg,
            }),
        );
        return;
    }

    let content_length = match parse_framing(&req.headers) {
        Ok(len) => len,
        Err((status, code, msg)) => {
            write_http_json(
                &mut stream,
                status,
                &json!({
                    "ok": false,
                    "code": code,
                    "error": msg,
                }),
            );
            return;
        }
    };

    if req.path == "/" {
        if req.method != "GET" {
            write_http_json(
                &mut stream,
                "405 Method Not Allowed",
                &json!({
                    "ok": false,
                    "code": "method_not_allowed",
                    "error": "GET required for /",
                }),
            );
            return;
        }
        write_http_html(&mut stream, &state.html_page);
        return;
    }

    let is_protected = matches!(
        req.path.as_str(),
        "/info" | "/frame.png" | "/snapshot.json" | "/events" | "/action" | "/stop"
    );
    if !is_protected {
        write_http_json(
            &mut stream,
            "404 Not Found",
            &json!({
                "ok": false,
                "code": "not_found",
                "error": "unknown Live View endpoint",
            }),
        );
        return;
    }

    if let Err((code, msg)) = check_protected_headers(&req.headers, state) {
        write_http_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "ok": false,
                "code": code,
                "error": msg,
            }),
        );
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/info") => {
            let size = state.current_screen_size();
            write_http_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "platform": state.platform,
                    "device": state.device_id,
                    "driver": state.driver_name,
                    "readOnly": state.read_only,
                    "intervalMs": state.interval_ms,
                    "screenWidth": size.map(|s| s.width),
                    "screenHeight": size.map(|s| s.height),
                }),
            );
        }
        ("GET", "/frame.png") => {
            match state
                .device
                .send_command(|reply| DeviceCommand::CaptureFrame { reply })
            {
                Ok(png) if !png.is_empty() => write_http_png(&mut stream, &png),
                Ok(_) => write_http_json(
                    &mut stream,
                    "502 Bad Gateway",
                    &json!({
                        "ok": false,
                        "code": "screenshot_error",
                        "error": "device returned empty screenshot",
                    }),
                ),
                Err(err) => write_cli_error_response(&mut stream, &err, state),
            }
        }
        ("GET", "/snapshot.json") => {
            match state
                .device
                .send_command(|reply| DeviceCommand::Snapshot { reply })
            {
                Ok(screen) => {
                    state.update_screen_size(screen.size);
                    write_http_json(&mut stream, "200 OK", &live_snapshot_to_json(&screen));
                }
                Err(err) => write_cli_error_response(&mut stream, &err, state),
            }
        }
        ("GET", "/events") => {
            let since = parse_query_param(req.query.as_deref(), "since");
            let events = state.collect_events(since.as_deref());
            write_http_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "device": state.device_id,
                    "events": events,
                }),
            );
        }
        ("POST", "/stop") => {
            write_http_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "stopped": true,
                }),
            );
            let _ = stream.shutdown(Shutdown::Both);
            drop(stream);
            state.shutdown.store(true, Ordering::Release);
            let addr = SocketAddr::from(([127, 0, 0, 1], state.port));
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        }
        ("POST", "/action") => {
            if state.read_only {
                write_http_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "code": "read_only",
                        "error": "Live View is running in --read-only mode",
                    }),
                );
                return;
            }
            let body = match read_exact_body(
                &mut stream,
                req.body_prefix,
                content_length,
                &state.shutdown,
                deadline,
            ) {
                Ok(b) => b,
                Err(msg) => {
                    write_http_json(
                        &mut stream,
                        "400 Bad Request",
                        &json!({
                            "ok": false,
                            "code": "bad_request",
                            "error": msg,
                        }),
                    );
                    return;
                }
            };
            let action = match parse_action_request(&body) {
                Ok(a) => a,
                Err(err) => {
                    write_cli_error_response(&mut stream, &err, state);
                    return;
                }
            };
            match state
                .device
                .send_command(|reply| DeviceCommand::PerformAction { action, reply })
            {
                Ok(outcome) => {
                    if let Some(ref scr) = outcome.screen {
                        state.update_screen_size(scr.size);
                    }
                    let mut resp = serde_json::Map::new();
                    resp.insert("ok".to_string(), json!(true));
                    resp.insert("action".to_string(), json!(outcome.action));
                    resp.insert("command".to_string(), json!(outcome.command));
                    if let Some(ev) = outcome.event {
                        resp.insert("event".to_string(), json!(ev));
                        state.record_action_event(ev);
                    }
                    if let Some(scr) = outcome.screen {
                        resp.insert("screen".to_string(), live_snapshot_to_json(&scr));
                    }
                    write_http_json(&mut stream, "200 OK", &Value::Object(resp));
                }
                Err(err) => write_cli_error_response(&mut stream, &err, state),
            }
        }
        _ => {
            write_http_json(
                &mut stream,
                "405 Method Not Allowed",
                &json!({
                    "ok": false,
                    "code": "method_not_allowed",
                    "error": "HTTP method not allowed for this endpoint",
                }),
            );
        }
    }
}

fn write_cli_error_response(stream: &mut TcpStream, err: &CliError, state: &LiveState) {
    let status = if err.code == "stale_ref" {
        "409 Conflict"
    } else if err.code == "not_found" {
        "404 Not Found"
    } else if err.code == "server_busy" {
        "503 Service Unavailable"
    } else if err.exit_code == EXIT_BAD_REQUEST {
        "400 Bad Request"
    } else {
        "502 Bad Gateway"
    };

    let mut obj = serde_json::Map::new();
    obj.insert("ok".to_string(), json!(false));
    obj.insert("code".to_string(), json!(err.code));
    obj.insert("error".to_string(), json!(err.message));
    if let Some(hint) = &err.hint {
        obj.insert("hint".to_string(), json!(hint));
    }
    if let Some(screen) = &err.screen {
        state.update_screen_size(screen.size);
        obj.insert("screen".to_string(), live_snapshot_to_json(screen));
    }
    write_http_json(stream, status, &Value::Object(obj));
}

fn write_http_json(stream: &mut TcpStream, status: &str, body: &Value) {
    let encoded = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n\r\n\
         {encoded}",
        encoded.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn write_http_png(stream: &mut TcpStream, png: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: image/png\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n\r\n",
        png.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(png);
    let _ = stream.flush();
}

fn write_http_html(stream: &mut TcpStream, html: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Frame-Options: DENY\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: {LIVE_CSP_HEADER}\r\n\
         Connection: close\r\n\r\n",
        html.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(html.as_bytes());
    let _ = stream.flush();
}

fn render_live_html(token: &str) -> String {
    LIVE_HTML_TEMPLATE.replace("__PHONE_LIVE_TOKEN__", token)
}

const LIVE_HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="phone-live-token" content="__PHONE_LIVE_TOKEN__">
<title>phone live</title>
<style>
:root {
  --bg: #0b0d12;
  --panel: #12161f;
  --panel-alt: #181d29;
  --border: #252c3b;
  --text: #e6ebf5;
  --muted: #8b96ad;
  --accent: #38bdf8;
  --accent-soft: rgba(56, 189, 248, 0.16);
  --ok: #34d399;
  --warn: #f59e0b;
  --danger: #f87171;
  --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  --sans: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
}
* { box-sizing: border-box; }
[hidden] { display: none !important; }
html, body {
  margin: 0;
  padding: 0;
  height: 100%;
  background: var(--bg);
  color: var(--text);
  font-family: var(--sans);
  font-size: 13px;
  line-height: 1.4;
}
button, input {
  font-family: inherit;
  font-size: 12px;
  color: var(--text);
}
button {
  background: var(--panel-alt);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 6px 10px;
  cursor: pointer;
  transition: background 120ms ease, border-color 120ms ease;
}
button:hover:not(:disabled) {
  border-color: var(--accent);
  background: #1f2738;
}
button:focus-visible, input:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}
button:disabled, input:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}
button.primary {
  background: #0c4a6e;
  border-color: #0284c7;
}
button.primary:hover:not(:disabled) {
  background: #075985;
}
button.danger {
  background: rgba(248, 113, 113, 0.14);
  border-color: rgba(248, 113, 113, 0.5);
  color: #fca5a5;
}
button.danger:hover:not(:disabled) {
  background: rgba(248, 113, 113, 0.24);
  border-color: var(--danger);
}
input[type="text"] {
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 6px 8px;
  width: 100%;
}
.app {
  display: flex;
  flex-direction: column;
  height: 100vh;
  overflow: hidden;
}
.topbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 16px;
  background: var(--panel);
  border-bottom: 1px solid var(--border);
  flex-wrap: wrap;
}
.brand {
  display: flex;
  align-items: center;
  gap: 10px;
  min-width: 0;
}
.title {
  font-family: var(--mono);
  font-weight: 700;
  font-size: 14px;
  letter-spacing: 0.02em;
}
.pill {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 3px 8px;
  border-radius: 999px;
  background: var(--panel-alt);
  border: 1px solid var(--border);
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
  max-width: 420px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.pill.readonly {
  background: rgba(245, 158, 11, 0.14);
  border-color: rgba(245, 158, 11, 0.5);
  color: #fbbf24;
  font-weight: 600;
}
.dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--ok);
  flex-shrink: 0;
}
.dot.paused { background: var(--warn); }
.dot.err { background: var(--danger); }
.dot.stopped { background: var(--danger); }
.toolbar {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.toggle {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 5px 9px;
  border-radius: 6px;
  background: var(--panel-alt);
  border: 1px solid var(--border);
  cursor: pointer;
  user-select: none;
  font-size: 12px;
}
.workspace {
  flex: 1;
  display: grid;
  grid-template-columns: minmax(0, 1fr) 390px;
  min-height: 0;
}
@media (max-width: 900px) {
  .workspace {
    grid-template-columns: 1fr;
    grid-template-rows: minmax(320px, 1fr) auto;
    overflow-y: auto;
  }
}
.stage-col {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  padding: 16px;
  min-height: 0;
  position: relative;
  overflow: auto;
}
.phone-frame {
  position: relative;
  display: inline-block;
  border-radius: 16px;
  overflow: hidden;
  border: 1px solid var(--border);
  background: #05070b;
  box-shadow: 0 18px 48px rgba(0, 0, 0, 0.55);
  line-height: 0;
}
#screen-img {
  display: block;
  max-height: calc(100vh - 130px);
  max-width: 100%;
  width: auto;
  height: auto;
  user-select: none;
  cursor: crosshair;
}
#screen-img.readonly {
  cursor: default;
}
#overlay-layer {
  position: absolute;
  inset: 0;
  pointer-events: none;
}
.el-box {
  position: absolute;
  border: 1.5px solid rgba(56, 189, 248, 0.78);
  background: rgba(56, 189, 248, 0.08);
  pointer-events: auto;
  cursor: pointer;
  transition: background 90ms ease, border-color 90ms ease;
}
.el-box:hover, .el-box.selected {
  border-color: #7dd3fc;
  background: rgba(56, 189, 248, 0.24);
  z-index: 4;
}
.el-box.readonly {
  cursor: help;
}
.el-tag {
  position: absolute;
  top: 0;
  left: 0;
  background: rgba(11, 13, 18, 0.88);
  color: #7dd3fc;
  font-family: var(--mono);
  font-size: 10px;
  line-height: 1.2;
  padding: 1px 4px;
  border-bottom-right-radius: 4px;
  pointer-events: none;
}
.tap-dot {
  position: absolute;
  width: 16px;
  height: 16px;
  margin-left: -8px;
  margin-top: -8px;
  border-radius: 50%;
  border: 2px solid var(--accent);
  background: rgba(56, 189, 248, 0.3);
  pointer-events: none;
  z-index: 8;
}
#action-overlay-layer {
  position: absolute;
  inset: 0;
  pointer-events: none;
  overflow: hidden;
  z-index: 10;
}
#gesture-svg {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  pointer-events: none;
}
.tap-ring {
  position: absolute;
  width: 28px;
  height: 28px;
  margin-left: -14px;
  margin-top: -14px;
  border-radius: 50%;
  border: 3px solid var(--accent);
  background: rgba(56, 189, 248, 0.22);
  box-shadow: 0 0 12px rgba(56, 189, 248, 0.45);
  pointer-events: none;
  animation: tap-ring-expand 680ms ease-out forwards;
}
.tap-ring.cli {
  border-color: var(--ok);
  background: rgba(52, 211, 153, 0.24);
  box-shadow: 0 0 12px rgba(52, 211, 153, 0.45);
}
@keyframes tap-ring-expand {
  0% { transform: scale(0.45); opacity: 1; }
  70% { transform: scale(1.45); opacity: 0.72; }
  100% { transform: scale(1.9); opacity: 0; }
}
.swipe-trail {
  animation: swipe-trail-fade 900ms ease-out forwards;
}
@keyframes swipe-trail-fade {
  0% { opacity: 0.95; }
  70% { opacity: 0.75; }
  100% { opacity: 0; }
}
.action-banner {
  position: absolute;
  top: 10px;
  left: 50%;
  transform: translateX(-50%);
  z-index: 12;
  pointer-events: none;
  max-width: calc(100% - 20px);
  padding: 5px 11px;
  border-radius: 999px;
  background: rgba(11, 13, 18, 0.88);
  border: 1px solid var(--accent);
  color: var(--text);
  font-family: var(--mono);
  font-size: 11px;
  font-weight: 600;
  line-height: 1.3;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  box-shadow: 0 6px 20px rgba(0, 0, 0, 0.45);
}
.action-banner.cli {
  border-color: var(--ok);
  color: #a7f3d0;
}
.action-banner.stopped {
  background: rgba(127, 29, 29, 0.92);
  border-color: var(--danger);
  color: #fee2e2;
}
#hover-tooltip {
  position: fixed;
  z-index: 20;
  pointer-events: none;
  background: rgba(11, 13, 18, 0.96);
  border: 1px solid var(--accent);
  border-radius: 6px;
  padding: 6px 8px;
  font-family: var(--mono);
  font-size: 11px;
  color: var(--text);
  max-width: 320px;
  display: none;
  white-space: pre-wrap;
  word-break: break-word;
}
.status-bar {
  margin-top: 10px;
  min-height: 20px;
  font-family: var(--mono);
  font-size: 11px;
  color: var(--muted);
  text-align: center;
  max-width: 100%;
  word-break: break-word;
}
.status-bar.err { color: var(--danger); }
.sidebar {
  background: var(--panel);
  border-left: 1px solid var(--border);
  display: flex;
  flex-direction: column;
  min-height: 0;
  overflow-y: auto;
}
.section {
  padding: 12px 14px;
  border-bottom: 1px solid var(--border);
}
.section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 8px;
}
.section-title {
  font-size: 11px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--muted);
}
.btn-grid {
  display: grid;
  grid-template-columns: repeat(4, 1fr);
  gap: 6px;
  margin-bottom: 10px;
}
.input-row {
  display: flex;
  gap: 6px;
  align-items: center;
  margin-bottom: 8px;
}
.check-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 10px;
  font-size: 12px;
  color: var(--muted);
}
.inspector-grid {
  display: grid;
  grid-template-columns: 72px minmax(0, 1fr);
  gap: 4px 8px;
  font-family: var(--mono);
  font-size: 11px;
  margin-bottom: 8px;
}
.inspector-key { color: var(--muted); }
.inspector-val { word-break: break-word; color: var(--text); }
.el-list {
  max-height: 170px;
  overflow-y: auto;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--bg);
}
.el-row {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 5px 8px;
  border-bottom: 1px solid #191e2a;
  font-family: var(--mono);
  font-size: 11px;
  cursor: pointer;
}
.el-row:last-child { border-bottom: none; }
.el-row:hover, .el-row.selected { background: var(--accent-soft); }
.el-row-ref { color: var(--accent); font-weight: 600; flex-shrink: 0; }
.el-row-role { color: var(--muted); flex-shrink: 0; }
.el-row-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.cmd-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 220px;
  overflow-y: auto;
}
.cmd-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 6px 8px;
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 6px;
  font-family: var(--mono);
  font-size: 11px;
}
.cmd-text {
  overflow-x: auto;
  white-space: nowrap;
  flex: 1;
}
.empty {
  color: var(--muted);
  font-size: 12px;
  padding: 6px 2px;
}
.readonly-note {
  background: rgba(245, 158, 11, 0.1);
  border: 1px solid rgba(245, 158, 11, 0.35);
  color: #fbbf24;
  border-radius: 6px;
  padding: 6px 8px;
  font-size: 11px;
  margin-bottom: 8px;
}
</style>
</head>
<body>
<div class="app">
  <header class="topbar">
    <div class="brand">
      <span class="title">phone live</span>
      <span id="device-pill" class="pill">connecting...</span>
      <span id="seq-pill" class="pill"><span id="live-dot" class="dot"></span><span id="seq-text">seq=-</span></span>
      <span id="readonly-badge" class="pill readonly" hidden>READ-ONLY</span>
    </div>
    <div class="toolbar">
      <label class="toggle"><input id="overlay-toggle" type="checkbox" checked> Overlays (e0..eN)</label>
      <button id="pause-btn" type="button">Pause</button>
      <button id="refresh-btn" type="button">Refresh</button>
      <button id="stop-btn" class="danger" type="button">Stop</button>
    </div>
  </header>

  <main class="workspace">
    <section class="stage-col">
      <div id="phone-frame" class="phone-frame">
        <img id="screen-img" alt="Live phone screen">
        <div id="overlay-layer"></div>
        <div id="action-overlay-layer" aria-hidden="true">
          <svg id="gesture-svg"></svg>
        </div>
        <div id="action-banner" class="action-banner" hidden></div>
      </div>
      <div id="status-bar" class="status-bar">Loading device metadata...</div>
    </section>

    <aside class="sidebar">
      <section class="section">
        <div class="section-head">
          <span class="section-title">Quick Controls</span>
        </div>
        <div id="readonly-note" class="readonly-note" hidden>Read-only mode active (--read-only). Interactive controls are disabled.</div>
        <div class="btn-grid">
          <button id="btn-back" type="button">Back</button>
          <button id="btn-home" type="button">Home</button>
          <button id="btn-scroll-up" type="button">Scroll Up</button>
          <button id="btn-scroll-down" type="button">Scroll Down</button>
        </div>
        <div class="input-row">
          <input id="type-input" type="text" placeholder="Type text into focused field or selected ref">
          <button id="btn-type" class="primary" type="button">Send</button>
        </div>
        <div class="check-row">
          <label><input id="type-submit" type="checkbox"> Submit (Enter)</label>
          <label><input id="type-use-ref" type="checkbox"> Use selected ref</label>
        </div>
        <div class="input-row">
          <input id="open-input" type="text" placeholder="Open app alias, bundle/pkg ID, or URL">
          <button id="btn-open" type="button">Open</button>
        </div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">Element Inspector</span>
          <button id="btn-tap-selected" type="button" disabled>Tap Selected</button>
        </div>
        <div id="inspector-body" class="empty">Hover or select an interactive overlay to inspect it.</div>
        <div id="el-list" class="el-list"></div>
      </section>

      <section class="section">
        <div class="section-head">
          <span class="section-title">Command Log</span>
          <div>
            <button id="btn-copy-script" type="button">Copy Script</button>
            <button id="btn-clear-log" type="button">Clear</button>
          </div>
        </div>
        <div id="cmd-list" class="cmd-list">
          <div class="empty">Executed phone commands will appear here.</div>
        </div>
      </section>
    </aside>
  </main>
</div>
<div id="hover-tooltip"></div>

<script>
(function () {
  "use strict";

  const tokenMeta = document.querySelector('meta[name="phone-live-token"]');
  const TOKEN = tokenMeta ? tokenMeta.getAttribute("content") || "" : "";

  const devicePill = document.getElementById("device-pill");
  const liveDot = document.getElementById("live-dot");
  const seqText = document.getElementById("seq-text");
  const readOnlyBadge = document.getElementById("readonly-badge");
  const readOnlyNote = document.getElementById("readonly-note");
  const overlayToggle = document.getElementById("overlay-toggle");
  const pauseBtn = document.getElementById("pause-btn");
  const refreshBtn = document.getElementById("refresh-btn");
  const stopBtn = document.getElementById("stop-btn");
  const screenImg = document.getElementById("screen-img");
  const overlayLayer = document.getElementById("overlay-layer");
  const actionOverlayLayer = document.getElementById("action-overlay-layer");
  const gestureSvg = document.getElementById("gesture-svg");
  const actionBanner = document.getElementById("action-banner");
  const statusBar = document.getElementById("status-bar");
  const tooltip = document.getElementById("hover-tooltip");
  const btnBack = document.getElementById("btn-back");
  const btnHome = document.getElementById("btn-home");
  const btnScrollUp = document.getElementById("btn-scroll-up");
  const btnScrollDown = document.getElementById("btn-scroll-down");
  const typeInput = document.getElementById("type-input");
  const typeSubmit = document.getElementById("type-submit");
  const typeUseRef = document.getElementById("type-use-ref");
  const btnType = document.getElementById("btn-type");
  const openInput = document.getElementById("open-input");
  const btnOpen = document.getElementById("btn-open");
  const btnTapSelected = document.getElementById("btn-tap-selected");
  const inspectorBody = document.getElementById("inspector-body");
  const elList = document.getElementById("el-list");
  const cmdList = document.getElementById("cmd-list");
  const btnCopyScript = document.getElementById("btn-copy-script");
  const btnClearLog = document.getElementById("btn-clear-log");

  let info = null;
  let snapshot = null;
  let selectedElement = null;
  let snapshotEpoch = 0;
  let paused = false;
  let stopped = false;
  let stopInFlight = false;
  let pollTimer = null;
  let pollInFlight = false;
  let activeBlobUrl = null;
  let bannerTimer = null;
  let lastEventId = null;
  const bootTsMs = Date.now();
  const seenEventIds = new Set();
  const commandLog = [];

  function setStatus(msg, isError) {
    statusBar.textContent = msg;
    statusBar.className = isError ? "status-bar err" : "status-bar";
  }

  function updateDot(state) {
    liveDot.className =
      state === "paused"
        ? "dot paused"
        : state === "stopped"
          ? "dot stopped"
          : state === "err"
            ? "dot err"
            : "dot";
  }

  function authHeaders(extra) {
    const headers = { "X-Phone-Live-Token": TOKEN };
    if (extra) {
      Object.keys(extra).forEach(function (k) {
        headers[k] = extra[k];
      });
    }
    return headers;
  }

  function disableAllControls() {
    const controls = [
      overlayToggle,
      pauseBtn,
      refreshBtn,
      stopBtn,
      btnBack,
      btnHome,
      btnScrollUp,
      btnScrollDown,
      typeInput,
      typeSubmit,
      typeUseRef,
      btnType,
      openInput,
      btnOpen,
      btnTapSelected,
    ];
    controls.forEach(function (ctrl) {
      ctrl.disabled = true;
    });
    screenImg.className = "readonly";
  }

  function applyReadOnlyUI(readOnly) {
    readOnlyBadge.hidden = !readOnly;
    readOnlyNote.hidden = !readOnly;
    if (stopped) {
      disableAllControls();
      return;
    }
    screenImg.className = readOnly ? "readonly" : "";
    const controls = [
      btnBack,
      btnHome,
      btnScrollUp,
      btnScrollDown,
      typeInput,
      typeSubmit,
      typeUseRef,
      btnType,
      openInput,
      btnOpen,
    ];
    controls.forEach(function (ctrl) {
      ctrl.disabled = readOnly;
    });
    updateTapSelectedButton();
  }

  function updateTapSelectedButton() {
    const readOnly = Boolean(info && info.readOnly);
    btnTapSelected.disabled = stopped || readOnly || !selectedElement;
  }

  function formatElementLabel(el) {
    return el.label || el.text || el.desc || el.res || "";
  }

  function showTooltip(el, clientX, clientY) {
    const lines = [
      "[" + el.ref + "] " + el.role + (formatElementLabel(el) ? ' "' + formatElementLabel(el) + '"' : ""),
      "frame: [" + el.frame.join(", ") + "]",
    ];
    if (el.res) {
      lines.push("res: " + el.res);
    }
    tooltip.textContent = lines.join("\n");
    tooltip.style.display = "block";
    const pad = 12;
    const x = Math.min(window.innerWidth - 330, clientX + pad);
    const y = Math.min(window.innerHeight - 90, clientY + pad);
    tooltip.style.left = Math.max(8, x) + "px";
    tooltip.style.top = Math.max(8, y) + "px";
  }

  function hideTooltip() {
    tooltip.style.display = "none";
  }

  function renderInspector(el) {
    inspectorBody.replaceChildren();
    if (!el) {
      inspectorBody.className = "empty";
      inspectorBody.textContent = "Hover or select an interactive overlay to inspect it.";
      return;
    }
    inspectorBody.className = "inspector-grid";
    const rows = [
      ["ref", el.ref],
      ["role", el.role],
      ["label", formatElementLabel(el) || "-"],
      ["class", el.class || "-"],
      ["frame", "[" + el.frame.join(", ") + "]"],
    ];
    if (el.res) rows.push(["res", el.res]);
    if (el.value) rows.push(["value", el.value]);
    const states = [];
    if (el.checked) states.push("checked");
    if (el.selected) states.push("selected");
    if (el.disabled) states.push("disabled");
    if (states.length > 0) rows.push(["state", states.join(", ")]);

    rows.forEach(function (pair) {
      const k = document.createElement("div");
      k.className = "inspector-key";
      k.textContent = pair[0];
      const v = document.createElement("div");
      v.className = "inspector-val";
      v.textContent = pair[1];
      inspectorBody.appendChild(k);
      inspectorBody.appendChild(v);
    });
  }

  function selectElement(el) {
    selectedElement = el;
    renderSelection();
  }

  function renderSelection() {
    updateTapSelectedButton();
    renderInspector(findElementByRef(selectedElement?.ref));
    renderOverlays();
    renderElementList();
  }

  function renderOverlays() {
    overlayLayer.replaceChildren();
    if (!overlayToggle.checked || !snapshot || !snapshot.screenWidth || !snapshot.screenHeight) {
      return;
    }
    const sw = snapshot.screenWidth;
    const sh = snapshot.screenHeight;
    const readOnly = Boolean(info && info.readOnly);

    snapshot.elements.forEach(function (el) {
      if (!el.interactive || !Array.isArray(el.frame) || el.frame.length !== 4) {
        return;
      }
      const x = el.frame[0];
      const y = el.frame[1];
      const w = el.frame[2];
      const h = el.frame[3];
      if (w <= 0 || h <= 0) {
        return;
      }
      const left = Math.max(0, Math.min(100, (x / sw) * 100));
      const top = Math.max(0, Math.min(100, (y / sh) * 100));
      const width = Math.max(0, Math.min(100 - left, (w / sw) * 100));
      const height = Math.max(0, Math.min(100 - top, (h / sh) * 100));
      if (width <= 0 || height <= 0) {
        return;
      }

      const box = document.createElement("div");
      box.className = "el-box" + (readOnly ? " readonly" : "") + (selectedElement?.ref === el.ref ? " selected" : "");
      box.style.left = left.toFixed(3) + "%";
      box.style.top = top.toFixed(3) + "%";
      box.style.width = width.toFixed(3) + "%";
      box.style.height = height.toFixed(3) + "%";

      const tag = document.createElement("span");
      tag.className = "el-tag";
      tag.textContent = el.ref;
      box.appendChild(tag);

      box.addEventListener("mouseenter", function (ev) {
        showTooltip(el, ev.clientX, ev.clientY);
        renderInspector(el);
      });
      box.addEventListener("mousemove", function (ev) {
        showTooltip(el, ev.clientX, ev.clientY);
      });
      box.addEventListener("mouseleave", function () {
        hideTooltip();
        const cur = findElementByRef(selectedElement?.ref);
        renderInspector(cur);
      });
      box.addEventListener("click", function (ev) {
        ev.stopPropagation();
        selectElement(el);
        if (!readOnly && !stopped) {
          sendAction({ action: "tap", ref: el.ref, seq: snapshot.seq });
        }
      });

      overlayLayer.appendChild(box);
    });
  }

  function findElementByRef(refName) {
    if (!refName || !snapshot || !Array.isArray(snapshot.elements)) {
      return null;
    }
    for (let i = 0; i < snapshot.elements.length; i += 1) {
      if (snapshot.elements[i].ref === refName) {
        return snapshot.elements[i];
      }
    }
    return null;
  }

  function renderElementList() {
    elList.replaceChildren();
    if (!snapshot || !Array.isArray(snapshot.elements)) {
      return;
    }
    const items = snapshot.elements.filter(function (el) {
      return el.interactive;
    });
    if (items.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "No interactive elements in current snapshot.";
      elList.appendChild(empty);
      return;
    }
    const readOnly = Boolean(info && info.readOnly);
    items.forEach(function (el) {
      const row = document.createElement("div");
      row.className = "el-row" + (selectedElement?.ref === el.ref ? " selected" : "");

      const refSpan = document.createElement("span");
      refSpan.className = "el-row-ref";
      refSpan.textContent = el.ref;

      const roleSpan = document.createElement("span");
      roleSpan.className = "el-row-role";
      roleSpan.textContent = el.role;

      const labelSpan = document.createElement("span");
      labelSpan.className = "el-row-label";
      labelSpan.textContent = formatElementLabel(el) || "(unlabeled)";

      row.appendChild(refSpan);
      row.appendChild(roleSpan);
      row.appendChild(labelSpan);

      row.addEventListener("click", function () {
        selectElement(el);
      });
      row.addEventListener("dblclick", function () {
        if (!readOnly && !stopped) {
          sendAction({ action: "tap", ref: el.ref, seq: snapshot.seq });
        }
      });
      elList.appendChild(row);
    });
  }

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () {
        setStatus("Copied to clipboard.", false);
      }).catch(function () {
        setStatus("Clipboard write blocked by browser.", true);
      });
    } else {
      setStatus("Clipboard API unavailable in this browser context.", true);
    }
  }

  function renderCommandLog() {
    cmdList.replaceChildren();
    if (commandLog.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = "Executed phone commands will appear here.";
      cmdList.appendChild(empty);
      return;
    }
    commandLog.forEach(function (cmd) {
      const row = document.createElement("div");
      row.className = "cmd-row";
      const code = document.createElement("span");
      code.className = "cmd-text";
      code.textContent = cmd;
      const copyBtn = document.createElement("button");
      copyBtn.type = "button";
      copyBtn.textContent = "Copy";
      copyBtn.addEventListener("click", function () {
        copyText(cmd);
      });
      row.appendChild(code);
      row.appendChild(copyBtn);
      cmdList.appendChild(row);
    });
  }

  function appendCommand(cmd) {
    if (!cmd) return;
    commandLog.push(cmd);
    renderCommandLog();
  }

  function showTapMarker(relX, relY, source) {
    const ring = document.createElement("div");
    ring.className = source === "cli" ? "tap-ring cli" : "tap-ring";
    ring.style.left = (relX * 100).toFixed(2) + "%";
    ring.style.top = (relY * 100).toFixed(2) + "%";
    actionOverlayLayer.appendChild(ring);
    window.setTimeout(function () {
      if (ring.parentNode) {
        ring.parentNode.removeChild(ring);
      }
    }, 720);
  }

  function showSwipeTrail(x1, y1, x2, y2, sw, sh, source) {
    if (!sw || !sh || !gestureSvg) return;
    const ns = gestureSvg.namespaceURI;
    if (!ns) return;
    gestureSvg.setAttribute("viewBox", "0 0 " + sw + " " + sh);
    const strokeColor = source === "cli" ? "#34d399" : "#38bdf8";
    const unit = Math.max(3, Math.round(Math.min(sw, sh) * 0.014));
    const group = document.createElementNS(ns, "g");
    group.setAttribute("class", "swipe-trail");

    const line = document.createElementNS(ns, "line");
    line.setAttribute("x1", String(x1));
    line.setAttribute("y1", String(y1));
    line.setAttribute("x2", String(x2));
    line.setAttribute("y2", String(y2));
    line.setAttribute("stroke", strokeColor);
    line.setAttribute("stroke-width", String(unit));
    line.setAttribute("stroke-linecap", "round");
    group.appendChild(line);

    const startDot = document.createElementNS(ns, "circle");
    startDot.setAttribute("cx", String(x1));
    startDot.setAttribute("cy", String(y1));
    startDot.setAttribute("r", String(unit * 1.1));
    startDot.setAttribute("fill", strokeColor);
    group.appendChild(startDot);

    const dx = x2 - x1;
    const dy = y2 - y1;
    const dist = Math.hypot(dx, dy);
    if (dist > 1) {
      const ux = dx / dist;
      const uy = dy / dist;
      const headLen = unit * 3.2;
      const headW = unit * 1.7;
      const bx = x2 - ux * headLen;
      const by = y2 - uy * headLen;
      const px = -uy * headW;
      const py = ux * headW;
      const arrow = document.createElementNS(ns, "polygon");
      arrow.setAttribute(
        "points",
        x2.toFixed(1) + "," + y2.toFixed(1) + " " +
        (bx + px).toFixed(1) + "," + (by + py).toFixed(1) + " " +
        (bx - px).toFixed(1) + "," + (by - py).toFixed(1)
      );
      arrow.setAttribute("fill", strokeColor);
      group.appendChild(arrow);
    }

    gestureSvg.appendChild(group);
    window.setTimeout(function () {
      if (group.parentNode) {
        group.parentNode.removeChild(group);
      }
    }, 950);
  }

  function showActionBanner(text, variant, persist) {
    if (bannerTimer !== null) {
      window.clearTimeout(bannerTimer);
      bannerTimer = null;
    }
    actionBanner.textContent = text;
    actionBanner.className =
      variant === "stopped"
        ? "action-banner stopped"
        : variant === "cli"
          ? "action-banner cli"
          : "action-banner";
    actionBanner.hidden = false;
    if (!persist) {
      bannerTimer = window.setTimeout(function () {
        if (!stopped) {
          actionBanner.hidden = true;
        }
        bannerTimer = null;
      }, 2200);
    }
  }

  function renderActionEvent(ev) {
    if (!ev || !ev.id || seenEventIds.has(ev.id)) {
      return;
    }
    seenEventIds.add(ev.id);
    if (seenEventIds.size > 256) {
      const firstKey = seenEventIds.values().next().value;
      if (firstKey !== undefined) {
        seenEventIds.delete(firstKey);
      }
    }
    const sw = ev.screenWidth || (snapshot && snapshot.screenWidth) || (info && info.screenWidth);
    const sh = ev.screenHeight || (snapshot && snapshot.screenHeight) || (info && info.screenHeight);
    if (typeof ev.x === "number" && typeof ev.y === "number" && sw && sh) {
      const relX = Math.max(0, Math.min(1, ev.x / sw));
      const relY = Math.max(0, Math.min(1, ev.y / sh));
      showTapMarker(relX, relY, ev.source);
    }
    if (
      typeof ev.x1 === "number" &&
      typeof ev.y1 === "number" &&
      typeof ev.x2 === "number" &&
      typeof ev.y2 === "number" &&
      sw &&
      sh
    ) {
      showSwipeTrail(ev.x1, ev.y1, ev.x2, ev.y2, sw, sh, ev.source);
    }
    if (ev.label && !stopped) {
      const prefix = ev.source === "cli" ? "[cli] " : "";
      showActionBanner(prefix + ev.label, ev.source === "cli" ? "cli" : "live", false);
    }
  }

  async function fetchEvents(isInitial) {
    const query = lastEventId ? "?since=" + encodeURIComponent(lastEventId) : "";
    const resp = await fetch("/events" + query, { headers: authHeaders(), cache: "no-store" });
    const data = await resp.json();
    if (!resp.ok || !data.ok || !Array.isArray(data.events)) {
      return;
    }
    data.events.forEach(function (ev) {
      if (!ev || !ev.id) return;
      lastEventId = ev.id;
      if (isInitial && typeof ev.tsMs === "number" && ev.tsMs < bootTsMs - 2000) {
        seenEventIds.add(ev.id);
        return;
      }
      renderActionEvent(ev);
    });
  }

  async function stopLiveView() {
    if (stopped || stopInFlight) return;
    stopInFlight = true;
    stopBtn.disabled = true;
    setStatus("Stopping Live View server...", false);
    try {
      const resp = await fetch("/stop", {
        method: "POST",
        headers: authHeaders(),
        cache: "no-store",
      });
      let data = null;
      try {
        data = await resp.json();
      } catch (_) {}
      if (!resp.ok || !data || data.ok !== true || data.stopped !== true) {
        const msg =
          (data && data.error) ||
          "Failed to stop Live View (" + resp.status + "). Retry Stop.";
        updateDot("err");
        setStatus(msg, true);
        return;
      }
      stopped = true;
      paused = true;
      if (pollTimer !== null) {
        window.clearTimeout(pollTimer);
        pollTimer = null;
      }
      disableAllControls();
      updateDot("stopped");
      showActionBanner("Stopped", "stopped", true);
      setStatus("Live View stopped.", false);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      updateDot("err");
      setStatus("Failed to stop Live View: " + msg + ". Retry Stop.", true);
    } finally {
      stopInFlight = false;
      if (!stopped) {
        stopBtn.disabled = false;
        applyReadOnlyUI(Boolean(info && info.readOnly));
      }
    }
  }

  function updateHeaderMeta() {
    if (!info) return;
    const sw = (snapshot && snapshot.screenWidth) || info.screenWidth;
    const sh = (snapshot && snapshot.screenHeight) || info.screenHeight;
    const dim = sw && sh ? " " + sw + "x" + sh : "";
    const app = snapshot && snapshot.app ? " | " + snapshot.app : "";
    devicePill.textContent = info.platform + " / " + info.device + " (" + info.driver + ")" + dim + app;
    if (snapshot) {
      seqText.textContent =
        "seq=" + snapshot.seq + " (" + snapshot.interactiveCount + "/" + snapshot.totalCount + ")";
    } else {
      seqText.textContent = "seq=-";
    }
  }

  async function fetchInfo() {
    const resp = await fetch("/info", { headers: authHeaders(), cache: "no-store" });
    const data = await resp.json();
    if (!resp.ok || !data.ok) {
      throw new Error(data.error || "failed to load /info");
    }
    info = data;
    applyReadOnlyUI(Boolean(info.readOnly));
    updateHeaderMeta();
  }

  async function fetchFrame() {
    const resp = await fetch("/frame.png", { headers: authHeaders(), cache: "no-store" });
    if (!resp.ok) {
      let msg = "frame error (" + resp.status + ")";
      try {
        const err = await resp.json();
        if (err && err.error) msg = err.error;
      } catch (_) {}
      throw new Error(msg);
    }
    const blob = await resp.blob();
    const nextUrl = URL.createObjectURL(blob);
    const prevUrl = activeBlobUrl;
    activeBlobUrl = nextUrl;
    screenImg.onload = function () {
      if (prevUrl) {
        URL.revokeObjectURL(prevUrl);
      }
    };
    screenImg.onerror = function () {
      if (prevUrl) {
        URL.revokeObjectURL(prevUrl);
      }
    };
    screenImg.src = nextUrl;
  }

  function selectionMatches(previous) {
    const current = findElementByRef(selectedElement.ref);
    if (!previous || !current?.interactive || previous.app !== snapshot.app ||
        !snapshot.screenWidth || !snapshot.screenHeight ||
        previous.screenWidth !== snapshot.screenWidth || previous.screenHeight !== snapshot.screenHeight) {
      return false;
    }
    // Compare with the original selection so successive one-pixel shifts cannot accumulate.
    const fields = ["role", "class", "label", "text", "desc", "res", "value", "checked", "selected", "disabled"];
    return selectedElement.frame?.length === 4 && current.frame?.length === 4 &&
      fields.every(key => selectedElement[key] === current[key]) &&
      selectedElement.frame.every((v, i) => Math.abs(v - current.frame[i]) <= 1);
  }

  async function fetchSnapshot() {
    const epoch = snapshotEpoch;
    const resp = await fetch("/snapshot.json", { headers: authHeaders(), cache: "no-store" });
    const data = await resp.json();
    if (epoch !== snapshotEpoch) return;
    if (!resp.ok || !data.ok) {
      throw new Error(data.error || "failed to load /snapshot.json");
    }
    if (snapshot && data.seq < snapshot.seq) return;
    const previous = snapshot;
    snapshot = data;
    if (selectedElement && !selectionMatches(previous)) {
      selectedElement = null;
      setStatus("Selection changed. Select the element again.", true);
    }
    updateHeaderMeta();
    renderSelection();
  }

  async function pollOnce(isInitial) {
    if (pollInFlight || stopped) return;
    pollInFlight = true;
    try {
      await fetchFrame();
      await fetchSnapshot();
      await fetchEvents(Boolean(isInitial));
      if (!paused && !stopped) {
        updateDot("live");
      }
    } catch (err) {
      if (!stopped) {
        updateDot("err");
        setStatus(err instanceof Error ? err.message : String(err), true);
      }
    } finally {
      pollInFlight = false;
    }
  }

  function schedulePoll() {
    if (pollTimer !== null) {
      window.clearTimeout(pollTimer);
      pollTimer = null;
    }
    if (paused || stopped || document.hidden) {
      return;
    }
    const interval = info && info.intervalMs ? info.intervalMs : 500;
    pollTimer = window.setTimeout(async function () {
      await pollOnce(false);
      schedulePoll();
    }, interval);
  }

  async function sendAction(payload) {
    if (stopped) return;
    if (info && info.readOnly) {
      setStatus("Read-only mode active; actions are disabled.", true);
      return;
    }
    try {
      setStatus("Running " + payload.action + "...", false);
      const resp = await fetch("/action", {
        method: "POST",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify(payload),
        cache: "no-store",
      });
      const data = await resp.json();
      if (resp.status === 409 && data && data.code === "stale_ref") {
        if (!data.screen) {
          // A poll already in flight must not restore the rejected rows.
          snapshotEpoch++;
          snapshot = null;
        } else if (!snapshot || data.screen.seq >= snapshot.seq) {
          snapshot = data.screen;
        }
        updateHeaderMeta();
        selectElement(null);
        setStatus(snapshot ? "Screen changed (stale_ref). Select the element again."
          : "Screen changed (stale_ref). Refresh before selecting again.", true);
        if (!snapshot && !paused && !document.hidden) pollOnce(false);
        return;
      }
      if (!resp.ok || !data.ok) {
        setStatus((data && data.error) || "Action failed (" + resp.status + ")", true);
        return;
      }
      if (payload.action === "type" && typeInput.value === payload.text) {
        typeInput.value = "";
      }
      if (data.event) {
        renderActionEvent(data.event);
      }
      appendCommand(data.command);
      setStatus("Executed: " + data.command, false);
      await pollOnce(false);
    } catch (err) {
      if (!stopped) {
        setStatus(err instanceof Error ? err.message : String(err), true);
      }
    }
  }

  screenImg.addEventListener("click", function (ev) {
    if (stopped || !info || info.readOnly) return;
    const sw = (snapshot && snapshot.screenWidth) || info.screenWidth;
    const sh = (snapshot && snapshot.screenHeight) || info.screenHeight;
    if (!sw || !sh) {
      setStatus("Waiting for logical screen dimensions before tapping by coordinate.", true);
      return;
    }
    const rect = screenImg.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const relX = Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width));
    const relY = Math.max(0, Math.min(1, (ev.clientY - rect.top) / rect.height));
    const x = Math.round(relX * sw);
    const y = Math.round(relY * sh);
    showTapMarker(relX, relY, "live");
    sendAction({ action: "tap", x: x, y: y });
  });

  overlayToggle.addEventListener("change", function () {
    renderOverlays();
  });

  pauseBtn.addEventListener("click", function () {
    if (stopped) return;
    paused = !paused;
    pauseBtn.textContent = paused ? "Resume" : "Pause";
    if (paused) {
      updateDot("paused");
      if (pollTimer !== null) {
        window.clearTimeout(pollTimer);
        pollTimer = null;
      }
      setStatus("Polling paused.", false);
    } else {
      updateDot("live");
      setStatus("Polling resumed.", false);
      pollOnce(false).then(schedulePoll);
    }
  });

  refreshBtn.addEventListener("click", function () {
    if (!stopped) {
      pollOnce(false);
    }
  });

  stopBtn.addEventListener("click", function () {
    stopLiveView();
  });

  btnBack.addEventListener("click", function () {
    sendAction({ action: "press", key: "back" });
  });
  btnHome.addEventListener("click", function () {
    sendAction({ action: "press", key: "home" });
  });
  btnScrollUp.addEventListener("click", function () {
    sendAction({ action: "scroll", direction: "up" });
  });
  btnScrollDown.addEventListener("click", function () {
    sendAction({ action: "scroll", direction: "down" });
  });
  btnType.addEventListener("click", async function () {
    const text = typeInput.value;
    if (!text) {
      setStatus("Enter text to type.", true);
      return;
    }
    const payload = { action: "type", text: text, submit: Boolean(typeSubmit.checked) };
    if (typeUseRef.checked) {
      if (!selectedElement || !snapshot) {
        setStatus("Select an element before typing.", true);
        return;
      }
      payload.ref = selectedElement.ref;
      payload.seq = snapshot.seq;
    }
    btnType.disabled = true;
    try {
      await sendAction(payload);
    } finally {
      btnType.disabled = stopped || Boolean(info && info.readOnly);
    }
  });
  typeInput.addEventListener("keydown", function (ev) {
    if (ev.key === "Enter") {
      ev.preventDefault();
      btnType.click();
    }
  });
  btnOpen.addEventListener("click", function () {
    const target = openInput.value.trim();
    if (!target) {
      setStatus("Enter an app alias, bundle/package ID, or URL.", true);
      return;
    }
    sendAction({ action: "open", target: target });
  });
  openInput.addEventListener("keydown", function (ev) {
    if (ev.key === "Enter") {
      ev.preventDefault();
      btnOpen.click();
    }
  });
  btnTapSelected.addEventListener("click", function () {
    if (!selectedElement || !snapshot) return;
    sendAction({ action: "tap", ref: selectedElement.ref, seq: snapshot.seq });
  });
  btnCopyScript.addEventListener("click", function () {
    if (commandLog.length === 0) {
      setStatus("Command log is empty.", true);
      return;
    }
    copyText("#!/usr/bin/env sh\nset -e\n" + commandLog.join("\n") + "\n");
  });
  btnClearLog.addEventListener("click", function () {
    commandLog.length = 0;
    renderCommandLog();
  });

  document.addEventListener("visibilitychange", function () {
    if (!document.hidden && !paused && !stopped) {
      pollOnce(false).then(schedulePoll);
    }
  });

  window.addEventListener("beforeunload", function () {
    if (activeBlobUrl) {
      URL.revokeObjectURL(activeBlobUrl);
      activeBlobUrl = null;
    }
  });

  (async function boot() {
    try {
      await fetchInfo();
      setStatus("Connected.", false);
      await pollOnce(true);
      schedulePoll();
    } catch (err) {
      updateDot("err");
      setStatus(err instanceof Error ? err.message : String(err), true);
    }
  })();
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use lusor_drivers::{Frame, RawScreen};

    struct LiveTestBackend {
        platform: Platform,
        taps: Arc<AtomicUsize>,
        types: Arc<AtomicUsize>,
    }

    impl InteractBackend for LiveTestBackend {
        fn platform(&self) -> Platform {
            self.platform
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize {
                    width: 1080,
                    height: 2400,
                }),
                app: Some("com.example.app".to_string()),
                elements: vec![InteractElement {
                    r#ref: None,
                    frame: [100, 200, 500, 80],
                    text: Some("Message".to_string()),
                    desc: None,
                    id: None,
                    class: "EditText".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: Some(false),
                    focused: Some(true),
                    clickable: true,
                }],
                formatted: None,
            })
        }

        fn tap(&mut self, _point: Point) -> Result<(), String> {
            self.taps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
            self.types.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Err("unsupported".to_string())
        }

        fn swipe(&mut self, _start: Point, _end: Point, _duration_ms: u32) -> Result<(), String> {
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
    fn execute_live_type_refuses_tab_on_android_and_allows_on_apple() {
        let android_taps = Arc::new(AtomicUsize::new(0));
        let android_types = Arc::new(AtomicUsize::new(0));
        let mut android_engine = InteractEngine::new(LiveTestBackend {
            platform: Platform::Android,
            taps: Arc::clone(&android_taps),
            types: Arc::clone(&android_types),
        });
        android_engine.state_ref().expect("android snapshot");
        let target = Target::Ref {
            r#ref: "e0".to_string(),
            seq: Some(1),
        };
        let err = execute_live_type(
            &mut android_engine,
            "hello\tworld",
            Some(&target),
            true,
            false,
        )
        .expect_err("Android live type must refuse tab before tap/type");
        assert!(err.message.contains("phone press tab"), "{}", err.message);
        assert_eq!(android_taps.load(Ordering::SeqCst), 0);
        assert_eq!(android_types.load(Ordering::SeqCst), 0);

        let apple_taps = Arc::new(AtomicUsize::new(0));
        let apple_types = Arc::new(AtomicUsize::new(0));
        let mut apple_engine = InteractEngine::new(LiveTestBackend {
            platform: Platform::Ios,
            taps: Arc::clone(&apple_taps),
            types: Arc::clone(&apple_types),
        });
        apple_engine.state_ref().expect("apple snapshot");
        execute_live_type(
            &mut apple_engine,
            "hello\tworld",
            Some(&target),
            false,
            false,
        )
        .expect("Apple live type must preserve tab acceptance");
        assert_eq!(apple_taps.load(Ordering::SeqCst), 1);
        assert_eq!(apple_types.load(Ordering::SeqCst), 1);
    }
}
