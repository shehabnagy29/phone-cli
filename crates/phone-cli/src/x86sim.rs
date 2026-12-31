//! Out-of-process `x86sim` Linux Apple Simulator discovery and control driver.
//!
//! `x86sim` is an optional user-installed external tool that runs Apple's iOS, iPadOS, tvOS,
//! watchOS, and visionOS Simulators on `x86_64` Linux. This module is a clean-room MIT
//! integration that communicates strictly out-of-process via fixed-argument
//! [`std::process::Command`] invocations (`X86SIM_BIN` override or `x86sim` on `PATH`) or an
//! optional local control endpoint (`--x86sim-sock` / `X86SIM_SOCK` or loopback-only
//! `--x86sim-url` / `X86SIM_URL`). Zero third-party GPL code is linked or bundled.
//!
//! Translates `x86sim` screen reads and actions into [`InteractBackend`] operations so
//! `InteractEngine` stamps the same generational `{ seq, elements: [{ ref: "e0".."eN" }] }`
//! model used across physical iPhones, Android devices, and local `vphone` guests.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use lusor_drivers::adb::{
    classify_apple_device, validate_open_url, validate_text, DeviceOs, FormFactor,
};
use lusor_drivers::interact::{Frame, InteractBackend, InteractElement, Point, RawScreen};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::{NodeRange, Platform};
use lusor_ios_native::same_udid;
use serde_json::{json, Value};
use url::Url;

use crate::backend::is_url_target;
use crate::ios_native::{find_executable_on_path, resolve_ios_app_target};
use crate::output::decode_base64;

/// Environment variable overriding the `x86sim` executable path.
pub const X86SIM_BIN_ENV: &str = "X86SIM_BIN";
/// Environment variable specifying an optional loopback `x86sim` HTTP control endpoint URL.
pub const X86SIM_URL_ENV: &str = "X86SIM_URL";
/// Environment variable specifying an optional local `x86sim` Unix domain socket path.
pub const X86SIM_SOCK_ENV: &str = "X86SIM_SOCK";
/// Environment variable carrying an optional Bearer token for `--x86sim-url` / `X86SIM_URL`.
pub const X86SIM_TOKEN_ENV: &str = "X86SIM_TOKEN";

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

static TEMP_SHOT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Out-of-process transport endpoint for `x86sim` simulators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X86simEndpoint {
    /// Out-of-process `x86sim` CLI binary invoked via fixed-argument `Command::new`.
    Cli(PathBuf),
    /// Loopback-only HTTP control endpoint (`GET <base_url>/api/phones`, `POST <base_url>/v1/rpc`).
    Http {
        /// Normalized loopback base URL without trailing slash (for example `http://127.0.0.1:7380`).
        base_url: String,
        /// Optional Bearer token sent in `Authorization: Bearer <token>`.
        token: Option<String>,
    },
    /// Local Unix domain socket control endpoint (newline-delimited JSON RPC).
    UnixSocket(PathBuf),
}

impl X86simEndpoint {
    /// Returns the transport label reported in `phone devices`.
    #[must_use]
    pub const fn transport_name(&self) -> &'static str {
        match self {
            Self::Cli(_) => "x86sim",
            Self::Http { .. } => "x86sim-http",
            Self::UnixSocket(_) => "x86sim-sock",
        }
    }

    /// Returns a human-readable endpoint description for diagnostics and errors.
    #[must_use]
    pub fn display_target(&self) -> String {
        match self {
            Self::Cli(bin) => bin.display().to_string(),
            Self::Http { base_url, .. } => base_url.clone(),
            Self::UnixSocket(path) => path.display().to_string(),
        }
    }
}

/// Discovered `x86sim` simulator metadata across iOS, iPadOS, tvOS, watchOS, and visionOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X86simDeviceInfo {
    /// Canonical device ID (`x86sim:<name>`).
    pub id: String,
    /// Simulator phone name passed to `x86sim --phone <sim_name>`.
    pub sim_name: String,
    /// Optional simulator UDID reported by `x86sim`.
    pub udid: Option<String>,
    /// Display name reported by `x86sim`, falling back to `sim_name`.
    pub name: Option<String>,
    /// Hardware model or Apple device identifier (`iPhone 17 Pro`, `Apple TV 4K`, `Watch7,18`, ...).
    pub model: Option<String>,
    /// Device family / type label when reported separately from `model`.
    pub device_type: Option<String>,
    /// Simulator runtime string (`iOS 27.2`, `iPadOS 27.2`, `tvOS 27.2`, `watchOS 12.2`, `visionOS 3.0`).
    pub runtime: Option<String>,
    /// Extracted OS version string (`27.2`, `12.2`, `3.0`).
    pub os_version: Option<String>,
    /// Normalized readiness state (`"ready"` or `"stopped"`).
    pub state: String,
    /// Whether this simulator is running and immediately ready for actions.
    pub ready: bool,
    /// Underlying out-of-process CLI, loopback HTTP, or Unix socket transport.
    pub endpoint: X86simEndpoint,
}

impl X86simDeviceInfo {
    /// Returns the transport label (`"x86sim"`, `"x86sim-http"`, or `"x86sim-sock"`).
    #[must_use]
    pub const fn transport(&self) -> &'static str {
        self.endpoint.transport_name()
    }

    /// Classifies this simulator into [`FormFactor`] and [`DeviceOs`] across
    /// `ios`, `ipados`, `tvos`, `watchos`, and `visionos`.
    #[must_use]
    pub fn classify(&self) -> (FormFactor, DeviceOs) {
        classify_apple_device(
            self.model.as_deref(),
            self.device_type.as_deref(),
            self.runtime.as_deref(),
            self.name.as_deref().or(Some(self.sim_name.as_str())),
        )
        .unwrap_or((FormFactor::Phone, DeviceOs::Ios))
    }

    /// Returns `true` when `query` matches this simulator's canonical ID, bare `sim_name`,
    /// `x86sim:<sim_name>` form, or UDID.
    #[must_use]
    pub fn matches_query(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.id == trimmed || self.id.eq_ignore_ascii_case(trimmed) {
            return true;
        }
        if self.sim_name == trimmed || self.sim_name.eq_ignore_ascii_case(trimmed) {
            return true;
        }
        if let Some(stripped) = trimmed.strip_prefix("x86sim:") {
            if stripped == self.sim_name || stripped.eq_ignore_ascii_case(&self.sim_name) {
                return true;
            }
        }
        if let Some(udid) = self.udid.as_deref() {
            if udid == trimmed || (!trimmed.chars().all(|c| c == '-') && same_udid(udid, trimmed)) {
                return true;
            }
        }
        false
    }

    /// Returns `true` when `selector` matches this simulator's display name case-insensitively.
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

/// Returns `true` when `name` is a safe `x86sim` simulator name that cannot be parsed as a flag.
#[must_use]
pub fn is_valid_x86sim_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.starts_with('-')
        && !trimmed.contains('\0')
        && !trimmed.chars().any(char::is_control)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn is_unix_socket_path(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

/// Validates an explicit `x86sim` binary path (`--x86sim-bin` or `X86SIM_BIN`).
///
/// # Errors
///
/// Returns a descriptive error string if the path is empty, contains NUL bytes, or does not
/// point to an existing executable file.
pub fn validate_x86sim_bin_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("x86sim binary path must not be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("x86sim binary path must not contain NUL bytes".to_string());
    }
    let path = PathBuf::from(trimmed);
    if !is_executable_file(&path) {
        return Err(format!(
            "x86sim binary path \"{}\" does not point to an executable file",
            path.display()
        ));
    }
    Ok(path)
}

/// Validates and normalizes a loopback-only HTTP URL for `--x86sim-url` / `X86SIM_URL`.
///
/// Refuses non-HTTP schemes, userinfo credentials, query/fragment components, and any
/// non-loopback host.
///
/// # Errors
///
/// Returns a descriptive error string when the URL is malformed or points off loopback.
pub fn validate_x86sim_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("x86sim URL must not be empty".to_string());
    }
    let parsed =
        Url::parse(trimmed).map_err(|err| format!("invalid x86sim URL \"{trimmed}\": {err}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "x86sim URL must use http:// on loopback (got scheme \"{}\")",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("x86sim URL must not contain userinfo credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("x86sim URL must not contain query or fragment components".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("x86sim URL is missing a host".to_string());
    };
    let is_loopback = host == "127.0.0.1"
        || host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host == "::1";
    if !is_loopback {
        return Err(format!(
            "refusing non-loopback x86sim URL host \"{host}\"; only 127.0.0.1, localhost, and [::1] are allowed"
        ));
    }
    let port_suffix = parsed.port().map_or_else(String::new, |p| format!(":{p}"));
    let formatted_host = if host == "::1" { "[::1]" } else { host };
    let path = parsed.path().trim_end_matches('/');
    let base_path = path
        .strip_suffix("/v1/rpc")
        .or_else(|| path.strip_suffix("/api/phones"))
        .unwrap_or(path);
    Ok(format!("http://{formatted_host}{port_suffix}{base_path}"))
}

/// Validates an explicit Unix domain socket path for `--x86sim-sock` / `X86SIM_SOCK`.
///
/// # Errors
///
/// Returns a descriptive error string on unsupported OS, empty path, or non-socket target.
pub fn validate_x86sim_socket_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("x86sim socket path must not be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("x86sim socket path must not contain NUL bytes".to_string());
    }
    #[cfg(not(unix))]
    {
        let _ = trimmed;
        Err("Unix domain sockets (--x86sim-sock) are only supported on Linux and macOS; use --x86sim-url http://127.0.0.1:<port> instead".to_string())
    }
    #[cfg(unix)]
    {
        let path = PathBuf::from(trimmed);
        if !is_unix_socket_path(&path) {
            return Err(format!(
                "x86sim socket path \"{}\" does not point to a Unix domain socket",
                path.display()
            ));
        }
        Ok(path)
    }
}

/// Reads the optional `X86SIM_TOKEN` environment variable.
#[must_use]
pub fn load_x86sim_api_token() -> Option<String> {
    std::env::var(X86SIM_TOKEN_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolves explicit `--x86sim-bin`, `--x86sim-url`, or `--x86sim-sock` CLI flags into one
/// validated [`X86simEndpoint`].
///
/// # Errors
///
/// Returns an error if more than one explicit x86sim transport flag is passed or validation fails.
pub fn resolve_explicit_x86sim_endpoint(
    explicit_bin: Option<&str>,
    explicit_url: Option<&str>,
    explicit_sock: Option<&str>,
) -> Result<Option<X86simEndpoint>, String> {
    let count = usize::from(explicit_bin.is_some())
        + usize::from(explicit_url.is_some())
        + usize::from(explicit_sock.is_some());
    if count > 1 {
        return Err(
            "cannot combine --x86sim-bin, --x86sim-url, and --x86sim-sock; pass only one"
                .to_string(),
        );
    }
    if let Some(raw_bin) = explicit_bin {
        return Ok(Some(X86simEndpoint::Cli(validate_x86sim_bin_path(
            raw_bin,
        )?)));
    }
    if let Some(raw_url) = explicit_url {
        let base_url = validate_x86sim_http_url(raw_url)?;
        return Ok(Some(X86simEndpoint::Http {
            base_url,
            token: load_x86sim_api_token(),
        }));
    }
    if let Some(raw_sock) = explicit_sock {
        return Ok(Some(X86simEndpoint::UnixSocket(
            validate_x86sim_socket_path(raw_sock)?,
        )));
    }
    Ok(None)
}

/// Resolves the `x86sim` binary from `X86SIM_BIN` (if set and valid) or `PATH`.
#[must_use]
pub fn resolve_env_or_path_x86sim_bin() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(X86SIM_BIN_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return validate_x86sim_bin_path(trimmed).ok();
        }
    }
    find_executable_on_path("x86sim")
}

/// Discovers `x86sim` simulators from `X86SIM_BIN` / `PATH`, `X86SIM_SOCK`, and `X86SIM_URL`.
///
/// Never returns an error when `x86sim` is not installed or unreachable; returns an empty list
/// cleanly so `phone devices` works identically on hosts without `x86sim`.
#[must_use]
pub fn discover_x86sim_devices() -> Vec<X86simDeviceInfo> {
    let mut devices = Vec::new();

    if let Some(bin) = resolve_env_or_path_x86sim_bin() {
        let ep = X86simEndpoint::Cli(bin);
        if let Ok(list) = probe_x86sim_endpoint(&ep) {
            devices.extend(list);
        }
    }

    if let Ok(raw_sock) = std::env::var(X86SIM_SOCK_ENV) {
        let trimmed = raw_sock.trim();
        if !trimmed.is_empty() {
            if let Ok(path) = validate_x86sim_socket_path(trimmed) {
                let ep = X86simEndpoint::UnixSocket(path);
                if let Ok(list) = probe_x86sim_endpoint(&ep) {
                    merge_discovered_x86sim(&mut devices, list);
                }
            }
        }
    }

    if let Ok(raw_url) = std::env::var(X86SIM_URL_ENV) {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            if let Ok(base_url) = validate_x86sim_http_url(trimmed) {
                let ep = X86simEndpoint::Http {
                    base_url,
                    token: load_x86sim_api_token(),
                };
                if let Ok(list) = probe_x86sim_endpoint(&ep) {
                    merge_discovered_x86sim(&mut devices, list);
                }
            }
        }
    }

    disambiguate_discovered_x86sim_ids(&mut devices);
    devices
}

fn merge_discovered_x86sim(target: &mut Vec<X86simDeviceInfo>, incoming: Vec<X86simDeviceInfo>) {
    for dev in incoming {
        let duplicate = target.iter().any(|existing| {
            (existing.sim_name == dev.sim_name && existing.endpoint == dev.endpoint)
                || existing
                    .udid
                    .as_deref()
                    .zip(dev.udid.as_deref())
                    .is_some_and(|(a, b)| same_udid(a, b))
        });
        if !duplicate {
            target.push(dev);
        }
    }
}

/// Deterministically disambiguates colliding `x86sim:<name>` IDs when multiple distinct
/// endpoints expose simulators with the same name.
pub(crate) fn disambiguate_discovered_x86sim_ids(devices: &mut [X86simDeviceInfo]) {
    let base_ids: Vec<String> = devices
        .iter()
        .map(|d| format!("x86sim:{}", d.sim_name))
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for base in &base_ids {
        *counts.entry(base.as_str()).or_insert(0) += 1;
    }

    let mut used: HashSet<String> = HashSet::with_capacity(devices.len());
    for (dev, base) in devices.iter_mut().zip(&base_ids) {
        if counts.get(base.as_str()).copied().unwrap_or(0) == 1 {
            dev.id.clone_from(base);
            used.insert(dev.id.clone());
        }
    }

    for (dev, base) in devices.iter_mut().zip(&base_ids) {
        if counts.get(base.as_str()).copied().unwrap_or(0) <= 1 {
            continue;
        }
        let fp = endpoint_fingerprint_hex(&dev.endpoint, &dev.sim_name);
        let mut assigned = None;
        for len in [8usize, 12, 16, 32, 64] {
            let candidate = format!("{base}-{}", &fp[..len]);
            if used.insert(candidate.clone()) {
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
                if used.insert(candidate.clone()) {
                    dev.id = candidate;
                    break;
                }
                suffix += 1;
            }
        }
    }
}

fn endpoint_fingerprint_hex(endpoint: &X86simEndpoint, sim_name: &str) -> String {
    let key = format!("{}|{sim_name}", endpoint.display_target());
    let digest = crate::map::sha256_digest(key.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Probes an [`X86simEndpoint`] and returns all discovered simulators.
///
/// # Errors
///
/// Returns an error string if the binary fails, the control endpoint is unreachable,
/// or the JSON response cannot be parsed.
pub fn probe_x86sim_endpoint(endpoint: &X86simEndpoint) -> Result<Vec<X86simDeviceInfo>, String> {
    let val = match endpoint {
        X86simEndpoint::Cli(bin) => {
            let out = run_x86sim_command(bin, &["device", "list", "--json"], DISCOVERY_TIMEOUT)?;
            serde_json::from_str::<Value>(&out).map_err(|err| {
                format!(
                    "failed to parse JSON from `{} device list --json`: {err}",
                    bin.display()
                )
            })?
        }
        X86simEndpoint::Http { base_url, token } => {
            match http_get_json(&format!("{base_url}/api/phones"), token.as_deref(), DISCOVERY_TIMEOUT) {
                Ok(v) => v,
                Err(get_err) => http_rpc_request(
                    base_url,
                    token.as_deref(),
                    "device.list",
                    &json!({}),
                    DISCOVERY_TIMEOUT,
                )
                .map_err(|rpc_err| {
                    format!("x86sim HTTP discovery failed (GET /api/phones: {get_err}; POST /v1/rpc: {rpc_err})")
                })?,
            }
        }
        X86simEndpoint::UnixSocket(sock_path) => {
            unix_rpc_request(sock_path, "device.list", &json!({}), DISCOVERY_TIMEOUT)?
        }
    };

    let mut devices = parse_x86sim_device_list(&val, endpoint);
    disambiguate_discovered_x86sim_ids(&mut devices);
    Ok(devices)
}

/// Parses JSON output from `x86sim device list --json` (or HTTP `/api/phones` / RPC `device.list`)
/// into [`X86simDeviceInfo`] entries.
#[must_use]
pub fn parse_x86sim_device_list(
    payload: &Value,
    endpoint: &X86simEndpoint,
) -> Vec<X86simDeviceInfo> {
    let list_opt = payload
        .as_array()
        .or_else(|| payload.get("phones").and_then(Value::as_array))
        .or_else(|| payload.get("devices").and_then(Value::as_array))
        .or_else(|| payload.get("simulators").and_then(Value::as_array))
        .or_else(|| payload.get("items").and_then(Value::as_array));

    let Some(items) = list_opt else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| parse_x86sim_device_item(item, endpoint))
        .collect()
}

const X86SIM_NAME_KEYS: &[&str] = &[
    "name",
    "phone",
    "folder",
    "id",
    "udid",
    "device_name",
    "deviceName",
];
const X86SIM_DISPLAY_KEYS: &[&str] = &[
    "display_name",
    "displayName",
    "label",
    "device_name",
    "deviceName",
    "name",
];
const X86SIM_MODEL_KEYS: &[&str] = &[
    "model",
    "product_type",
    "productType",
    "hardware_model",
    "hardwareModel",
    "device_model",
    "deviceModel",
    "hardware",
];
const X86SIM_DEVICE_TYPE_KEYS: &[&str] = &[
    "device_type",
    "deviceType",
    "device_type_identifier",
    "deviceTypeIdentifier",
    "device_class",
    "deviceClass",
    "form_factor",
    "formFactor",
    "kind",
    "family",
];
const X86SIM_RUNTIME_KEYS: &[&str] = &[
    "runtime",
    "os",
    "platform",
    "sdk",
    "runtime_name",
    "runtimeName",
];
const X86SIM_OS_VERSION_KEYS: &[&str] = &[
    "os_version",
    "osVersion",
    "ios_version",
    "iosVersion",
    "product_version",
    "productVersion",
    "version",
];

fn parse_x86sim_device_item(item: &Value, endpoint: &X86simEndpoint) -> Option<X86simDeviceInfo> {
    let obj = item.as_object()?;
    let sim_name =
        first_non_empty_str(item, X86SIM_NAME_KEYS).filter(|s| is_valid_x86sim_name(s))?;
    let udid = first_non_empty_str(item, &["udid", "uuid", "ecid"])
        .or_else(|| first_non_empty_str(item, &["id"]).filter(|s| s != &sim_name && s.len() >= 16));
    let display_name =
        first_non_empty_str(item, X86SIM_DISPLAY_KEYS).or_else(|| Some(sim_name.clone()));
    let model = first_non_empty_str(item, X86SIM_MODEL_KEYS);
    let device_type =
        first_non_empty_str(item, X86SIM_DEVICE_TYPE_KEYS).map(|dt| normalize_sim_device_type(&dt));
    let runtime = first_non_empty_str(item, X86SIM_RUNTIME_KEYS);
    let os_version = first_non_empty_str(item, X86SIM_OS_VERSION_KEYS).or_else(|| {
        runtime
            .as_deref()
            .map(extract_version_from_runtime)
            .filter(|v| !v.is_empty())
    });

    let ready = parse_running_state(obj);
    let state = if ready {
        "ready".to_string()
    } else {
        "stopped".to_string()
    };

    Some(X86simDeviceInfo {
        id: format!("x86sim:{sim_name}"),
        sim_name,
        udid,
        name: display_name,
        model,
        device_type,
        runtime,
        os_version,
        state,
        ready,
        endpoint: endpoint.clone(),
    })
}

fn parse_running_state(obj: &serde_json::Map<String, Value>) -> bool {
    if let Some(running) = obj.get("running").and_then(Value::as_bool) {
        return running;
    }
    if let Some(ready) = obj.get("ready").and_then(Value::as_bool) {
        return ready;
    }
    if let Some(raw_state) = obj
        .get("state")
        .or_else(|| obj.get("status"))
        .and_then(Value::as_str)
    {
        let lower = raw_state.trim().to_ascii_lowercase();
        return matches!(
            lower.as_str(),
            "running" | "booted" | "ready" | "online" | "active" | "started"
        );
    }
    // If an entry includes a positive PID without an explicit state, treat as running.
    obj.get("pid")
        .and_then(Value::as_u64)
        .is_some_and(|p| p > 0)
}

fn normalize_sim_device_type(raw: &str) -> String {
    let trimmed = raw.trim();
    let tail = trimmed
        .strip_prefix("com.apple.CoreSimulator.SimDeviceType.")
        .unwrap_or(trimmed);
    tail.replace('-', " ")
}

fn extract_version_from_runtime(runtime: &str) -> String {
    let trimmed = runtime.trim();
    for prefix in [
        "iOS ",
        "iPadOS ",
        "tvOS ",
        "watchOS ",
        "visionOS ",
        "xrOS ",
        "ios ",
        "ipados ",
        "tvos ",
        "watchos ",
        "visionos ",
        "xros ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
    }
    // Handle CoreSimulator runtime identifier form like `com.apple.CoreSimulator.SimRuntime.tvOS-27-2`.
    if let Some(tail) = trimmed.strip_prefix("com.apple.CoreSimulator.SimRuntime.") {
        if let Some((_, ver)) = tail.split_once('-') {
            return ver.replace('-', ".");
        }
    }
    String::new()
}

/// [`InteractBackend`] implementation backed by an out-of-process `x86sim` simulator.
#[derive(Debug, Clone)]
pub struct X86simBackend {
    device_id: String,
    sim_name: String,
    endpoint: X86simEndpoint,
    last_screen_size: Option<ScreenSize>,
}

impl X86simBackend {
    /// Creates a new [`X86simBackend`] targeting `sim_name` via `endpoint`.
    #[must_use]
    pub fn new(
        device_id: impl Into<String>,
        sim_name: impl Into<String>,
        endpoint: X86simEndpoint,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            sim_name: sim_name.into(),
            endpoint,
            last_screen_size: None,
        }
    }

    /// Returns the canonical device identifier (`x86sim:<name>`).
    #[must_use]
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Returns the simulator name passed to `x86sim --phone <sim_name>`.
    #[must_use]
    pub fn sim_name(&self) -> &str {
        &self.sim_name
    }

    /// Returns the underlying [`X86simEndpoint`].
    #[must_use]
    pub const fn endpoint(&self) -> &X86simEndpoint {
        &self.endpoint
    }

    /// Returns the most recently observed logical screen size, if known.
    #[must_use]
    pub const fn last_screen_size(&self) -> Option<ScreenSize> {
        self.last_screen_size
    }

    fn run_phone_cli(&self, sub_args: &[&str], timeout: Duration) -> Result<String, String> {
        if !is_valid_x86sim_name(&self.sim_name) {
            return Err(format!(
                "invalid x86sim simulator name \"{}\"",
                self.sim_name
            ));
        }
        let X86simEndpoint::Cli(bin) = &self.endpoint else {
            return Err("internal error: CLI runner called on non-CLI x86sim endpoint".to_string());
        };
        let mut argv: Vec<&str> = Vec::with_capacity(sub_args.len() + 2);
        argv.push("--phone");
        argv.push(&self.sim_name);
        argv.extend_from_slice(sub_args);
        run_x86sim_command(bin, &argv, timeout)
    }

    fn run_rpc(&self, method: &str, params: &Value, timeout: Duration) -> Result<Value, String> {
        let mut payload = params.clone();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("phone".to_string(), json!(self.sim_name));
        }
        match &self.endpoint {
            X86simEndpoint::Http { base_url, token } => {
                http_rpc_request(base_url, token.as_deref(), method, &payload, timeout)
            }
            X86simEndpoint::UnixSocket(sock_path) => {
                unix_rpc_request(sock_path, method, &payload, timeout)
            }
            X86simEndpoint::Cli(_) => {
                Err("internal error: RPC runner called on CLI x86sim endpoint".to_string())
            }
        }
    }

    /// Captures a PNG screenshot from the `x86sim` simulator.
    ///
    /// # Errors
    ///
    /// Returns an error string if the capture command fails or returns non-PNG bytes.
    pub fn screenshot(&mut self) -> Result<Vec<u8>, String> {
        match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                let guard = PrivateTempPng::create()?;
                let path_str = guard
                    .path()
                    .to_str()
                    .ok_or_else(|| "temporary screenshot path is not valid UTF-8".to_string())?;
                self.run_phone_cli(&["screenshot", path_str], SCREENSHOT_TIMEOUT)?;
                let bytes = fs::read(guard.path()).map_err(|err| {
                    format!(
                        "x86sim screenshot did not produce {}: {err}",
                        guard.path().display()
                    )
                })?;
                if !is_png_bytes(&bytes) {
                    return Err("x86sim screenshot did not return valid PNG bytes".to_string());
                }
                Ok(bytes)
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                let val = self.run_rpc("screen.screenshot", &json!({}), SCREENSHOT_TIMEOUT)?;
                let bytes = extract_screenshot_bytes(&val)?;
                if !is_png_bytes(&bytes) {
                    return Err("x86sim screenshot returned non-PNG bytes".to_string());
                }
                Ok(bytes)
            }
        }
    }
}

impl InteractBackend for X86simBackend {
    fn platform(&self) -> Platform {
        Platform::Ios
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        let raw = match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                let out = self.run_phone_cli(&["snapshot", "--json"], ACTION_TIMEOUT)?;
                if let Ok(json_val) = serde_json::from_str::<Value>(&out) {
                    parse_x86sim_snapshot_json(&json_val)
                } else {
                    parse_x86sim_snapshot_text(&out)
                }
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                let val = self.run_rpc("ui.tree", &json!({}), ACTION_TIMEOUT)?;
                parse_x86sim_snapshot_json(&val)
            }
        };
        if let Some(sz) = raw.size {
            self.last_screen_size = Some(sz);
        }
        Ok(raw)
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                let coords = format!("{},{}", point.x, point.y);
                self.run_phone_cli(&["tap", &coords], ACTION_TIMEOUT)?;
                Ok(())
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                self.run_rpc(
                    "input.tap",
                    &json!({ "x": point.x, "y": point.y }),
                    ACTION_TIMEOUT,
                )?;
                Ok(())
            }
        }
    }

    fn tap_with_hold(&mut self, point: Point, hold_ms: u32) -> Result<bool, String> {
        match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                self.tap(point)?;
                Ok(false)
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                self.swipe(point, point, hold_ms.max(1))?;
                Ok(true)
            }
        }
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_text(text).map_err(|e| e.to_string())?;
        match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                if clear {
                    self.run_phone_cli(&["key", "cmd+a"], ACTION_TIMEOUT)?;
                    self.run_phone_cli(&["key", "delete"], ACTION_TIMEOUT)?;
                }
                if text.starts_with('-') {
                    self.run_phone_cli(&["type", "--", text], ACTION_TIMEOUT)?;
                } else {
                    self.run_phone_cli(&["type", text], ACTION_TIMEOUT)?;
                }
                Ok(())
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                if clear {
                    self.run_rpc("input.key", &json!({ "name": "cmd+a" }), ACTION_TIMEOUT)?;
                    self.run_rpc("input.key", &json!({ "name": "delete" }), ACTION_TIMEOUT)?;
                }
                self.run_rpc("input.type", &json!({ "text": text }), ACTION_TIMEOUT)?;
                Ok(())
            }
        }
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Err("set_value is not supported by the x86sim driver".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        match &self.endpoint {
            X86simEndpoint::Cli(_) => {
                let from = format!("{},{}", start.x, start.y);
                let to = format!("{},{}", end.x, end.y);
                self.run_phone_cli(&["swipe", &from, &to], ACTION_TIMEOUT)?;
                Ok(())
            }
            X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                let seconds = (f64::from(duration_ms.max(1)) / 1000.0).clamp(0.05, 60.0);
                self.run_rpc(
                    "input.swipe",
                    &json!({
                        "from": [start.x, start.y],
                        "to": [end.x, end.y],
                        "seconds": seconds,
                    }),
                    ACTION_TIMEOUT,
                )?;
                Ok(())
            }
        }
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        if key_code.is_some() {
            return Err("numeric keyCode is not supported on Apple simulators".to_string());
        }
        let name = key.ok_or_else(|| "key requires a key name".to_string())?;
        match map_x86sim_press_action(name)? {
            X86simPressAction::Button(btn) => match &self.endpoint {
                X86simEndpoint::Cli(_) => {
                    self.run_phone_cli(&["press", btn], ACTION_TIMEOUT)?;
                    Ok(())
                }
                X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                    self.run_rpc("input.button", &json!({ "name": btn }), ACTION_TIMEOUT)?;
                    Ok(())
                }
            },
            X86simPressAction::Key(k) => match &self.endpoint {
                X86simEndpoint::Cli(_) => {
                    self.run_phone_cli(&["key", k], ACTION_TIMEOUT)?;
                    Ok(())
                }
                X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                    self.run_rpc("input.key", &json!({ "name": k }), ACTION_TIMEOUT)?;
                    Ok(())
                }
            },
        }
    }

    fn back(&mut self) -> Result<(), String> {
        Err(
            "Apple simulators have no Android back key; use `phone press menu` on tvOS, tap an in-app Back button by ref, or swipe right from the left edge"
                .to_string(),
        )
    }

    fn home(&mut self) -> Result<(), String> {
        self.key(Some("home"), None)
    }

    fn recent(&mut self) -> Result<(), String> {
        Err(
            "app switcher key is not supported on x86sim; use `phone press home` or `phone open <app>`"
                .to_string(),
        )
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        if activity.is_some() {
            return Err("activity is not supported on Apple simulators".to_string());
        }
        let resolved = resolve_ios_app_target(app);
        if is_url_target(&resolved) {
            validate_open_url(&resolved).map_err(|e| e.to_string())?;
            match &self.endpoint {
                X86simEndpoint::Cli(_) => {
                    self.run_phone_cli(&["openurl", &resolved], ACTION_TIMEOUT)?;
                    Ok(())
                }
                X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                    self.run_rpc("apps.open_url", &json!({ "url": resolved }), ACTION_TIMEOUT)?;
                    Ok(())
                }
            }
        } else {
            let trimmed = resolved.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('-')
                || trimmed.contains('\0')
                || trimmed.chars().any(char::is_control)
            {
                return Err(format!("invalid bundle identifier \"{resolved}\""));
            }
            match &self.endpoint {
                X86simEndpoint::Cli(_) => {
                    self.run_phone_cli(&["launch", trimmed], ACTION_TIMEOUT)?;
                    Ok(())
                }
                X86simEndpoint::Http { .. } | X86simEndpoint::UnixSocket(_) => {
                    self.run_rpc(
                        "apps.launch",
                        &json!({ "bundle_id": trimmed }),
                        ACTION_TIMEOUT,
                    )?;
                    Ok(())
                }
            }
        }
    }
}

/// Mapped `x86sim` press action distinguishing hardware/remote/crown buttons (`press <btn>`)
/// from keyboard/D-pad keys (`key <name>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X86simPressAction {
    /// Hardware, TV remote, or Watch crown button dispatched via `x86sim press <btn>`.
    Button(&'static str),
    /// Keyboard or navigation key dispatched via `x86sim key <key>`.
    Key(&'static str),
}

/// Maps a CLI press key name into an `x86sim` hardware/remote/crown button or keyboard key.
///
/// Supports standard iOS keys plus Apple TV (`tvos`: `menu`, `tv`, `dpad_*`, `select`,
/// `play_pause`, `mute`, media/channel keys) and Apple Watch (`watchos`: `crown` /
/// `stem_primary`, `stem_1` / `side`, `sleep`, `wakeup`).
///
/// # Errors
///
/// Returns an error string for unsupported keys.
pub fn map_x86sim_press_action(key: &str) -> Result<X86simPressAction, String> {
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        "home" | "stem_primary" | "stem-primary" | "crown" | "watch_button" | "watch-button" => {
            Ok(X86simPressAction::Button("home"))
        }
        "tv" | "tv_home" | "tv-home" => Ok(X86simPressAction::Button("tv")),
        "menu" => Ok(X86simPressAction::Button("menu")),
        "power" | "lock" | "sleep" | "wakeup" | "wake_up" | "wake-up" | "wake" => {
            Ok(X86simPressAction::Button("lock"))
        }
        "side" | "stem_1" | "stem-1" => Ok(X86simPressAction::Button("side")),
        "stem_2" | "stem-2" | "action" => Ok(X86simPressAction::Button("action")),
        "stem_3" | "stem-3" | "siri" => Ok(X86simPressAction::Button("siri")),
        "volume-up" | "volume_up" | "vol-up" | "volup" => {
            Ok(X86simPressAction::Button("volume-up"))
        }
        "volume-down" | "volume_down" | "vol-down" | "voldown" => {
            Ok(X86simPressAction::Button("volume-down"))
        }
        "play_pause" | "play-pause" | "playpause" | "media_play_pause" | "media-play-pause"
        | "media_play" | "media-play" | "play" | "media_pause" | "media-pause" | "pause" => {
            Ok(X86simPressAction::Button("playpause"))
        }
        "mute" | "volume_mute" | "volume-mute" => Ok(X86simPressAction::Button("mute")),
        "select" | "dpad_center" | "dpad-center" | "dpadcenter" | "ok" => {
            Ok(X86simPressAction::Button("select"))
        }
        "media_next" | "media-next" | "next" => Ok(X86simPressAction::Button("next")),
        "media_prev" | "media-prev" | "media_previous" | "media-previous" | "prev" | "previous" => {
            Ok(X86simPressAction::Button("previous"))
        }
        "rewind" | "media_rewind" | "media-rewind" => Ok(X86simPressAction::Button("rewind")),
        "fast_forward" | "fast-forward" | "fastforward" | "ff" | "media_fast_forward"
        | "media-fast-forward" => Ok(X86simPressAction::Button("fastforward")),
        "channel_up" | "channel-up" | "ch_up" | "ch-up" => {
            Ok(X86simPressAction::Button("channel-up"))
        }
        "channel_down" | "channel-down" | "ch_down" | "ch-down" => {
            Ok(X86simPressAction::Button("channel-down"))
        }
        "captions" | "cc" | "subtitles" => Ok(X86simPressAction::Button("captions")),
        "guide" | "tv_guide" | "tv-guide" => Ok(X86simPressAction::Button("guide")),
        "info" => Ok(X86simPressAction::Button("info")),
        "enter" | "return" | "search" => Ok(X86simPressAction::Key("return")),
        "backspace" | "delete" | "del" => Ok(X86simPressAction::Key("delete")),
        "escape" | "esc" => Ok(X86simPressAction::Key("escape")),
        "tab" => Ok(X86simPressAction::Key("tab")),
        "space" => Ok(X86simPressAction::Key("space")),
        "up" | "arrow-up" | "arrow_up" | "arrowup" | "dpad_up" | "dpad-up" => {
            Ok(X86simPressAction::Key("up"))
        }
        "down" | "arrow-down" | "arrow_down" | "arrowdown" | "dpad_down" | "dpad-down" => {
            Ok(X86simPressAction::Key("down"))
        }
        "left" | "arrow-left" | "arrow_left" | "arrowleft" | "dpad_left" | "dpad-left" => {
            Ok(X86simPressAction::Key("left"))
        }
        "right" | "arrow-right" | "arrow_right" | "arrowright" | "dpad_right" | "dpad-right" => {
            Ok(X86simPressAction::Key("right"))
        }
        "back" => Err(
            "Apple simulators have no Android back key; use `phone press menu` on tvOS, tap an in-app Back button by ref, or swipe right from the left edge"
                .to_string(),
        ),
        "recent" | "recents" | "app_switcher" | "app-switcher" => Err(
            "app switcher key is not supported on x86sim; use `phone press home` or `phone open <app>`"
                .to_string(),
        ),
        other => Err(format!("unsupported x86sim key \"{other}\"")),
    }
}

/// Parses an `x86sim snapshot --json` payload into a [`RawScreen`] ready for `InteractEngine`
/// generational `{ seq, ref: "e0".."eN" }` stamping.
#[must_use]
pub fn parse_x86sim_snapshot_json(payload: &Value) -> RawScreen {
    let size = parse_screen_size(payload);
    let app = first_non_empty_str(
        payload,
        &[
            "front",
            "frontmost",
            "app",
            "bundle_id",
            "bundleId",
            "frontmost_bundle_id",
            "frontmostBundleId",
        ],
    );
    let focus_ref = first_non_empty_str(payload, &["focus", "focused_ref", "focusedRef"])
        .map(|s| s.trim_start_matches('@').to_string());

    let mut elements = Vec::new();
    let list_opt = payload
        .as_array()
        .or_else(|| payload.get("elements").and_then(Value::as_array))
        .or_else(|| payload.get("nodes").and_then(Value::as_array))
        .or_else(|| payload.get("tree").and_then(Value::as_array))
        .or_else(|| payload.get("items").and_then(Value::as_array));

    if let Some(items) = list_opt {
        for item in items {
            collect_x86sim_elements(item, focus_ref.as_deref(), &mut elements);
        }
    } else if payload.is_object()
        && (payload.get("frame").is_some()
            || payload.get("bounds").is_some()
            || payload.get("children").is_some())
    {
        collect_x86sim_elements(payload, focus_ref.as_deref(), &mut elements);
    }

    RawScreen {
        size,
        app,
        elements,
        formatted: None,
    }
}

fn collect_x86sim_elements(node: &Value, focus_ref: Option<&str>, out: &mut Vec<InteractElement>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    if obj.get("visible").and_then(Value::as_bool) == Some(false) {
        return;
    }

    if let Some(elem) = build_x86sim_element(obj, focus_ref) {
        out.push(elem);
    }

    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for child in children {
            collect_x86sim_elements(child, focus_ref, out);
        }
    }
}

fn build_x86sim_element(
    obj: &serde_json::Map<String, Value>,
    focus_ref: Option<&str>,
) -> Option<InteractElement> {
    let frame = extract_element_frame(obj)?;
    let traits = extract_traits(obj);
    let states = extract_states(obj);
    let clickable = obj
        .get("clickable")
        .or_else(|| obj.get("actionable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_role = obj
        .get("role")
        .or_else(|| obj.get("type"))
        .or_else(|| obj.get("class"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let class = normalize_x86sim_role(raw_role, &traits, clickable);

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
    let node_ref = non_empty_string(obj.get("ref")).map(|r| r.trim_start_matches('@').to_string());

    let disabled = match obj.get("enabled").and_then(Value::as_bool) {
        Some(false) => Some(true),
        _ if obj.get("disabled").and_then(Value::as_bool) == Some(true)
            || traits.iter().any(|t| t == "not_enabled" || t == "disabled")
            || states.iter().any(|s| s == "disabled" || s == "not_enabled") =>
        {
            Some(true)
        }
        _ => None,
    };
    let selected = match obj.get("selected").and_then(Value::as_bool) {
        Some(true) => Some(true),
        _ if traits.iter().any(|t| t == "selected") || states.iter().any(|s| s == "selected") => {
            Some(true)
        }
        _ => None,
    };
    let focused = (obj
        .get("focused")
        .or_else(|| obj.get("hasFocus"))
        .or_else(|| obj.get("has_focus"))
        .and_then(Value::as_bool)
        == Some(true)
        || traits
            .iter()
            .any(|t| t == "focused" || t == "keyboard_focused")
        || states.iter().any(|s| s == "focused" || s == "focus")
        || focus_ref.is_some_and(|want| node_ref.as_deref() == Some(want)))
    .then_some(true);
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
    keep.then_some(InteractElement {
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
    })
}

/// Parses plain-text `x86sim snapshot` lines as a graceful fallback when JSON is unavailable.
#[must_use]
pub fn parse_x86sim_snapshot_text(text: &str) -> RawScreen {
    let mut size: Option<ScreenSize> = None;
    let mut app: Option<String> = None;
    let mut focus_ref: Option<String> = None;
    let mut raw_items: Vec<(Option<String>, InteractElement)> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("device ") {
            for part in trimmed.split('·').map(str::trim) {
                if let Some(rest) = part.strip_prefix("front ") {
                    let bundle = rest.trim();
                    if !bundle.is_empty() {
                        app = Some(bundle.to_string());
                    }
                } else if let Some(dims) =
                    part.strip_suffix(" pt").or_else(|| part.strip_suffix("pt"))
                {
                    if let Some((w_s, h_s)) = dims.trim().split_once('x') {
                        if let (Ok(w), Ok(h)) =
                            (w_s.trim().parse::<u32>(), h_s.trim().parse::<u32>())
                        {
                            if w > 0 && h > 0 {
                                size = Some(ScreenSize::new(w, h));
                            }
                        }
                    }
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("focus:") {
            if let Some(tok) = rest.split_whitespace().next() {
                focus_ref = Some(tok.trim_start_matches('@').to_string());
            }
            continue;
        }
        if !trimmed.starts_with("@e") {
            continue;
        }
        if let Some((ref_tok, elem)) = parse_text_snapshot_line(trimmed) {
            raw_items.push((Some(ref_tok), elem));
        }
    }

    let mut elements = Vec::with_capacity(raw_items.len());
    for (ref_tok, mut elem) in raw_items {
        if focus_ref.is_some() && ref_tok == focus_ref {
            elem.focused = Some(true);
        }
        elements.push(elem);
    }

    RawScreen {
        size,
        app,
        elements,
        formatted: None,
    }
}

fn parse_text_snapshot_line(line: &str) -> Option<(String, InteractElement)> {
    // Expected shape: `@e17 button "General" id=com.apple.settings.general (201,319)`
    let open_paren = line.rfind('(')?;
    let close_paren = line[open_paren..].find(')')? + open_paren;
    let coords = &line[open_paren + 1..close_paren];
    let (x_s, y_s) = coords.split_once(',')?;
    let cx = x_s.trim().parse::<i32>().ok()?;
    let cy = y_s.trim().parse::<i32>().ok()?;

    let head = line[..open_paren].trim();
    let mut parts = head.splitn(3, char::is_whitespace);
    let ref_tok = parts.next()?.trim_start_matches('@').to_string();
    let raw_role = parts.next()?.trim();
    let remainder = parts.next().unwrap_or("").trim();

    let (label, after_label) = if let Some(rest) = remainder.strip_prefix('"') {
        if let Some(end_q) = rest.find('"') {
            (Some(rest[..end_q].to_string()), rest[end_q + 1..].trim())
        } else {
            (None, remainder)
        }
    } else {
        (None, remainder)
    };

    let mut id = None;
    for tok in after_label.split_whitespace() {
        if let Some(val) = tok.strip_prefix("id=") {
            if !val.is_empty() {
                id = Some(val.to_string());
            }
        }
    }

    let class = normalize_x86sim_role(raw_role, &[], true);
    Some((
        ref_tok,
        InteractElement {
            r#ref: None,
            frame: [cx, cy, 1, 1],
            text: label,
            desc: None,
            id,
            class,
            value: None,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
            clickable: false,
        },
    ))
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
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        obj.get("x").and_then(value_to_i32),
        obj.get("y").and_then(value_to_i32),
        obj.get("width")
            .or_else(|| obj.get("w"))
            .and_then(value_to_i32),
        obj.get("height")
            .or_else(|| obj.get("h"))
            .and_then(value_to_i32),
    ) {
        return Some([x, y, w, h]);
    }
    if let Some(pt) = obj.get("point").or_else(|| obj.get("center")) {
        if let Some(arr) = pt.as_array() {
            if arr.len() == 2 {
                let x = value_to_i32(&arr[0])?;
                let y = value_to_i32(&arr[1])?;
                return Some([x, y, 1, 1]);
            }
        } else if let Some(pobj) = pt.as_object() {
            let x = value_to_i32(pobj.get("x")?)?;
            let y = value_to_i32(pobj.get("y")?)?;
            return Some([x, y, 1, 1]);
        }
    }
    None
}

fn parse_frame_xywh(val: &Value) -> Option<Frame> {
    if let Some(arr) = val.as_array() {
        if arr.len() == 4 {
            return Some([
                value_to_i32(&arr[0])?,
                value_to_i32(&arr[1])?,
                value_to_i32(&arr[2])?,
                value_to_i32(&arr[3])?,
            ]);
        }
    }
    let obj = val.as_object()?;
    if let (Some(origin), Some(size)) = (
        obj.get("origin").and_then(Value::as_object),
        obj.get("size").and_then(Value::as_object),
    ) {
        return Some([
            value_to_i32(origin.get("x")?)?,
            value_to_i32(origin.get("y")?)?,
            value_to_i32(size.get("width").or_else(|| size.get("w"))?)?,
            value_to_i32(size.get("height").or_else(|| size.get("h"))?)?,
        ]);
    }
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
        _ => Vec::new(),
    }
}

fn extract_states(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    match obj.get("states") {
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
        _ => Vec::new(),
    }
}

fn normalize_x86sim_role(raw_role: &str, traits: &[String], clickable: bool) -> String {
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

    if trimmed.is_empty() || matches!(lower.as_str(), "other" | "view" | "uiview" | "element") {
        if traits.iter().any(|t| t == "button") || clickable {
            return "XCUIElementTypeButton".to_string();
        }
        if traits.iter().any(|t| t == "link") {
            return "XCUIElementTypeLink".to_string();
        }
        if traits.iter().any(|t| t == "adjustable") {
            return "XCUIElementTypeSlider".to_string();
        }
        return "XCUIElementTypeOther".to_string();
    }
    trimmed.to_string()
}

fn parse_node_range(obj: &serde_json::Map<String, Value>) -> Option<NodeRange> {
    let range_obj = obj.get("range").and_then(Value::as_object);
    let min = range_obj
        .and_then(|r| r.get("min"))
        .or_else(|| obj.get("min"))
        .and_then(Value::as_f64)?;
    let max = range_obj
        .and_then(|r| r.get("max"))
        .or_else(|| obj.get("max"))
        .and_then(Value::as_f64)?;
    if !min.is_finite() || !max.is_finite() {
        return None;
    }
    let current = range_obj
        .and_then(|r| {
            r.get("current")
                .or_else(|| r.get("val"))
                .or_else(|| r.get("value"))
        })
        .or_else(|| obj.get("value").filter(|v| v.is_number()))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(min);
    Some(NodeRange { min, max, current })
}

fn parse_screen_size(val: &Value) -> Option<ScreenSize> {
    for key in ["screen", "size", "viewport", "display"] {
        if let Some(sub) = val.get(key) {
            if let Some(sz) = parse_size_value(sub) {
                return Some(sz);
            }
        }
    }
    parse_size_value(val)
}

fn parse_size_value(val: &Value) -> Option<ScreenSize> {
    if let Some(arr) = val.as_array() {
        if arr.len() == 2 {
            let w = value_to_u32(&arr[0])?;
            let h = value_to_u32(&arr[1])?;
            if w > 0 && h > 0 {
                return Some(ScreenSize::new(w, h));
            }
        }
    }
    let obj = val.as_object()?;
    let w = value_to_u32(
        obj.get("width")
            .or_else(|| obj.get("w"))
            .or_else(|| obj.get("points_width"))
            .or_else(|| obj.get("logical_width"))?,
    )?;
    let h = value_to_u32(
        obj.get("height")
            .or_else(|| obj.get("h"))
            .or_else(|| obj.get("points_height"))
            .or_else(|| obj.get("logical_height"))?,
    )?;
    (w > 0 && h > 0).then_some(ScreenSize::new(w, h))
}

fn first_non_empty_str(val: &Value, keys: &[&str]) -> Option<String> {
    let obj = val.as_object()?;
    for key in keys {
        if let Some(s) = non_empty_string(obj.get(*key)) {
            return Some(s);
        }
    }
    None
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

#[allow(clippy::cast_possible_truncation)]
fn value_to_i32(val: &Value) -> Option<i32> {
    if let Some(i) = val.as_i64() {
        return i32::try_from(i).ok();
    }
    let f = val.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    let rounded = f.round();
    if rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX) {
        Some(rounded as i32)
    } else {
        None
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn value_to_u32(val: &Value) -> Option<u32> {
    if let Some(u) = val.as_u64() {
        return u32::try_from(u).ok();
    }
    let f = val.as_f64()?;
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    let rounded = f.round();
    if rounded <= f64::from(u32::MAX) {
        Some(rounded as u32)
    } else {
        None
    }
}

fn is_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_MAGIC.len() && bytes[..PNG_MAGIC.len()] == PNG_MAGIC
}

fn extract_screenshot_bytes(val: &Value) -> Result<Vec<u8>, String> {
    let b64 = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| first_non_empty_str(val, &["png", "png_base64", "pngBase64", "base64", "data"]))
        .ok_or_else(|| "x86sim screenshot payload missing base64 PNG data".to_string())?;
    let clean = b64.strip_prefix("data:image/png;base64,").unwrap_or(&b64);
    decode_base64(clean).map_err(|err| format!("invalid base64 screenshot from x86sim: {err}"))
}

fn run_x86sim_command(bin: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn {}: {err}", bin.display()))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture x86sim stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture x86sim stderr".to_string())?;

    let stdout_thread = thread::spawn(move || read_pipe_bounded(stdout_pipe, MAX_OUTPUT_BYTES));
    let stderr_thread = thread::spawn(move || read_pipe_bounded(stderr_pipe, MAX_OUTPUT_BYTES));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(format!(
                        "x86sim command timed out after {} ms",
                        timeout.as_millis()
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(format!("failed waiting on x86sim process: {err}"));
            }
        }
    };

    let stdout_bytes = stdout_thread
        .join()
        .map_err(|_| "x86sim stdout reader panicked".to_string())??;
    let stderr_bytes = stderr_thread
        .join()
        .map_err(|_| "x86sim stderr reader panicked".to_string())??;

    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("non-zero exit status");
        return Err(format!(
            "x86sim exited with {}: {detail}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string())
        ));
    }

    Ok(stdout)
}

fn read_pipe_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed reading x86sim output: {err}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "x86sim output exceeded maximum size ({max_bytes} bytes)"
        ));
    }
    Ok(buf)
}

fn http_get_json(url: &str, token: Option<&str>, timeout: Duration) -> Result<Value, String> {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut req = agent.get(url);
    if let Some(tok) = token {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let mut resp = req
        .call()
        .map_err(|err| format!("HTTP GET {url} failed: {err}"))?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!(
            "HTTP {status}: redirects are disabled for loopback x86sim endpoints"
        ));
    }
    let body = read_http_body_bounded(resp.body_mut().as_reader())?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", body.trim()));
    }
    serde_json::from_str::<Value>(&body).map_err(|err| format!("invalid JSON from {url}: {err}"))
}

fn http_rpc_request(
    base_url: &str,
    token: Option<&str>,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let url = format!("{base_url}/v1/rpc");
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut req = agent.post(&url).header("Content-Type", "application/json");
    if let Some(tok) = token {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let body_json = json!({
        "method": method,
        "params": params,
    });
    let mut resp = req
        .send_json(&body_json)
        .map_err(|err| format!("HTTP POST {url} failed: {err}"))?;
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!(
            "HTTP {status}: redirects are disabled for loopback x86sim endpoints"
        ));
    }
    let body = read_http_body_bounded(resp.body_mut().as_reader())?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", body.trim()));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|err| format!("invalid JSON response from {url}: {err}"))?;
    unwrap_rpc_envelope(parsed)
}

fn read_http_body_bounded<R: Read>(reader: R) -> Result<String, String> {
    let mut limited = reader.take((MAX_OUTPUT_BYTES as u64).saturating_add(1));
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed reading x86sim HTTP body: {err}"))?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "x86sim HTTP response exceeded {MAX_OUTPUT_BYTES} bytes"
        ));
    }
    String::from_utf8(bytes).map_err(|err| format!("x86sim HTTP body was not valid UTF-8: {err}"))
}

#[cfg(unix)]
fn unix_rpc_request(
    sock_path: &Path,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let path = sock_path.to_path_buf();
    let payload = json!({
        "method": method,
        "params": params,
    });
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = unix_json_line_exchange(&path, &payload, timeout);
        let _ = tx.send(res);
    });
    let val = rx
        .recv_timeout(timeout + Duration::from_millis(200))
        .map_err(|_| {
            format!(
                "x86sim socket {} timed out after {} ms",
                sock_path.display(),
                timeout.as_millis()
            )
        })??;
    unwrap_rpc_envelope(val)
}

#[cfg(not(unix))]
fn unix_rpc_request(
    _sock_path: &Path,
    _method: &str,
    _params: &Value,
    _timeout: Duration,
) -> Result<Value, String> {
    Err("Unix domain sockets are only supported on Linux and macOS".to_string())
}

#[cfg(unix)]
fn unix_json_line_exchange(
    sock_path: &Path,
    request: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(sock_path)
        .map_err(|err| format!("connect {} failed: {err}", sock_path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut line = serde_json::to_string(request)
        .map_err(|err| format!("serialize x86sim request failed: {err}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|err| format!("write to {} failed: {err}", sock_path.display()))?;
    stream
        .flush()
        .map_err(|err| format!("flush {} failed: {err}", sock_path.display()))?;

    let mut reader = BufReader::new(stream).take((MAX_OUTPUT_BYTES as u64).saturating_add(1));
    let mut resp_line = String::new();
    let n = reader
        .read_line(&mut resp_line)
        .map_err(|err| format!("read from {} failed: {err}", sock_path.display()))?;
    if n == 0 {
        return Err(format!(
            "x86sim socket {} closed without response",
            sock_path.display()
        ));
    }
    if resp_line.len() > MAX_OUTPUT_BYTES {
        return Err(format!(
            "x86sim socket response exceeded {MAX_OUTPUT_BYTES} bytes"
        ));
    }
    serde_json::from_str::<Value>(resp_line.trim())
        .map_err(|err| format!("invalid JSON from {}: {err}", sock_path.display()))
}

fn unwrap_rpc_envelope(val: Value) -> Result<Value, String> {
    if let Some(obj) = val.as_object() {
        if obj.get("ok").and_then(Value::as_bool) == Some(false) {
            let msg = obj
                .get("error")
                .and_then(|e| {
                    e.as_str().map(ToString::to_string).or_else(|| {
                        e.get("message")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    })
                })
                .unwrap_or_else(|| "x86sim RPC error".to_string());
            return Err(msg);
        }
        if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .as_str()
                .map(ToString::to_string)
                .or_else(|| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| err.to_string());
            return Err(msg);
        }
        if let Some(result) = obj.get("result") {
            return Ok(result.clone());
        }
    }
    Ok(val)
}

/// RAII wrapper creating a private `0600` temp PNG path removed automatically on drop.
struct PrivateTempPng {
    path: PathBuf,
}

impl PrivateTempPng {
    fn create() -> Result<Self, String> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = TEMP_SHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("phone-cli-x86sim-{pid}-{seq}.png"));
            match open_private_new(&candidate) {
                Ok(_file) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!(
                        "failed to allocate private temp PNG {}: {err}",
                        candidate.display()
                    ));
                }
            }
        }
        Err("failed to allocate unique temporary screenshot file".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempPng {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn open_private_new(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}
