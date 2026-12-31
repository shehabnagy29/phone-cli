//! Stdio and loopback Streamable HTTP JSON-RPC 2.0 MCP server (`phone mcp`).
//!
//! Handles `initialize`, `notifications/initialized`, `ping`, `tools/list`, and `tools/call`
//! for all 15 phone tools (plus backwards-compatible `phone_cdp` alias), working identically
//! locally or with `--cloud`.
//!
//! - `phone mcp` runs the zero-config stdio transport.
//! - `phone mcp --http [127.0.0.1:<port>] [--bearer-token-env <VAR>]` runs a loopback-only
//!   Streamable HTTP MCP server (`POST`/`GET`/`DELETE /mcp`) with `Mcp-Session-Id` session
//!   isolation, strict `Host`/`Origin`/`Sec-Fetch-Site` DNS-rebinding guards, and optional
//!   constant-time Bearer token auth read from an environment variable.
//! - `phone mcp add` / `phone add-mcp` / `phone mcp --print-config` prints zero-network client
//!   configuration snippets for Claude Code, Cursor, Codex, and Pi.

use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{self, BufRead, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lusor_drivers::interact::{Point, Selector, Target};
#[cfg(unix)]
use rustix::fs::{
    mkdirat, open as rustix_open, openat, statat, unlinkat, AtFlags, FileType, Mode, OFlags,
};
#[cfg(unix)]
use rustix::io::Errno;
use serde_json::{json, Value};
use url::Url;

use crate::backend::png_dimensions;
use crate::browser_bridge::{is_allowed_ws_origin, is_valid_loopback_host};
use crate::cli::{
    normalize_press_key_name, BrowserProtocol, CdpAction, Command, DevicesAction, Direction,
    DoctorTarget, GlobalOptions, LongTapSpec, MapAction, MapInput, MapShowFormat, McpClient,
    OutputFormat, SnapshotReadMode, SnapshotScreenshotSpec, SnapshotSomSpec, SwipeSpec, TapSpec,
    TargetPlatform, TypeSpec, VERSION,
};
use crate::dispatch_command;
use crate::lease::validate_wait_secs;
use crate::live::{constant_time_eq, generate_csrf_token};
use crate::output::{
    decode_base64, emit_interactive_notice, write_stdout_line, CliError, CommandOutput, EXIT_OK,
};
use crate::session::validate_session_key;
use crate::vision::sha256_bytes_hex;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const STREAMABLE_HTTP_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_HTTP_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Environment variable fallback for operator-only `phone mcp --screenshot-dir <dir>`.
pub const MCP_SCREENSHOT_DIR_ENV: &str = "PHONE_CLI_MCP_SCREENSHOT_DIR";
/// Default loopback bind address for `phone mcp --http`.
pub const DEFAULT_MCP_HTTP_BIND: &str = "127.0.0.1:8788";
/// Default Streamable HTTP MCP endpoint URL for `phone mcp add --http`.
pub const DEFAULT_MCP_HTTP_URL: &str = "http://127.0.0.1:8788/mcp";
/// Maximum accepted HTTP request header section size in bytes (64 KiB).
pub const MAX_MCP_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// Maximum accepted HTTP header count per request.
pub const MAX_MCP_HTTP_HEADERS: usize = 128;
/// Maximum accepted HTTP request body size in bytes (4 MiB).
pub const MAX_MCP_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum concurrent active HTTP connections.
pub const MAX_MCP_HTTP_CONNECTIONS: usize = 32;
/// Maximum concurrent tracked `Mcp-Session-Id` sessions.
pub const MAX_MCP_HTTP_SESSIONS: usize = 256;

const MCP_HTTP_IO_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_HTTP_READ_POLL_SLICE: Duration = Duration::from_millis(200);
const MCP_HTTP_ACCEPT_POLL_SLICE: Duration = Duration::from_millis(25);
const MCP_HTTP_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_HTTP_SESSION_IDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const MCP_MAP_PATH_REJECTED_MSG: &str =
    "phone_map_* over MCP accepts inline 'map' JSON only and does not read host files; use CLI 'phone map ... <path>' locally";
const MCP_X86SIM_BIN_REJECTED_MSG: &str =
    "x86simBin is not accepted in MCP tool arguments; configure the x86sim executable at startup via --x86sim-bin, X86SIM_BIN, or PATH";
const MCP_SCREENSHOT_DIR_REJECTED_MSG: &str =
    "screenshotDir is not accepted in MCP tool arguments; configure the screenshot directory at startup via --screenshot-dir or PHONE_CLI_MCP_SCREENSHOT_DIR";
const MAX_MCP_AUTO_SCREENSHOT_SUFFIX: usize = 1000;
const MCP_VISION_OVERRIDE_REJECTED_MSG: &str =
    "vision binary, dylib, cache directory, output path, and model URL overrides are not accepted in MCP tool arguments; configure local vision models on the host via `phone setup vision`";
const MCP_VISION_FORBIDDEN_KEYS: &[&str] = &[
    "visionBin",
    "visionOnnxBin",
    "onnxBin",
    "ortDylibPath",
    "visionModelUrl",
    "modelUrl",
    "visionDir",
    "somOut",
    "somPath",
];

/// Operator-configured MCP screenshot output root anchored to an opened directory handle on
/// Unix so post-startup renames or symlink swaps along ancestor paths cannot redirect writes.
#[derive(Debug, Clone)]
pub struct McpScreenshotRoot {
    canonical_path: PathBuf,
    #[cfg(unix)]
    dir_fd: Arc<OwnedFd>,
}

impl McpScreenshotRoot {
    /// Validates, canonicalizes, and opens an operator-configured MCP screenshot directory.
    ///
    /// # Errors
    ///
    /// Returns exit-2 [`CliError`] (`invalid_screenshot_dir`) if `dir` is empty, contains NUL,
    /// does not exist, cannot be canonicalized, or cannot be opened as a non-symlink directory.
    pub fn open(dir: &Path) -> Result<Self, CliError> {
        let raw = dir.to_string_lossy();
        if raw.trim().is_empty() {
            return Err(CliError::bad_request(
                "invalid_screenshot_dir",
                "--screenshot-dir must be a non-empty existing directory path",
            ));
        }
        if raw.contains('\0') {
            return Err(CliError::bad_request(
                "invalid_screenshot_dir",
                "--screenshot-dir cannot contain NUL bytes",
            ));
        }
        let canonical = fs::canonicalize(dir).map_err(|err| {
            CliError::bad_request(
                "invalid_screenshot_dir",
                format!(
                    "--screenshot-dir \"{}\" must exist and be an accessible directory: {err}",
                    dir.display()
                ),
            )
        })?;

        #[cfg(unix)]
        {
            let fd = rustix_open(
                &canonical,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|err| {
                let io_err = io::Error::from(err);
                CliError::bad_request(
                    "invalid_screenshot_dir",
                    format!(
                        "--screenshot-dir \"{}\" must be an accessible directory: {io_err}",
                        dir.display()
                    ),
                )
            })?;
            Ok(Self {
                canonical_path: canonical,
                dir_fd: Arc::new(fd),
            })
        }

        #[cfg(not(unix))]
        {
            let meta = fs::symlink_metadata(&canonical).map_err(|err| {
                CliError::bad_request(
                    "invalid_screenshot_dir",
                    format!(
                        "failed to inspect --screenshot-dir \"{}\": {err}",
                        canonical.display()
                    ),
                )
            })?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(CliError::bad_request(
                    "invalid_screenshot_dir",
                    format!("--screenshot-dir \"{}\" must be a directory", dir.display()),
                ));
            }
            Ok(Self {
                canonical_path: canonical,
            })
        }
    }

    /// Returns the canonical path recorded when the screenshot root was opened.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.canonical_path
    }

    #[cfg(unix)]
    pub(crate) fn dir_fd(&self) -> BorrowedFd<'_> {
        self.dir_fd.as_fd()
    }
}

/// Validates and canonicalizes an operator-configured MCP screenshot output directory.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] (`invalid_screenshot_dir`) if `dir` is empty, contains NUL,
/// does not exist, cannot be canonicalized, or is not a directory.
pub fn validate_mcp_screenshot_dir(dir: &Path) -> Result<PathBuf, CliError> {
    McpScreenshotRoot::open(dir).map(|root| root.canonical_path)
}

/// Resolves and opens the operator-configured MCP screenshot root from explicit
/// `--screenshot-dir` or `PHONE_CLI_MCP_SCREENSHOT_DIR`, failing closed when configured to an
/// invalid path.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] (`invalid_screenshot_dir`) when a configured directory does not
/// exist, cannot be canonicalized, or cannot be opened as a non-symlink directory.
pub fn resolve_mcp_screenshot_root(
    explicit: Option<&str>,
) -> Result<Option<McpScreenshotRoot>, CliError> {
    if let Some(raw) = explicit {
        return McpScreenshotRoot::open(Path::new(raw)).map(Some);
    }
    let Some(env_val) = std::env::var_os(MCP_SCREENSHOT_DIR_ENV) else {
        return Ok(None);
    };
    let lossy = env_val.to_string_lossy();
    if lossy.contains('\0') {
        return Err(CliError::bad_request(
            "invalid_screenshot_dir",
            format!("{MCP_SCREENSHOT_DIR_ENV} cannot contain NUL bytes"),
        ));
    }
    if lossy.trim().is_empty() {
        return Ok(None);
    }
    McpScreenshotRoot::open(Path::new(&env_val)).map(Some)
}

/// Resolves the operator-configured MCP screenshot directory from explicit `--screenshot-dir`
/// or `PHONE_CLI_MCP_SCREENSHOT_DIR`, failing closed when configured to an invalid path.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] (`invalid_screenshot_dir`) when a configured directory does not
/// exist, cannot be canonicalized, or is not a directory.
pub fn resolve_mcp_screenshot_dir(explicit: Option<&str>) -> Result<Option<PathBuf>, CliError> {
    resolve_mcp_screenshot_root(explicit).map(|opt| opt.map(|root| root.canonical_path))
}

fn parse_confined_relative_segments(raw: &str) -> Result<Vec<OsString>, CliError> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path must be a non-empty relative filename inside --screenshot-dir",
        ));
    }
    if raw.contains('\0') {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path cannot contain NUL bytes",
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.ends_with('/') || raw.ends_with('\\') {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path must be a relative filename inside --screenshot-dir (no leading or trailing path separators)",
        ));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path must not include a drive prefix",
        ));
    }
    #[cfg(not(windows))]
    if raw.contains('\\') {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path must use '/' separators without backslashes",
        ));
    }

    for part in raw.split(['/', '\\']) {
        if part.is_empty() {
            return Err(CliError::bad_request(
                "unsafe_path",
                "screenshot path contains an empty path component",
            ));
        }
        if part == "." {
            return Err(CliError::bad_request(
                "unsafe_path",
                "screenshot path must not contain '.' segments",
            ));
        }
        if part == ".." {
            return Err(CliError::bad_request(
                "unsafe_path",
                "screenshot path must not contain '..' traversal segments",
            ));
        }
    }

    let mut segments = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.is_empty() {
                    return Err(CliError::bad_request(
                        "unsafe_path",
                        "screenshot path contains an empty component",
                    ));
                }
                segments.push(seg.to_os_string());
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    "screenshot path must be relative to --screenshot-dir",
                ));
            }
            Component::ParentDir => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    "screenshot path must not contain '..' traversal segments",
                ));
            }
            Component::CurDir => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    "screenshot path must not contain '.' segments",
                ));
            }
        }
    }

    if segments.is_empty() {
        return Err(CliError::bad_request(
            "unsafe_path",
            "screenshot path must name a file inside --screenshot-dir",
        ));
    }
    Ok(segments)
}

#[cfg(unix)]
fn map_dir_open_errno(err: Errno, display_path: &Path) -> CliError {
    if matches!(err, Errno::LOOP | Errno::NOTDIR) {
        return CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing symlink or non-directory component inside --screenshot-dir: {}",
                display_path.display()
            ),
        );
    }
    CliError::runtime(
        "io_error",
        format!(
            "failed to inspect {} inside --screenshot-dir: {}",
            display_path.display(),
            io::Error::from(err)
        ),
    )
}

#[cfg(unix)]
fn preflight_confined_screenshot_target(
    root: &McpScreenshotRoot,
    segments: &[OsString],
) -> Result<(), CliError> {
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut cur_dir: Option<OwnedFd> = None;
    let mut display_path = root.canonical_path.clone();
    let parent_count = segments.len().saturating_sub(1);

    for seg in &segments[..parent_count] {
        display_path.push(seg);
        let parent_fd = cur_dir.as_ref().map_or_else(|| root.dir_fd(), AsFd::as_fd);
        match openat(parent_fd, seg, dir_flags, Mode::empty()) {
            Ok(next_fd) => {
                cur_dir = Some(next_fd);
            }
            Err(Errno::NOENT) => return Ok(()),
            Err(err) => return Err(map_dir_open_errno(err, &display_path)),
        }
    }

    let leaf = &segments[segments.len() - 1];
    display_path.push(leaf);
    let parent_fd = cur_dir.as_ref().map_or_else(|| root.dir_fd(), AsFd::as_fd);
    match statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            let ftype = FileType::from_raw_mode(stat.st_mode);
            if ftype == FileType::Symlink {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing symlink target inside --screenshot-dir: {}",
                        display_path.display()
                    ),
                ));
            }
            if ftype == FileType::Directory {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "screenshot target inside --screenshot-dir is a directory: {}",
                        display_path.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!(
                "failed to inspect {}: {}",
                display_path.display(),
                io::Error::from(err)
            ),
        )),
    }
}

#[cfg(unix)]
fn open_or_create_parent_dir_unix(
    root: &McpScreenshotRoot,
    parent_segments: &[OsString],
) -> Result<(Option<OwnedFd>, PathBuf), CliError> {
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
    let mut cur_dir: Option<OwnedFd> = None;
    let mut display_path = root.canonical_path.clone();

    for seg in parent_segments {
        display_path.push(seg);
        let parent_fd = cur_dir.as_ref().map_or_else(|| root.dir_fd(), AsFd::as_fd);
        let next_fd = match openat(parent_fd, seg, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                match mkdirat(parent_fd, seg, dir_mode) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => {
                        return Err(CliError::runtime(
                            "io_error",
                            format!(
                                "failed to create subdirectory {} inside --screenshot-dir: {}",
                                display_path.display(),
                                io::Error::from(err)
                            ),
                        ));
                    }
                }
                openat(parent_fd, seg, dir_flags, Mode::empty())
                    .map_err(|err| map_dir_open_errno(err, &display_path))?
            }
            Err(err) => return Err(map_dir_open_errno(err, &display_path)),
        };
        cur_dir = Some(next_fd);
    }

    Ok((cur_dir, display_path))
}

#[cfg(unix)]
pub(crate) fn open_exclusive_leaf_unix(
    parent_fd: BorrowedFd<'_>,
    leaf: &OsStr,
    display_path: &Path,
) -> Result<fs::File, CliError> {
    let file_flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file_mode = Mode::RUSR | Mode::WUSR;
    match openat(parent_fd, leaf, file_flags, file_mode) {
        Ok(fd) => Ok(fs::File::from(fd)),
        Err(Errno::EXIST) => {
            if let Ok(stat) = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                let ftype = FileType::from_raw_mode(stat.st_mode);
                if ftype == FileType::Symlink {
                    return Err(CliError::bad_request(
                        "unsafe_path",
                        format!(
                            "refusing symlink target inside --screenshot-dir: {}",
                            display_path.display()
                        ),
                    ));
                }
                if ftype == FileType::Directory {
                    return Err(CliError::bad_request(
                        "unsafe_path",
                        format!(
                            "screenshot target inside --screenshot-dir is a directory: {}",
                            display_path.display()
                        ),
                    ));
                }
            }
            Err(CliError::bad_request(
                "already_exists",
                format!(
                    "refusing to overwrite existing screenshot file: {}",
                    display_path.display()
                ),
            ))
        }
        Err(Errno::LOOP | Errno::ISDIR) => Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing symlink or directory target inside --screenshot-dir: {}",
                display_path.display()
            ),
        )),
        Err(err) => Err(CliError::runtime(
            "io_error",
            format!(
                "failed to create screenshot file {}: {}",
                display_path.display(),
                io::Error::from(err)
            ),
        )),
    }
}

#[cfg(unix)]
pub(crate) fn write_file_and_cleanup_on_error_at<W>(
    parent_fd: BorrowedFd<'_>,
    leaf: &OsStr,
    display_path: &Path,
    mut file: fs::File,
    write_fn: W,
) -> Result<(), CliError>
where
    W: FnOnce(&mut fs::File) -> io::Result<()>,
{
    if let Err(err) = write_fn(&mut file) {
        drop(file);
        // INVARIANT: cleanup stays anchored to the opened parent directory fd so post-open path
        // swaps can never redirect unlink outside the screenshot root.
        let _ = unlinkat(parent_fd, leaf, AtFlags::empty());
        return Err(CliError::runtime(
            "io_error",
            format!(
                "failed to write screenshot {}: {err}",
                display_path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn write_mcp_screenshot_exclusive(
    root: &McpScreenshotRoot,
    rel_path: Option<&str>,
    png_bytes: &[u8],
) -> Result<PathBuf, CliError> {
    if let Some(rel) = rel_path {
        let segments = parse_confined_relative_segments(rel)?;
        let parent_count = segments.len().saturating_sub(1);
        let (parent_dir, mut display_path) =
            open_or_create_parent_dir_unix(root, &segments[..parent_count])?;
        let leaf = segments[segments.len() - 1].as_os_str();
        display_path.push(leaf);
        let parent_fd = parent_dir
            .as_ref()
            .map_or_else(|| root.dir_fd(), AsFd::as_fd);
        let file = open_exclusive_leaf_unix(parent_fd, leaf, &display_path)?;
        write_file_and_cleanup_on_error_at(parent_fd, leaf, &display_path, file, |f| {
            f.write_all(png_bytes).and_then(|()| f.sync_all())
        })?;
        return Ok(display_path);
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    for suffix in 0..=MAX_MCP_AUTO_SCREENSHOT_SUFFIX {
        let file_name = if suffix == 0 {
            format!("phone-screenshot-{ts}.png")
        } else {
            format!("phone-screenshot-{ts}-{suffix}.png")
        };
        let display_path = root.canonical_path.join(&file_name);
        let leaf = OsStr::new(&file_name);
        match open_exclusive_leaf_unix(root.dir_fd(), leaf, &display_path) {
            Ok(file) => {
                write_file_and_cleanup_on_error_at(
                    root.dir_fd(),
                    leaf,
                    &display_path,
                    file,
                    |f| f.write_all(png_bytes).and_then(|()| f.sync_all()),
                )?;
                return Ok(display_path);
            }
            Err(err) if err.code == "already_exists" => {}
            Err(err) => return Err(err),
        }
    }

    Err(CliError::runtime(
        "already_exists",
        format!(
            "all auto-named screenshot filenames already exist in {}",
            root.canonical_path.display()
        ),
    ))
}

#[cfg(not(unix))]
fn ensure_confined_screenshot_root_non_unix(canonical_root: &Path) -> Result<(), CliError> {
    let root_meta = fs::symlink_metadata(canonical_root).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!(
                "failed to inspect --screenshot-dir {}: {err}",
                canonical_root.display()
            ),
        )
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "--screenshot-dir {} is no longer a regular directory",
                canonical_root.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_confined_parent_dir_non_unix(cur: &Path) -> Result<(), CliError> {
    fs::DirBuilder::new().create(cur).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!(
                "failed to create subdirectory {} inside --screenshot-dir: {err}",
                cur.display()
            ),
        )
    })?;
    let meta = fs::symlink_metadata(cur).map_err(|err| {
        CliError::runtime(
            "io_error",
            format!("failed to verify subdirectory {}: {err}", cur.display()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "refusing symlink directory component inside --screenshot-dir: {}",
                cur.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_confined_screenshot_target_non_unix(
    canonical_root: &Path,
    segments: &[OsString],
    create_parents: bool,
) -> Result<PathBuf, CliError> {
    ensure_confined_screenshot_root_non_unix(canonical_root)?;

    let mut cur = canonical_root.to_path_buf();
    let parent_count = segments.len().saturating_sub(1);
    for seg in &segments[..parent_count] {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing symlink directory component inside --screenshot-dir: {}",
                        cur.display()
                    ),
                ));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "parent path inside --screenshot-dir is not a directory: {}",
                        cur.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if create_parents {
                    create_confined_parent_dir_non_unix(&cur)?;
                } else {
                    let mut full = cur;
                    for rem in &segments[parent_count..] {
                        full.push(rem);
                    }
                    return Ok(full);
                }
            }
            Err(err) => {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to inspect {}: {err}", cur.display()),
                ));
            }
        }

        let canonical_parent = fs::canonicalize(&cur).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to resolve {}: {err}", cur.display()),
            )
        })?;
        if !canonical_parent.starts_with(canonical_root) {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "screenshot directory {} escapes --screenshot-dir {}",
                    cur.display(),
                    canonical_root.display()
                ),
            ));
        }
    }

    cur.push(&segments[segments.len() - 1]);
    match fs::symlink_metadata(&cur) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing symlink target inside --screenshot-dir: {}",
                    cur.display()
                ),
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "screenshot target inside --screenshot-dir is a directory: {}",
                    cur.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::runtime(
                "io_error",
                format!("failed to inspect {}: {err}", cur.display()),
            ));
        }
    }

    Ok(cur)
}

#[cfg(not(unix))]
fn preflight_confined_screenshot_target(
    root: &McpScreenshotRoot,
    segments: &[OsString],
) -> Result<(), CliError> {
    let _ = verify_confined_screenshot_target_non_unix(&root.canonical_path, segments, false)?;
    Ok(())
}

#[cfg(not(unix))]
fn open_exclusive_screenshot_file_non_unix(path: &Path) -> Result<fs::File, CliError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                    return CliError::bad_request(
                        "unsafe_path",
                        format!(
                            "refusing symlink target inside --screenshot-dir: {}",
                            path.display()
                        ),
                    );
                }
                return CliError::bad_request(
                    "already_exists",
                    format!(
                        "refusing to overwrite existing screenshot file: {}",
                        path.display()
                    ),
                );
            }
            if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return CliError::bad_request(
                    "unsafe_path",
                    format!(
                        "refusing symlink target inside --screenshot-dir: {}",
                        path.display()
                    ),
                );
            }
            CliError::runtime(
                "io_error",
                format!("failed to create screenshot file {}: {err}", path.display()),
            )
        })
}

#[cfg(not(unix))]
pub(crate) fn write_mcp_screenshot_exclusive(
    root: &McpScreenshotRoot,
    rel_path: Option<&str>,
    png_bytes: &[u8],
) -> Result<PathBuf, CliError> {
    let canonical_root = &root.canonical_path;
    if let Some(rel) = rel_path {
        let segments = parse_confined_relative_segments(rel)?;
        let dest = verify_confined_screenshot_target_non_unix(canonical_root, &segments, true)?;
        let mut file = open_exclusive_screenshot_file_non_unix(&dest)?;
        if let Err(err) = file.write_all(png_bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&dest);
            return Err(CliError::runtime(
                "io_error",
                format!("failed to write screenshot {}: {err}", dest.display()),
            ));
        }
        return Ok(dest);
    }

    ensure_confined_screenshot_root_non_unix(canonical_root)?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    for suffix in 0..=MAX_MCP_AUTO_SCREENSHOT_SUFFIX {
        let file_name = if suffix == 0 {
            format!("phone-screenshot-{ts}.png")
        } else {
            format!("phone-screenshot-{ts}-{suffix}.png")
        };
        let candidate = canonical_root.join(&file_name);
        if fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing symlink target inside --screenshot-dir: {}",
                    candidate.display()
                ),
            ));
        }
        match open_exclusive_screenshot_file_non_unix(&candidate) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(png_bytes).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(CliError::runtime(
                        "io_error",
                        format!("failed to write screenshot {}: {err}", candidate.display()),
                    ));
                }
                return Ok(candidate);
            }
            Err(err) if err.code == "already_exists" => {}
            Err(err) => return Err(err),
        }
    }

    Err(CliError::runtime(
        "already_exists",
        format!(
            "all auto-named screenshot filenames already exist in {}",
            canonical_root.display()
        ),
    ))
}

/// Runs the stdio MCP JSON-RPC 2.0 loop until EOF on stdin.
#[must_use]
pub fn run_mcp_stdio(defaults: &GlobalOptions) -> u8 {
    run_mcp_stdio_with_screenshot_root(defaults, None)
}

/// Runs the stdio MCP JSON-RPC 2.0 loop with an optional canonicalized screenshot output directory.
#[must_use]
pub fn run_mcp_stdio_with_screenshot_dir(
    defaults: &GlobalOptions,
    screenshot_dir: Option<&Path>,
) -> u8 {
    let opened_root = match screenshot_dir {
        Some(dir) => match McpScreenshotRoot::open(dir) {
            Ok(root) => Some(root),
            Err(err) => {
                return crate::output::emit_error(
                    &err,
                    defaults.output_format() == OutputFormat::Json,
                );
            }
        },
        None => None,
    };
    run_mcp_stdio_with_screenshot_root(defaults, opened_root.as_ref())
}

/// Runs the stdio MCP JSON-RPC 2.0 loop with an optional startup-opened screenshot root handle.
#[must_use]
pub fn run_mcp_stdio_with_screenshot_root(
    defaults: &GlobalOptions,
    screenshot_root: Option<&McpScreenshotRoot>,
) -> u8 {
    let _ios_scope = crate::ios_native::IosNativeSessionScope::enter();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(reply) = handle_jsonrpc_line_with_screenshot_root(
            trimmed,
            defaults,
            screenshot_root,
            &dispatch_command,
        ) {
            if let Ok(encoded) = serde_json::to_string(&reply) {
                if writeln!(stdout, "{encoded}").is_err() || stdout.flush().is_err() {
                    return 1;
                }
            }
        }
    }
    EXIT_OK
}

/// Processes a single JSON-RPC 2.0 line and returns an optional JSON-RPC response object.
///
/// Notifications (messages without `"id"` or `notifications/*`) return `None`.
#[must_use]
pub fn handle_jsonrpc_line<F>(line: &str, defaults: &GlobalOptions, executor: &F) -> Option<Value>
where
    F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError>,
{
    handle_jsonrpc_line_with_screenshot_root(line, defaults, None, executor)
}

/// Processes a single JSON-RPC 2.0 line with an optional operator-configured screenshot directory.
///
/// Notifications (messages without `"id"` or `notifications/*`) return `None`.
#[must_use]
pub fn handle_jsonrpc_line_with_screenshot_dir<F>(
    line: &str,
    defaults: &GlobalOptions,
    screenshot_dir: Option<&Path>,
    executor: &F,
) -> Option<Value>
where
    F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError>,
{
    let Some(dir) = screenshot_dir else {
        return handle_jsonrpc_line_with_screenshot_root(line, defaults, None, executor);
    };
    match McpScreenshotRoot::open(dir) {
        Ok(root) => handle_jsonrpc_line_with_screenshot_root(line, defaults, Some(&root), executor),
        Err(err) => {
            let parsed: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(parse_err) => {
                    return Some(jsonrpc_error(
                        &Value::Null,
                        -32700,
                        &format!("Parse error: {parse_err}"),
                    ));
                }
            };
            let Some(obj) = parsed.as_object() else {
                return Some(jsonrpc_error(
                    &Value::Null,
                    -32600,
                    "Invalid Request: expected JSON object",
                ));
            };
            let method = obj.get("method").and_then(Value::as_str);
            let id = obj.get("id").cloned();
            if method.is_some_and(|m| m.starts_with("notifications/")) || id.is_none() {
                return None;
            }
            let req_id = id.unwrap_or(Value::Null);
            let text = serde_json::to_string_pretty(&err.to_json_value())
                .unwrap_or_else(|_| err.to_compact_text());
            Some(jsonrpc_ok(
                &req_id,
                &json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": err.to_json_value(),
                    "isError": true
                }),
            ))
        }
    }
}

/// Processes a single JSON-RPC 2.0 line with an optional startup-opened screenshot root handle.
///
/// Notifications (messages without `"id"` or `notifications/*`) return `None`.
#[must_use]
pub fn handle_jsonrpc_line_with_screenshot_root<F>(
    line: &str,
    defaults: &GlobalOptions,
    screenshot_root: Option<&McpScreenshotRoot>,
    executor: &F,
) -> Option<Value>
where
    F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError>,
{
    let parsed: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(jsonrpc_error(
                &Value::Null,
                -32700,
                &format!("Parse error: {err}"),
            ));
        }
    };

    let Some(obj) = parsed.as_object() else {
        return Some(jsonrpc_error(
            &Value::Null,
            -32600,
            "Invalid Request: expected JSON object",
        ));
    };

    let method = obj.get("method").and_then(Value::as_str);
    let id = obj.get("id").cloned();

    if method.is_some_and(|m| m.starts_with("notifications/")) || id.is_none() {
        return None;
    }
    let req_id = id.unwrap_or(Value::Null);
    let Some(method_name) = method else {
        return Some(jsonrpc_error(
            &req_id,
            -32600,
            "Invalid Request: missing method",
        ));
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    match method_name {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(jsonrpc_ok(
                &req_id,
                &json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "phone-cli",
                        "version": VERSION
                    }
                }),
            ))
        }
        "ping" => Some(jsonrpc_ok(&req_id, &json!({}))),
        "tools/list" => Some(jsonrpc_ok(
            &req_id,
            &json!({ "tools": mcp_tool_definitions_with_options(defaults, screenshot_root.map(McpScreenshotRoot::path)) }),
        )),
        "tools/call" => Some(handle_tools_call_with_http_namespace(
            &req_id,
            &params,
            defaults,
            screenshot_root,
            None,
            executor,
        )),
        other => Some(jsonrpc_error(
            &req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

fn namespace_http_session_key(
    http_session_key: &str,
    requested: Option<&str>,
) -> Result<String, CliError> {
    let Some(trimmed) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(http_session_key.to_string());
    };
    validate_session_key(trimmed)?;
    let combined = format!("{http_session_key}--{trimmed}");
    if combined.len() <= 128 {
        Ok(combined)
    } else {
        let digest = sha256_bytes_hex(trimmed.as_bytes());
        Ok(format!("{http_session_key}--{}", &digest[..32]))
    }
}

struct McpHttpCallContext<'a> {
    session_namespace: &'a str,
    authenticated: bool,
}

fn mcp_call_targets_macos_desktop(global: &GlobalOptions, cmd: &Command) -> bool {
    global.platform == Some(TargetPlatform::MacOs)
        || matches!(cmd, Command::Doctor(DoctorTarget::MacOs))
        || (global.platform.is_none()
            && crate::backend::device_resolves_to_macos(global.device.as_deref()))
}

fn execute_mcp_screenshot_in_dir<F>(
    global: &GlobalOptions,
    root: &McpScreenshotRoot,
    rel_path: Option<&str>,
    want_base64: bool,
    executor: &F,
) -> Result<CommandOutput, CliError>
where
    F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError>,
{
    let capture_cmd = Command::Screenshot {
        path: None,
        base64: true,
    };
    let out = executor(global, &capture_cmd)?;
    if out.exit_code != EXIT_OK {
        return Ok(out);
    }
    let encoded = out
        .json
        .get("base64")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::runtime(
                "screenshot_error",
                "screenshot capture did not return PNG bytes",
            )
        })?;
    let png_bytes = decode_base64(encoded).map_err(|err| {
        CliError::runtime(
            "screenshot_error",
            format!("invalid screenshot base64 payload: {err}"),
        )
    })?;
    let written = write_mcp_screenshot_exclusive(root, rel_path, &png_bytes)?;
    let written_str = written.display().to_string();

    let text = if want_base64 {
        format!(
            "ok: saved screenshot to {written_str} ({} bytes)\n{encoded}",
            png_bytes.len()
        )
    } else {
        format!(
            "ok: saved screenshot to {written_str} ({} bytes)",
            png_bytes.len()
        )
    };

    let mut payload = serde_json::Map::new();
    payload.insert("bytes".to_string(), json!(png_bytes.len()));
    payload.insert("mimeType".to_string(), json!("image/png"));
    if let Some((width, height)) = png_dimensions(&png_bytes) {
        payload.insert("width".to_string(), json!(width));
        payload.insert("height".to_string(), json!(height));
    }
    payload.insert("path".to_string(), json!(written_str));
    if want_base64 {
        payload.insert("base64".to_string(), json!(encoded));
    }
    Ok(CommandOutput::ok(text, Value::Object(payload)))
}

#[allow(clippy::too_many_lines)]
fn handle_tools_call_with_http_namespace<F>(
    req_id: &Value,
    params: &Value,
    defaults: &GlobalOptions,
    screenshot_root: Option<&McpScreenshotRoot>,
    http_ctx: Option<McpHttpCallContext<'_>>,
    executor: &F,
) -> Value
where
    F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError>,
{
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "Invalid params: missing tool name");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    if matches!(
        name,
        "phone_map_show" | "phone_map_route" | "phone_map_validate"
    ) && args.as_object().is_some_and(|obj| obj.contains_key("path"))
    {
        return jsonrpc_error(req_id, -32602, MCP_MAP_PATH_REJECTED_MSG);
    }

    if args
        .as_object()
        .is_some_and(|obj| obj.contains_key("x86simBin"))
    {
        return jsonrpc_error(req_id, -32602, MCP_X86SIM_BIN_REJECTED_MSG);
    }

    if args
        .as_object()
        .is_some_and(|obj| obj.contains_key("screenshotDir") || obj.contains_key("screenshot_dir"))
    {
        return jsonrpc_error(req_id, -32602, MCP_SCREENSHOT_DIR_REJECTED_MSG);
    }

    if args.as_object().is_some_and(|obj| {
        MCP_VISION_FORBIDDEN_KEYS
            .iter()
            .any(|key| obj.contains_key(*key))
    }) {
        return jsonrpc_error(req_id, -32602, MCP_VISION_OVERRIDE_REJECTED_MSG);
    }

    let (mut global, cmd) =
        match parse_mcp_tool_call_with_screenshot_root(name, &args, defaults, screenshot_root) {
            Ok(pair) => pair,
            Err(err) => {
                let text = serde_json::to_string_pretty(&err.to_json_value())
                    .unwrap_or_else(|_| err.to_compact_text());
                return jsonrpc_ok(
                    req_id,
                    &json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": err.to_json_value(),
                        "isError": true
                    }),
                );
            }
        };

    if let Some(ctx) = http_ctx {
        if !ctx.authenticated {
            global.disallow_macos_desktop = true;
            if mcp_call_targets_macos_desktop(&global, &cmd) {
                let err = crate::backend::macos_http_auth_required_error();
                let text = serde_json::to_string_pretty(&err.to_json_value())
                    .unwrap_or_else(|_| err.to_compact_text());
                return jsonrpc_ok(
                    req_id,
                    &json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": err.to_json_value(),
                        "isError": true
                    }),
                );
            }
        }
        match namespace_http_session_key(ctx.session_namespace, global.session.as_deref()) {
            Ok(scoped) => global.session = Some(scoped),
            Err(err) => {
                let text = serde_json::to_string_pretty(&err.to_json_value())
                    .unwrap_or_else(|_| err.to_compact_text());
                return jsonrpc_ok(
                    req_id,
                    &json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": err.to_json_value(),
                        "isError": true
                    }),
                );
            }
        }
    }

    let exec_result = match (&cmd, screenshot_root) {
        (Command::Screenshot { path, base64 }, Some(root)) if path.is_some() || !*base64 => {
            execute_mcp_screenshot_in_dir(&global, root, path.as_deref(), *base64, executor)
        }
        _ => executor(&global, &cmd),
    };

    match exec_result {
        Ok(out) => {
            let is_error = out.exit_code != EXIT_OK;
            let structured = out.to_json_envelope();
            let text = if global.json {
                serde_json::to_string_pretty(&structured).unwrap_or(out.text)
            } else {
                out.text
            };
            let mut content = vec![json!({ "type": "text", "text": text })];
            if matches!(cmd, Command::Screenshot { .. }) {
                if let Some(b64) = structured
                    .get("base64")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = structured
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    content.push(json!({
                        "type": "image",
                        "data": b64,
                        "mimeType": mime
                    }));
                }
            }
            if matches!(
                cmd,
                Command::Snapshot {
                    screenshot: Some(_),
                    ..
                } | Command::Read {
                    screenshot: Some(_),
                    ..
                }
            ) {
                if let Some(b64) = structured
                    .pointer("/screenshot/base64")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = structured
                        .pointer("/screenshot/mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    content.push(json!({
                        "type": "image",
                        "data": b64,
                        "mimeType": mime
                    }));
                }
            }
            if matches!(
                cmd,
                Command::Snapshot { som: Some(_), .. } | Command::Read { som: Some(_), .. }
            ) {
                if let Some(b64) = structured
                    .pointer("/som/base64")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = structured
                        .pointer("/som/mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    content.push(json!({
                        "type": "image",
                        "data": b64,
                        "mimeType": mime
                    }));
                }
            }
            let mut result = serde_json::Map::new();
            result.insert("content".to_string(), Value::Array(content));
            result.insert("structuredContent".to_string(), structured);
            if is_error {
                result.insert("isError".to_string(), json!(true));
            }
            jsonrpc_ok(req_id, &Value::Object(result))
        }
        Err(err) => {
            let text = serde_json::to_string_pretty(&err.to_json_value())
                .unwrap_or_else(|_| err.to_compact_text());
            jsonrpc_ok(
                req_id,
                &json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": err.to_json_value(),
                    "isError": true
                }),
            )
        }
    }
}

/// Parses an MCP `tools/call` invocation into `(GlobalOptions, Command)`.
///
/// # Errors
///
/// Returns [`CliError`] for unknown tool names or invalid tool arguments.
pub fn parse_mcp_tool_call(
    tool_name: &str,
    args: &Value,
    defaults: &GlobalOptions,
) -> Result<(GlobalOptions, Command), CliError> {
    parse_mcp_tool_call_with_screenshot_dir(tool_name, args, defaults, None)
}

/// Parses an MCP `tools/call` invocation with an optional operator-configured screenshot root.
///
/// # Errors
///
/// Returns [`CliError`] for unknown tool names, operator mode-lock conflicts, disabled or unsafe
/// screenshot paths, or invalid tool arguments.
pub fn parse_mcp_tool_call_with_screenshot_dir(
    tool_name: &str,
    args: &Value,
    defaults: &GlobalOptions,
    screenshot_dir: Option<&Path>,
) -> Result<(GlobalOptions, Command), CliError> {
    let opened_root = match screenshot_dir {
        Some(dir) if tool_name == "phone_screenshot" => Some(McpScreenshotRoot::open(dir)?),
        _ => None,
    };
    parse_mcp_tool_call_with_screenshot_root(tool_name, args, defaults, opened_root.as_ref())
}

#[allow(clippy::too_many_lines)]
fn parse_mcp_tool_call_with_screenshot_root(
    tool_name: &str,
    args: &Value,
    defaults: &GlobalOptions,
    screenshot_root: Option<&McpScreenshotRoot>,
) -> Result<(GlobalOptions, Command), CliError> {
    let mut global = defaults.clone();
    if args
        .as_object()
        .is_some_and(|obj| obj.contains_key("screenshotDir") || obj.contains_key("screenshot_dir"))
    {
        return Err(CliError::bad_request(
            "invalid_params",
            MCP_SCREENSHOT_DIR_REJECTED_MSG,
        ));
    }
    if let Some(dev) = args.get("device").and_then(Value::as_str) {
        if !dev.trim().is_empty() {
            global.device = Some(dev.trim().to_string());
        }
    }
    if let Some(plat) = args.get("platform").and_then(Value::as_str) {
        global.platform = Some(TargetPlatform::parse(plat)?);
    }
    let parse_opt_ios_host = |key: &str| -> Result<Option<String>, CliError> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    let parsed = crate::ios_native::parse_ios_host(trimmed)
                        .map_err(|e| CliError::bad_request("bad_request", e))?;
                    Ok(Some(parsed.normalized()))
                }
            }
            Some(_) => Err(CliError::bad_request(
                "bad_request",
                format!("{key} must be a string (<ip-or-host>[:port])"),
            )),
        }
    };
    let chosen_ios_host = match (
        parse_opt_ios_host("ios_host")?,
        parse_opt_ios_host("iosHost")?,
    ) {
        (Some(a), Some(b)) if a != b => {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot pass conflicting ios_host and iosHost values",
            ));
        }
        (Some(host), _) | (None, Some(host)) => Some(host),
        (None, None) => None,
    };
    if let Some(host) = chosen_ios_host {
        global.ios_host = Some(host);
    }
    if let Some(wda) = args.get("wdaUrl").and_then(Value::as_str) {
        if !wda.trim().is_empty() {
            global.wda_url = Some(wda.trim().to_string());
        }
    }
    if let Some(sock) = args.get("vphoneSock").and_then(Value::as_str) {
        if !sock.trim().is_empty() {
            global.vphone_sock = Some(sock.trim().to_string());
        }
    }
    if let Some(url) = args.get("vphoneUrl").and_then(Value::as_str) {
        if !url.trim().is_empty() {
            global.vphone_url = Some(url.trim().to_string());
        }
    }
    if args
        .as_object()
        .is_some_and(|obj| obj.contains_key("x86simBin"))
    {
        return Err(CliError::bad_request(
            "invalid_params",
            MCP_X86SIM_BIN_REJECTED_MSG,
        ));
    }
    if args.as_object().is_some_and(|obj| {
        MCP_VISION_FORBIDDEN_KEYS
            .iter()
            .any(|key| obj.contains_key(*key))
    }) {
        return Err(CliError::bad_request(
            "invalid_params",
            MCP_VISION_OVERRIDE_REJECTED_MSG,
        ));
    }
    if let Some(url) = args.get("x86simUrl").and_then(Value::as_str) {
        if !url.trim().is_empty() {
            global.x86sim_url = Some(url.trim().to_string());
        }
    }
    if let Some(sock) = args.get("x86simSock").and_then(Value::as_str) {
        if !sock.trim().is_empty() {
            global.x86sim_sock = Some(sock.trim().to_string());
        }
    }
    if global.vphone_sock.is_some() && global.vphone_url.is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine vphoneSock with vphoneUrl; pass only one",
        ));
    }
    let x86sim_count = usize::from(global.x86sim_bin.is_some())
        + usize::from(global.x86sim_url.is_some())
        + usize::from(global.x86sim_sock.is_some());
    if x86sim_count > 1 {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine --x86sim-bin, x86simUrl, and x86simSock; pass only one",
        ));
    }
    let has_vphone = global.vphone_sock.is_some() || global.vphone_url.is_some();
    let has_x86sim = x86sim_count > 0;
    if global.wda_url.is_some() && has_vphone {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine wdaUrl with vphoneSock or vphoneUrl; pass only one",
        ));
    }
    if has_x86sim && (global.wda_url.is_some() || has_vphone) {
        return Err(CliError::bad_request(
            "bad_request",
            "cannot combine x86sim* options with wdaUrl or vphone*; pass only one",
        ));
    }
    match args.get("cloud") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(requested)) => {
            if *requested != defaults.cloud {
                let msg = if defaults.cloud {
                    "MCP server is locked to Lusor Cloud mode by the operator (`phone mcp --cloud`); per-call cloud: false is not allowed"
                } else {
                    "MCP server is locked to local mode by the operator (`phone mcp`); per-call cloud: true is not allowed"
                };
                return Err(CliError::bad_request("mode_locked", msg));
            }
        }
        Some(_) => {
            return Err(CliError::bad_request(
                "bad_request",
                "cloud must be a boolean",
            ));
        }
    }
    if let Some(raw_humanize) = args.get("humanize") {
        if let Some(val) = raw_humanize.as_bool() {
            global.humanize = Some(val);
        } else if !raw_humanize.is_null() {
            return Err(CliError::bad_request(
                "bad_request",
                "humanize must be a boolean",
            ));
        }
    }
    if global.ios_host.is_some() {
        if global.cloud {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine ios_host with cloud: true; pass only one",
            ));
        }
        if global.platform == Some(TargetPlatform::Android) {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine ios_host with platform: \"android\"; ios_host targets iOS 27+ RemotePairing",
            ));
        }
        if global.wda_url.is_some()
            || has_vphone
            || has_x86sim
            || global.direct_adb
            || global.embedded_usbmuxd
        {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine ios_host with wdaUrl, vphone*, x86sim*, direct-adb, or embedded-usbmuxd; pass only one",
            ));
        }
    }
    crate::backend::validate_effective_macos_target_conflicts(&global)?;
    if let Some(session) = args.get("session").and_then(Value::as_str) {
        if !session.trim().is_empty() {
            global.session = Some(session.trim().to_string());
        }
    }
    if let Some(lease) = args.get("lease").and_then(Value::as_str) {
        if !lease.trim().is_empty() {
            global.lease = Some(lease.trim().to_string());
        }
    }
    if let Some(wait_val) = args.get("waitSecs") {
        if !wait_val.is_null() {
            let secs = wait_val.as_u64().ok_or_else(|| {
                CliError::bad_request("bad_request", "waitSecs must be a non-negative integer")
            })?;
            global.wait_secs = Some(validate_wait_secs(secs)?);
        }
    }

    let cmd = match tool_name {
        "phone_devices" => {
            if let Some(raw_fmt) = args.get("format").and_then(Value::as_str) {
                let fmt = OutputFormat::parse(raw_fmt)?;
                global.format = fmt;
                global.format_explicit = true;
                global.json = fmt == OutputFormat::Json;
            }
            Command::Devices(DevicesAction::List)
        }
        "phone_doctor" => {
            let target = match args.get("target").and_then(Value::as_str) {
                None | Some("" | "all") => DoctorTarget::All,
                Some("ios" | "iphone") => DoctorTarget::Ios,
                Some("android") => DoctorTarget::Android,
                Some("macos" | "mac" | "desktop") => DoctorTarget::MacOs,
                Some("cloud") => DoctorTarget::Cloud,
                Some(other) => {
                    return Err(CliError::bad_request(
                        "bad_request",
                        format!("unknown doctor target \"{other}\""),
                    ));
                }
            };
            if !defaults.cloud && target == DoctorTarget::Cloud {
                return Err(CliError::bad_request(
                    "mode_locked",
                    "MCP server is locked to local mode by the operator (`phone mcp`); phone_doctor target \"cloud\" is not allowed",
                ));
            }
            if defaults.cloud
                && matches!(
                    target,
                    DoctorTarget::Ios | DoctorTarget::Android | DoctorTarget::MacOs
                )
            {
                let name = match target {
                    DoctorTarget::Ios => "ios",
                    DoctorTarget::Android => "android",
                    DoctorTarget::MacOs => "macos",
                    DoctorTarget::All | DoctorTarget::Cloud => unreachable!(),
                };
                return Err(CliError::bad_request(
                    "mode_locked",
                    format!(
                        "MCP server is locked to Lusor Cloud mode by the operator (`phone mcp --cloud`); phone_doctor target \"{name}\" is not allowed"
                    ),
                ));
            }
            Command::Doctor(target)
        }
        "phone_snapshot" => {
            let interactive = args
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let som_flag = args.get("som").and_then(Value::as_bool).unwrap_or(false);
            if global.cloud && som_flag {
                return Err(CliError::bad_request(
                    "unsupported_cloud_option",
                    "som is not supported with cloud: true because Cloud state and screenshot requests are separate captures and cannot guarantee atomic frame alignment",
                ));
            }
            let read = if let Some(raw_read) = args.get("read").and_then(Value::as_str) {
                let parsed = SnapshotReadMode::parse(raw_read)?;
                if global.cloud {
                    return Err(CliError::bad_request(
                        "unsupported_cloud_option",
                        format!(
                            "read \"{}\" is not supported with cloud: true; omit read on cloud snapshots",
                            parsed.as_str()
                        ),
                    ));
                }
                parsed
            } else if som_flag {
                SnapshotReadMode::Hybrid
            } else {
                SnapshotReadMode::Tree
            };
            let screenshot = args
                .get("screenshot")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .then_some(SnapshotScreenshotSpec {
                    path: None,
                    base64: true,
                });
            let som = som_flag.then_some(SnapshotSomSpec {
                out_path: None,
                base64: true,
            });
            if let Some(raw_fmt) = args.get("format").and_then(Value::as_str) {
                let fmt = OutputFormat::parse(raw_fmt)?;
                global.format = fmt;
                global.format_explicit = true;
                global.json = fmt == OutputFormat::Json;
            }
            Command::Snapshot {
                interactive,
                read,
                screenshot,
                som,
                diff: false,
            }
        }
        "phone_read" => {
            let interactive = args
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let som_flag = args.get("som").and_then(Value::as_bool).unwrap_or(false);
            if global.cloud && som_flag {
                return Err(CliError::bad_request(
                    "unsupported_cloud_option",
                    "som is not supported with cloud: true because Cloud state and screenshot requests are separate captures and cannot guarantee atomic frame alignment",
                ));
            }
            let read = if let Some(raw_read) = args.get("read").and_then(Value::as_str) {
                let parsed = SnapshotReadMode::parse(raw_read)?;
                if global.cloud {
                    return Err(CliError::bad_request(
                        "unsupported_cloud_option",
                        format!(
                            "read \"{}\" is not supported with cloud: true; omit read on cloud reads",
                            parsed.as_str()
                        ),
                    ));
                }
                parsed
            } else if som_flag {
                SnapshotReadMode::Hybrid
            } else {
                SnapshotReadMode::Tree
            };
            let screenshot = args
                .get("screenshot")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .then_some(SnapshotScreenshotSpec {
                    path: None,
                    base64: true,
                });
            let som = som_flag.then_some(SnapshotSomSpec {
                out_path: None,
                base64: true,
            });
            if let Some(raw_fmt) = args.get("format").and_then(Value::as_str) {
                let fmt = OutputFormat::parse(raw_fmt)?;
                global.format = fmt;
                global.format_explicit = true;
                global.json = fmt == OutputFormat::Json;
            }
            Command::Read {
                interactive,
                read,
                screenshot,
                som,
            }
        }
        "phone_tap" => parse_mcp_tap_command(args)?,
        "phone_type" => Command::Type(parse_mcp_type(args)?),
        "phone_swipe" => Command::Swipe(parse_mcp_swipe(args)?),
        "phone_swipe_catch" => Command::SwipeCatch(parse_mcp_swipe_catch(args)?),
        "phone_scroll" => {
            let dir_str = args
                .get("direction")
                .and_then(Value::as_str)
                .ok_or_else(|| CliError::bad_request("bad_request", "direction is required"))?;
            let direction = Direction::parse(dir_str)?;
            let amount = args.get("amount").and_then(Value::as_f64).unwrap_or(0.6);
            if !amount.is_finite() || amount <= 0.0 || amount > 1.0 {
                return Err(CliError::bad_request(
                    "bad_request",
                    "amount must be in (0.0, 1.0]",
                ));
            }
            Command::Scroll { direction, amount }
        }
        "phone_press" => {
            let key_raw = args
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| CliError::bad_request("bad_request", "key is required"))?;
            Command::Press {
                key: normalize_press_key_name(key_raw)?,
            }
        }
        "phone_open" => {
            let target = args
                .get("target")
                .or_else(|| args.get("app"))
                .or_else(|| args.get("url"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::bad_request("bad_request", "target is required"))?;
            Command::Open {
                target: target.to_string(),
            }
        }
        "phone_screenshot" => {
            let raw_path = match args.get("path") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => {
                    if screenshot_root.is_none() {
                        return Err(CliError::bad_request(
                            "screenshot_path_disabled",
                            "MCP phone_screenshot returns inline bytes only by default and cannot write host files; omit 'path' or start `phone mcp --screenshot-dir <dir>`",
                        ));
                    }
                    return Err(CliError::bad_request(
                        "bad_request",
                        "path must be a string",
                    ));
                }
            };
            let raw_base64 = match args.get("base64") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => {
                    return Err(CliError::bad_request(
                        "bad_request",
                        "base64 must be a boolean",
                    ));
                }
            };
            match screenshot_root {
                None => {
                    if raw_path.is_some() {
                        return Err(CliError::bad_request(
                            "screenshot_path_disabled",
                            "MCP phone_screenshot returns inline bytes only by default and cannot write host files; omit 'path' or start `phone mcp --screenshot-dir <dir>` (or set PHONE_CLI_MCP_SCREENSHOT_DIR)",
                        ));
                    }
                    if raw_base64 == Some(false) {
                        return Err(CliError::bad_request(
                            "screenshot_path_disabled",
                            "MCP phone_screenshot returns inline bytes only by default and cannot disable base64 output; omit 'base64' (or pass base64: true) or start `phone mcp --screenshot-dir <dir>`",
                        ));
                    }
                    Command::Screenshot {
                        path: None,
                        base64: true,
                    }
                }
                Some(root) => {
                    let validated_rel = match raw_path {
                        Some(rel) => {
                            let segments = parse_confined_relative_segments(rel)?;
                            preflight_confined_screenshot_target(root, &segments)?;
                            Some(rel.to_string())
                        }
                        None => None,
                    };
                    let base64 = raw_base64.unwrap_or(validated_rel.is_none());
                    Command::Screenshot {
                        path: validated_rel,
                        base64,
                    }
                }
            }
        }
        "phone_browser" | "phone_cdp" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| CliError::bad_request("bad_request", "action is required"))?;
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&p| p > 0);
            let tab = args
                .get("tab")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let cdp = match action {
                "tabs" => CdpAction::Tabs { port },
                "ws" => {
                    let protocol = match args.get("protocol").and_then(Value::as_str) {
                        Some(raw) if !raw.trim().is_empty() => Some(BrowserProtocol::parse(raw)?),
                        _ => None,
                    };
                    let raw_compat = args
                        .get("cdpCompat")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if protocol == Some(BrowserProtocol::Webkit) && raw_compat {
                        return Err(CliError::bad_request(
                            "bad_request",
                            "cannot combine protocol=\"webkit\" with cdpCompat=true",
                        ));
                    }
                    let cdp_compat = raw_compat || protocol == Some(BrowserProtocol::Cdp);
                    CdpAction::Ws {
                        port,
                        tab,
                        protocol,
                        cdp_compat,
                    }
                }
                "eval" => {
                    let expression = args
                        .get("expression")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            CliError::bad_request("bad_request", "expression is required for eval")
                        })?
                        .to_string();
                    CdpAction::Eval {
                        expression,
                        port,
                        tab,
                    }
                }
                "url" => {
                    let target_url = args
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToString::to_string);
                    CdpAction::Url {
                        target_url,
                        port,
                        tab,
                    }
                }
                "call" => {
                    let method = args
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            CliError::bad_request("bad_request", "method is required for call")
                        })?
                        .to_string();
                    let params = match args.get("params") {
                        None | Some(Value::Null) => json!({}),
                        Some(obj @ Value::Object(_)) => obj.clone(),
                        Some(_) => {
                            return Err(CliError::bad_request(
                                "bad_request",
                                "params must be a JSON object",
                            ));
                        }
                    };
                    CdpAction::Call {
                        method,
                        params,
                        port,
                        tab,
                    }
                }
                other => {
                    return Err(CliError::bad_request(
                        "bad_request",
                        format!("unknown browser action \"{other}\""),
                    ));
                }
            };
            Command::Cdp(cdp)
        }
        "phone_map_show" => {
            let input = parse_mcp_map_input(args)?;
            let format = match args.get("format").and_then(Value::as_str) {
                Some(raw) if !raw.trim().is_empty() => Some(MapShowFormat::parse(raw)?),
                _ => None,
            };
            Command::Map(MapAction::Show { input, format })
        }
        "phone_map_route" => {
            let input = parse_mcp_map_input(args)?;
            let to = args
                .get("to")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliError::bad_request("bad_request", "to is required"))?
                .to_string();
            let app = args
                .get("app")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let from_title = args
                .get("fromTitle")
                .or_else(|| args.get("from_title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let max_depth = match args.get("maxDepth").or_else(|| args.get("max_depth")) {
                None | Some(Value::Null) => None,
                Some(val) => {
                    let parsed = val
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&d| (1..=8).contains(&d))
                        .ok_or_else(|| {
                            CliError::bad_request(
                                "bad_request",
                                "maxDepth must be an integer between 1 and 8",
                            )
                        })?;
                    Some(parsed)
                }
            };
            Command::Map(MapAction::Route {
                input,
                to,
                app,
                from_title,
                max_depth,
            })
        }
        "phone_map_validate" => {
            let input = parse_mcp_map_input(args)?;
            let strict = args.get("strict").and_then(Value::as_bool).unwrap_or(false);
            Command::Map(MapAction::Validate { input, strict })
        }
        other => {
            return Err(CliError::bad_request(
                "unknown_tool",
                format!("unknown MCP tool \"{other}\""),
            ));
        }
    };

    Ok((global, cmd))
}

fn parse_mcp_tap_command(args: &Value) -> Result<Command, CliError> {
    let spec = parse_mcp_tap(args)?;
    let long_flag = args.get("long").and_then(Value::as_bool).unwrap_or(false);
    let duration_val = args.get("durationMs").or_else(|| args.get("ms"));
    let duration_ms = match duration_val {
        None | Some(Value::Null) => None,
        Some(v) => {
            let parsed = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&ms| (50..=10_000).contains(&ms))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        "durationMs must be an integer between 50 and 10000",
                    )
                })?;
            Some(parsed)
        }
    };
    if long_flag || duration_ms.is_some() {
        Ok(Command::LongTap(LongTapSpec {
            target: spec.target,
            duration_ms: duration_ms.unwrap_or(600),
        }))
    } else {
        Ok(Command::Tap(spec))
    }
}

fn parse_mcp_tap(args: &Value) -> Result<TapSpec, CliError> {
    let seq = args.get("seq").and_then(Value::as_u64);
    let index = args
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());

    if let Some(r) = args.get("ref").and_then(Value::as_str) {
        return Ok(TapSpec {
            target: Target::Ref {
                r#ref: r.to_string(),
                seq,
            },
        });
    }
    if let (Some(x), Some(y)) = (
        args.get("x").and_then(Value::as_i64),
        args.get("y").and_then(Value::as_i64),
    ) {
        let xi =
            i32::try_from(x).map_err(|_| CliError::bad_request("bad_request", "x out of range"))?;
        let yi =
            i32::try_from(y).map_err(|_| CliError::bad_request("bad_request", "y out of range"))?;
        return Ok(TapSpec {
            target: Target::Coords(Point { x: xi, y: yi }),
        });
    }
    if let Some(text) = args.get("text").and_then(Value::as_str) {
        let mut sel = Selector::text(text);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        return Ok(TapSpec {
            target: Target::Selector(sel),
        });
    }
    if let Some(desc) = args.get("desc").and_then(Value::as_str) {
        let mut sel = Selector::desc(desc);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        return Ok(TapSpec {
            target: Target::Selector(sel),
        });
    }
    if let Some(res) = args.get("res").and_then(Value::as_str) {
        let mut sel = Selector::res(res);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        return Ok(TapSpec {
            target: Target::Selector(sel),
        });
    }
    Err(CliError::bad_request(
        "bad_request",
        "phone_tap requires ref, x+y, or one of text/desc/res",
    ))
}

fn parse_mcp_type(args: &Value) -> Result<TypeSpec, CliError> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CliError::bad_request("bad_request", "text is required"))?
        .to_string();
    let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
    let seq = args.get("seq").and_then(Value::as_u64);
    let index = args
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());

    let target = if let Some(r) = args.get("ref").and_then(Value::as_str) {
        Some(Target::Ref {
            r#ref: r.to_string(),
            seq,
        })
    } else if let Some(sel_text) = args.get("targetText").and_then(Value::as_str) {
        let mut sel = Selector::text(sel_text);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        Some(Target::Selector(sel))
    } else if let Some(desc) = args.get("desc").and_then(Value::as_str) {
        let mut sel = Selector::desc(desc);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        Some(Target::Selector(sel))
    } else if let Some(res) = args.get("res").and_then(Value::as_str) {
        let mut sel = Selector::res(res);
        if let Some(i) = index {
            sel = sel.with_index(i);
        }
        Some(Target::Selector(sel))
    } else {
        None
    };

    Ok(TypeSpec {
        text,
        target,
        clear,
        submit,
    })
}

fn parse_mcp_swipe(args: &Value) -> Result<SwipeSpec, CliError> {
    let duration_ms = args
        .get("ms")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| (1..=60_000).contains(&n))
        .unwrap_or(300);

    if let Some(dir) = args.get("direction").and_then(Value::as_str) {
        return Ok(SwipeSpec::Directed {
            direction: Direction::parse(dir)?,
            duration_ms,
        });
    }
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
        args.get("x1").and_then(Value::as_i64),
        args.get("y1").and_then(Value::as_i64),
        args.get("x2").and_then(Value::as_i64),
        args.get("y2").and_then(Value::as_i64),
    ) {
        let p1 = Point {
            x: i32::try_from(x1)
                .map_err(|_| CliError::bad_request("bad_request", "x1 out of range"))?,
            y: i32::try_from(y1)
                .map_err(|_| CliError::bad_request("bad_request", "y1 out of range"))?,
        };
        let p2 = Point {
            x: i32::try_from(x2)
                .map_err(|_| CliError::bad_request("bad_request", "x2 out of range"))?,
            y: i32::try_from(y2)
                .map_err(|_| CliError::bad_request("bad_request", "y2 out of range"))?,
        };
        return Ok(SwipeSpec::Coords {
            start: p1,
            end: p2,
            duration_ms,
        });
    }
    Err(CliError::bad_request(
        "bad_request",
        "phone_swipe requires direction or x1, y1, x2, y2",
    ))
}

fn parse_mcp_u32_opt(
    args: &Value,
    camel: &str,
    snake: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Result<u32, CliError> {
    let raw = args.get(camel).or_else(|| args.get(snake));
    match raw {
        None | Some(Value::Null) => Ok(default),
        Some(val) => {
            let parsed = val
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| (min..=max).contains(&n))
                .ok_or_else(|| {
                    CliError::bad_request(
                        "bad_request",
                        format!("{camel} must be an integer between {min} and {max}"),
                    )
                })?;
            Ok(parsed)
        }
    }
}

fn parse_mcp_swipe_catch(args: &Value) -> Result<crate::cli::SwipeCatchSpec, CliError> {
    use lusor_drivers::humanize::{
        SwipeCatchOpts, SWIPE_CATCH_DEFAULT_AFTER_MS, SWIPE_CATCH_DEFAULT_DURATION_MS,
        SWIPE_CATCH_DEFAULT_HOLD_MS, SWIPE_CATCH_MAX_AFTER_MS, SWIPE_CATCH_MAX_DURATION_MS,
        SWIPE_CATCH_MAX_HOLD_MS, SWIPE_CATCH_MIN_HOLD_MS,
    };

    let duration_ms = match args
        .get("ms")
        .or_else(|| args.get("durationMs"))
        .or_else(|| args.get("duration_ms"))
    {
        None | Some(Value::Null) => SWIPE_CATCH_DEFAULT_DURATION_MS,
        Some(val) => val
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| (1..=SWIPE_CATCH_MAX_DURATION_MS).contains(&n))
            .ok_or_else(|| {
                CliError::bad_request(
                    "bad_request",
                    format!("ms must be an integer between 1 and {SWIPE_CATCH_MAX_DURATION_MS}"),
                )
            })?,
    };
    let catch_after_ms = parse_mcp_u32_opt(
        args,
        "catchAfterMs",
        "catch_after_ms",
        SWIPE_CATCH_DEFAULT_AFTER_MS,
        0,
        SWIPE_CATCH_MAX_AFTER_MS,
    )?;
    let catch_hold_ms = parse_mcp_u32_opt(
        args,
        "catchHoldMs",
        "catch_hold_ms",
        SWIPE_CATCH_DEFAULT_HOLD_MS,
        SWIPE_CATCH_MIN_HOLD_MS,
        SWIPE_CATCH_MAX_HOLD_MS,
    )?;
    let catch_back_px = parse_mcp_u32_opt(args, "catchBackPx", "catch_back_px", 0, 0, 5_000)?;

    let opts = SwipeCatchOpts {
        duration_ms,
        catch_after_ms,
        catch_hold_ms,
        catch_back_px,
    };

    if let Some(dir) = args.get("direction").and_then(Value::as_str) {
        return Ok(crate::cli::SwipeCatchSpec {
            target: crate::cli::SwipeCatchTarget::Directed {
                direction: Direction::parse(dir)?,
            },
            opts,
        });
    }
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
        args.get("x1").and_then(Value::as_i64),
        args.get("y1").and_then(Value::as_i64),
        args.get("x2").and_then(Value::as_i64),
        args.get("y2").and_then(Value::as_i64),
    ) {
        let p1 = Point {
            x: i32::try_from(x1)
                .map_err(|_| CliError::bad_request("bad_request", "x1 out of range"))?,
            y: i32::try_from(y1)
                .map_err(|_| CliError::bad_request("bad_request", "y1 out of range"))?,
        };
        let p2 = Point {
            x: i32::try_from(x2)
                .map_err(|_| CliError::bad_request("bad_request", "x2 out of range"))?,
            y: i32::try_from(y2)
                .map_err(|_| CliError::bad_request("bad_request", "y2 out of range"))?,
        };
        return Ok(crate::cli::SwipeCatchSpec {
            target: crate::cli::SwipeCatchTarget::Coords { start: p1, end: p2 },
            opts,
        });
    }
    Err(CliError::bad_request(
        "bad_request",
        "phone_swipe_catch requires direction or x1, y1, x2, y2",
    ))
}

fn parse_mcp_map_input(args: &Value) -> Result<MapInput, CliError> {
    if args.as_object().is_some_and(|obj| obj.contains_key("path")) {
        return Err(CliError::bad_request(
            "invalid_params",
            MCP_MAP_PATH_REJECTED_MSG,
        ));
    }
    let Some(map_val) = args.get("map").filter(|v| !v.is_null()) else {
        return Err(CliError::bad_request(
            "bad_request",
            "map (JSON object) is required",
        ));
    };
    if !map_val.is_object() {
        return Err(CliError::bad_request(
            "bad_request",
            "map must be a JSON object",
        ));
    }
    Ok(MapInput::Inline(map_val.clone()))
}

/// Returns the list of 16 MCP tool definitions exposed by `phone mcp` in default local bytes-only mode.
#[must_use]
pub fn mcp_tool_definitions() -> Vec<Value> {
    mcp_tool_definitions_for(&GlobalOptions::default())
}

/// Returns the list of 16 MCP tool definitions tailored to `defaults` (local vs `--cloud`, bytes-only screenshots).
#[must_use]
pub fn mcp_tool_definitions_for(defaults: &GlobalOptions) -> Vec<Value> {
    mcp_tool_definitions_with_options(defaults, None)
}

/// Returns the list of 16 MCP tool definitions tailored to `defaults` and optional `--screenshot-dir`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn mcp_tool_definitions_with_options(
    defaults: &GlobalOptions,
    screenshot_dir: Option<&Path>,
) -> Vec<Value> {
    let cloud_mode = defaults.cloud;
    let platform_enum = if cloud_mode {
        json!(["ios", "android"])
    } else {
        json!(["ios", "android", "macos"])
    };

    let devices_schema = if cloud_mode {
        json!({
            "type": "object",
            "properties": {
                "platform": { "type": "string", "enum": ["ios", "android"] },
                "format": { "type": "string", "enum": ["compact", "markdown", "json"] }
            }
        })
    } else {
        json!({
            "type": "object",
            "properties": {
                "platform": { "type": "string", "enum": ["ios", "android", "macos"] },
                "format": { "type": "string", "enum": ["compact", "markdown", "json"] },
                "wdaUrl": { "type": "string" },
                "vphoneSock": { "type": "string" },
                "vphoneUrl": { "type": "string" },
                "x86simUrl": { "type": "string" },
                "x86simSock": { "type": "string" }
            }
        })
    };

    let devices_desc = if cloud_mode {
        "List Lusor Cloud phones (server locked to Lusor Cloud mode)."
    } else {
        "List connected local Apple devices (iPhones, iPads, Simulators, vphone-cli 3.x virtual guests, out-of-process Linux x86sim iOS/iPadOS/tvOS/watchOS/visionOS simulators, native macOS desktop) and Android devices (phones, tablets, Android TV, Fire TV, Wear OS) with formFactor and deviceOs metadata (server locked to local mode)."
    };

    let doctor_schema = if cloud_mode {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string", "enum": ["cloud", "all"] }
            }
        })
    } else {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string", "enum": ["all", "ios", "android", "macos"] },
                "platform": { "type": "string", "enum": ["ios", "android", "macos"] },
                "wdaUrl": { "type": "string" },
                "vphoneSock": { "type": "string" },
                "vphoneUrl": { "type": "string" },
                "x86simUrl": { "type": "string" },
                "x86simSock": { "type": "string" }
            }
        })
    };

    let doctor_desc = if cloud_mode {
        "Check Lusor Cloud authentication and connectivity (server locked to Lusor Cloud mode)."
    } else {
        "Check local iOS, vphone, x86sim, Android, and macOS desktop drivers (server locked to local mode)."
    };

    let (screenshot_desc, screenshot_schema) = if screenshot_dir.is_some() {
        (
            "Capture a PNG screenshot of the screen as inline image bytes, or write exclusively to a relative filename inside the operator-configured --screenshot-dir (never overwrites existing files).",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional relative filename inside the operator-configured --screenshot-dir (no absolute paths, '..', '.', or symlinks; fails if the file already exists)."
                    },
                    "base64": {
                        "type": "boolean",
                        "description": "Return inline base64 PNG bytes and an MCP image content block (defaults to true when path is omitted)."
                    },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
        )
    } else {
        (
            "Capture a PNG screenshot of the screen and return inline image bytes only (writes no host files).",
            json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
        )
    };

    vec![
        tool_def("phone_devices", devices_desc, devices_schema, cloud_mode),
        tool_def("phone_doctor", doctor_desc, doctor_schema, cloud_mode),
        tool_def(
            "phone_snapshot",
            "Read the current UI tree stamped with generational seq and e0..eN refs (iOS, Android, or native macOS desktop), optionally fusing zero-key local hybrid vision (read: \"hybrid\") and returning a PNG screenshot or Set-of-Mark (som: true) overlay.",
            json!({
                "type": "object",
                "properties": {
                    "interactive": { "type": "boolean" },
                    "read": { "type": "string", "enum": ["tree", "hybrid"], "description": "Screen read mode: 'tree' (default fast AX tree) or 'hybrid' (AX tree fused with zero-key local vision)." },
                    "som": { "type": "boolean", "description": "Render a Set-of-Mark (SoM) annotated PNG overlay with e0..eN boxes/badges and return it as an image content block (default false; implies read='hybrid' unless read='tree' is passed)." },
                    "screenshot": { "type": "boolean", "description": "Capture a PNG screenshot alongside the UI tree and return it as an image content block (default false)." },
                    "format": { "type": "string", "enum": ["compact", "markdown", "json"] },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_read",
            "Read the current screen as clean Markdown with generational seq and e0..eN refs (iOS, Android, or native macOS desktop), optionally fusing zero-key local hybrid vision (read: \"hybrid\") and returning a PNG screenshot or Set-of-Mark (som: true) overlay.",
            json!({
                "type": "object",
                "properties": {
                    "interactive": { "type": "boolean" },
                    "read": { "type": "string", "enum": ["tree", "hybrid"], "description": "Screen read mode: 'tree' (default fast AX tree) or 'hybrid' (AX tree fused with zero-key local vision)." },
                    "som": { "type": "boolean", "description": "Render a Set-of-Mark (SoM) annotated PNG overlay with e0..eN boxes/badges and return it as an image content block (default false)." },
                    "screenshot": { "type": "boolean", "description": "Capture a PNG screenshot alongside the screen read and return it as an image content block (default false)." },
                    "format": { "type": "string", "enum": ["markdown", "compact", "json"] },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_tap",
            "Tap (or press-and-hold with long: true / durationMs) an element by generational ref (e0), coordinates (x, y), or selector (text, desc, res).",
            json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "string" },
                    "seq": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "text": { "type": "string" },
                    "desc": { "type": "string" },
                    "res": { "type": "string" },
                    "index": { "type": "integer" },
                    "long": { "type": "boolean", "description": "Press and hold instead of a quick tap (default false)." },
                    "durationMs": { "type": "integer", "minimum": 50, "maximum": 10000, "description": "Hold duration in milliseconds for long tap (implies long: true; default 600)." },
                    "humanize": { "type": "boolean", "description": "Use natural touch motion with clamped coordinate jitter and natural tap hold (default false)." },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_type",
            "Type text into the focused field or a target element by ref or selector.",
            json!({
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string" },
                    "ref": { "type": "string" },
                    "seq": { "type": "integer" },
                    "targetText": { "type": "string" },
                    "desc": { "type": "string" },
                    "res": { "type": "string" },
                    "index": { "type": "integer" },
                    "clear": { "type": "boolean" },
                    "submit": { "type": "boolean" },
                    "humanize": { "type": "boolean", "description": "Use natural per-chunk typing cadence (default false)." },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_swipe",
            "Swipe or drag by cardinal direction or explicit start/end coordinates.",
            json!({
                "type": "object",
                "properties": {
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "ms": { "type": "integer" },
                    "humanize": { "type": "boolean", "description": "Use natural curved Bezier swipe motion with ease-in-out timing (default false)." },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_swipe_catch",
            "Perform a guarded flick swipe followed by a catch stop to brake scroll momentum cleanly inside screen bounds.",
            json!({
                "type": "object",
                "properties": {
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "ms": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Flick duration in milliseconds (default 300)." },
                    "catchAfterMs": { "type": "integer", "minimum": 0, "maximum": 300, "description": "Delay in milliseconds between flick lift and catch touch (default 150)." },
                    "catchHoldMs": { "type": "integer", "minimum": 100, "maximum": 300, "description": "Catch hold duration in milliseconds (default 150)." },
                    "catchBackPx": { "type": "integer", "minimum": 0, "maximum": 5000, "description": "Distance in pixels/points to step back along the swipe axis before catching (default 0)." },
                    "humanize": { "type": "boolean", "description": "Apply natural touch motion alongside swipe-catch (default false)." },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_scroll",
            "Scroll the current screen in a direction (up, down, left, right).",
            json!({
                "type": "object",
                "required": ["direction"],
                "properties": {
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "amount": { "type": "number" },
                    "humanize": { "type": "boolean", "description": "Use natural curved scroll motion with ease-in-out timing (default false)." },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_press",
            "Press a hardware, keyboard, desktop chord (cmd+c, cmd+shift+p), TV D-pad/media remote, or Wear OS/Watch key (core: home, back, enter, backspace, tab, escape, up, down, left, right, recent, search, volume-up, volume-down, power; desktop: space, end, pageup, pagedown, f1..f12, cmd+...; TV/remote: dpad_up, dpad_down, dpad_left, dpad_right, dpad_center/select/ok, menu, play_pause, media_play, media_pause, media_next, media_prev, rewind, fast_forward, channel_up, channel_down, mute, captions, guide, info; watch: stem_primary/crown/watch_button, stem_1, stem_2, stem_3, sleep, wakeup).",
            json!({
                "type": "object",
                "required": ["key"],
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "Key name, alias, or macOS modifier chord (for example home, back, enter, cmd+c, cmd+shift+p, dpad_up, dpad_center, select, menu, play_pause, stem_primary, crown)."
                    },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_open",
            "Launch an app by name, bundle ID, or package name, or open a URL.",
            json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string" },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": platform_enum },
                    "session": { "type": "string" },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_screenshot",
            screenshot_desc,
            screenshot_schema,
            cloud_mode,
        ),
        tool_def(
            "phone_browser",
            "Inspect or drive iOS 27+ Safari/WebView (WebKit Inspector + optional CDP compat bridge) or Android Chrome/WebView CDP (tabs, ws, url, eval, call).",
            json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["tabs", "ws", "url", "eval", "call"] },
                    "expression": { "type": "string" },
                    "url": { "type": "string" },
                    "method": { "type": "string" },
                    "params": { "type": "object" },
                    "tab": { "type": "string" },
                    "port": { "type": "integer" },
                    "protocol": { "type": "string", "enum": ["webkit", "cdp"] },
                    "cdpCompat": { "type": "boolean" },
                    "device": { "type": "string" },
                    "platform": { "type": "string", "enum": ["ios", "android"] },
                    "lease": { "type": "string" },
                    "waitSecs": { "type": "integer", "minimum": 0, "maximum": 3600 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_map_show",
            "Read-only rendering of an inline canonical app-map.json as compact text, Markdown, JSON, or Mermaid flowchart.",
            json!({
                "type": "object",
                "required": ["map"],
                "properties": {
                    "map": { "type": "object", "description": "Inline canonical app-map.json object." },
                    "format": { "type": "string", "enum": ["compact", "markdown", "json", "mermaid"] }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_map_route",
            "Read-only BFS route lookup across an inline canonical app-map.json to reach a target step label.",
            json!({
                "type": "object",
                "required": ["map", "to"],
                "properties": {
                    "map": { "type": "object", "description": "Inline canonical app-map.json object." },
                    "to": { "type": "string", "description": "Target control or step label to route to." },
                    "app": { "type": "string", "description": "Optional app package or bundle identifier." },
                    "fromTitle": { "type": "string", "description": "Optional starting screen title." },
                    "maxDepth": { "type": "integer", "minimum": 1, "maximum": 8 }
                }
            }),
            cloud_mode,
        ),
        tool_def(
            "phone_map_validate",
            "Read-only schema, referential integrity, and PII/secret validation of an inline canonical app-map.json.",
            json!({
                "type": "object",
                "required": ["map"],
                "properties": {
                    "map": { "type": "object", "description": "Inline canonical app-map.json object." },
                    "strict": { "type": "boolean", "description": "Require sanitized == true, canonical SHA-256 screen keys, no unknown fields, and reject raw point edges." }
                }
            }),
            cloud_mode,
        ),
    ]
}

fn tool_def(name: &str, description: &str, mut input_schema: Value, cloud_mode: bool) -> Value {
    const IOS_HOST_TOOLS: &[&str] = &[
        "phone_devices",
        "phone_doctor",
        "phone_snapshot",
        "phone_read",
        "phone_tap",
        "phone_type",
        "phone_swipe",
        "phone_swipe_catch",
        "phone_scroll",
        "phone_press",
        "phone_open",
        "phone_screenshot",
        "phone_browser",
    ];
    if !cloud_mode && IOS_HOST_TOOLS.contains(&name) {
        if let Some(props) = input_schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            props.insert(
                "ios_host".to_string(),
                json!({
                    "type": "string",
                    "description": "Explicit paired iOS 27+ RemotePairing host (<ip-or-host>[:port], default port 49152) over Wi-Fi or Tailscale."
                }),
            );
        }
    }
    let mut obj = serde_json::Map::with_capacity(3);
    obj.insert("name".to_string(), json!(name));
    obj.insert("description".to_string(), json!(description));
    obj.insert("inputSchema".to_string(), input_schema);
    Value::Object(obj)
}

fn jsonrpc_ok(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Validates an environment variable name passed to `--bearer-token-env`.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `name` is empty, too long, or not a valid POSIX env var identifier.
pub fn validate_env_var_name(name: &str) -> Result<(), CliError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(CliError::bad_request(
            "bad_request",
            "--bearer-token-env must be a non-empty environment variable name",
        ));
    }
    let bytes = trimmed.as_bytes();
    let first_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    let rest_ok = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if !first_ok || !rest_ok {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid environment variable name \"{trimmed}\" for --bearer-token-env; expected [A-Za-z_][A-Za-z0-9_]* (never pass raw secrets on argv)"
            ),
        ));
    }
    Ok(())
}

/// Parses and validates a loopback-only bind address for `phone mcp --http`.
///
/// Accepts `127.0.0.1:<port>`, `[::1]:<port>`, `localhost:<port>`, `:<port>`, or a bare loopback
/// host (defaulting to port `8788`). Rejects non-loopback hosts such as `0.0.0.0`, `[::]`, or
/// LAN/remote addresses.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] with code `forbidden_bind` or `bad_request` on non-loopback or
/// malformed addresses.
pub fn parse_loopback_bind_addr(raw: &str) -> Result<SocketAddr, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "bind address must be non-empty",
        ));
    }

    let candidate = trimmed
        .strip_prefix("http://")
        .unwrap_or(trimmed)
        .trim_end_matches("/mcp")
        .trim_end_matches('/');

    if let Some(port_str) = candidate.strip_prefix(':') {
        let port = parse_bind_port(port_str, raw)?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }

    if candidate.eq_ignore_ascii_case("localhost") || candidate == "127.0.0.1" {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8788));
    }
    if candidate == "[::1]" || candidate == "::1" {
        return Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8788));
    }

    if let Some(rest) = candidate
        .strip_prefix("localhost:")
        .or_else(|| candidate.strip_prefix("LOCALHOST:"))
    {
        let port = parse_bind_port(rest, raw)?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }

    if let Some((host, port_str)) = candidate.rsplit_once(':') {
        if host.eq_ignore_ascii_case("localhost") {
            let port = parse_bind_port(port_str, raw)?;
            return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        }
    }

    let addr = candidate.parse::<SocketAddr>().map_err(|_| {
        CliError::bad_request(
            "forbidden_bind",
            format!(
                "invalid or non-loopback bind address \"{raw}\"; `phone mcp --http` only binds to loopback (127.0.0.1:<port>, [::1]:<port>, or localhost:<port>)"
            ),
        )
    })?;

    if !addr.ip().is_loopback() {
        return Err(CliError::bad_request(
            "forbidden_bind",
            format!(
                "refusing non-loopback bind address \"{raw}\"; `phone mcp --http` only binds to loopback (127.0.0.1 or [::1])"
            ),
        ));
    }

    Ok(addr)
}

fn parse_bind_port(port_str: &str, raw: &str) -> Result<u16, CliError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CliError::bad_request(
            "bad_request",
            format!("invalid port in bind address \"{raw}\""),
        ));
    }
    port_str.parse::<u16>().map_err(|_| {
        CliError::bad_request(
            "bad_request",
            format!("port out of range (0..=65535) in bind address \"{raw}\""),
        )
    })
}

/// Normalizes a validated loopback bind address into canonical `ip:port` form.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `raw` is not a valid loopback bind address.
pub fn normalize_loopback_bind_str(raw: &str) -> Result<String, CliError> {
    let addr = parse_loopback_bind_addr(raw)?;
    Ok(addr.to_string())
}

/// Normalizes a Streamable HTTP MCP URL for `phone mcp add --http`.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if the URL is malformed, uses an unsupported scheme, or embeds
/// credentials in userinfo.
pub fn normalize_mcp_http_url(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_MCP_HTTP_URL.to_string());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let mut parsed = Url::parse(trimmed).map_err(|err| {
            CliError::bad_request(
                "bad_request",
                format!("invalid MCP HTTP URL \"{raw}\": {err}"),
            )
        })?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                "MCP HTTP URL must not embed credentials; use --bearer-token-env <ENV_VAR>",
            ));
        }
        if parsed.path().is_empty() || parsed.path() == "/" {
            parsed.set_path("/mcp");
        }
        return Ok(parsed.to_string());
    }

    let addr = parse_loopback_bind_addr(trimmed)?;
    Ok(format_mcp_http_url(addr))
}

fn format_mcp_http_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{}:{}/mcp", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("http://[{}]:{}/mcp", v6.ip(), v6.port()),
    }
}

/// Configuration for [`McpHttpServer`].
#[derive(Debug, Clone)]
pub struct McpHttpConfig {
    /// Loopback bind address (`127.0.0.1:<port>` or `[::1]:<port>`).
    pub bind: SocketAddr,
    /// Default [`GlobalOptions`] inherited by MCP tool calls.
    pub defaults: GlobalOptions,
    /// Optional secret bearer token enforced via constant-time comparison on all `/mcp` requests.
    pub bearer_token: Option<String>,
    /// Optional name of the environment variable from which `bearer_token` was read (never the value).
    pub bearer_token_env: Option<String>,
    /// Optional operator-configured directory confining MCP `phone_screenshot` file writes.
    pub screenshot_dir: Option<PathBuf>,
}

/// Public startup metadata reported by [`McpHttpServer::info`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHttpServerInfo {
    /// Bound `SocketAddr` formatted as `ip:port`.
    pub bind: String,
    /// Bound TCP port.
    pub port: u16,
    /// Full Streamable HTTP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    pub url: String,
    /// Whether `Authorization: Bearer` authentication is enabled.
    pub auth_required: bool,
    /// Environment variable name holding the bearer token when enabled.
    pub bearer_token_env: Option<String>,
}

impl McpHttpServerInfo {
    /// Encodes startup metadata as a JSON object (never including any token value).
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".to_string(), json!(true));
        obj.insert("transport".to_string(), json!("http"));
        obj.insert(
            "protocolVersion".to_string(),
            json!(STREAMABLE_HTTP_PROTOCOL_VERSION),
        );
        obj.insert("bind".to_string(), json!(self.bind));
        obj.insert("port".to_string(), json!(self.port));
        obj.insert("url".to_string(), json!(self.url));
        obj.insert("authRequired".to_string(), json!(self.auth_required));
        if let Some(env_name) = &self.bearer_token_env {
            obj.insert("bearerTokenEnv".to_string(), json!(env_name));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone)]
struct McpHttpSession {
    protocol_version: String,
    session_key: String,
    initialized: bool,
    last_active_at: Instant,
}

struct ToolDispatchJob {
    req_id: Value,
    params: Value,
    defaults: GlobalOptions,
    screenshot_root: Option<McpScreenshotRoot>,
    http_session_key: String,
    http_authenticated: bool,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    reply_tx: mpsc::SyncSender<Value>,
}

struct McpHttpState {
    port: u16,
    defaults: GlobalOptions,
    screenshot_root: Option<McpScreenshotRoot>,
    bearer_token: Option<String>,
    tool_timeout: Duration,
    sessions: Mutex<HashMap<String, McpHttpSession>>,
    tool_tx: mpsc::SyncSender<ToolDispatchJob>,
    shutdown: Arc<AtomicBool>,
    active_conns: AtomicUsize,
}

/// Loopback-only Streamable HTTP MCP server (`POST`/`GET`/`DELETE /mcp`).
pub struct McpHttpServer {
    listener: TcpListener,
    info: McpHttpServerInfo,
    state: Arc<McpHttpState>,
    worker: Option<JoinHandle<()>>,
}

impl McpHttpServer {
    /// Binds a loopback Streamable HTTP MCP server backed by [`dispatch_command`].
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if `config.bind` is non-loopback or binding the TCP socket fails.
    pub fn bind(config: McpHttpConfig) -> Result<Self, CliError> {
        Self::bind_with_executor(config, dispatch_command)
    }

    /// Binds a loopback Streamable HTTP MCP server backed by a custom command `executor`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] if `config.bind` is non-loopback or binding the TCP socket fails.
    pub fn bind_with_executor<F>(config: McpHttpConfig, executor: F) -> Result<Self, CliError>
    where
        F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError> + Send + 'static,
    {
        Self::bind_with_executor_and_timeout(config, MCP_HTTP_TOOL_TIMEOUT, executor)
    }

    pub(crate) fn bind_with_executor_and_timeout<F>(
        config: McpHttpConfig,
        tool_timeout: Duration,
        executor: F,
    ) -> Result<Self, CliError>
    where
        F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError> + Send + 'static,
    {
        if !config.bind.ip().is_loopback() {
            return Err(CliError::bad_request(
                "forbidden_bind",
                format!(
                    "refusing non-loopback bind address {}; `phone mcp --http` only binds to loopback",
                    config.bind
                ),
            ));
        }
        let validated_screenshot_root = match &config.screenshot_dir {
            Some(dir) => Some(McpScreenshotRoot::open(dir)?),
            None => None,
        };
        Self::bind_with_root_executor_and_timeout(
            config,
            validated_screenshot_root,
            tool_timeout,
            executor,
        )
    }

    fn bind_with_root_executor_and_timeout<F>(
        config: McpHttpConfig,
        screenshot_root: Option<McpScreenshotRoot>,
        tool_timeout: Duration,
        executor: F,
    ) -> Result<Self, CliError>
    where
        F: Fn(&GlobalOptions, &Command) -> Result<CommandOutput, CliError> + Send + 'static,
    {
        if !config.bind.ip().is_loopback() {
            return Err(CliError::bad_request(
                "forbidden_bind",
                format!(
                    "refusing non-loopback bind address {}; `phone mcp --http` only binds to loopback",
                    config.bind
                ),
            ));
        }

        let listener = TcpListener::bind(config.bind).map_err(|err| {
            CliError::runtime(
                "bind_error",
                format!("failed to bind MCP HTTP server on {}: {err}", config.bind),
            )
        })?;
        let local_addr = listener.local_addr().map_err(|err| {
            CliError::runtime(
                "bind_error",
                format!("failed to read bound MCP HTTP address: {err}"),
            )
        })?;
        listener.set_nonblocking(true).map_err(|err| {
            CliError::runtime(
                "bind_error",
                format!("failed to set nonblocking mode on MCP HTTP listener: {err}"),
            )
        })?;

        let (tool_tx, tool_rx) = mpsc::sync_channel::<ToolDispatchJob>(64);
        let worker = thread::Builder::new()
            .name("phone-mcp-http-worker".to_string())
            .spawn(move || {
                let _ios_scope = crate::ios_native::IosNativeSessionScope::enter();
                while let Ok(job) = tool_rx.recv() {
                    if job.cancelled.load(Ordering::SeqCst) || Instant::now() >= job.deadline {
                        let _ = job.reply_tx.send(jsonrpc_error(
                            &job.req_id,
                            -32603,
                            "queued MCP tool call expired before execution started",
                        ));
                        continue;
                    }
                    // INVARIANT: SeqCst Dekker pair with the HTTP handler's timeout cancellation
                    // ensures an expired queued job never executes after the caller reports a queue timeout.
                    job.started.store(true, Ordering::SeqCst);
                    if job.cancelled.load(Ordering::SeqCst) || Instant::now() >= job.deadline {
                        let _ = job.reply_tx.send(jsonrpc_error(
                            &job.req_id,
                            -32603,
                            "queued MCP tool call expired before execution started",
                        ));
                        continue;
                    }
                    let reply = handle_tools_call_with_http_namespace(
                        &job.req_id,
                        &job.params,
                        &job.defaults,
                        job.screenshot_root.as_ref(),
                        Some(McpHttpCallContext {
                            session_namespace: job.http_session_key.as_str(),
                            authenticated: job.http_authenticated,
                        }),
                        &executor,
                    );
                    let _ = job.reply_tx.send(reply);
                }
            })
            .map_err(|err| {
                CliError::runtime(
                    "thread_error",
                    format!("failed to spawn MCP HTTP tool worker thread: {err}"),
                )
            })?;

        let info = McpHttpServerInfo {
            bind: local_addr.to_string(),
            port: local_addr.port(),
            url: format_mcp_http_url(local_addr),
            auth_required: config.bearer_token.is_some(),
            bearer_token_env: config.bearer_token_env,
        };

        let state = Arc::new(McpHttpState {
            port: local_addr.port(),
            defaults: config.defaults,
            screenshot_root,
            bearer_token: config.bearer_token,
            tool_timeout,
            sessions: Mutex::new(HashMap::new()),
            tool_tx,
            shutdown: Arc::new(AtomicBool::new(false)),
            active_conns: AtomicUsize::new(0),
        });

        Ok(Self {
            listener,
            info,
            state,
            worker: Some(worker),
        })
    }

    /// Returns startup metadata for the bound server.
    #[must_use]
    pub const fn info(&self) -> &McpHttpServerInfo {
        &self.info
    }

    /// Returns the shared shutdown flag used to stop [`Self::serve`] cleanly.
    #[must_use]
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.state.shutdown)
    }

    /// Runs the accept loop until [`Self::shutdown_handle`] is set to `true`.
    pub fn serve(mut self) {
        while !self.state.shutdown.load(Ordering::Acquire) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let prev = self.state.active_conns.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_MCP_HTTP_CONNECTIONS {
                        self.state.active_conns.fetch_sub(1, Ordering::AcqRel);
                        let mut busy_stream = stream;
                        let _ = busy_stream.set_write_timeout(Some(Duration::from_millis(200)));
                        write_mcp_http_response(
                            &mut busy_stream,
                            "503 Service Unavailable",
                            &[],
                            Some(&jsonrpc_error(
                                &Value::Null,
                                -32000,
                                "too many concurrent HTTP MCP connections",
                            )),
                        );
                        let _ = busy_stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    let state = Arc::clone(&self.state);
                    let spawn_res = thread::Builder::new()
                        .name("phone-mcp-http-conn".to_string())
                        .spawn(move || {
                            handle_http_connection(stream, &state);
                            state.active_conns.fetch_sub(1, Ordering::AcqRel);
                        });
                    if spawn_res.is_err() {
                        self.state.active_conns.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(MCP_HTTP_ACCEPT_POLL_SLICE);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    thread::sleep(MCP_HTTP_ACCEPT_POLL_SLICE);
                }
            }
        }

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while self.state.active_conns.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }

        let worker = self.worker.take();
        drop(self.listener);
        drop(self.state);
        if let Some(handle) = worker {
            let _ = handle.join();
        }
    }
}

/// Starts the loopback Streamable HTTP MCP server (`phone mcp --http ...`).
///
/// # Errors
///
/// Returns [`CliError`] if the bind address is non-loopback, `--bearer-token-env` is unset or
/// empty, `--screenshot-dir` / `PHONE_CLI_MCP_SCREENSHOT_DIR` is invalid, or binding fails.
pub fn run_mcp_http(
    global: &GlobalOptions,
    bind: &str,
    bearer_token_env: Option<&str>,
) -> Result<CommandOutput, CliError> {
    run_mcp_http_with_screenshot_dir(global, bind, bearer_token_env, None)
}

/// Starts the loopback Streamable HTTP MCP server with an explicit optional `--screenshot-dir`.
///
/// # Errors
///
/// Returns [`CliError`] if the bind address is non-loopback, `--bearer-token-env` is unset or
/// empty, `--screenshot-dir` / `PHONE_CLI_MCP_SCREENSHOT_DIR` is invalid, or binding fails.
pub fn run_mcp_http_with_screenshot_dir(
    global: &GlobalOptions,
    bind: &str,
    bearer_token_env: Option<&str>,
    screenshot_dir: Option<&str>,
) -> Result<CommandOutput, CliError> {
    let bind_addr = parse_loopback_bind_addr(bind)?;
    let resolved_screenshot_root = resolve_mcp_screenshot_root(screenshot_dir)?;
    let bearer_token = match bearer_token_env {
        Some(env_name) => {
            validate_env_var_name(env_name)?;
            let raw = std::env::var(env_name).map_err(|_| {
                CliError::bad_request(
                    "missing_bearer_token",
                    format!(
                        "environment variable {env_name} is not set; export {env_name} before starting `phone mcp --http`"
                    ),
                )
            })?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CliError::bad_request(
                    "missing_bearer_token",
                    format!(
                        "environment variable {env_name} is empty; set a non-empty token before starting `phone mcp --http`"
                    ),
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let server = McpHttpServer::bind_with_root_executor_and_timeout(
        McpHttpConfig {
            bind: bind_addr,
            defaults: global.clone(),
            bearer_token,
            bearer_token_env: bearer_token_env.map(ToString::to_string),
            screenshot_dir: resolved_screenshot_root
                .as_ref()
                .map(|root| root.path().to_path_buf()),
        },
        resolved_screenshot_root,
        MCP_HTTP_TOOL_TIMEOUT,
        dispatch_command,
    )?;

    let info = server.info().clone();
    let payload = info.to_json_value();

    if global.output_format() == OutputFormat::Json {
        let ready_line = serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string());
        let _ = write_stdout_line(&ready_line);
    } else {
        let _ = write_stdout_line(&info.url);
        let auth_note = match &info.bearer_token_env {
            Some(var) => format!(" (Bearer auth via ${var})"),
            None => String::new(),
        };
        emit_interactive_notice(
            &format!(
                "phone mcp Streamable HTTP server listening at {}{auth_note} (loopback only). Press Ctrl-C to stop.",
                info.url
            ),
            false,
            true,
        );
    }

    server.serve();
    Ok(CommandOutput::ok(info.url, payload).mark_emitted())
}

struct ParsedHttpHead {
    method: String,
    target: String,
    headers: HashMap<String, Vec<String>>,
    body_prefix: Vec<u8>,
}

enum HttpHeadError {
    Closed,
    HeaderTooLarge,
    BadRequest(&'static str),
}

fn read_mcp_http_head(
    stream: &mut TcpStream,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<ParsedHttpHead, HttpHeadError> {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_MCP_HTTP_HEADER_BYTES {
            return Err(HttpHeadError::HeaderTooLarge);
        }
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(HttpHeadError::Closed);
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return if buf.is_empty() {
                    Err(HttpHeadError::Closed)
                } else {
                    Err(HttpHeadError::BadRequest("incomplete HTTP request headers"))
                };
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Err(HttpHeadError::Closed),
        }
    };

    if header_end > MAX_MCP_HTTP_HEADER_BYTES {
        return Err(HttpHeadError::HeaderTooLarge);
    }

    let head_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpHeadError::BadRequest("HTTP headers must be valid UTF-8"))?;
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Err(HttpHeadError::BadRequest("missing HTTP request line"));
    };
    let mut parts = req_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(HttpHeadError::BadRequest("missing HTTP method"));
    };
    let Some(target) = parts.next() else {
        return Err(HttpHeadError::BadRequest("missing HTTP request target"));
    };
    let Some(version) = parts.next() else {
        return Err(HttpHeadError::BadRequest("missing HTTP version"));
    };
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(HttpHeadError::BadRequest("unsupported HTTP request line"));
    }

    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    let mut header_count = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        header_count += 1;
        if header_count > MAX_MCP_HTTP_HEADERS {
            return Err(HttpHeadError::HeaderTooLarge);
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpHeadError::BadRequest("malformed HTTP header line"));
        };
        let key = name.trim().to_ascii_lowercase();
        if key.is_empty()
            || key
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(HttpHeadError::BadRequest("invalid HTTP header name"));
        }
        headers
            .entry(key)
            .or_default()
            .push(value.trim().to_string());
    }

    let body_prefix = buf[header_end + 4..].to_vec();
    Ok(ParsedHttpHead {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        body_prefix,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn single_http_header<'a>(
    headers: &'a HashMap<String, Vec<String>>,
    name: &str,
) -> Result<Option<&'a str>, &'static str> {
    match headers.get(name) {
        None => Ok(None),
        Some(vals) if vals.len() == 1 => Ok(Some(vals[0].as_str())),
        Some(_) => Err("duplicate HTTP header"),
    }
}

fn parse_mcp_http_content_length(
    headers: &HashMap<String, Vec<String>>,
) -> Result<usize, (&'static str, &'static str)> {
    if headers.contains_key("transfer-encoding") {
        return Err((
            "501 Not Implemented",
            "Transfer-Encoding is not supported; send Content-Length",
        ));
    }
    match single_http_header(headers, "content-length") {
        Ok(None) => Ok(0),
        Ok(Some(raw)) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(("400 Bad Request", "invalid Content-Length header"));
            }
            let len = raw
                .parse::<usize>()
                .map_err(|_| ("400 Bad Request", "Content-Length out of range"))?;
            if len > MAX_MCP_HTTP_BODY_BYTES {
                return Err((
                    "413 Payload Too Large",
                    "HTTP request body exceeds 4 MiB limit",
                ));
            }
            Ok(len)
        }
        Err(_) => Err(("400 Bad Request", "duplicate Content-Length header")),
    }
}

fn read_mcp_http_body(
    stream: &mut TcpStream,
    mut prefix: Vec<u8>,
    content_length: usize,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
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

fn is_valid_mcp_host(host: Option<&str>, port: u16) -> bool {
    if is_valid_loopback_host(host, port) {
        return true;
    }
    if port == 80 {
        if let Some(raw) = host.map(str::trim) {
            return raw == "127.0.0.1" || raw.eq_ignore_ascii_case("localhost") || raw == "[::1]";
        }
    }
    false
}

fn check_mcp_bearer_auth(headers: &HashMap<String, Vec<String>>, expected_token: &str) -> bool {
    let Ok(Some(auth)) = single_http_header(headers, "authorization") else {
        return false;
    };
    let trimmed = auth.trim();
    let Some((scheme, rest)) = trimmed.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let token = rest.trim();
    !token.is_empty() && constant_time_eq(token.as_bytes(), expected_token.as_bytes())
}

fn negotiate_http_protocol_version(requested: Option<&str>) -> String {
    if let Some(ver) = requested.map(str::trim) {
        if SUPPORTED_HTTP_PROTOCOL_VERSIONS.contains(&ver) {
            return ver.to_string();
        }
    }
    STREAMABLE_HTTP_PROTOCOL_VERSION.to_string()
}

fn prune_expired_sessions(sessions: &mut HashMap<String, McpHttpSession>) {
    let now = Instant::now();
    sessions
        .retain(|_, s| now.saturating_duration_since(s.last_active_at) < MCP_HTTP_SESSION_IDLE_TTL);
}

#[allow(clippy::too_many_lines)]
fn handle_http_connection(mut stream: TcpStream, state: &McpHttpState) {
    let deadline = Instant::now() + MCP_HTTP_IO_TIMEOUT;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(MCP_HTTP_READ_POLL_SLICE));
    let _ = stream.set_write_timeout(Some(MCP_HTTP_IO_TIMEOUT));

    let req = match read_mcp_http_head(&mut stream, &state.shutdown, deadline) {
        Ok(r) => r,
        Err(HttpHeadError::Closed) => return,
        Err(HttpHeadError::HeaderTooLarge) => {
            write_mcp_http_response(
                &mut stream,
                "431 Request Header Fields Too Large",
                &[],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32600,
                    "HTTP request headers exceed safety bounds",
                )),
            );
            return;
        }
        Err(HttpHeadError::BadRequest(msg)) => {
            write_mcp_http_response(
                &mut stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32600, msg)),
            );
            return;
        }
    };

    // INVARIANT: every request validates Host against loopback + bound port to block DNS rebinding.
    let host_ok = match single_http_header(&req.headers, "host") {
        Ok(Some(host)) => is_valid_mcp_host(Some(host), state.port),
        _ => false,
    };
    if !host_ok {
        write_mcp_http_response(
            &mut stream,
            "403 Forbidden",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32003,
                "Forbidden: Host header must match loopback address and bound port",
            )),
        );
        return;
    }

    // INVARIANT: every request validates Origin against loopback-only origins to block cross-site requests.
    let origin_ok = match single_http_header(&req.headers, "origin") {
        Ok(origin_opt) => is_allowed_ws_origin(origin_opt),
        Err(_) => false,
    };
    if !origin_ok {
        write_mcp_http_response(
            &mut stream,
            "403 Forbidden",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32003,
                "Forbidden: non-loopback Origin header rejected",
            )),
        );
        return;
    }

    let fetch_site_ok = match single_http_header(&req.headers, "sec-fetch-site") {
        Ok(None) => true,
        Ok(Some(site)) => {
            let trimmed = site.trim();
            trimmed.eq_ignore_ascii_case("same-origin") || trimmed.eq_ignore_ascii_case("none")
        }
        Err(_) => false,
    };
    if !fetch_site_ok {
        write_mcp_http_response(
            &mut stream,
            "403 Forbidden",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32003,
                "Forbidden: Sec-Fetch-Site must be same-origin or none",
            )),
        );
        return;
    }

    let path = req
        .target
        .split_once('?')
        .map_or(req.target.as_str(), |(p, _)| p);
    if path != "/mcp" {
        write_mcp_http_response(
            &mut stream,
            "404 Not Found",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32004,
                "Not Found: Streamable HTTP MCP endpoint is /mcp",
            )),
        );
        return;
    }

    // INVARIANT: when --bearer-token-env is configured, enforce constant-time Bearer auth on every /mcp method.
    if let Some(expected) = &state.bearer_token {
        if !check_mcp_bearer_auth(&req.headers, expected) {
            write_mcp_http_response(
                &mut stream,
                "401 Unauthorized",
                &[("WWW-Authenticate", "Bearer realm=\"phone-cli\"")],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32001,
                    "Unauthorized: missing or invalid Authorization: Bearer token",
                )),
            );
            return;
        }
    }

    let content_length = match parse_mcp_http_content_length(&req.headers) {
        Ok(len) => len,
        Err((status, msg)) => {
            write_mcp_http_response(
                &mut stream,
                status,
                &[],
                Some(&jsonrpc_error(&Value::Null, -32600, msg)),
            );
            return;
        }
    };

    match req.method.as_str() {
        "POST" => handle_mcp_http_post(&mut stream, &req, content_length, state, deadline),
        "GET" => handle_mcp_http_get(&mut stream, &req, state),
        "DELETE" => handle_mcp_http_delete(&mut stream, &req, state),
        _ => {
            write_mcp_http_response(
                &mut stream,
                "405 Method Not Allowed",
                &[("Allow", "POST, GET, DELETE")],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32600,
                    "Method Not Allowed: /mcp supports POST, GET, and DELETE",
                )),
            );
        }
    }
}

fn handle_mcp_http_get(stream: &mut TcpStream, req: &ParsedHttpHead, state: &McpHttpState) {
    let sid = match single_http_header(&req.headers, "mcp-session-id") {
        Ok(Some(s)) if !s.trim().is_empty() => s.trim(),
        Ok(_) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32000,
                    "missing Mcp-Session-Id header",
                )),
            );
            return;
        }
        Err(msg) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32600, msg)),
            );
            return;
        }
    };

    let exists = {
        let Ok(mut sessions) = state.sessions.lock() else {
            write_mcp_http_response(
                stream,
                "500 Internal Server Error",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32603, "session store error")),
            );
            return;
        };
        prune_expired_sessions(&mut sessions);
        if let Some(sess) = sessions.get_mut(sid) {
            sess.last_active_at = Instant::now();
            true
        } else {
            false
        }
    };

    if !exists {
        write_mcp_http_response(
            stream,
            "404 Not Found",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32001,
                "Unknown or closed Mcp-Session-Id",
            )),
        );
        return;
    }

    write_mcp_http_response(
        stream,
        "405 Method Not Allowed",
        &[("Allow", "POST, DELETE"), ("Mcp-Session-Id", sid)],
        Some(&jsonrpc_error(
            &Value::Null,
            -32000,
            "server does not offer an unsolicited SSE stream on GET /mcp; use POST /mcp",
        )),
    );
}

fn handle_mcp_http_delete(stream: &mut TcpStream, req: &ParsedHttpHead, state: &McpHttpState) {
    let sid = match single_http_header(&req.headers, "mcp-session-id") {
        Ok(Some(s)) if !s.trim().is_empty() => s.trim(),
        Ok(_) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32000,
                    "missing Mcp-Session-Id header",
                )),
            );
            return;
        }
        Err(msg) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32600, msg)),
            );
            return;
        }
    };

    let removed = {
        let Ok(mut sessions) = state.sessions.lock() else {
            write_mcp_http_response(
                stream,
                "500 Internal Server Error",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32603, "session store error")),
            );
            return;
        };
        prune_expired_sessions(&mut sessions);
        sessions.remove(sid).is_some()
    };

    if !removed {
        write_mcp_http_response(
            stream,
            "404 Not Found",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32001,
                "Unknown or closed Mcp-Session-Id",
            )),
        );
        return;
    }

    write_mcp_http_response(
        stream,
        "200 OK",
        &[],
        Some(&json!({ "ok": true, "closed": true, "sessionId": sid })),
    );
}

#[allow(clippy::too_many_lines)]
fn handle_mcp_http_post(
    stream: &mut TcpStream,
    req: &ParsedHttpHead,
    content_length: usize,
    state: &McpHttpState,
    deadline: Instant,
) {
    let content_type_ok = match single_http_header(&req.headers, "content-type") {
        Ok(Some(ct)) => {
            let media = ct.split(';').next().map_or("", str::trim);
            media.eq_ignore_ascii_case("application/json")
        }
        _ => false,
    };
    if !content_type_ok {
        write_mcp_http_response(
            stream,
            "415 Unsupported Media Type",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32600,
                "Content-Type must be application/json",
            )),
        );
        return;
    }

    let body = match read_mcp_http_body(
        stream,
        req.body_prefix.clone(),
        content_length,
        &state.shutdown,
        deadline,
    ) {
        Ok(b) => b,
        Err(msg) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32700, msg)),
            );
            return;
        }
    };

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32700,
                    &format!("Parse error: {err}"),
                )),
            );
            return;
        }
    };

    let Some(obj) = parsed.as_object() else {
        write_mcp_http_response(
            stream,
            "400 Bad Request",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32600,
                "Invalid Request: expected JSON object",
            )),
        );
        return;
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        write_mcp_http_response(
            stream,
            "400 Bad Request",
            &[],
            Some(&jsonrpc_error(
                &Value::Null,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"",
            )),
        );
        return;
    }

    if let Some(raw_id) = obj.get("id") {
        if !(raw_id.is_string() || raw_id.is_number() || raw_id.is_null()) {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    &Value::Null,
                    -32600,
                    "Invalid Request: id must be a string, number, or null",
                )),
            );
            return;
        }
    }

    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
    else {
        write_mcp_http_response(
            stream,
            "400 Bad Request",
            &[],
            Some(&jsonrpc_error(
                obj.get("id").unwrap_or(&Value::Null),
                -32600,
                "Invalid Request: method must be a non-empty string",
            )),
        );
        return;
    };

    if let Some(raw_params) = obj.get("params") {
        if !(raw_params.is_object() || raw_params.is_array()) {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    obj.get("id").unwrap_or(&Value::Null),
                    -32600,
                    "Invalid Request: params must be an object or array",
                )),
            );
            return;
        }
    }

    let id = obj.get("id").cloned();
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    let incoming_session_id = match single_http_header(&req.headers, "mcp-session-id") {
        Ok(opt) => opt.map(str::trim).filter(|s| !s.is_empty()),
        Err(msg) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(&Value::Null, -32600, msg)),
            );
            return;
        }
    };

    let incoming_protocol_version = match single_http_header(&req.headers, "mcp-protocol-version") {
        Ok(opt) => opt.map(str::trim),
        Err(msg) => {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    id.as_ref().unwrap_or(&Value::Null),
                    -32600,
                    msg,
                )),
            );
            return;
        }
    };

    if method == "initialize" && id.is_some() {
        if incoming_session_id.is_some() {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    id.as_ref().unwrap_or(&Value::Null),
                    -32600,
                    "initialize must not send an existing Mcp-Session-Id",
                )),
            );
            return;
        }
        let req_id = id.unwrap_or(Value::Null);
        let protocol_version =
            negotiate_http_protocol_version(params.get("protocolVersion").and_then(Value::as_str));
        let Ok(session_id) = generate_csrf_token() else {
            write_mcp_http_response(
                stream,
                "500 Internal Server Error",
                &[],
                Some(&jsonrpc_error(
                    &req_id,
                    -32603,
                    "failed to mint Mcp-Session-Id",
                )),
            );
            return;
        };
        let session_key = format!("mcp-{}", &session_id[..16.min(session_id.len())]);
        {
            let Ok(mut sessions) = state.sessions.lock() else {
                write_mcp_http_response(
                    stream,
                    "500 Internal Server Error",
                    &[],
                    Some(&jsonrpc_error(&req_id, -32603, "session store error")),
                );
                return;
            };
            prune_expired_sessions(&mut sessions);
            if sessions.len() >= MAX_MCP_HTTP_SESSIONS {
                write_mcp_http_response(
                    stream,
                    "503 Service Unavailable",
                    &[],
                    Some(&jsonrpc_error(
                        &req_id,
                        -32000,
                        "maximum concurrent MCP HTTP sessions reached; close unused sessions via DELETE /mcp",
                    )),
                );
                return;
            }
            sessions.insert(
                session_id.clone(),
                McpHttpSession {
                    protocol_version: protocol_version.clone(),
                    session_key,
                    initialized: false,
                    last_active_at: Instant::now(),
                },
            );
        }

        let reply = jsonrpc_ok(
            &req_id,
            &json!({
                "protocolVersion": protocol_version,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "phone-cli",
                    "version": VERSION
                }
            }),
        );
        write_mcp_http_response(
            stream,
            "200 OK",
            &[
                ("Mcp-Session-Id", &session_id),
                ("MCP-Protocol-Version", &protocol_version),
            ],
            Some(&reply),
        );
        return;
    }

    let Some(sid) = incoming_session_id else {
        write_mcp_http_response(
            stream,
            "400 Bad Request",
            &[],
            Some(&jsonrpc_error(
                id.as_ref().unwrap_or(&Value::Null),
                -32000,
                "missing Mcp-Session-Id header; call initialize first",
            )),
        );
        return;
    };

    if let Some(proto_hdr) = incoming_protocol_version {
        if !SUPPORTED_HTTP_PROTOCOL_VERSIONS.contains(&proto_hdr) {
            write_mcp_http_response(
                stream,
                "400 Bad Request",
                &[],
                Some(&jsonrpc_error(
                    id.as_ref().unwrap_or(&Value::Null),
                    -32600,
                    &format!("unsupported MCP-Protocol-Version \"{proto_hdr}\""),
                )),
            );
            return;
        }
    }

    let is_notification = method.starts_with("notifications/") || id.is_none();

    let session_snapshot = {
        let Ok(mut sessions) = state.sessions.lock() else {
            write_mcp_http_response(
                stream,
                "500 Internal Server Error",
                &[],
                Some(&jsonrpc_error(
                    id.as_ref().unwrap_or(&Value::Null),
                    -32603,
                    "session store error",
                )),
            );
            return;
        };
        prune_expired_sessions(&mut sessions);
        let Some(sess) = sessions.get_mut(sid) else {
            write_mcp_http_response(
                stream,
                "404 Not Found",
                &[],
                Some(&jsonrpc_error(
                    id.as_ref().unwrap_or(&Value::Null),
                    -32001,
                    "Unknown or closed Mcp-Session-Id",
                )),
            );
            return;
        };
        sess.last_active_at = Instant::now();
        if method == "notifications/initialized" {
            sess.initialized = true;
        }
        sess.clone()
    };

    if is_notification {
        write_mcp_http_response(
            stream,
            "202 Accepted",
            &[
                ("Mcp-Session-Id", sid),
                ("MCP-Protocol-Version", &session_snapshot.protocol_version),
            ],
            None,
        );
        return;
    }

    let req_id = id.unwrap_or(Value::Null);

    let reply = match method {
        "ping" => jsonrpc_ok(&req_id, &json!({})),
        "tools/list" => jsonrpc_ok(
            &req_id,
            &json!({
                "tools": mcp_tool_definitions_with_options(
                    &state.defaults,
                    state.screenshot_root.as_ref().map(McpScreenshotRoot::path)
                )
            }),
        ),
        "tools/call" => {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let cancelled = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicBool::new(false));
            let job_deadline = Instant::now() + state.tool_timeout;
            let job = ToolDispatchJob {
                req_id: req_id.clone(),
                params,
                defaults: state.defaults.clone(),
                screenshot_root: state.screenshot_root.clone(),
                http_session_key: session_snapshot.session_key,
                http_authenticated: state.bearer_token.is_some(),
                deadline: job_deadline,
                cancelled: Arc::clone(&cancelled),
                started: Arc::clone(&started),
                reply_tx,
            };
            if state.tool_tx.send(job).is_err() {
                jsonrpc_error(&req_id, -32603, "MCP HTTP worker is shutting down")
            } else if let Ok(val) = reply_rx.recv_timeout(state.tool_timeout) {
                val
            } else {
                cancelled.store(true, Ordering::SeqCst);
                let msg = if started.load(Ordering::SeqCst) {
                    "timed out waiting for in-flight MCP tool execution"
                } else {
                    "timed out waiting in MCP tool queue before execution started"
                };
                jsonrpc_error(&req_id, -32603, msg)
            }
        }
        other => jsonrpc_error(&req_id, -32601, &format!("Method not found: {other}")),
    };

    write_mcp_http_response(
        stream,
        "200 OK",
        &[
            ("Mcp-Session-Id", sid),
            ("MCP-Protocol-Version", &session_snapshot.protocol_version),
        ],
        Some(&reply),
    );
}

fn write_mcp_http_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) {
    let encoded = body.map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()));
    let mut head = format!("HTTP/1.1 {status}\r\n");
    if encoded.is_some() {
        head.push_str("Content-Type: application/json; charset=utf-8\r\n");
    }
    let content_len = encoded.as_ref().map_or(0, String::len);
    let _ = write!(head, "Content-Length: {content_len}\r\n");
    head.push_str("Cache-Control: no-store\r\n");
    head.push_str("X-Content-Type-Options: nosniff\r\n");
    for (k, v) in extra_headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    if let Some(payload) = encoded {
        let _ = stream.write_all(payload.as_bytes());
    }
    let _ = stream.flush();
}

/// Prints zero-network MCP client configuration snippets (`phone mcp add` / `phone add-mcp` /
/// `phone mcp --print-config`) for Claude Code, Cursor, Codex, and Pi.
///
/// # Errors
///
/// Returns [`CliError`] if `http_url` or `bearer_token_env` is invalid.
#[allow(clippy::too_many_lines)]
pub fn run_mcp_add(
    global: &GlobalOptions,
    client: McpClient,
    http_url: Option<&str>,
    bearer_token_env: Option<&str>,
) -> Result<CommandOutput, CliError> {
    if let Some(env_name) = bearer_token_env {
        validate_env_var_name(env_name)?;
    }
    let normalized_url = match http_url {
        Some(raw) => Some(normalize_mcp_http_url(raw)?),
        None => None,
    };

    let transport = if normalized_url.is_some() {
        "http"
    } else {
        "stdio"
    };

    let claude_cmd = match (&normalized_url, bearer_token_env) {
        (Some(url), Some(env_var)) => {
            format!("claude mcp add --transport http phone {url} --header \"Authorization: Bearer ${{{env_var}}}\"")
        }
        (Some(url), None) => format!("claude mcp add --transport http phone {url}"),
        (None, _) => "claude mcp add phone -- phone mcp".to_string(),
    };

    let cursor_json = match (&normalized_url, bearer_token_env) {
        (Some(url), Some(env_var)) => json!({
            "mcpServers": {
                "phone": {
                    "url": url,
                    "headers": {
                        "Authorization": format!("Bearer ${{env:{env_var}}}")
                    }
                }
            }
        }),
        (Some(url), None) => json!({
            "mcpServers": {
                "phone": {
                    "url": url
                }
            }
        }),
        (None, _) => json!({
            "mcpServers": {
                "phone": {
                    "command": "phone",
                    "args": ["mcp"]
                }
            }
        }),
    };

    let codex_snippet = match (&normalized_url, bearer_token_env) {
        (Some(url), Some(env_var)) => {
            format!("[mcp_servers.phone]\nurl = \"{url}\"\nbearer_token_env_var = \"{env_var}\"")
        }
        (Some(url), None) => format!("[mcp_servers.phone]\nurl = \"{url}\""),
        (None, _) => {
            "codex mcp add phone -- phone mcp\n\n# or in ~/.codex/config.toml:\n[mcp_servers.phone]\ncommand = \"phone\"\nargs = [\"mcp\"]"
                .to_string()
        }
    };

    let pi_snippet = match (&normalized_url, bearer_token_env) {
        (Some(url), Some(env_var)) => format!(
            "# Start server:\nphone mcp --http --bearer-token-env {env_var}\n\n# Add to ~/.pi/agent/mcp.json:\n{}",
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "phone": {
                        "url": url,
                        "headers": {
                            "Authorization": format!("Bearer ${{{env_var}}}")
                        }
                    }
                }
            }))
            .unwrap_or_default()
        ),
        (Some(url), None) => format!(
            "# Start server:\nphone mcp --http\n\n# Add to ~/.pi/agent/mcp.json:\n{}",
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "phone": {
                        "url": url
                    }
                }
            }))
            .unwrap_or_default()
        ),
        (None, _) => {
            "pi install npm:pi-phone-cli\n\n# or stdio MCP in ~/.pi/agent/mcp.json:\n{\n  \"mcpServers\": {\n    \"phone\": {\n      \"command\": \"phone\",\n      \"args\": [\"mcp\"]\n    }\n  }\n}"
                .to_string()
        }
    };

    let include = |target: McpClient| client == McpClient::All || client == target;
    let mut clients_json = serde_json::Map::new();
    let mut text = String::new();
    let is_md = global.output_format() == OutputFormat::Markdown;

    if include(McpClient::Claude) {
        clients_json.insert("claude".to_string(), json!({ "command": claude_cmd }));
        if is_md {
            let _ = writeln!(text, "### Claude Code\n\n```sh\n{claude_cmd}\n```\n");
        } else {
            let _ = writeln!(text, "Claude Code:\n  {claude_cmd}\n");
        }
    }

    if include(McpClient::Cursor) {
        let pretty = serde_json::to_string_pretty(&cursor_json).unwrap_or_default();
        clients_json.insert(
            "cursor".to_string(),
            json!({ "path": ".cursor/mcp.json", "config": cursor_json }),
        );
        if is_md {
            let _ = writeln!(
                text,
                "### Cursor (`.cursor/mcp.json`)\n\n```json\n{pretty}\n```\n"
            );
        } else {
            let _ = writeln!(text, "Cursor (.cursor/mcp.json):\n{pretty}\n");
        }
    }

    if include(McpClient::Codex) {
        clients_json.insert(
            "codex".to_string(),
            json!({ "path": "~/.codex/config.toml", "snippet": codex_snippet }),
        );
        if is_md {
            let _ = writeln!(
                text,
                "### Codex (`~/.codex/config.toml`)\n\n```toml\n{codex_snippet}\n```\n"
            );
        } else {
            let _ = writeln!(text, "Codex (~/.codex/config.toml):\n{codex_snippet}\n");
        }
    }

    if include(McpClient::Pi) {
        clients_json.insert("pi".to_string(), json!({ "snippet": pi_snippet }));
        if is_md {
            let _ = writeln!(text, "### Pi\n\n```sh\n{pi_snippet}\n```\n");
        } else {
            let _ = writeln!(text, "Pi:\n{pi_snippet}\n");
        }
    }

    let mut payload = serde_json::Map::new();
    payload.insert("transport".to_string(), json!(transport));
    payload.insert("client".to_string(), json!(client.as_str()));
    if let Some(url) = &normalized_url {
        payload.insert("url".to_string(), json!(url));
    }
    if let Some(env_var) = bearer_token_env {
        payload.insert("bearerTokenEnv".to_string(), json!(env_var));
    }
    payload.insert("clients".to_string(), Value::Object(clients_json));

    Ok(CommandOutput::ok(
        text.trim_end().to_string(),
        Value::Object(payload),
    ))
}
