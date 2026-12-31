//! Clean-room MIT native macOS desktop control driver (`--platform macos`).
//!
//! Compiles an embedded Swift helper (`macos_helper.swift`) on demand via `/usr/bin/swiftc`
//! into a content-addressed binary under `~/.phone-cli/cache/macos-helper-<sha256-16>`
//! (`0700` directory, `0700` binary, symlink-checked, owner UID verified, atomic rename).
//! All helper invocations pass JSON over `stdin` and read strict JSON from `stdout` with
//! zero shell interpolation and zero `unsafe` Rust code.

use std::fmt::Write as _;
use std::fs;
#[cfg(target_os = "macos")]
use std::fs::OpenOptions;
use std::io;
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(any(unix, target_os = "macos"))]
use std::process::Command;
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::process::Stdio;
#[cfg(any(target_os = "macos", test))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::sync::mpsc;
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::thread;
use std::time::Duration;
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::time::Instant;

use lusor_drivers::adb::{validate_open_url, validate_text};
use lusor_drivers::interact::{Frame, InteractBackend, InteractElement, Point, RawScreen};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::{NodeRange, Platform};
use serde_json::{json, Value};

use crate::backend::is_url_target;
use crate::cli::Direction;
use crate::output::{decode_base64, CliError};
use crate::vision::sha256_bytes_hex;

/// Canonical device identifier for the local macOS desktop target.
pub const MACOS_DEVICE_ID: &str = "macos";
/// Environment variable overriding the macOS helper cache directory (default `~/.phone-cli/cache`).
pub const MACOS_CACHE_DIR_ENV: &str = "PHONE_CLI_MACOS_CACHE_DIR";
/// Embedded clean-room MIT Swift helper source compiled on macOS via `/usr/bin/swiftc`.
pub const MACOS_HELPER_SWIFT: &str = include_str!("macos_helper.swift");
/// Default display size fallback before the first macOS snapshot or doctor probe.
pub const DEFAULT_MACOS_SCREEN: ScreenSize = ScreenSize {
    width: 1440,
    height: 900,
};

#[cfg(target_os = "macos")]
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(target_os = "macos")]
const HELPER_ACTION_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_os = "macos")]
const HELPER_SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(target_os = "macos")]
const MAX_HELPER_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

#[cfg(any(target_os = "macos", test))]
static HELPER_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Rust-owned `0700` temporary screenshot directory with unconditional RAII cleanup on [`Drop`].
#[cfg(any(target_os = "macos", test))]
pub(crate) struct PrivateScreenshotTempDir {
    dir: PathBuf,
    file_path: PathBuf,
}

#[cfg(any(target_os = "macos", test))]
impl PrivateScreenshotTempDir {
    #[cfg(target_os = "macos")]
    pub(crate) fn create_default() -> Result<Self, CliError> {
        Self::create_in(&std::env::temp_dir())
    }

    pub(crate) fn create_in(base: &Path) -> Result<Self, CliError> {
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = HELPER_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = base.join(format!("phone-cli-shot-{pid}-{seq}-{nanos}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {
                    let file_path = dir.join("screen.png");
                    return Ok(Self { dir, file_path });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(CliError::runtime(
                        "io_error",
                        format!(
                            "failed to create private screenshot temp dir {}: {err}",
                            dir.display()
                        ),
                    ));
                }
            }
        }
        Err(CliError::runtime(
            "io_error",
            "failed to allocate unique private screenshot temp directory",
        ))
    }

    #[cfg(test)]
    pub(crate) fn dir_path(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn file_path(&self) -> &Path {
        &self.file_path
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for PrivateScreenshotTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn read_and_validate_png_file(path: &Path) -> Result<Vec<u8>, CliError> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
        CliError::runtime(
            "screenshot_error",
            format!(
                "captured screenshot file {} is missing or unreadable: {err}",
                path.display()
            ),
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(CliError::runtime(
            "unsafe_path",
            "screenshot output is not a regular file",
        ));
    }
    let bytes = fs::read(path).map_err(|err| {
        CliError::runtime(
            "screenshot_error",
            format!("failed reading screenshot {}: {err}", path.display()),
        )
    })?;
    if bytes.len() < 24 || bytes[..8] != PNG_MAGIC {
        return Err(CliError::runtime(
            "screenshot_error",
            "macOS screenshot helper did not produce a valid PNG image",
        ));
    }
    Ok(bytes)
}

/// Returns `true` when compiled for a macOS host.
#[must_use]
pub const fn is_macos_host() -> bool {
    cfg!(target_os = "macos")
}

/// Returns the structured `not_supported_on_host` error used on Linux/Windows hosts.
#[must_use]
pub fn not_supported_on_host_error() -> CliError {
    CliError::runtime(
        "not_supported_on_host",
        format!(
            "native macOS desktop control (--platform macos) is only supported on macOS hosts (current host: {})",
            std::env::consts::OS
        ),
    )
    .with_hint(
        "Run `--platform macos` directly on a Mac, or target local phones / `--cloud` for Lusor Cloud devices.",
    )
}

/// Returns the first 16 lowercase hex characters of the SHA-256 digest of [`MACOS_HELPER_SWIFT`].
#[must_use]
pub fn helper_source_hash_16() -> String {
    let full = sha256_bytes_hex(MACOS_HELPER_SWIFT.as_bytes());
    full[..16].to_string()
}

/// Resolves the default cache directory (`PHONE_CLI_MACOS_CACHE_DIR` or `~/.phone-cli/cache`).
#[must_use]
pub fn default_macos_cache_dir() -> PathBuf {
    if let Ok(raw) = std::env::var(MACOS_CACHE_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return resolve_dir_path(Path::new(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        );
    home.join(".phone-cli").join("cache")
}

/// Computes the content-addressed helper binary path `<cache_dir>/macos-helper-<sha256-16>`.
#[must_use]
pub fn helper_binary_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(format!("macos-helper-{}", helper_source_hash_16()))
}

fn resolve_dir_path(raw: &Path) -> PathBuf {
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

fn set_mode_0700(path: &Path) -> io::Result<()> {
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

/// Ensures `cache_dir` exists as a private `0700` non-symlink directory owned by the current UID.
///
/// # Errors
///
/// Returns [`CliError`] with code `"unsafe_path"` if any path component is a symlink, if the
/// directory has group/other permissions, or if the owner UID does not match the current user.
pub fn ensure_private_cache_dir(cache_dir: &Path) -> Result<PathBuf, CliError> {
    let resolved = resolve_dir_path(cache_dir);
    check_no_symlink_components(&resolved, "macos helper cache directory")?;

    let mut to_create = Vec::new();
    let mut cur = resolved.clone();
    while !cur.exists() {
        to_create.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    if let Some(meta) = check_not_symlink(&cur, "macos cache ancestor")? {
        if !meta.is_dir() {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "macos helper cache ancestor is not a directory: {}",
                    cur.display()
                ),
            ));
        }
    }
    for next in to_create.into_iter().rev() {
        check_not_symlink(&next, "macos helper cache directory")?;
        if let Err(err) = fs::create_dir(&next) {
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(CliError::runtime(
                    "io_error",
                    format!("failed to create {}: {err}", next.display()),
                ));
            }
        }
        set_mode_0700(&next).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to set 0700 on {}: {err}", next.display()),
            )
        })?;
    }

    let Some(meta) = check_not_symlink(&resolved, "macos helper cache directory")? else {
        return Err(CliError::runtime(
            "io_error",
            format!("cache directory disappeared: {}", resolved.display()),
        ));
    };
    if !meta.is_dir() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "macos helper cache path is not a directory: {}",
                resolved.display()
            ),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o7777;
        if mode & 0o077 != 0 {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing macos helper cache directory {} with group/other permissions ({mode:04o}); expected 0700",
                    resolved.display()
                ),
            ));
        }
        let my_uid = current_effective_uid().ok_or_else(|| {
            CliError::runtime(
                "io_error",
                "unable to determine current UID to verify macos helper cache ownership",
            )
        })?;
        if meta.uid() != my_uid {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing macos helper cache directory {} owned by uid {} (expected {my_uid})",
                    resolved.display(),
                    meta.uid()
                ),
            ));
        }
    }

    Ok(resolved)
}

/// Verifies whether a cached helper binary at `path` exists and passes all safety invariants:
/// non-symlink regular file, exact `0700` permissions on Unix, and matching owner UID.
///
/// Returns `Ok(false)` when no file exists at `path`, `Ok(true)` when safe to execute, and
/// `Err(unsafe_path)` when a symlink, wrong permissions, wrong file type, or foreign owner is found.
///
/// # Errors
///
/// Returns [`CliError`] with `"unsafe_path"` on any cache integrity violation.
pub fn verify_cached_helper_binary(path: &Path) -> Result<bool, CliError> {
    if let Some(parent) = path.parent() {
        check_no_symlink_components(parent, "macos helper cache directory")?;
    }
    let Some(meta) = check_not_symlink(path, "macos helper binary")? else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Err(CliError::bad_request(
            "unsafe_path",
            format!(
                "macos helper path is not a regular file: {}",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o7777;
        if mode != 0o700 {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing macos helper binary {} with mode {mode:04o} (expected 0700)",
                    path.display()
                ),
            ));
        }
        let my_uid = current_effective_uid().ok_or_else(|| {
            CliError::runtime(
                "io_error",
                "unable to determine current UID to verify macos helper binary ownership",
            )
        })?;
        if meta.uid() != my_uid {
            return Err(CliError::bad_request(
                "unsafe_path",
                format!(
                    "refusing macos helper binary {} owned by uid {} (expected {my_uid})",
                    path.display(),
                    meta.uid()
                ),
            ));
        }
    }
    Ok(true)
}

/// Ensures the embedded Swift helper is compiled and verified inside `cache_dir`.
///
/// On non-macOS hosts, returns `not_supported_on_host`.
///
/// # Errors
///
/// Returns [`CliError`] on unsupported host OS, unsafe cache path, missing `/usr/bin/swiftc`,
/// compilation failure, or timeout.
pub fn ensure_compiled_macos_helper(cache_dir: &Path) -> Result<PathBuf, CliError> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cache_dir;
        Err(not_supported_on_host_error())
    }
    #[cfg(target_os = "macos")]
    {
        let resolved_dir = ensure_private_cache_dir(cache_dir)?;
        let bin_path = helper_binary_path(&resolved_dir);
        if verify_cached_helper_binary(&bin_path)? {
            return Ok(bin_path);
        }

        let swiftc = Path::new("/usr/bin/swiftc");
        if !swiftc.is_file() {
            return Err(CliError::runtime(
                "swiftc_missing",
                "/usr/bin/swiftc not found; macOS Command Line Tools are required to compile the native macOS helper",
            )
            .with_hint("Run `xcode-select --install` to install macOS Command Line Tools (zero full Xcode required)."));
        }

        let seq = HELPER_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let hash = helper_source_hash_16();
        let tmp_src = resolved_dir.join(format!(".macos-helper-{hash}.{pid}.{seq}.swift"));
        let tmp_bin = resolved_dir.join(format!(".macos-helper-{hash}.{pid}.{seq}.bin"));

        let mut src_opts = OpenOptions::new();
        src_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            src_opts.mode(0o600);
        }
        let mut src_file = src_opts.open(&tmp_src).map_err(|err| {
            CliError::runtime(
                "io_error",
                format!("failed to create temp Swift source: {err}"),
            )
        })?;
        if let Err(err) = src_file
            .write_all(MACOS_HELPER_SWIFT.as_bytes())
            .and_then(|()| src_file.sync_all())
        {
            drop(src_file);
            let _ = fs::remove_file(&tmp_src);
            return Err(CliError::runtime(
                "io_error",
                format!("failed to write temp Swift source: {err}"),
            ));
        }
        drop(src_file);

        let compile_res = run_command_bounded(
            swiftc,
            &[
                "-O",
                "-warnings-as-errors",
                tmp_src.to_string_lossy().as_ref(),
                "-o",
                tmp_bin.to_string_lossy().as_ref(),
            ],
            None,
            COMPILE_TIMEOUT,
            1024 * 1024,
        );
        let _ = fs::remove_file(&tmp_src);

        let (status_ok, _stdout, stderr) = match compile_res {
            Ok(out) => out,
            Err(err) => {
                let _ = fs::remove_file(&tmp_bin);
                return Err(err);
            }
        };
        if !status_ok {
            let _ = fs::remove_file(&tmp_bin);
            let msg = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(CliError::runtime(
                "macos_helper_compile_failed",
                format!("failed to compile native macOS helper via /usr/bin/swiftc: {msg}"),
            ));
        }

        if let Err(err) = set_mode_0700(&tmp_bin) {
            let _ = fs::remove_file(&tmp_bin);
            return Err(CliError::runtime(
                "io_error",
                format!("failed to set 0700 on compiled macOS helper: {err}"),
            ));
        }
        if let Err(err) = verify_cached_helper_binary(&tmp_bin) {
            let _ = fs::remove_file(&tmp_bin);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_bin, &bin_path) {
            let _ = fs::remove_file(&tmp_bin);
            return Err(CliError::runtime(
                "io_error",
                format!("failed to install compiled macOS helper: {err}"),
            ));
        }

        let _ = verify_cached_helper_binary(&bin_path)?;
        Ok(bin_path)
    }
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn terminate_child_gracefully(child: &mut std::process::Child, grace: Duration) {
    let pid = child.id().to_string();
    let _ = Command::new("/bin/kill")
        .args(["-TERM", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let grace_deadline = Instant::now() + grace;
    while Instant::now() < grace_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(any(target_os = "macos", all(unix, test)))]
#[allow(clippy::too_many_lines)]
pub(crate) fn run_command_bounded(
    program: &Path,
    args: &[&str],
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<(bool, Vec<u8>, Vec<u8>), CliError> {
    let deadline = Instant::now() + timeout;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        CliError::runtime(
            "macos_helper_error",
            format!("failed to spawn {}: {err}", program.display()),
        )
    })?;

    if let Some(bytes) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            let owned = bytes.to_vec();
            let _ = thread::Builder::new()
                .name("phone-macos-stdin".to_string())
                .spawn(move || {
                    let _ = stdin.write_all(&owned);
                    let _ = stdin.flush();
                });
        }
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
    let (err_tx, err_rx) = mpsc::sync_channel::<Vec<u8>>(1);

    let _ = thread::Builder::new()
        .name("phone-macos-stdout".to_string())
        .spawn(move || {
            let res = if let Some(pipe) = stdout_pipe {
                let mut buf = Vec::new();
                let mut limited = pipe.take((max_output_bytes as u64).saturating_add(1));
                match limited.read_to_end(&mut buf) {
                    Ok(_) if buf.len() > max_output_bytes => Err(format!(
                        "helper stdout exceeded {max_output_bytes} bytes limit"
                    )),
                    Ok(_) => Ok(buf),
                    Err(e) => Err(format!("failed reading helper stdout: {e}")),
                }
            } else {
                Ok(Vec::new())
            };
            let _ = out_tx.send(res);
        });

    let _ = thread::Builder::new()
        .name("phone-macos-stderr".to_string())
        .spawn(move || {
            let buf = if let Some(pipe) = stderr_pipe {
                let mut buf = Vec::new();
                let _ = pipe.take(256 * 1024).read_to_end(&mut buf);
                buf
            } else {
                Vec::new()
            };
            let _ = err_tx.send(buf);
        });

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_child_gracefully(&mut child, Duration::from_millis(300));
                    let _ = out_rx.recv_timeout(Duration::from_millis(300));
                    let _ = err_rx.recv_timeout(Duration::from_millis(300));
                    return Err(CliError::runtime(
                        "timeout",
                        format!(
                            "{} timed out after {}s",
                            program.display(),
                            timeout.as_secs()
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                terminate_child_gracefully(&mut child, Duration::from_millis(300));
                let _ = out_rx.recv_timeout(Duration::from_millis(300));
                let _ = err_rx.recv_timeout(Duration::from_millis(300));
                return Err(CliError::runtime(
                    "macos_helper_error",
                    format!("failed waiting on {}: {err}", program.display()),
                ));
            }
        }
    };

    let out_wait = deadline.saturating_duration_since(Instant::now());
    let stdout = match out_rx.recv_timeout(out_wait) {
        Ok(res) => res.map_err(|e| CliError::runtime("macos_helper_error", e))?,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(CliError::runtime(
                "timeout",
                format!(
                    "{} stdout did not close within {}s",
                    program.display(),
                    timeout.as_secs()
                ),
            ));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(CliError::runtime(
                "macos_helper_error",
                "helper stdout reader terminated unexpectedly",
            ));
        }
    };
    let err_wait = deadline.saturating_duration_since(Instant::now());
    let stderr = match err_rx.recv_timeout(err_wait) {
        Ok(buf) => buf,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(CliError::runtime(
                "timeout",
                format!(
                    "{} stderr did not close within {}s",
                    program.display(),
                    timeout.as_secs()
                ),
            ));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(CliError::runtime(
                "macos_helper_error",
                "helper stderr reader terminated unexpectedly",
            ));
        }
    };

    Ok((status.success(), stdout, stderr))
}

#[cfg(target_os = "macos")]
fn invoke_helper(cache_dir: &Path, payload: &Value, timeout: Duration) -> Result<Value, CliError> {
    let bin = ensure_compiled_macos_helper(cache_dir)?;
    let encoded = serde_json::to_vec(payload).map_err(|err| {
        CliError::runtime(
            "serialize_error",
            format!("failed to encode helper payload: {err}"),
        )
    })?;
    let (ok_status, stdout, stderr) =
        run_command_bounded(&bin, &[], Some(&encoded), timeout, MAX_HELPER_OUTPUT_BYTES)?;
    let stdout_str = String::from_utf8_lossy(&stdout);
    let trimmed = stdout_str.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
            let code = parsed
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("macos_helper_error");
            let msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("macOS helper returned an error");
            let mut err = if code == "bad_request" || code == "unsafe_path" {
                CliError::bad_request(code, msg)
            } else {
                CliError::runtime(code, msg)
            };
            if let Some(hint) = parsed.get("hint").and_then(Value::as_str) {
                err = err.with_hint(hint);
            }
            return Err(err);
        }
        if ok_status {
            return Ok(parsed);
        }
    }

    let err_detail = String::from_utf8_lossy(&stderr).trim().to_string();
    Err(CliError::runtime(
        "macos_helper_error",
        if err_detail.is_empty() {
            format!("macOS helper failed with invalid response: {trimmed}")
        } else {
            format!("macOS helper failed: {err_detail}")
        },
    ))
}

#[cfg(not(target_os = "macos"))]
fn invoke_helper(
    _cache_dir: &Path,
    _payload: &Value,
    _timeout: Duration,
) -> Result<Value, CliError> {
    Err(not_supported_on_host_error())
}

/// Parsed macOS key or modifier chord (`cmd+c`, `cmd+shift+p`, `return`, `escape`, `up`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosKeyChord {
    /// Canonical lowercase modifier names in deterministic order (`cmd`, `ctrl`, `alt`, `shift`).
    pub modifiers: Vec<&'static str>,
    /// Canonical lowercase base key name (`return`, `tab`, `escape`, `a`, `f5`, ...).
    pub key: String,
}

impl MacosKeyChord {
    /// Formats this key or chord in canonical lowercase form (for example `"cmd+shift+p"`).
    #[must_use]
    pub fn canonical_string(&self) -> String {
        if self.modifiers.is_empty() {
            self.key.clone()
        } else {
            format!("{}+{}", self.modifiers.join("+"), self.key)
        }
    }
}

fn canonical_macos_base_key(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "return" | "enter" => "return",
        "tab" => "tab",
        "escape" | "esc" => "escape",
        "backspace" | "delete" | "del" => "backspace",
        "forward_delete" | "forwarddelete" => "forward_delete",
        "space" => "space",
        "up" | "arrow-up" | "arrow_up" | "arrowup" | "dpad_up" | "dpad-up" => "up",
        "down" | "arrow-down" | "arrow_down" | "arrowdown" | "dpad_down" | "dpad-down" => "down",
        "left" | "arrow-left" | "arrow_left" | "arrowleft" | "dpad_left" | "dpad-left" => "left",
        "right" | "arrow-right" | "arrow_right" | "arrowright" | "dpad_right" | "dpad-right" => {
            "right"
        }
        "home" => "home",
        "end" => "end",
        "pageup" | "page-up" | "page_up" => "pageup",
        "pagedown" | "page-down" | "page_down" => "pagedown",
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            return Some(lower);
        }
        _ => {
            if lower.len() == 1 {
                let b = lower.as_bytes()[0];
                if b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'-' | b'='
                            | b'['
                            | b']'
                            | b'\\'
                            | b';'
                            | b'\''
                            | b','
                            | b'.'
                            | b'/'
                            | b'`'
                    )
                {
                    return Some(lower);
                }
            }
            return None;
        }
    };
    Some(mapped.to_string())
}

fn canonical_macos_modifier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" => Some("cmd"),
        "ctrl" | "control" => Some("ctrl"),
        "alt" | "opt" | "option" => Some("alt"),
        "shift" => Some("shift"),
        _ => None,
    }
}

/// Parses and validates a macOS key or modifier chord (`cmd+c`, `cmd+shift+p`, `return`, `up`).
///
/// Rejects empty tokens, unknown modifiers, duplicate modifiers, modifier-only chords, and
/// unrecognized base keys.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if `raw` is not a valid macOS key or chord.
pub fn parse_macos_key_chord(raw: &str) -> Result<MacosKeyChord, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::bad_request(
            "bad_request",
            "key must not be empty",
        ));
    }

    if !trimmed.contains('+') {
        if canonical_macos_modifier(trimmed).is_some() {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "modifier \"{trimmed}\" requires a key (for example \"{}+c\")",
                    trimmed.to_ascii_lowercase()
                ),
            ));
        }
        let key = canonical_macos_base_key(trimmed).ok_or_else(|| {
            CliError::bad_request(
                "bad_request",
                format!("unsupported macOS key \"{trimmed}\""),
            )
        })?;
        return Ok(MacosKeyChord {
            modifiers: Vec::new(),
            key,
        });
    }

    let parts: Vec<&str> = trimmed.split('+').collect();
    if parts.len() < 2 || parts.iter().any(|p| p.trim().is_empty()) {
        return Err(CliError::bad_request(
            "bad_request",
            format!(
                "invalid key chord \"{trimmed}\": expected <modifier>+<key> (for example cmd+c)"
            ),
        ));
    }

    let mut has_cmd = false;
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;

    for raw_mod in &parts[..parts.len() - 1] {
        let Some(canon) = canonical_macos_modifier(raw_mod) else {
            return Err(CliError::bad_request(
                "bad_request",
                format!(
                    "unknown modifier \"{raw_mod}\" in key chord \"{trimmed}\": expected cmd, ctrl, alt/opt, or shift"
                ),
            ));
        };
        let slot = match canon {
            "cmd" => &mut has_cmd,
            "ctrl" => &mut has_ctrl,
            "alt" => &mut has_alt,
            "shift" => &mut has_shift,
            _ => unreachable!(),
        };
        if *slot {
            return Err(CliError::bad_request(
                "bad_request",
                format!("duplicate modifier \"{canon}\" in key chord \"{trimmed}\""),
            ));
        }
        *slot = true;
    }

    let raw_key = parts[parts.len() - 1];
    if canonical_macos_modifier(raw_key).is_some() {
        return Err(CliError::bad_request(
            "bad_request",
            format!("key chord \"{trimmed}\" ends with modifier \"{raw_key}\" instead of a key"),
        ));
    }
    let key = canonical_macos_base_key(raw_key).ok_or_else(|| {
        CliError::bad_request(
            "bad_request",
            format!("unsupported key \"{raw_key}\" in chord \"{trimmed}\""),
        )
    })?;

    let mut modifiers = Vec::with_capacity(4);
    if has_cmd {
        modifiers.push("cmd");
    }
    if has_ctrl {
        modifiers.push("ctrl");
    }
    if has_alt {
        modifiers.push("alt");
    }
    if has_shift {
        modifiers.push("shift");
    }

    Ok(MacosKeyChord { modifiers, key })
}

/// Resolves friendly app aliases (`safari`, `settings`, `finder`, `terminal`, ...) to macOS
/// bundle identifiers while preserving URLs, explicit bundle IDs, and app names.
#[must_use]
pub fn resolve_macos_app_target(target: &str) -> String {
    let trimmed = target.trim();
    if is_url_target(trimmed) {
        return trimmed.to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "settings"
        | "system-settings"
        | "system_settings"
        | "preferences"
        | "com.apple.preferences" => "com.apple.systempreferences".to_string(),
        "safari" | "com.apple.mobilesafari" => "com.apple.Safari".to_string(),
        "finder" => "com.apple.finder".to_string(),
        "terminal" => "com.apple.Terminal".to_string(),
        "notes" | "com.apple.mobilenotes" => "com.apple.Notes".to_string(),
        "messages" => "com.apple.MobileSMS".to_string(),
        "mail" | "com.apple.mobilemail" => "com.apple.mail".to_string(),
        "calendar" | "com.apple.mobilecal" => "com.apple.iCal".to_string(),
        "photos" | "com.apple.mobileslideshow" => "com.apple.Photos".to_string(),
        "music" => "com.apple.Music".to_string(),
        "calculator" => "com.apple.calculator".to_string(),
        "textedit" => "com.apple.TextEdit".to_string(),
        "chrome" => "com.google.Chrome".to_string(),
        "firefox" => "org.mozilla.firefox".to_string(),
        "vscode" | "code" => "com.microsoft.VSCode".to_string(),
        "slack" => "com.tinyspeck.slackmacgap".to_string(),
        _ => trimmed.to_string(),
    }
}

/// Structured result parsed from the macOS helper `doctor` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosDoctorReport {
    /// Whether `AXIsProcessTrusted()` returned `true`.
    pub accessibility_trusted: bool,
    /// Whether `CGPreflightScreenCaptureAccess()` returned `true`.
    pub screen_recording_granted: bool,
    /// Frontmost application bundle identifier when available.
    pub frontmost_app: Option<String>,
    /// Frontmost application display name when available.
    pub frontmost_app_name: Option<String>,
    /// Main display width in points.
    pub display_width: u32,
    /// Main display height in points.
    pub display_height: u32,
    /// macOS version string (for example `"15.3.1"`).
    pub macos_version: String,
    /// Local Mac display/host name.
    pub host_name: String,
    /// CPU architecture (`"arm64"` or `"x86_64"`).
    pub arch: String,
    /// Actionable guidance when Accessibility permission is missing.
    pub accessibility_hint: Option<String>,
    /// Actionable guidance when Screen Recording permission is missing.
    pub screen_recording_hint: Option<String>,
}

/// Parses the strict JSON object returned by the macOS helper `doctor` command.
///
/// # Errors
///
/// Returns [`CliError`] when required fields are missing or malformed.
#[allow(clippy::too_many_lines)]
pub fn parse_doctor_response(value: &Value) -> Result<MacosDoctorReport, CliError> {
    let obj = value.as_object().ok_or_else(|| {
        CliError::runtime("macos_helper_error", "doctor payload must be a JSON object")
    })?;
    let accessibility_trusted = obj
        .get("accessibilityTrusted")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            CliError::runtime(
                "macos_helper_error",
                "doctor payload missing boolean accessibilityTrusted",
            )
        })?;
    let screen_recording_granted = obj
        .get("screenRecordingGranted")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            CliError::runtime(
                "macos_helper_error",
                "doctor payload missing boolean screenRecordingGranted",
            )
        })?;
    let display_width = obj
        .get("displayWidth")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&w| w > 0)
        .unwrap_or(DEFAULT_MACOS_SCREEN.width);
    let display_height = obj
        .get("displayHeight")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&h| h > 0)
        .unwrap_or(DEFAULT_MACOS_SCREEN.height);
    let macos_version = obj
        .get("macosVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let host_name = obj
        .get("hostName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Mac")
        .to_string();
    let arch = obj
        .get("arch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(std::env::consts::ARCH)
        .to_string();
    let frontmost_app = obj
        .get("frontmostApp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let frontmost_app_name = obj
        .get("frontmostAppName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let accessibility_hint = obj
        .get("accessibilityHint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            (!accessibility_trusted).then(|| {
                "Open System Settings > Privacy & Security > Accessibility and enable your terminal or phone-cli."
                    .to_string()
            })
        });
    let screen_recording_hint = obj
        .get("screenRecordingHint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            (!screen_recording_granted).then(|| {
                "Open System Settings > Privacy & Security > Screen & System Audio Recording and enable your terminal or phone-cli."
                    .to_string()
            })
        });

    Ok(MacosDoctorReport {
        accessibility_trusted,
        screen_recording_granted,
        frontmost_app,
        frontmost_app_name,
        display_width,
        display_height,
        macos_version,
        host_name,
        arch,
        accessibility_hint,
        screen_recording_hint,
    })
}

fn non_empty_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn parse_frame(val: Option<&Value>) -> Option<Frame> {
    let arr = val?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let x = i32::try_from(arr[0].as_i64()?).ok()?;
    let y = i32::try_from(arr[1].as_i64()?).ok()?;
    let w = i32::try_from(arr[2].as_i64()?).ok()?;
    let h = i32::try_from(arr[3].as_i64()?).ok()?;
    (w > 0 && h > 0).then_some([x, y, w, h])
}

fn parse_range(val: Option<&Value>) -> Option<NodeRange> {
    let obj = val?.as_object()?;
    let min = obj.get("min")?.as_f64()?;
    let max = obj.get("max")?.as_f64()?;
    let current = obj.get("current").and_then(Value::as_f64).unwrap_or(min);
    if min.is_finite() && max.is_finite() && current.is_finite() && max > min {
        Some(NodeRange { min, max, current })
    } else {
        None
    }
}

/// Converts the JSON payload returned by the macOS helper `snapshot` command into a
/// [`RawScreen`] ready for [`lusor_drivers::interact::InteractEngine`].
///
/// Emits a 1-to-1 `formatted` representation so `phone snapshot -i` honors helper-reported
/// `actionable` traits (`AXPress`, `AXConfirm`, `AXShowMenu`, editable text roles) alongside
/// role-based interactivity.
///
/// # Errors
///
/// Returns [`CliError`] if the JSON structure is missing the `elements` array.
#[allow(clippy::too_many_lines)]
pub fn parse_snapshot_response(value: &Value) -> Result<RawScreen, CliError> {
    let obj = value.as_object().ok_or_else(|| {
        CliError::runtime(
            "macos_helper_error",
            "snapshot payload must be a JSON object",
        )
    })?;
    let raw_elements = obj
        .get("elements")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CliError::runtime(
                "macos_helper_error",
                "snapshot payload missing elements array",
            )
        })?;

    let width = obj
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&w| w > 0);
    let height = obj
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&h| h > 0);
    let size = match (width, height) {
        (Some(w), Some(h)) => Some(ScreenSize {
            width: w,
            height: h,
        }),
        _ => None,
    };
    let app = non_empty_str(obj, "app").or_else(|| non_empty_str(obj, "appName"));

    let mut elements = Vec::with_capacity(raw_elements.len());
    let mut formatted = String::new();

    for raw in raw_elements {
        let Some(item) = raw.as_object() else {
            continue;
        };
        let Some(raw_frame) = parse_frame(item.get("frame")) else {
            continue;
        };
        // INVARIANT: screencapture -m captures only the main display [0..width, 0..height], so
        // clip/drop off-display elements and keep size equal to main display bounds for 1:1 SoM.
        let frame = if let Some(main) = size {
            let left = i64::from(raw_frame[0]).max(0);
            let top = i64::from(raw_frame[1]).max(0);
            let right =
                (i64::from(raw_frame[0]) + i64::from(raw_frame[2])).min(i64::from(main.width));
            let bottom =
                (i64::from(raw_frame[1]) + i64::from(raw_frame[3])).min(i64::from(main.height));
            if right <= left || bottom <= top {
                continue;
            }
            let Ok(cx) = i32::try_from(left) else {
                continue;
            };
            let Ok(cy) = i32::try_from(top) else {
                continue;
            };
            let Ok(cw) = i32::try_from(right - left) else {
                continue;
            };
            let Ok(ch) = i32::try_from(bottom - top) else {
                continue;
            };
            [cx, cy, cw, ch]
        } else {
            raw_frame
        };
        let role = non_empty_str(item, "role").unwrap_or_else(|| "AXUnknown".to_string());
        let title = non_empty_str(item, "title");
        let desc = non_empty_str(item, "description");
        let id = non_empty_str(item, "identifier");
        let value_str = non_empty_str(item, "value");
        let placeholder = non_empty_str(item, "placeholder");
        let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let focused = item
            .get("focused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let selected = item
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let checked = item.get("checked").and_then(Value::as_bool);
        let range = parse_range(item.get("range"));
        let actionable = item
            .get("actionable")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let text = if role == "AXStaticText" {
            title.or_else(|| value_str.clone()).or(placeholder)
        } else {
            title.or(placeholder)
        };

        let idx = elements.len();
        if idx > 0 {
            formatted.push('\n');
        }
        if actionable {
            let _ = write!(formatted, "[{idx}]<{role} />");
        } else {
            let _ = write!(formatted, "<{role} />");
        }

        elements.push(InteractElement {
            r#ref: None,
            frame,
            text,
            desc,
            id,
            class: role,
            value: value_str,
            range,
            checked,
            selected: selected.then_some(true),
            disabled: (!enabled).then_some(true),
            focused: focused.then_some(true),
            clickable: false,
        });
    }

    Ok(RawScreen {
        size,
        app,
        elements,
        formatted: (!formatted.is_empty()).then_some(formatted),
    })
}

/// Parses and validates PNG bytes returned by the macOS helper `screenshot` command.
///
/// # Errors
///
/// Returns [`CliError`] if `base64` is missing, invalid, or not a PNG image.
pub fn parse_screenshot_response(value: &Value) -> Result<Vec<u8>, CliError> {
    let b64 = value
        .get("base64")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::runtime(
                "screenshot_error",
                "macOS screenshot payload missing base64",
            )
        })?;
    let bytes = decode_base64(b64).map_err(|err| {
        CliError::runtime(
            "screenshot_error",
            format!("invalid base64 in macOS screenshot payload: {err}"),
        )
    })?;
    if bytes.len() < 24 || bytes[..8] != PNG_MAGIC {
        return Err(CliError::runtime(
            "screenshot_error",
            "macOS screenshot helper did not return a valid PNG image",
        ));
    }
    Ok(bytes)
}

/// Computes pixel `(dx, dy)` deltas for macOS `CGEvent` scroll wheel events.
///
/// Positive `dy` scrolls up (revealing higher content); negative `dy` scrolls down.
/// Positive `dx` scrolls left; negative `dx` scrolls right.
#[must_use]
pub fn macos_scroll_deltas(direction: Direction, amount: f64, screen: ScreenSize) -> (i32, i32) {
    let frac = amount.clamp(0.05, 0.95);
    #[allow(clippy::cast_possible_truncation)]
    let step_y = (f64::from(screen.height.max(100)) * frac * 0.5).clamp(40.0, 1200.0) as i32;
    #[allow(clippy::cast_possible_truncation)]
    let step_x = (f64::from(screen.width.max(100)) * frac * 0.5).clamp(40.0, 1200.0) as i32;
    match direction {
        Direction::Up => (0, step_y),
        Direction::Down => (0, -step_y),
        Direction::Left => (step_x, 0),
        Direction::Right => (-step_x, 0),
    }
}

/// Probes macOS Accessibility, Screen Recording, display dimensions, and OS version.
///
/// # Errors
///
/// Returns `not_supported_on_host` on non-macOS hosts or a helper/compile error on macOS.
pub fn probe_macos_doctor() -> Result<MacosDoctorReport, CliError> {
    if !is_macos_host() {
        return Err(not_supported_on_host_error());
    }
    let cache_dir = default_macos_cache_dir();
    #[cfg(target_os = "macos")]
    let raw = invoke_helper(
        &cache_dir,
        &json!({ "cmd": "doctor" }),
        HELPER_ACTION_TIMEOUT,
    )?;
    #[cfg(not(target_os = "macos"))]
    let raw = invoke_helper(
        &cache_dir,
        &json!({ "cmd": "doctor" }),
        Duration::from_secs(15),
    )?;
    parse_doctor_response(&raw)
}

/// Best-effort local macOS desktop discovery for `phone devices` (returns `None` on non-macOS).
#[must_use]
pub fn discover_macos_device() -> Option<MacosDoctorReport> {
    if !is_macos_host() {
        return None;
    }
    probe_macos_doctor().ok()
}

/// Clean-room MIT native macOS desktop backend implementing [`InteractBackend`].
#[derive(Debug, Clone)]
pub struct MacosBackend {
    cache_dir: PathBuf,
    last_screen_size: Option<ScreenSize>,
}

impl MacosBackend {
    /// Creates a new [`MacosBackend`] using the default helper cache directory.
    ///
    /// # Errors
    ///
    /// Returns `not_supported_on_host` on non-macOS hosts.
    pub fn new() -> Result<Self, CliError> {
        if !is_macos_host() {
            return Err(not_supported_on_host_error());
        }
        Ok(Self {
            cache_dir: default_macos_cache_dir(),
            last_screen_size: None,
        })
    }

    /// Returns the last observed main display size if known.
    #[must_use]
    pub const fn last_screen_size(&self) -> Option<ScreenSize> {
        self.last_screen_size
    }

    fn call_action(&self, payload: &Value) -> Result<Value, String> {
        #[cfg(target_os = "macos")]
        let timeout = HELPER_ACTION_TIMEOUT;
        #[cfg(not(target_os = "macos"))]
        let timeout = Duration::from_secs(15);
        invoke_helper(&self.cache_dir, payload, timeout).map_err(|e| {
            if let Some(hint) = e.hint {
                format!("{} ({hint})", e.message)
            } else {
                e.message
            }
        })
    }

    /// Performs a press-and-hold left mouse click (`long_tap`) at `point` for `duration_ms`.
    ///
    /// # Errors
    ///
    /// Returns an error string on host or permission failure.
    pub fn long_tap(&mut self, point: Point, duration_ms: u32) -> Result<(), String> {
        let clamped = duration_ms.clamp(50, 10_000);
        let _ = self.call_action(&json!({
            "cmd": "long_tap",
            "x": point.x,
            "y": point.y,
            "durationMs": clamped,
        }))?;
        Ok(())
    }

    /// Dispatches a native `CGEvent` pixel scroll wheel gesture centered on `screen`.
    ///
    /// # Errors
    ///
    /// Returns an error string on host or permission failure.
    pub fn scroll_wheel(
        &mut self,
        direction: Direction,
        amount: f64,
        screen: ScreenSize,
    ) -> Result<(), String> {
        let (dx, dy) = macos_scroll_deltas(direction, amount, screen);
        let cx = i32::try_from(screen.width / 2).unwrap_or(720);
        let cy = i32::try_from(screen.height / 2).unwrap_or(450);
        let _ = self.call_action(&json!({
            "cmd": "scroll",
            "x": cx,
            "y": cy,
            "dx": dx,
            "dy": dy,
        }))?;
        Ok(())
    }

    /// Captures a PNG screenshot of the main macOS display via `/usr/sbin/screencapture`.
    ///
    /// # Errors
    ///
    /// Returns an error string on permission, capture, or PNG validation failure.
    pub fn screenshot(&mut self) -> Result<Vec<u8>, String> {
        #[cfg(target_os = "macos")]
        {
            let temp_shot = PrivateScreenshotTempDir::create_default().map_err(|e| e.message)?;
            let out_path = temp_shot.file_path().to_string_lossy().into_owned();
            let timeout_ms = HELPER_SCREENSHOT_TIMEOUT
                .as_millis()
                .saturating_sub(2_000)
                .clamp(1_000, 30_000);
            let _raw = invoke_helper(
                &self.cache_dir,
                &json!({ "cmd": "screenshot", "outputPath": out_path, "timeoutMs": timeout_ms }),
                HELPER_SCREENSHOT_TIMEOUT,
            )
            .map_err(|e| {
                if let Some(hint) = e.hint {
                    format!("{} ({hint})", e.message)
                } else {
                    e.message
                }
            })?;
            read_and_validate_png_file(temp_shot.file_path()).map_err(|e| e.message)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let err = not_supported_on_host_error();
            Err(if let Some(hint) = err.hint {
                format!("{} ({hint})", err.message)
            } else {
                err.message
            })
        }
    }
}

impl InteractBackend for MacosBackend {
    fn platform(&self) -> Platform {
        // INVARIANT: InteractEngine accepts Android or Ios; macOS uses AX* roles so PickerWheel never matches.
        Platform::Ios
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        let raw = self.call_action(&json!({
            "cmd": "snapshot",
            "maxDepth": 16,
            "maxNodes": 2000,
        }))?;
        let screen = parse_snapshot_response(&raw).map_err(|e| e.message)?;
        if let Some(sz) = screen.size {
            self.last_screen_size = Some(sz);
        }
        Ok(screen)
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        let _ = self.call_action(&json!({
            "cmd": "tap",
            "x": point.x,
            "y": point.y,
        }))?;
        Ok(())
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_text(text).map_err(|e| e.to_string())?;
        let _ = self.call_action(&json!({
            "cmd": "type",
            "text": text,
            "clear": clear,
        }))?;
        Ok(())
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Err("set_value is not supported on macOS desktop".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        if start == end {
            return self.long_tap(start, duration_ms);
        }
        let _ = self.call_action(&json!({
            "cmd": "swipe",
            "x1": start.x,
            "y1": start.y,
            "x2": end.x,
            "y2": end.y,
            "durationMs": duration_ms,
        }))?;
        Ok(())
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        if key_code.is_some() {
            return Err("numeric keyCode is not supported on macOS desktop".to_string());
        }
        let raw = key.ok_or_else(|| "key requires a key name on macOS desktop".to_string())?;
        let chord = parse_macos_key_chord(raw).map_err(|e| e.message)?;
        let _ = self.call_action(&json!({
            "cmd": "press",
            "key": chord.key,
            "modifiers": chord.modifiers,
        }))?;
        Ok(())
    }

    fn back(&mut self) -> Result<(), String> {
        self.key(Some("cmd+["), None)
    }

    fn home(&mut self) -> Result<(), String> {
        self.key(Some("home"), None)
    }

    fn recent(&mut self) -> Result<(), String> {
        self.key(Some("cmd+tab"), None)
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        if activity.is_some() {
            return Err("activity is not supported on macOS desktop".to_string());
        }
        let resolved = resolve_macos_app_target(app);
        if is_url_target(&resolved) {
            validate_open_url(&resolved).map_err(|e| e.to_string())?;
        }
        let _ = self.call_action(&json!({
            "cmd": "open",
            "target": resolved,
        }))?;
        Ok(())
    }
}
