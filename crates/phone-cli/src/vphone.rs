//! Local `vphone-cli` 3.x virtual Apple device discovery and control driver.
//!
//! Discovers running local `vphone-cli` 3.x virtual devices via Unix domain sockets
//! (`~/.vphone/machines/*/vphone.sock`, `VPHONE_MACHINES_DIR`, or macOS Launchpad
//! `~/Library/Application Support/vphone-launchpad/machines/*/vphone.sock`), an explicit
//! `--vphone-sock` / `VPHONE_SOCK` socket path, or a loopback-only HTTP RPC endpoint
//! (`--vphone-url` / `VPHONE_API_URL` with optional `VPHONE_API_TOKEN` Bearer auth).
//!
//! Translates `vphone` JSON-line and `/v1/rpc` calls into [`InteractBackend`] operations so
//! `InteractEngine` stamps the same `{ seq, elements: [{ ref: "e0".."eN" }] }` model used
//! across real iPhones and Android devices.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use lusor_drivers::adb::{validate_open_url, validate_text};
use lusor_drivers::interact::{Frame, InteractBackend, InteractElement, Point, RawScreen};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::{NodeRange, Platform};
use lusor_ios_native::same_udid;
use serde_json::{json, Value};
use url::Url;

use crate::backend::is_url_target;
use crate::ios_native::resolve_ios_app_target;
use crate::output::decode_base64;

/// Environment variable overriding the scanned `vphone` machines directory.
pub const VPHONE_MACHINES_DIR_ENV: &str = "VPHONE_MACHINES_DIR";
/// Environment variable specifying an explicit local `vphone.sock` path.
pub const VPHONE_SOCK_ENV: &str = "VPHONE_SOCK";
/// Environment variable specifying an explicit loopback `vphone` HTTP API base URL.
pub const VPHONE_API_URL_ENV: &str = "VPHONE_API_URL";
/// Environment variable carrying the optional Bearer token for `--vphone-url` / `VPHONE_API_URL`.
pub const VPHONE_API_TOKEN_ENV: &str = "VPHONE_API_TOKEN";

const CONNECT_AND_PING_TIMEOUT: Duration = Duration::from_millis(300);
const DISCOVERY_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const ACTION_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const SCREENSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_UI_TREE_ELEMENTS: u32 = 200;
const MAX_JSON_LINE_BYTES: usize = 32 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

static TEMP_SHOT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Connection endpoint for a local `vphone-cli` 3.x virtual device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VphoneEndpoint {
    /// Local Unix domain socket (`vphone.sock`, newline-delimited JSON per connection).
    UnixSocket(PathBuf),
    /// Loopback-only HTTP RPC endpoint (`POST <base_url>/v1/rpc`).
    Http {
        /// Normalized loopback base URL without trailing slash (for example `http://127.0.0.1:8080`).
        base_url: String,
        /// Optional Bearer token sent in `Authorization: Bearer <token>`.
        token: Option<String>,
    },
}

impl VphoneEndpoint {
    /// Returns the transport label reported in `phone devices` (`"vphone"` or `"vphone-http"`).
    #[must_use]
    pub const fn transport_name(&self) -> &'static str {
        match self {
            Self::UnixSocket(_) => "vphone",
            Self::Http { .. } => "vphone-http",
        }
    }

    /// Returns a human-readable endpoint label for error messages and diagnostics.
    #[must_use]
    pub fn display_target(&self) -> String {
        match self {
            Self::UnixSocket(path) => path.display().to_string(),
            Self::Http { base_url, .. } => base_url.clone(),
        }
    }
}

/// Discovered local `vphone-cli` 3.x virtual device metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VphoneDeviceInfo {
    /// Canonical device ID (`vphone:<vm-name>`, UDID, or explicit endpoint identifier).
    pub id: String,
    /// Machine directory name when discovered under a `machines/<name>/vphone.sock` tree.
    pub vm_name: Option<String>,
    /// Guest UDID reported by `device.info` or `udid.get`, if available.
    pub udid: Option<String>,
    /// Display name reported by `device.info`, falling back to `vm_name`.
    pub name: Option<String>,
    /// Hardware model or device type (`iPhone`, `iPad`, `AppleTV`, `Watch`, `Vision`, ...).
    pub model: Option<String>,
    /// Device family / type label when reported separately from hardware model.
    pub device_type: Option<String>,
    /// Guest OS version string (for example `27.2`).
    pub ios_version: Option<String>,
    /// Underlying socket or loopback HTTP endpoint.
    pub endpoint: VphoneEndpoint,
}

impl VphoneDeviceInfo {
    /// Returns the transport label (`"vphone"` or `"vphone-http"`).
    #[must_use]
    pub const fn transport(&self) -> &'static str {
        self.endpoint.transport_name()
    }

    /// Returns `true` when `query` matches this VM's canonical ID, bare VM name,
    /// `vphone:<vm-name>` form, or reported UDID.
    #[must_use]
    pub fn matches_query(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.id == trimmed || self.id.eq_ignore_ascii_case(trimmed) {
            return true;
        }
        if let Some(vm) = self.vm_name.as_deref() {
            if vm == trimmed {
                return true;
            }
            if let Some(stripped) = trimmed.strip_prefix("vphone:") {
                if stripped == vm {
                    return true;
                }
            }
        }
        if let Some(udid) = self.udid.as_deref() {
            if udid == trimmed || (!trimmed.chars().all(|c| c == '-') && same_udid(udid, trimmed)) {
                return true;
            }
        }
        false
    }

    /// Returns `true` when `selector` matches this VM's direct identity: canonical ID,
    /// UDID, `vm_name` (including `vphone:<vm>` and disambiguated hash form), or endpoint target.
    #[must_use]
    pub(crate) fn matches_direct_identity(&self, selector: &str) -> bool {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.matches_query(trimmed) {
            return true;
        }
        let target = self.endpoint.display_target();
        if target == trimmed || trimmed.strip_prefix("vphone:") == Some(target.as_str()) {
            return true;
        }
        match &self.endpoint {
            VphoneEndpoint::Http { base_url, .. } => {
                let candidate = trimmed.strip_prefix("vphone:").unwrap_or(trimmed);
                if validate_vphone_http_url(candidate).ok().as_deref() == Some(base_url.as_str()) {
                    return true;
                }
            }
            VphoneEndpoint::UnixSocket(sock_path) => {
                let candidate = trimmed.strip_prefix("vphone:").unwrap_or(trimmed);
                if let (Ok(actual), Ok(want)) = (
                    fs::canonicalize(sock_path),
                    fs::canonicalize(Path::new(candidate)),
                ) {
                    if actual == want {
                        return true;
                    }
                }
                let inferred_vm = self.vm_name.clone().or_else(|| {
                    (sock_path.file_name().and_then(|s| s.to_str()) == Some("vphone.sock"))
                        .then(|| infer_vm_name_from_socket_path(sock_path))
                        .flatten()
                });
                if let Some(vm) = inferred_vm {
                    if vm == trimmed || trimmed.strip_prefix("vphone:") == Some(vm.as_str()) {
                        return true;
                    }
                    let prefix = format!("vphone:{vm}-");
                    if let Some(suffix) = trimmed.strip_prefix(&prefix) {
                        let fp = endpoint_fingerprint_hex(&self.endpoint);
                        if suffix.len() >= 8 && suffix.len() <= fp.len() && fp.starts_with(suffix) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Returns `true` when `selector` matches this VM's reported display name case-insensitively.
    #[must_use]
    pub(crate) fn matches_display_name(&self, selector: &str) -> bool {
        let trimmed = selector.trim();
        !trimmed.is_empty()
            && self
                .name
                .as_deref()
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(trimmed))
    }
}

/// Returns `true` when `name` is a safe single-segment machine directory name.
#[must_use]
pub fn is_valid_machine_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
        && !name.trim().is_empty()
}

/// Validates and normalizes a loopback-only HTTP URL for `--vphone-url` / `VPHONE_API_URL`.
///
/// Refuses non-HTTP schemes, credentials, query/fragment components, and any non-loopback host.
///
/// # Errors
///
/// Returns a descriptive error string when the URL is malformed or points off loopback.
pub fn validate_vphone_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("vphone URL must not be empty".to_string());
    }
    let parsed =
        Url::parse(trimmed).map_err(|err| format!("invalid vphone URL \"{trimmed}\": {err}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "vphone URL must use http:// on loopback (got scheme \"{}\")",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("vphone URL must not contain userinfo credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("vphone URL must not contain query or fragment components".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("vphone URL is missing a host".to_string());
    };
    let is_loopback = host == "127.0.0.1"
        || host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host == "::1";
    if !is_loopback {
        return Err(format!(
            "refusing non-loopback vphone URL host \"{host}\"; only 127.0.0.1, localhost, and [::1] are allowed"
        ));
    }
    let port_suffix = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
    let formatted_host = if host == "::1" { "[::1]" } else { host };
    let path = parsed.path().trim_end_matches('/');
    let base_path = path.strip_suffix("/v1/rpc").unwrap_or(path);
    Ok(format!("http://{formatted_host}{port_suffix}{base_path}"))
}

/// Validates an explicit Unix domain socket path for `--vphone-sock` / `VPHONE_SOCK`.
///
/// Allows symlinks whose resolved target is a real Unix domain socket.
///
/// # Errors
///
/// Returns an error description on unsupported OS, missing path, or non-socket target.
pub fn validate_vphone_socket_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("vphone socket path must not be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("vphone socket path must not contain NUL bytes".to_string());
    }
    #[cfg(not(unix))]
    {
        let _ = trimmed;
        Err("Unix domain sockets (--vphone-sock) are only supported on macOS and Linux; use --vphone-url http://127.0.0.1:<port> instead".to_string())
    }
    #[cfg(unix)]
    {
        let path = PathBuf::from(trimmed);
        if !is_unix_socket_path(&path) {
            return Err(format!(
                "vphone socket path \"{}\" does not point to a Unix domain socket",
                path.display()
            ));
        }
        Ok(path)
    }
}

/// Reads the optional `VPHONE_API_TOKEN` environment variable.
#[must_use]
pub fn load_vphone_api_token() -> Option<String> {
    std::env::var(VPHONE_API_TOKEN_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolves an explicit CLI `--vphone-sock` or `--vphone-url` option into a [`VphoneEndpoint`].
///
/// # Errors
///
/// Returns an error description if both flags are passed or if validation fails.
pub fn resolve_explicit_vphone_endpoint(
    explicit_sock: Option<&str>,
    explicit_url: Option<&str>,
) -> Result<Option<VphoneEndpoint>, String> {
    if explicit_sock.is_some() && explicit_url.is_some() {
        return Err("cannot combine --vphone-sock with --vphone-url; pass only one".to_string());
    }
    if let Some(raw_sock) = explicit_sock {
        let path = validate_vphone_socket_path(raw_sock)?;
        return Ok(Some(VphoneEndpoint::UnixSocket(path)));
    }
    if let Some(raw_url) = explicit_url {
        let base_url = validate_vphone_http_url(raw_url)?;
        return Ok(Some(VphoneEndpoint::Http {
            base_url,
            token: load_vphone_api_token(),
        }));
    }
    Ok(None)
}

/// Returns the default machine directories scanned for `*/vphone.sock`.
///
/// When `VPHONE_MACHINES_DIR` is set and non-empty, only that directory is scanned.
#[must_use]
pub fn default_vphone_machines_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var(VPHONE_MACHINES_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return vec![PathBuf::from(trimmed)];
        }
    }

    let mut dirs = Vec::new();
    if let Some(home) = user_home_dir() {
        dirs.push(home.join(".vphone").join("machines"));
        #[cfg(target_os = "macos")]
        {
            dirs.push(
                home.join("Library")
                    .join("Application Support")
                    .join("vphone-launchpad")
                    .join("machines"),
            );
        }
    }
    dirs
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

/// Discovers live local `vphone-cli` 3.x virtual devices from machine directories and
/// optional `VPHONE_SOCK` / `VPHONE_API_URL` environment variables.
///
/// Dead, stale, or unresponsive sockets are skipped cleanly without hanging.
#[must_use]
pub fn discover_vphone_devices() -> Vec<VphoneDeviceInfo> {
    let dirs = default_vphone_machines_dirs();
    let mut devices = discover_vphone_devices_in_dirs(&dirs);

    if let Ok(raw_sock) = std::env::var(VPHONE_SOCK_ENV) {
        let trimmed = raw_sock.trim();
        if !trimmed.is_empty() {
            if let Ok(path) = validate_vphone_socket_path(trimmed) {
                let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let already_seen = devices.iter().any(|d| match &d.endpoint {
                    VphoneEndpoint::UnixSocket(p) => {
                        fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == canon
                    }
                    VphoneEndpoint::Http { .. } => false,
                });
                if !already_seen {
                    let vm_name = infer_vm_name_from_socket_path(&path);
                    let ep = VphoneEndpoint::UnixSocket(path);
                    if let Ok(info) = probe_vphone_endpoint(&ep, vm_name) {
                        devices.push(info);
                    }
                }
            }
        }
    }

    if let Ok(raw_url) = std::env::var(VPHONE_API_URL_ENV) {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            if let Ok(base_url) = validate_vphone_http_url(trimmed) {
                let ep = VphoneEndpoint::Http {
                    base_url,
                    token: load_vphone_api_token(),
                };
                if let Ok(info) = probe_vphone_endpoint(&ep, None) {
                    if !devices.iter().any(|d| {
                        d.id == info.id
                            || (d.udid.is_some()
                                && info.udid.is_some()
                                && d.udid
                                    .as_deref()
                                    .zip(info.udid.as_deref())
                                    .is_some_and(|(a, b)| same_udid(a, b)))
                    }) {
                        devices.push(info);
                    }
                }
            }
        }
    }

    disambiguate_discovered_vphone_ids(&mut devices);
    devices
}

/// Computes a deterministic lowercase SHA-256 hex fingerprint for an endpoint's canonical path or URL.
fn endpoint_fingerprint_hex(endpoint: &VphoneEndpoint) -> String {
    let key = match endpoint {
        VphoneEndpoint::UnixSocket(path) => {
            let canon = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            canon.to_string_lossy().into_owned()
        }
        VphoneEndpoint::Http { base_url, .. } => base_url.clone(),
    };
    let digest = crate::map::sha256_digest(key.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Deterministically disambiguates colliding `vphone:<vm_name>` IDs when multiple distinct
/// sockets share the same machine directory name across roots, while keeping clean
/// `vphone:<vm_name>` IDs whenever unique.
pub(crate) fn disambiguate_discovered_vphone_ids(devices: &mut [VphoneDeviceInfo]) {
    let base_ids: Vec<String> = devices
        .iter()
        .map(|d| {
            d.vm_name
                .as_deref()
                .map_or_else(|| d.id.clone(), |vm| format!("vphone:{vm}"))
        })
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for base in &base_ids {
        *counts.entry(base.as_str()).or_insert(0) += 1;
    }

    let mut used_ids: HashSet<String> = HashSet::with_capacity(devices.len());
    for (dev, base) in devices.iter_mut().zip(&base_ids) {
        if counts.get(base.as_str()).copied().unwrap_or(0) == 1 {
            dev.id.clone_from(base);
            used_ids.insert(dev.id.clone());
        }
    }

    for (dev, base) in devices.iter_mut().zip(&base_ids) {
        if counts.get(base.as_str()).copied().unwrap_or(0) <= 1 {
            continue;
        }
        let fp = endpoint_fingerprint_hex(&dev.endpoint);
        let mut assigned = None;
        for len in [8usize, 12, 16, 32, 64] {
            let candidate = format!("{base}-{}", &fp[..len]);
            if used_ids.insert(candidate.clone()) {
                assigned = Some(candidate);
                break;
            }
        }
        if let Some(id) = assigned {
            dev.id = id;
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base}-{}-{suffix}", &fp[..8]);
                if used_ids.insert(candidate.clone()) {
                    dev.id = candidate;
                    break;
                }
                suffix += 1;
            }
        }
    }
}

/// Scans `dirs` for `<dir>/<machine-name>/vphone.sock` entries, probes each live socket
/// with bounded timeouts, and skips dead or invalid entries cleanly.
#[must_use]
pub fn discover_vphone_devices_in_dirs(dirs: &[PathBuf]) -> Vec<VphoneDeviceInfo> {
    #[cfg(not(unix))]
    {
        let _ = dirs;
        Vec::new()
    }
    #[cfg(unix)]
    {
        let mut seen_targets: HashSet<PathBuf> = HashSet::new();
        let mut candidates: Vec<(String, PathBuf)> = Vec::new();

        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut names: Vec<(String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let raw_name = entry.file_name();
                let Some(name) = raw_name.to_str() else {
                    continue;
                };
                if !is_valid_machine_name(name) {
                    continue;
                }
                let sock_path = entry.path().join("vphone.sock");
                if !is_unix_socket_path(&sock_path) {
                    continue;
                }
                let canonical = fs::canonicalize(&sock_path).unwrap_or_else(|_| sock_path.clone());
                if seen_targets.insert(canonical) {
                    names.push((name.to_string(), sock_path));
                }
            }
            names.sort_by(|a, b| a.0.cmp(&b.0));
            candidates.extend(names);
        }

        let mut found = Vec::new();
        for (vm_name, sock_path) in candidates {
            let endpoint = VphoneEndpoint::UnixSocket(sock_path);
            if let Ok(info) = probe_vphone_endpoint(&endpoint, Some(vm_name)) {
                found.push(info);
            }
        }
        disambiguate_discovered_vphone_ids(&mut found);
        found
    }
}

fn infer_vm_name_from_socket_path(path: &Path) -> Option<String> {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .filter(|name| is_valid_machine_name(name))
        .map(ToString::to_string)
}

#[cfg(unix)]
fn is_unix_socket_path(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[derive(Default)]
struct ProbedDeviceMetadata {
    name: Option<String>,
    udid: Option<String>,
    model: Option<String>,
    device_type: Option<String>,
    ios_version: Option<String>,
}

fn parse_device_info_metadata(info_val: &Value) -> ProbedDeviceMetadata {
    ProbedDeviceMetadata {
        name: first_non_empty_str(
            info_val,
            &[
                "name",
                "device_name",
                "deviceName",
                "display_name",
                "displayName",
                "vm_name",
                "vmName",
            ],
        ),
        udid: first_non_empty_str(info_val, &["udid", "ecid", "serial", "id"]),
        model: first_non_empty_str(
            info_val,
            &[
                "model",
                "product_type",
                "productType",
                "hardware_model",
                "hardwareModel",
                "device_model",
            ],
        ),
        device_type: first_non_empty_str(
            info_val,
            &[
                "device_type",
                "deviceType",
                "device_class",
                "deviceClass",
                "form_factor",
                "formFactor",
                "os",
            ],
        ),
        ios_version: first_non_empty_str(
            info_val,
            &[
                "os_version",
                "osVersion",
                "ios_version",
                "iosVersion",
                "product_version",
                "productVersion",
                "version",
            ],
        ),
    }
}

/// Probes a `vphone` endpoint (ping + `device.info` with `udid.get` / `device.screen` fallbacks)
/// and returns its discovered [`VphoneDeviceInfo`].
///
/// # Errors
///
/// Returns an error string if the socket or HTTP endpoint is unreachable, fails ping,
/// or times out.
pub fn probe_vphone_endpoint(
    endpoint: &VphoneEndpoint,
    vm_name: Option<String>,
) -> Result<VphoneDeviceInfo, String> {
    match endpoint {
        VphoneEndpoint::UnixSocket(path) => {
            let ping_resp = unix_json_line_request_bounded(
                path,
                &json!({ "t": "ping" }),
                CONNECT_AND_PING_TIMEOUT,
            )?;
            ensure_ok_envelope(&ping_resp)?;
        }
        VphoneEndpoint::Http { .. } => {}
    }

    let mut meta = ProbedDeviceMetadata::default();
    let mut any_rpc_ok = false;

    if let Ok(info_val) =
        send_rpc_with_timeout(endpoint, "device.info", &json!({}), DISCOVERY_RPC_TIMEOUT)
    {
        any_rpc_ok = true;
        meta = parse_device_info_metadata(&info_val);
    }

    if meta.udid.is_none() {
        if let Ok(udid_val) =
            send_rpc_with_timeout(endpoint, "udid.get", &json!({}), DISCOVERY_RPC_TIMEOUT)
        {
            any_rpc_ok = true;
            meta.udid = udid_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| first_non_empty_str(&udid_val, &["udid", "id", "value"]));
        }
    }

    if !any_rpc_ok {
        send_rpc_with_timeout(endpoint, "device.screen", &json!({}), DISCOVERY_RPC_TIMEOUT)
            .map_err(|err| match endpoint {
                VphoneEndpoint::Http { .. } => format!("vphone HTTP probe failed: {err}"),
                VphoneEndpoint::UnixSocket(_) => format!(
                    "vphone guest is not ready (device.info, udid.get, and device.screen all failed): {err}"
                ),
            })?;
    }

    let resolved_name = meta.name.or_else(|| vm_name.clone());
    let resolved_model = match (meta.model, meta.device_type.as_deref()) {
        (Some(m), _) => Some(m),
        (None, Some(dt)) => Some(dt.to_string()),
        (None, None) => None,
    };

    let id = if let Some(vm) = &vm_name {
        format!("vphone:{vm}")
    } else if let Some(u) = &meta.udid {
        u.clone()
    } else {
        match endpoint {
            VphoneEndpoint::UnixSocket(p) => format!("vphone:{}", p.display()),
            VphoneEndpoint::Http { base_url, .. } => format!("vphone:{base_url}"),
        }
    };

    Ok(VphoneDeviceInfo {
        id,
        vm_name,
        udid: meta.udid,
        name: resolved_name,
        model: resolved_model,
        device_type: meta.device_type,
        ios_version: meta.ios_version,
        endpoint: endpoint.clone(),
    })
}

/// [`InteractBackend`] implementation backed by a local `vphone-cli` 3.x virtual device.
#[derive(Debug, Clone)]
pub struct VphoneBackend {
    device_id: String,
    endpoint: VphoneEndpoint,
    last_screen_size: Option<ScreenSize>,
}

impl VphoneBackend {
    /// Creates a new [`VphoneBackend`] for `device_id` using `endpoint`.
    #[must_use]
    pub fn new(device_id: impl Into<String>, endpoint: VphoneEndpoint) -> Self {
        Self {
            device_id: device_id.into(),
            endpoint,
            last_screen_size: None,
        }
    }

    /// Returns the canonical device identifier for this backend.
    #[must_use]
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Returns the underlying [`VphoneEndpoint`].
    #[must_use]
    pub const fn endpoint(&self) -> &VphoneEndpoint {
        &self.endpoint
    }

    /// Returns the most recently observed logical screen size, if known.
    #[must_use]
    pub const fn last_screen_size(&self) -> Option<ScreenSize> {
        self.last_screen_size
    }

    /// Sends one `vphone` RPC call and returns its unwrapped result payload.
    ///
    /// # Errors
    ///
    /// Returns an error string on transport, timeout, or RPC-level failure.
    pub fn rpc(&self, method: &str, params: &Value) -> Result<Value, String> {
        send_rpc_with_timeout(&self.endpoint, method, params, ACTION_RPC_TIMEOUT)
    }

    /// Performs a long press at `point` for `seconds` via `input.long_press`.
    ///
    /// # Errors
    ///
    /// Returns an error string on invalid duration or RPC failure.
    pub fn long_press(&mut self, point: Point, seconds: f64) -> Result<(), String> {
        let clamped = if seconds.is_finite() && seconds > 0.0 {
            seconds.clamp(0.1, 30.0)
        } else {
            0.8
        };
        self.rpc(
            "input.long_press",
            &json!({
                "x": point.x,
                "y": point.y,
                "seconds": clamped,
            }),
        )?;
        Ok(())
    }

    /// Terminates an app by bundle ID via `apps.terminate`.
    ///
    /// # Errors
    ///
    /// Returns an error string on empty bundle ID or RPC failure.
    pub fn terminate_app(&mut self, bundle_id: &str) -> Result<(), String> {
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return Err("bundle_id must not be empty".to_string());
        }
        self.rpc("apps.terminate", &json!({ "bundle_id": trimmed }))?;
        Ok(())
    }

    /// Lists installed apps (bundle IDs and display names) on the `vphone` guest via `apps.list`.
    ///
    /// # Errors
    ///
    /// Returns an error string on RPC failure or unrecognized `apps.list` payload shape.
    pub fn list_installed_apps(&self) -> Result<Vec<VphoneInstalledApp>, String> {
        let val = self.rpc("apps.list", &json!({}))?;
        parse_vphone_apps_list(&val)
    }

    /// Checks whether `bundle_id` is installed on the `vphone` guest via `apps.list`.
    ///
    /// Tries the `vphoned` 3.6.0 `{"bundle_id": bundle_id}` single-app lookup first and falls
    /// back to an unfiltered `apps.list` (`{}`) when an older 3.5.x `vphoned` rejects the
    /// `bundle_id` parameter.
    ///
    /// # Errors
    ///
    /// Returns an error string on empty bundle ID, RPC failure, or unrecognized response shape.
    pub fn is_app_installed(&self, bundle_id: &str) -> Result<bool, String> {
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return Err("bundle_id must not be empty".to_string());
        }
        match self.rpc("apps.list", &json!({ "bundle_id": trimmed })) {
            Ok(val) => vphone_apps_list_contains(&val, trimmed),
            Err(err) if is_unknown_param_error(&err) => {
                let val = self.rpc("apps.list", &json!({}))?;
                vphone_apps_list_contains(&val, trimmed)
            }
            Err(err) => Err(err),
        }
    }

    /// Uninstalls an app by bundle ID via `apps.uninstall`.
    ///
    /// # Errors
    ///
    /// Returns an error string on empty bundle ID or RPC failure.
    pub fn uninstall_app(&mut self, bundle_id: &str) -> Result<(), String> {
        let trimmed = bundle_id.trim();
        if trimmed.is_empty() {
            return Err("bundle_id must not be empty".to_string());
        }
        self.rpc("apps.uninstall", &json!({ "bundle_id": trimmed }))?;
        Ok(())
    }

    /// Captures a PNG screenshot from the `vphone` guest.
    ///
    /// Tries `rpc screen.screenshot {}` first; when running over a local Unix socket and
    /// `screen.screenshot` is unavailable or returns non-PNG bytes, falls back to the
    /// `{"t":"screenshot","path":<private-0600-temp-png>}` host frame capture command.
    ///
    /// # Errors
    ///
    /// Returns an error string if neither screenshot path yields valid PNG bytes.
    pub fn screenshot(&mut self) -> Result<Vec<u8>, String> {
        let rpc_err = match send_rpc_with_timeout(
            &self.endpoint,
            "screen.screenshot",
            &json!({}),
            SCREENSHOT_RPC_TIMEOUT,
        ) {
            Ok(val) => match extract_screenshot_bytes(&val) {
                Ok(bytes) if is_png_bytes(&bytes) => return Ok(bytes),
                Ok(_) => "screen.screenshot returned non-PNG image bytes".to_string(),
                Err(err) => err,
            },
            Err(err) => err,
        };

        if let VphoneEndpoint::UnixSocket(sock_path) = &self.endpoint {
            return unix_socket_temp_png_screenshot(sock_path).map_err(|fb_err| {
                format!("vphone screenshot failed ({rpc_err}); fallback failed: {fb_err}")
            });
        }

        Err(format!("vphone screenshot failed: {rpc_err}"))
    }

    fn fetch_screen_size(&mut self) -> Option<ScreenSize> {
        if let Ok(val) = send_rpc_with_timeout(
            &self.endpoint,
            "device.screen",
            &json!({}),
            DISCOVERY_RPC_TIMEOUT,
        ) {
            if let Some(size) = parse_screen_size(&val) {
                self.last_screen_size = Some(size);
                return Some(size);
            }
        }
        self.last_screen_size
    }

    fn fetch_foreground_app(&self) -> Option<String> {
        let val = send_rpc_with_timeout(
            &self.endpoint,
            "apps.foreground",
            &json!({}),
            DISCOVERY_RPC_TIMEOUT,
        )
        .ok()?;
        val.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                first_non_empty_str(
                    &val,
                    &[
                        "bundle_id",
                        "bundleId",
                        "app",
                        "identifier",
                        "frontmost_bundle_id",
                        "frontmostBundleId",
                    ],
                )
            })
    }
}

impl InteractBackend for VphoneBackend {
    fn platform(&self) -> Platform {
        Platform::Ios
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        let size = self.fetch_screen_size();
        let app = self.fetch_foreground_app();

        match self.rpc("ui.tree", &json!({ "max_elements": MAX_UI_TREE_ELEMENTS })) {
            Ok(tree_val) => {
                let resolved_size = size.or_else(|| parse_screen_size(&tree_val));
                if let Some(sz) = resolved_size {
                    self.last_screen_size = Some(sz);
                }
                let resolved_app = app
                    .or_else(|| first_non_empty_str(&tree_val, &["bundle_id", "bundleId", "app"]));
                let elements = parse_vphone_ui_tree(&tree_val);
                Ok(RawScreen {
                    size: resolved_size,
                    app: resolved_app,
                    elements,
                    formatted: None,
                })
            }
            Err(err) if is_springboard_refusal(&err) => Ok(RawScreen {
                size,
                app: app.or_else(|| Some("com.apple.springboard".to_string())),
                elements: Vec::new(),
                formatted: None,
            }),
            Err(err) => Err(err),
        }
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.rpc("input.tap", &json!({ "x": point.x, "y": point.y }))?;
        Ok(())
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_text(text).map_err(|e| e.to_string())?;
        if clear {
            self.rpc(
                "input.key",
                &json!({ "name": "a", "modifiers": ["command"] }),
            )?;
            self.rpc("input.key", &json!({ "name": "delete" }))?;
        }
        self.rpc("input.type", &json!({ "text": text }))?;
        Ok(())
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Err("set_value is not supported by the vphone driver".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        let seconds = (f64::from(duration_ms.max(1)) / 1000.0).clamp(0.05, 60.0);
        self.rpc(
            "input.swipe",
            &json!({
                "from": [start.x, start.y],
                "to": [end.x, end.y],
                "seconds": seconds,
            }),
        )?;
        Ok(())
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        if key_code.is_some() {
            return Err("numeric keyCode is not supported on iOS".to_string());
        }
        let name = key.ok_or_else(|| "key requires a key name on iOS".to_string())?;
        match map_vphone_press_action(name)? {
            VphonePressAction::Button(btn) => {
                self.rpc("input.button", &json!({ "name": btn }))?;
            }
            VphonePressAction::Key(k) => {
                self.rpc("input.key", &json!({ "name": k }))?;
            }
            VphonePressAction::Hid { page, usage } => {
                self.rpc("input.hid", &json!({ "page": page, "usage": usage }))?;
            }
        }
        Ok(())
    }

    fn back(&mut self) -> Result<(), String> {
        Err(
            "iOS has no hardware back button; tap an in-app Back button by ref or swipe right from the left edge"
                .to_string(),
        )
    }

    fn home(&mut self) -> Result<(), String> {
        self.rpc("input.button", &json!({ "name": "home" }))?;
        Ok(())
    }

    fn recent(&mut self) -> Result<(), String> {
        Err(
            "app switcher key is not supported on iOS; use `phone press home` or `phone open <app>`"
                .to_string(),
        )
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        if activity.is_some() {
            return Err("activity is not supported on iOS".to_string());
        }
        let resolved = resolve_ios_app_target(app);
        if is_url_target(&resolved) {
            validate_open_url(&resolved).map_err(|e| e.to_string())?;
            self.rpc("apps.open_url", &json!({ "url": resolved }))?;
        } else {
            self.rpc("apps.launch", &json!({ "bundle_id": resolved }))?;
        }
        Ok(())
    }
}

/// Mapped `vphone` press action distinguishing hardware buttons (`input.button`),
/// keyboard keys (`input.key`), and raw USB HID usages (`input.hid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VphonePressAction {
    /// Hardware button dispatched via `input.button`.
    Button(&'static str),
    /// Keyboard key dispatched via `input.key`.
    Key(&'static str),
    /// USB HID usage dispatched via `input.hid` (`{ page, usage }`).
    Hid {
        /// USB HID usage page (for example `0x0C` Consumer or `0x01` Generic Desktop).
        page: u16,
        /// USB HID usage ID within `page`.
        usage: u16,
    },
}

fn map_vphone_remote_or_watch_action(lower: &str) -> Option<VphonePressAction> {
    match lower {
        "menu" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0040,
        }),
        "play_pause" | "play-pause" | "playpause" | "media_play_pause" | "media-play-pause" => {
            Some(VphonePressAction::Hid {
                page: 0x0C,
                usage: 0x00CD,
            })
        }
        "media_play" | "media-play" | "play" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B0,
        }),
        "media_pause" | "media-pause" | "pause" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B1,
        }),
        "media_next" | "media-next" | "next" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B5,
        }),
        "media_prev" | "media-prev" | "media_previous" | "media-previous" | "prev" | "previous" => {
            Some(VphonePressAction::Hid {
                page: 0x0C,
                usage: 0x00B6,
            })
        }
        "rewind" | "media_rewind" | "media-rewind" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B4,
        }),
        "fast_forward" | "fast-forward" | "fastforward" | "ff" | "media_fast_forward"
        | "media-fast-forward" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B3,
        }),
        "channel_up" | "channel-up" | "ch_up" | "ch-up" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x009C,
        }),
        "channel_down" | "channel-down" | "ch_down" | "ch-down" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x009D,
        }),
        "mute" | "volume_mute" | "volume-mute" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00E2,
        }),
        "captions" | "cc" | "subtitles" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0061,
        }),
        "guide" | "tv_guide" | "tv-guide" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x008D,
        }),
        "info" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0209,
        }),
        "stem_primary" | "stem-primary" | "crown" | "watch_button" | "watch-button" => {
            Some(VphonePressAction::Button("home"))
        }
        "stem_1" | "stem-1" => Some(VphonePressAction::Button("side")),
        "stem_2" | "stem-2" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0095,
        }),
        "stem_3" | "stem-3" => Some(VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0096,
        }),
        "sleep" => Some(VphonePressAction::Hid {
            page: 0x01,
            usage: 0x0082,
        }),
        "wakeup" | "wake_up" | "wake-up" | "wake" => Some(VphonePressAction::Hid {
            page: 0x01,
            usage: 0x0083,
        }),
        _ => None,
    }
}

/// Maps a CLI press key name into a `vphone` `input.button`, `input.key`, or `input.hid` action.
///
/// # Errors
///
/// Returns an error string for unsupported keys.
pub fn map_vphone_press_action(key: &str) -> Result<VphonePressAction, String> {
    let lower = key.trim().to_ascii_lowercase();
    if let Some(action) = map_vphone_remote_or_watch_action(&lower) {
        return Ok(action);
    }
    match lower.as_str() {
        "home" => Ok(VphonePressAction::Button("home")),
        "power" | "lock" => Ok(VphonePressAction::Button("power")),
        "volume-up" | "volume_up" | "vol-up" | "volup" => {
            Ok(VphonePressAction::Button("volume_up"))
        }
        "volume-down" | "volume_down" | "vol-down" | "voldown" => {
            Ok(VphonePressAction::Button("volume_down"))
        }
        "enter" | "return" | "search" | "dpad_center" | "dpad-center" | "dpadcenter"
        | "select" | "ok" => Ok(VphonePressAction::Key("return")),
        "backspace" | "delete" | "del" => Ok(VphonePressAction::Key("delete")),
        "escape" | "esc" => Ok(VphonePressAction::Key("escape")),
        "tab" => Ok(VphonePressAction::Key("tab")),
        "space" => Ok(VphonePressAction::Key("space")),
        "up" | "arrow-up" | "arrow_up" | "arrowup" | "dpad_up" | "dpad-up" => {
            Ok(VphonePressAction::Key("up"))
        }
        "down" | "arrow-down" | "arrow_down" | "arrowdown" | "dpad_down" | "dpad-down" => {
            Ok(VphonePressAction::Key("down"))
        }
        "left" | "arrow-left" | "arrow_left" | "arrowleft" | "dpad_left" | "dpad-left" => {
            Ok(VphonePressAction::Key("left"))
        }
        "right" | "arrow-right" | "arrow_right" | "arrowright" | "dpad_right" | "dpad-right" => {
            Ok(VphonePressAction::Key("right"))
        }
        "back" => Err(
            "iOS has no hardware back button; tap an in-app Back button by ref or swipe right from the left edge"
                .to_string(),
        ),
        "recent" | "recents" | "app_switcher" | "app-switcher" => Err(
            "app switcher key is not supported on iOS; use `phone press home` or `phone open <app>`"
                .to_string(),
        ),
        other => Err(format!("unsupported iOS key \"{other}\"")),
    }
}

/// Returns `true` when an `ui.tree` RPC error indicates a `SpringBoard` / Home Screen refusal
/// rather than a transport failure.
#[must_use]
pub fn is_springboard_refusal(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("frontmost app could not be verified")
        || lower.contains("springboard")
        || lower.contains("home screen")
        || lower.contains("no frontmost app")
}

/// Returns `true` when a `vphoned` error rejects an unrecognized RPC parameter (such as `bundle_id`
/// on `apps.list` in `vphoned` 3.5.x before 3.6.0).
fn is_unknown_param_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("unknown param")
        || lower.contains("unknown parameter")
        || lower.contains("unexpected param")
        || (lower.contains("invalid_param") && lower.contains("bundle_id"))
}

/// Parses a `vphone` `ui.tree` response payload into flat [`InteractElement`] records ready for
/// `InteractEngine` generational `{ seq, ref: "e0".."eN" }` stamping.
#[must_use]
pub fn parse_vphone_ui_tree(payload: &Value) -> Vec<InteractElement> {
    let mut out = Vec::new();
    let list_opt = payload
        .as_array()
        .or_else(|| payload.get("elements").and_then(Value::as_array))
        .or_else(|| payload.get("nodes").and_then(Value::as_array))
        .or_else(|| payload.get("tree").and_then(Value::as_array));

    if let Some(items) = list_opt {
        for item in items {
            collect_vphone_elements(item, &mut out);
        }
    } else if payload.is_object()
        && (payload.get("frame").is_some()
            || payload.get("bounds").is_some()
            || payload.get("children").is_some())
    {
        collect_vphone_elements(payload, &mut out);
    }
    out
}

fn collect_vphone_elements(node: &Value, out: &mut Vec<InteractElement>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    if obj.get("visible").and_then(Value::as_bool) == Some(false) {
        return;
    }

    if let Some(frame) = extract_element_frame(obj) {
        let traits = extract_traits(obj);
        let clickable = obj
            .get("clickable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_role = obj
            .get("role")
            .or_else(|| obj.get("type"))
            .or_else(|| obj.get("class"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let class = normalize_vphone_role(raw_role, &traits, clickable);

        let label = non_empty_string(obj.get("label"))
            .or_else(|| non_empty_string(obj.get("title")))
            .or_else(|| non_empty_string(obj.get("text")));
        let desc = non_empty_string(obj.get("desc"))
            .or_else(|| non_empty_string(obj.get("description")))
            .or_else(|| non_empty_string(obj.get("hint")));
        let id = non_empty_string(obj.get("identifier"))
            .or_else(|| non_empty_string(obj.get("id")))
            .or_else(|| non_empty_string(obj.get("res")));
        let value = value_to_non_empty_string(obj.get("value"));

        let disabled = match obj.get("enabled").and_then(Value::as_bool) {
            Some(false) => Some(true),
            _ if traits
                .iter()
                .any(|t| t == "not_enabled" || t == "disabled" || t == "notenabled") =>
            {
                Some(true)
            }
            _ => None,
        };
        let selected = match obj.get("selected").and_then(Value::as_bool) {
            Some(true) => Some(true),
            _ if traits.iter().any(|t| t == "selected") => Some(true),
            _ => None,
        };
        let focused = extract_vphone_focused(obj, &traits);
        let checked = obj.get("checked").and_then(Value::as_bool).or_else(|| {
            let lower_class = class.to_ascii_lowercase();
            if lower_class.contains("switch") || lower_class.contains("checkbox") {
                match value.as_deref().map(str::trim) {
                    Some("1" | "on" | "ON" | "true") => Some(true),
                    Some("0" | "off" | "OFF" | "false") => Some(false),
                    _ => None,
                }
            } else {
                None
            }
        });

        let range = parse_node_range(obj);

        let keep = frame[2] > 0
            && frame[3] > 0
            && (label.is_some()
                || desc.is_some()
                || id.is_some()
                || value.is_some()
                || clickable
                || !raw_role.is_empty());
        if keep {
            out.push(InteractElement {
                r#ref: None,
                frame,
                text: label,
                desc,
                id,
                class,
                value,
                range,
                checked,
                selected,
                disabled,
                focused,
                clickable,
            });
        }
    }

    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for child in children {
            collect_vphone_elements(child, out);
        }
    }
}

fn extract_vphone_focused(obj: &serde_json::Map<String, Value>, traits: &[String]) -> Option<bool> {
    if obj
        .get("focused")
        .or_else(|| obj.get("hasFocus"))
        .or_else(|| obj.get("has_focus"))
        .or_else(|| obj.get("keyboardFocused"))
        .or_else(|| obj.get("keyboard_focused"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(true);
    }
    traits
        .iter()
        .any(|t| {
            matches!(
                t.as_str(),
                "focused" | "keyboard_focused" | "keyboardfocused"
            )
        })
        .then_some(true)
}

fn extract_element_frame(obj: &serde_json::Map<String, Value>) -> Option<Frame> {
    if let Some(frame_val) = obj.get("frame") {
        if let Some(f) = parse_frame_xywh(frame_val) {
            return Some(f);
        }
    }
    if let Some(bounds_val) = obj.get("bounds") {
        if let Some(f) = parse_frame_xywh(bounds_val) {
            return Some(f);
        }
    }
    let x = value_to_i32(obj.get("x")?)?;
    let y = value_to_i32(obj.get("y")?)?;
    let w = value_to_i32(obj.get("width")?)?;
    let h = value_to_i32(obj.get("height")?)?;
    Some([x, y, w, h])
}

fn parse_frame_xywh(val: &Value) -> Option<Frame> {
    if let Some(arr) = val.as_array() {
        if arr.len() == 4 {
            let a = value_to_i32(&arr[0])?;
            let b = value_to_i32(&arr[1])?;
            let c = value_to_i32(&arr[2])?;
            let d = value_to_i32(&arr[3])?;
            return Some([a, b, c, d]);
        }
    }
    let obj = val.as_object()?;
    let x = value_to_i32(obj.get("x")?)?;
    let y = value_to_i32(obj.get("y")?)?;
    let w = value_to_i32(obj.get("width").or_else(|| obj.get("w"))?)?;
    let h = value_to_i32(obj.get("height").or_else(|| obj.get("h"))?)?;
    Some([x, y, w, h])
}

fn extract_traits(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    match obj.get("traits") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split([',', '|', ' '])
            .map(|tok| tok.trim().to_ascii_lowercase())
            .filter(|tok| !tok.is_empty())
            .collect(),
        Some(Value::Number(num)) => {
            let mut out = Vec::new();
            if let Some(bits) = num.as_u64() {
                if (bits & 0x1) != 0 {
                    out.push("button".to_string());
                }
                if (bits & 0x2) != 0 {
                    out.push("link".to_string());
                }
                if (bits & 0x10) != 0 {
                    out.push("selected".to_string());
                }
                if (bits & 0x100) != 0 {
                    out.push("not_enabled".to_string());
                }
                if (bits & 0x1000) != 0 {
                    out.push("adjustable".to_string());
                }
                if (bits & 0x20_0000) != 0 {
                    out.push("focused".to_string());
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn normalize_vphone_role(raw_role: &str, traits: &[String], clickable: bool) -> String {
    let trimmed = raw_role.trim();
    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "button" | "axbutton" | "uibutton" => Some("XCUIElementTypeButton"),
        "text_field" | "textfield" | "axtextfield" | "uitextfield" | "text_input" | "textinput" => {
            Some("XCUIElementTypeTextField")
        }
        "secure_text_field" | "securetextfield" | "password" => {
            Some("XCUIElementTypeSecureTextField")
        }
        "search_field" | "searchfield" | "search_bar" | "searchbar" => {
            Some("XCUIElementTypeSearchField")
        }
        "text_view" | "textview" | "uitextview" => Some("XCUIElementTypeTextView"),
        "static_text" | "statictext" | "text" | "label" | "axstatictext" => {
            Some("XCUIElementTypeStaticText")
        }
        "switch" | "toggle" | "axswitch" => Some("XCUIElementTypeSwitch"),
        "checkbox" | "check_box" | "axcheckbox" => Some("XCUIElementTypeCheckBox"),
        "slider" | "axslider" => Some("XCUIElementTypeSlider"),
        "picker" | "picker_wheel" | "pickerwheel" => Some("XCUIElementTypePickerWheel"),
        "link" | "axlink" => Some("XCUIElementTypeLink"),
        "tab" | "tab_item" | "axtab" => Some("XCUIElementTypeTab"),
        "cell" | "table_cell" | "axcell" => Some("XCUIElementTypeCell"),
        "image" | "aximage" | "icon" => Some("XCUIElementTypeImage"),
        _ => None,
    };
    if let Some(mapped) = canonical {
        return mapped.to_string();
    }

    let is_generic = trimmed.is_empty()
        || matches!(
            lower.as_str(),
            "other" | "view" | "group" | "container" | "element" | "xcuielementtypeother"
        );
    if is_generic {
        if traits
            .iter()
            .any(|t| t == "search_field" || t == "searchfield")
        {
            return "XCUIElementTypeSearchField".to_string();
        }
        if traits.iter().any(|t| t == "link") {
            return "XCUIElementTypeLink".to_string();
        }
        if traits.iter().any(|t| t == "adjustable") {
            return "XCUIElementTypeSlider".to_string();
        }
        if clickable || traits.iter().any(|t| t == "button") {
            return "XCUIElementTypeButton".to_string();
        }
    }

    if trimmed.is_empty() {
        "XCUIElementTypeOther".to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_node_range(obj: &serde_json::Map<String, Value>) -> Option<NodeRange> {
    let range_obj = obj.get("range").and_then(Value::as_object).unwrap_or(obj);
    let min = range_obj.get("min").and_then(Value::as_f64)?;
    let max = range_obj.get("max").and_then(Value::as_f64)?;
    if !(min.is_finite() && max.is_finite() && max > min) {
        return None;
    }
    let current = range_obj
        .get("current")
        .or_else(|| range_obj.get("value"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(min);
    Some(NodeRange { current, min, max })
}

fn parse_screen_size(val: &Value) -> Option<ScreenSize> {
    let target = val
        .get("screen")
        .or_else(|| val.get("bounds"))
        .or_else(|| val.get("size"))
        .unwrap_or(val);
    let w = value_to_i32(
        target
            .get("points_width")
            .or_else(|| target.get("logical_width"))
            .or_else(|| target.get("width"))?,
    )?;
    let h = value_to_i32(
        target
            .get("points_height")
            .or_else(|| target.get("logical_height"))
            .or_else(|| target.get("height"))?,
    )?;
    if w > 0 && h > 0 {
        Some(ScreenSize {
            width: u32::try_from(w).ok()?,
            height: u32::try_from(h).ok()?,
        })
    } else {
        None
    }
}

fn value_to_i32(val: &Value) -> Option<i32> {
    if let Some(i) = val.as_i64() {
        return i32::try_from(i).ok();
    }
    if let Some(u) = val.as_u64() {
        return i32::try_from(u).ok();
    }
    let f = val.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    let rounded = f.round();
    if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(rounded as i32)
}

fn non_empty_string(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn value_to_non_empty_string(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn first_non_empty_str(val: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(found) = non_empty_string(val.get(*key)) {
            return Some(found);
        }
    }
    None
}

fn is_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_MAGIC.len() && bytes[..PNG_MAGIC.len()] == PNG_MAGIC
}

fn extract_screenshot_bytes(val: &Value) -> Result<Vec<u8>, String> {
    let b64 = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["png", "image", "data", "base64", "bytes"]
                .iter()
                .find_map(|k| val.get(*k).and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
        });
    if let Some(raw_b64) = b64 {
        let stripped = raw_b64
            .split_once(";base64,")
            .map_or(raw_b64, |(_, tail)| tail);
        return decode_base64(stripped);
    }

    if let Some(arr) = val
        .as_array()
        .or_else(|| val.get("bytes").and_then(Value::as_array))
        .or_else(|| val.get("data").and_then(Value::as_array))
    {
        let mut bytes = Vec::with_capacity(arr.len());
        for item in arr {
            let n = item
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| "invalid byte array in screenshot response".to_string())?;
            bytes.push(n);
        }
        if !bytes.is_empty() {
            return Ok(bytes);
        }
    }

    Err("screen.screenshot response did not contain image bytes".to_string())
}

fn send_rpc_with_timeout(
    endpoint: &VphoneEndpoint,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    match endpoint {
        VphoneEndpoint::UnixSocket(path) => {
            let req = json!({
                "t": "rpc",
                "method": method,
                "params": params,
            });
            let resp = unix_json_line_request_bounded(path, &req, timeout)?;
            unwrap_rpc_envelope(resp)
        }
        VphoneEndpoint::Http { base_url, token } => {
            let req = json!({
                "method": method,
                "params": params,
            });
            let resp = http_rpc_request(base_url, token.as_deref(), &req, timeout)?;
            unwrap_rpc_envelope(resp)
        }
    }
}

fn ensure_ok_envelope(resp: &Value) -> Result<(), String> {
    if resp.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(extract_error_message(resp));
    }
    if resp.get("ok").and_then(Value::as_bool) != Some(true) && resp.get("error").is_some() {
        return Err(extract_error_message(resp));
    }
    Ok(())
}

fn unwrap_rpc_envelope(resp: Value) -> Result<Value, String> {
    ensure_ok_envelope(&resp)?;
    if let Some(result) = resp.get("result") {
        return Ok(result.clone());
    }
    if let Some(data) = resp.get("data") {
        return Ok(data.clone());
    }
    Ok(resp)
}

fn extract_error_message(resp: &Value) -> String {
    match resp.get("error") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        Some(Value::Object(obj)) => {
            let msg = obj
                .get("message")
                .or_else(|| obj.get("error"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let code = obj
                .get("code")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (code, msg) {
                (Some(c), Some(m)) => format!("{c}: {m}"),
                (None, Some(m)) => m.to_string(),
                (Some(c), None) => c.to_string(),
                (None, None) => "vphone RPC returned an error".to_string(),
            }
        }
        _ => resp
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("vphone RPC returned ok=false")
            .to_string(),
    }
}

fn http_rpc_request(
    base_url: &str,
    token: Option<&str>,
    body: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let url = format!("{base_url}/v1/rpc");
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");
    if let Some(tok) = token {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let encoded = serde_json::to_string(body).map_err(|e| format!("failed to encode RPC: {e}"))?;
    let mut resp = req
        .send(encoded.as_str())
        .map_err(|e| format!("vphone HTTP request to {url} failed: {e}"))?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!(
            "vphone HTTP {status}: redirects are disabled for loopback vphone RPC endpoints"
        ));
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("failed to read vphone HTTP response: {e}"))?;
    let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": format!("HTTP {status}: {}", text.trim())
        })
    });
    if !(200..300).contains(&status) {
        let msg = extract_error_message(&parsed);
        return Err(format!("vphone HTTP {status}: {msg}"));
    }
    Ok(parsed)
}

#[cfg(not(unix))]
fn unix_json_line_request_bounded(
    _path: &Path,
    _payload: &Value,
    _timeout: Duration,
) -> Result<Value, String> {
    Err("Unix domain sockets are not supported on this OS".to_string())
}

#[cfg(unix)]
fn unix_json_line_request_bounded(
    path: &Path,
    payload: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let path_owned = path.to_path_buf();
    let line =
        serde_json::to_string(payload).map_err(|e| format!("failed to serialize request: {e}"))?;
    let thread_line = line.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawn_res = thread::Builder::new()
        .name("phone-vphone-ipc".to_string())
        .spawn(move || {
            let res = unix_json_line_request_sync(&path_owned, &thread_line, timeout);
            let _ = tx.send(res);
        });
    if let Err(err) = spawn_res {
        return unix_json_line_request_sync(path, &line, timeout)
            .map_err(|e| format!("{e} (thread spawn fallback after {err})"));
    }
    let wait_budget = timeout + Duration::from_millis(150);
    match rx.recv_timeout(wait_budget) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "timed out waiting for vphone socket {}",
            path.display()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(format!(
            "vphone socket probe thread exited for {}",
            path.display()
        )),
    }
}

#[cfg(unix)]
fn unix_json_line_request_sync(
    path: &Path,
    serialized_line: &str,
    timeout: Duration,
) -> Result<Value, String> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path)
        .map_err(|e| format!("failed to connect to vphone socket {}: {e}", path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    stream
        .write_all(serialized_line.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed to write to vphone socket {}: {e}", path.display()))?;

    let mut reader = BufReader::new(stream).take(MAX_JSON_LINE_BYTES as u64 + 1);
    let mut response_line = String::new();
    let n = reader
        .read_line(&mut response_line)
        .map_err(|e| format!("failed to read from vphone socket {}: {e}", path.display()))?;
    if n == 0 {
        return Err(format!(
            "vphone socket {} closed without responding",
            path.display()
        ));
    }
    if response_line.len() > MAX_JSON_LINE_BYTES {
        return Err("vphone socket response exceeded 32 MiB safety limit".to_string());
    }

    serde_json::from_str(response_line.trim())
        .map_err(|e| format!("invalid JSON response from vphone socket: {e}"))
}

#[cfg(not(unix))]
fn unix_socket_temp_png_screenshot(_sock_path: &Path) -> Result<Vec<u8>, String> {
    Err("Unix socket screenshot fallback is not supported on this OS".to_string())
}

#[cfg(unix)]
fn unix_socket_temp_png_screenshot(sock_path: &Path) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let temp_dir = std::env::temp_dir();
    let mut temp_path: Option<PathBuf> = None;
    for _ in 0..16 {
        let seq = TEMP_SHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let rand_hex = random_hex_suffix();
        let candidate = temp_dir.join(format!(
            "phone-vphone-shot-{}-{seq}-{rand_hex}.png",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(_file) => {
                temp_path = Some(candidate);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "failed to create temporary screenshot file {}: {err}",
                    candidate.display()
                ));
            }
        }
    }
    let path =
        temp_path.ok_or_else(|| "failed to allocate temporary screenshot path".to_string())?;
    let _cleanup = TempFileCleanup(path.clone());

    let path_str = path
        .to_str()
        .ok_or_else(|| "temporary screenshot path is not valid UTF-8".to_string())?;
    let resp = unix_json_line_request_bounded(
        sock_path,
        &json!({ "t": "screenshot", "path": path_str }),
        SCREENSHOT_RPC_TIMEOUT,
    )?;
    ensure_ok_envelope(&resp)?;

    let bytes = fs::read(&path)
        .map_err(|e| format!("failed to read fallback screenshot {}: {e}", path.display()))?;
    if !is_png_bytes(&bytes) {
        return Err("vphone screenshot fallback did not produce a valid PNG file".to_string());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn random_hex_suffix() -> String {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            let mut out = String::with_capacity(16);
            for b in buf {
                use std::fmt::Write as _;
                let _ = write!(out, "{b:02x}");
            }
            return out;
        }
    }
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos())
    )
}

#[cfg(unix)]
struct TempFileCleanup(PathBuf);

#[cfg(unix)]
impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Installed app metadata parsed from a `vphone` `apps.list` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VphoneInstalledApp {
    /// Bundle identifier (for example `com.anthropic.claude`).
    pub bundle_id: String,
    /// Display or bundle names reported for the app, if present.
    pub display_names: Vec<String>,
    /// Whether the `apps.list` entry supplied non-empty display-name metadata.
    pub display_names_known: bool,
}

/// Parses a `vphone` `apps.list` JSON payload into installed app records.
///
/// Fails closed when the payload is neither a JSON array nor an object containing an
/// `apps`, `bundles`, `applications`, or `data` array, or when an entry lacks a valid
/// bundle identifier.
///
/// # Errors
///
/// Returns an error string when the payload shape is unrecognized.
pub fn parse_vphone_apps_list(payload: &Value) -> Result<Vec<VphoneInstalledApp>, String> {
    let items = payload
        .as_array()
        .or_else(|| payload.get("apps").and_then(Value::as_array))
        .or_else(|| payload.get("bundles").and_then(Value::as_array))
        .or_else(|| payload.get("applications").and_then(Value::as_array))
        .or_else(|| payload.get("data").and_then(Value::as_array))
        .ok_or_else(|| {
            "unrecognized vphone apps.list response shape: expected array or object with apps/bundles array".to_string()
        })?;

    let mut apps = Vec::with_capacity(items.len());
    for entry in items {
        if let Some(s) = entry.as_str() {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("vphone apps.list entry has an empty bundle identifier".to_string());
            }
            apps.push(VphoneInstalledApp {
                bundle_id: trimmed.to_string(),
                display_names: Vec::new(),
                display_names_known: false,
            });
            continue;
        }
        let Some(obj) = entry.as_object() else {
            return Err("unrecognized vphone apps.list entry shape".to_string());
        };
        let bundle_id = obj
            .get("bundle_id")
            .or_else(|| obj.get("bundleId"))
            .or_else(|| obj.get("bundleIdentifier"))
            .or_else(|| obj.get("identifier"))
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "vphone apps.list entry is missing a valid bundle identifier".to_string()
            })?;
        let mut display_names = Vec::new();
        for key in [
            "name",
            "display_name",
            "displayName",
            "CFBundleDisplayName",
            "CFBundleName",
            "label",
            "title",
        ] {
            if let Some(name) = obj.get(key).and_then(Value::as_str) {
                let trimmed = name.trim();
                if !trimmed.is_empty() && !display_names.iter().any(|n| n == trimmed) {
                    display_names.push(trimmed.to_string());
                }
            }
        }
        let display_names_known = !display_names.is_empty();
        apps.push(VphoneInstalledApp {
            bundle_id: bundle_id.to_string(),
            display_names,
            display_names_known,
        });
    }
    Ok(apps)
}

/// Returns `Ok(true)` when a `vphone` `apps.list` JSON payload contains exact `bundle_id`.
///
/// # Errors
///
/// Returns an error string on empty `bundle_id` or unrecognized `apps.list` JSON shape.
pub fn vphone_apps_list_contains(payload: &Value, bundle_id: &str) -> Result<bool, String> {
    let target = bundle_id.trim();
    if target.is_empty() {
        return Err("bundle_id must not be empty".to_string());
    }
    let apps = parse_vphone_apps_list(payload)?;
    Ok(apps.iter().any(|app| app.bundle_id == target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    struct EnvRestore {
        entries: Vec<(&'static str, Option<String>)>,
    }

    impl EnvRestore {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let mut entries = Vec::with_capacity(vars.len());
            for (key, val) in vars {
                entries.push((*key, std::env::var(key).ok()));
                std::env::set_var(key, val);
            }
            Self { entries }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, prev) in self.entries.drain(..).rev() {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn http_rpc_request_ignores_ambient_proxy_env() {
        let _guard = crate::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env = EnvRestore::set(&[
            ("HTTP_PROXY", "http://127.0.0.1:1"),
            ("http_proxy", "http://127.0.0.1:1"),
            ("ALL_PROXY", "http://127.0.0.1:1"),
            ("all_proxy", "http://127.0.0.1:1"),
        ]);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept loopback");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).expect("read request");
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"ok":true,"data":{"pong":true}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).expect("write response");
            req
        });

        let base_url = format!("http://{addr}");
        let resp = http_rpc_request(
            &base_url,
            Some("secret-loopback-token"),
            &json!({ "t": "ping" }),
            Duration::from_secs(2),
        )
        .expect("loopback request should bypass ambient proxy");

        assert_eq!(resp["ok"], Value::Bool(true));
        let raw_req = server.join().expect("join loopback server");
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer secret-loopback-token"),
            "loopback server should receive bearer token directly: {raw_req}"
        );
    }

    #[test]
    fn vphone_apps_list_contains_checks_exact_bundle_id() {
        assert_eq!(
            vphone_apps_list_contains(
                &json!(["com.apple.Preferences", "com.anthropic.claude"]),
                "com.anthropic.claude"
            ),
            Ok(true)
        );
        assert_eq!(
            vphone_apps_list_contains(
                &json!({ "apps": [{ "bundle_id": "com.anthropic.claude", "name": "Claude" }] }),
                "com.anthropic.claude"
            ),
            Ok(true)
        );
        assert_eq!(
            vphone_apps_list_contains(
                &json!({ "bundles": [{ "bundle_id": "com.anthropic.claude", "name": "Claude" }] }),
                "com.anthropic.claude"
            ),
            Ok(true)
        );
        assert_eq!(
            vphone_apps_list_contains(
                &json!({ "data": [{ "bundleIdentifier": "com.anthropic.claude" }] }),
                "com.anthropic.claude"
            ),
            Ok(true)
        );
        assert_eq!(
            vphone_apps_list_contains(
                &json!({ "apps": [{ "bundle_id": "com.anthropic.claude.beta" }] }),
                "com.anthropic.claude"
            ),
            Ok(false)
        );
        assert_eq!(
            vphone_apps_list_contains(&json!([]), "com.anthropic.claude"),
            Ok(false)
        );
    }

    #[test]
    fn parse_vphone_apps_list_tracks_display_name_metadata() {
        let id_only =
            parse_vphone_apps_list(&json!(["com.apple.Preferences", "com.anthropic.claude"]))
                .expect("parse string array");
        assert_eq!(id_only.len(), 2);
        assert!(id_only.iter().all(|app| !app.display_names_known));
        assert!(id_only.iter().all(|app| app.display_names.is_empty()));

        let mixed = parse_vphone_apps_list(&json!({
            "apps": [
                { "bundle_id": "com.anthropic.claude", "name": "Claude" },
                { "bundle_id": "com.apple.mobilesafari", "CFBundleDisplayName": "Safari" },
                { "bundle_id": "com.example.nameless" },
                { "bundle_id": "com.example.blank", "name": "   " }
            ]
        }))
        .expect("parse mixed objects");
        assert_eq!(mixed.len(), 4);
        assert!(mixed[0].display_names_known);
        assert_eq!(mixed[0].display_names, vec!["Claude"]);
        assert!(mixed[1].display_names_known);
        assert_eq!(mixed[1].display_names, vec!["Safari"]);
        assert!(!mixed[2].display_names_known);
        assert!(mixed[2].display_names.is_empty());
        assert!(!mixed[3].display_names_known);
        assert!(mixed[3].display_names.is_empty());
    }

    #[test]
    fn vphone_apps_list_unrecognized_shape_fails_closed() {
        for bad in [
            json!({}),
            json!({ "ok": true }),
            json!({ "apps": "not-an-array" }),
            json!({ "bundles": 123 }),
            json!("com.anthropic.claude"),
            json!(null),
            json!(42),
            json!([{ "name": "Claude" }]),
            json!([123]),
        ] {
            let err = vphone_apps_list_contains(&bad, "com.anthropic.claude")
                .expect_err("unrecognized shape must return Err, not Ok(false)");
            assert!(
                !err.is_empty(),
                "error message must explain unrecognized apps.list shape for {bad}"
            );
        }
    }

    fn spawn_mock_rpc_http_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let mut seen = Vec::with_capacity(responses.len());
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept loopback");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = stream.read(&mut chunk).expect("read HTTP request");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len().saturating_sub(end) >= content_len {
                            break;
                        }
                    }
                }
                let start = header_end.expect("HTTP header separator");
                let body_end = (start + content_len).min(raw.len());
                let json_part = std::str::from_utf8(&raw[start..body_end])
                    .expect("UTF-8 RPC body")
                    .trim();
                let parsed: Value = serde_json::from_str(json_part).expect("parse RPC body");
                seen.push(parsed);
                let reason = if status == 200 {
                    "OK"
                } else if status == 400 {
                    "Bad Request"
                } else {
                    "Service Unavailable"
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).expect("write response");
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn is_app_installed_uses_360_bundle_id_filter_when_supported() {
        let (base_url, server) = spawn_mock_rpc_http_server(vec![
            (
                200,
                r#"{"ok":true,"result":{"apps":[{"bundle_id":"com.anthropic.claude","name":"Claude"}]}}"#,
            ),
            (200, r#"{"ok":true,"result":{"apps":[]}}"#),
        ]);
        let backend = VphoneBackend::new(
            "vphone:test360",
            VphoneEndpoint::Http {
                base_url,
                token: None,
            },
        );
        assert_eq!(backend.is_app_installed("com.anthropic.claude"), Ok(true));
        assert_eq!(backend.is_app_installed("com.example.missing"), Ok(false));

        let seen = server.join().expect("join mock server");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["method"], "apps.list");
        assert_eq!(
            seen[0]["params"],
            json!({ "bundle_id": "com.anthropic.claude" })
        );
        assert_eq!(seen[1]["method"], "apps.list");
        assert_eq!(
            seen[1]["params"],
            json!({ "bundle_id": "com.example.missing" })
        );
    }

    #[test]
    fn is_app_installed_falls_back_to_unfiltered_apps_list_on_35x_unknown_param() {
        let (base_url, server) = spawn_mock_rpc_http_server(vec![
            (
                400,
                r#"{"ok":false,"error":{"code":"invalid_param","message":"Unknown param: bundle_id","hint":"Valid params: filter, limit, cursor"}}"#,
            ),
            (
                200,
                r#"{"ok":true,"result":{"apps":[{"bundle_id":"com.apple.Preferences"},{"bundle_id":"com.anthropic.claude","name":"Claude"}]}}"#,
            ),
            (
                400,
                r#"{"ok":false,"error":{"code":"invalid_param","message":"Unknown param: bundle_id"}}"#,
            ),
            (
                200,
                r#"{"ok":true,"result":{"apps":[{"bundle_id":"com.apple.Preferences"}]}}"#,
            ),
            (
                503,
                r#"{"ok":false,"error":{"code":"unavailable","message":"guest not connected"}}"#,
            ),
        ]);
        let backend = VphoneBackend::new(
            "vphone:test351",
            VphoneEndpoint::Http {
                base_url,
                token: None,
            },
        );
        assert_eq!(backend.is_app_installed("com.anthropic.claude"), Ok(true));
        assert_eq!(backend.is_app_installed("com.example.missing"), Ok(false));
        let err = backend
            .is_app_installed("com.anthropic.claude")
            .expect_err("non-param errors must propagate without fallback");
        assert!(
            err.contains("guest not connected"),
            "unexpected error: {err}"
        );

        let seen = server.join().expect("join mock server");
        assert_eq!(seen.len(), 5);
        assert_eq!(
            seen[0]["params"],
            json!({ "bundle_id": "com.anthropic.claude" })
        );
        assert_eq!(seen[1]["params"], json!({}));
        assert_eq!(
            seen[2]["params"],
            json!({ "bundle_id": "com.example.missing" })
        );
        assert_eq!(seen[3]["params"], json!({}));
        assert_eq!(
            seen[4]["params"],
            json!({ "bundle_id": "com.anthropic.claude" })
        );
    }
}
