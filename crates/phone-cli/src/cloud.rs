//! Optional `--cloud` backend routing commands to Lusor Cloud Phones.
//!
//! Uses `ureq` against Lusor Cloud's `/v1/devices` and `/v1/interact` endpoints with
//! `LUSOR_API_KEY` (or `~/.lusor/config.json`). Makes zero network calls unless `--cloud`
//! or `phone doctor cloud` is explicitly invoked.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use lusor_drivers::interact::{InteractElement, SnapshotScreen, Target};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::Platform;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::backend::{
    attach_device_aliases, attach_snapshot_screenshot, finalize_screenshot_output,
    format_devices_compact, format_devices_markdown, is_url_target, resolve_app_target,
    scroll_points_for_direction, swipe_points_for_direction, UnifiedDevice,
};
use crate::cli::{
    CdpAction, Direction, GlobalOptions, LongTapSpec, OutputFormat, SnapshotReadMode,
    SnapshotScreenshotSpec, SnapshotSomSpec, SwipeSpec, TapSpec, TargetPlatform, TypeSpec,
};
use crate::device_aliases::{
    canonical_device_key, load_default_device_registry_best_effort, resolve_device_query,
    DeviceLookup, ResolvableDevice,
};
use crate::lease::{
    default_leases_file, enforce_default_device_lease, enforce_device_lease_at,
    precheck_explicit_device_lease, resolve_device_for_lease_token_at,
};
use crate::output::{
    decode_base64, format_snapshot_compact, format_snapshot_markdown, snapshot_to_json, CliError,
    CommandOutput,
};
use crate::session::{
    default_session_key, default_sessions_dir, load_session_optional, save_session,
    PersistedSession, SessionLockGuard,
};

/// Default Lusor Cloud API base URL.
pub const DEFAULT_CLOUD_API_URL: &str = "https://api.lusor.ai";

/// Default Lusor Cloud device WebSocket origin used for `--cloud browser ws`.
pub const DEFAULT_CLOUD_DEVICE_URL: &str = "https://device.lusor.ai";

/// Signup and API key URL shown when `--cloud` or `doctor cloud` has no key configured.
pub const CLOUD_SIGNUP_URL: &str =
    "https://app.lusor.ai?utm_source=phone-cli&utm_medium=cli&utm_campaign=launch";

const CLOUD_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CLOUD_POLL_TIMEOUT: Duration = Duration::from_secs(90);
const CLOUD_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Resolved Lusor Cloud API configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudConfig {
    /// Base origin (e.g. `https://api.lusor.ai`).
    pub api_url: String,
    /// Bearer API key from `LUSOR_API_KEY` or `~/.lusor/config.json`.
    pub api_key: String,
}

/// Resolves the Lusor Cloud API base URL from `LUSOR_API_URL` (default `https://api.lusor.ai`),
/// refusing plaintext HTTP on non-loopback hosts.
///
/// # Errors
///
/// Returns [`CliError`] if `LUSOR_API_URL` is invalid or uses non-loopback HTTP.
pub fn resolve_cloud_api_url() -> Result<String, CliError> {
    let raw = std::env::var("LUSOR_API_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CLOUD_API_URL.to_string());
    validate_cloud_api_url(&raw)
}

/// Validates a cloud API base URL, allowing `https://` everywhere and `http://` only on loopback.
///
/// # Errors
///
/// Returns [`CliError`] if the URL is malformed or sends credentials over plaintext HTTP.
pub fn validate_cloud_api_url(raw: &str) -> Result<String, CliError> {
    let parsed = Url::parse(raw).map_err(|err| {
        CliError::bad_request(
            "bad_request",
            format!("invalid LUSOR_API_URL \"{raw}\": {err}"),
        )
    })?;
    let host = parsed.host_str().unwrap_or("");
    let is_loopback = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => Ok(raw.trim_end_matches('/').to_string()),
        "http" if is_loopback => Ok(raw.trim_end_matches('/').to_string()),
        "http" => Err(CliError::bad_request(
            "insecure_url",
            format!("refusing non-loopback HTTP LUSOR_API_URL ({raw}); use https://"),
        )),
        scheme => Err(CliError::bad_request(
            "bad_request",
            format!("unsupported LUSOR_API_URL scheme \"{scheme}\"; expected https"),
        )),
    }
}

/// Reads a Lusor API key from `LUSOR_API_KEY` or `~/.lusor/config.json`.
#[must_use]
pub fn load_cloud_api_key() -> Option<String> {
    if let Ok(raw) = std::env::var("LUSOR_API_KEY") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let path = PathBuf::from(home).join(".lusor").join("config.json");
    let raw = fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    parsed
        .get("apiKey")
        .or_else(|| parsed.get("api_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Resolves full [`CloudConfig`], returning an actionable `unauthorized` error with signup URL if missing.
///
/// # Errors
///
/// Returns [`CliError`] when `LUSOR_API_KEY` is missing or `LUSOR_API_URL` is invalid.
pub fn resolve_cloud_config() -> Result<CloudConfig, CliError> {
    let api_url = resolve_cloud_api_url()?;
    let Some(api_key) = load_cloud_api_key() else {
        return Err(CliError::runtime(
            "unauthorized",
            format!(
                "LUSOR_API_KEY is not set (or add apiKey to ~/.lusor/config.json). Get an API key at {CLOUD_SIGNUP_URL}"
            ),
        )
        .with_hint(format!("export LUSOR_API_KEY=<key>  # {CLOUD_SIGNUP_URL}")));
    };
    Ok(CloudConfig { api_url, api_key })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudDeviceRecord {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    paused: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct CloudDevicesEnvelope {
    data: Vec<CloudDeviceRecord>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudInteractStartResponse {
    id: String,
    #[serde(default, alias = "device_id")]
    device_id: Option<String>,
    #[serde(default)]
    device: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudInteractStatus {
    #[serde(default)]
    success: bool,
    status: String,
    #[serde(default, alias = "device_id")]
    device_id: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    recording_url: Option<String>,
}

fn cloud_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(CLOUD_HTTP_TIMEOUT))
        .build()
        .new_agent()
}

/// Fetches cloud devices from `GET /v1/devices`.
///
/// # Errors
///
/// Returns [`CliError`] on auth, transport, or response parsing failures.
pub fn fetch_cloud_devices(cfg: &CloudConfig) -> Result<Vec<UnifiedDevice>, CliError> {
    let url = format!("{}/v1/devices", cfg.api_url);
    let mut resp = cloud_agent()
        .get(&url)
        .header("Authorization", &format!("Bearer {}", cfg.api_key))
        .header("Accept", "application/json")
        .call()
        .map_err(|err| {
            CliError::runtime("cloud_error", format!("GET /v1/devices failed: {err}"))
        })?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if status == 401 || status == 403 {
        return Err(CliError::runtime(
            "unauthorized",
            format!("Lusor Cloud rejected LUSOR_API_KEY (HTTP {status}); check your key at {CLOUD_SIGNUP_URL}"),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(CliError::runtime(
            "cloud_error",
            format!(
                "GET /v1/devices returned HTTP {status}: {}",
                extract_cloud_err(&body)
            ),
        ));
    }
    let parsed: CloudDevicesEnvelope = serde_json::from_str(&body).map_err(|err| {
        CliError::runtime("cloud_error", format!("invalid /v1/devices JSON: {err}"))
    })?;
    let devices = parsed
        .data
        .into_iter()
        .map(|d| {
            let platform: &'static str = match d.platform.as_deref() {
                Some("ios" | "iphone") => "ios",
                _ => "android",
            };
            let state = if d.paused == Some(true) {
                "paused".to_string()
            } else if d.connected {
                "connected".to_string()
            } else {
                "offline".to_string()
            };
            let ready = d.connected && d.paused != Some(true);
            UnifiedDevice {
                id: d.id,
                platform,
                form_factor: None,
                device_os: None,
                state,
                transport: d.tier.or_else(|| Some("cloud".to_string())),
                name: d.name.clone(),
                alias: None,
                model: d.name,
                ios_version: None,
                driver: "cloud".to_string(),
                ready,
                recovery_hint: None,
            }
        })
        .collect();
    Ok(devices)
}

fn reject_macos_cloud_target(global: &GlobalOptions) -> Result<(), CliError> {
    if global.platform == Some(TargetPlatform::MacOs)
        || (global.platform.is_none()
            && crate::backend::device_resolves_to_macos(global.device.as_deref()))
    {
        return Err(CliError::bad_request(
            "unsupported_cloud_platform",
            "--platform macos / -d macos targets a local macOS host and cannot be combined with --cloud; use --platform ios or --platform android for Lusor Cloud phones",
        ));
    }
    Ok(())
}

/// Runs `phone --cloud devices`.
///
/// # Errors
///
/// Returns [`CliError`] if auth or `/v1/devices` fails.
pub fn run_cloud_devices(global: &GlobalOptions) -> Result<CommandOutput, CliError> {
    reject_macos_cloud_target(global)?;
    let cfg = resolve_cloud_config()?;
    let mut devices = fetch_cloud_devices(&cfg)?;
    if let Some(plat) = global.platform {
        let want = plat.as_str();
        devices.retain(|d| d.platform == want);
    }
    let registry = load_default_device_registry_best_effort();
    attach_device_aliases(&mut devices, &registry);
    let text = match global.output_format() {
        OutputFormat::Markdown => format_devices_markdown(&devices),
        OutputFormat::Compact | OutputFormat::Json => format_devices_compact(&devices),
    };
    Ok(CommandOutput::ok(
        text,
        json!({
            "mode": "cloud",
            "devices": devices
        }),
    ))
}

struct ResolvedCloudDevice {
    id: String,
    platform: Option<TargetPlatform>,
}

fn parse_cloud_platform(raw: &str) -> Option<TargetPlatform> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ios" | "iphone" => Some(TargetPlatform::Ios),
        "android" => Some(TargetPlatform::Android),
        _ => None,
    }
}

fn resolve_cloud_device_and_platform(
    cfg: &CloudConfig,
    query: &str,
) -> Result<ResolvedCloudDevice, CliError> {
    let registry = load_default_device_registry_best_effort();
    if let Ok(devices) = fetch_cloud_devices(cfg) {
        let resolvable: Vec<ResolvableDevice> =
            devices.iter().map(UnifiedDevice::to_resolvable).collect();
        let id = match resolve_device_query(query, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) | DeviceLookup::MatchedStoredAlias { id, .. } => id,
            DeviceLookup::NotFound => query.trim().to_string(),
        };
        let platform = devices
            .iter()
            .find(|d| canonical_device_key(&d.id) == canonical_device_key(&id))
            .and_then(|d| parse_cloud_platform(d.platform));
        return Ok(ResolvedCloudDevice { id, platform });
    }
    let id = registry
        .resolve_alias(query)
        .map_or_else(|| query.trim().to_string(), |entry| entry.id.clone());
    Ok(ResolvedCloudDevice { id, platform: None })
}

fn resolve_cloud_device_target(cfg: &CloudConfig, query: &str) -> Result<String, CliError> {
    resolve_cloud_device_and_platform(cfg, query).map(|resolved| resolved.id)
}

fn lookup_cloud_device_platform(cfg: &CloudConfig, device_id: &str) -> Option<TargetPlatform> {
    let want = canonical_device_key(device_id);
    let devices = fetch_cloud_devices(cfg).ok()?;
    devices
        .iter()
        .find(|d| canonical_device_key(&d.id) == want)
        .and_then(|d| parse_cloud_platform(d.platform))
}

/// Builds a `/v1/interact` `direct` action payload for a `tap` command.
#[must_use]
pub fn build_cloud_tap_action(spec: &TapSpec) -> Value {
    match &spec.target {
        Target::Ref { r#ref, seq } => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_string(), json!("tap"));
            obj.insert("ref".to_string(), json!(r#ref));
            if let Some(s) = seq {
                obj.insert("seq".to_string(), json!(s));
            }
            Value::Object(obj)
        }
        Target::Coords(p) => json!({ "type": "tap", "x": p.x, "y": p.y }),
        Target::Selector(sel) => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_string(), json!("tap"));
            obj.insert(sel.kind.as_str().to_string(), json!(sel.value));
            if let Some(i) = sel.index {
                obj.insert("index".to_string(), json!(i));
            }
            Value::Object(obj)
        }
    }
}

/// Builds a `/v1/interact` `direct` action payload for a `long-tap` command.
#[must_use]
pub fn build_cloud_long_tap_action(spec: &LongTapSpec) -> Value {
    let mut obj = match &spec.target {
        Target::Ref { r#ref, seq } => {
            let mut m = serde_json::Map::new();
            m.insert("type".to_string(), json!("longTap"));
            m.insert("ref".to_string(), json!(r#ref));
            if let Some(s) = seq {
                m.insert("seq".to_string(), json!(s));
            }
            m
        }
        Target::Coords(p) => {
            let mut m = serde_json::Map::new();
            m.insert("type".to_string(), json!("longTap"));
            m.insert("x".to_string(), json!(p.x));
            m.insert("y".to_string(), json!(p.y));
            m
        }
        Target::Selector(sel) => {
            let mut m = serde_json::Map::new();
            m.insert("type".to_string(), json!("longTap"));
            m.insert(sel.kind.as_str().to_string(), json!(sel.value));
            if let Some(i) = sel.index {
                m.insert("index".to_string(), json!(i));
            }
            m
        }
    };
    obj.insert("durationMs".to_string(), json!(spec.duration_ms));
    Value::Object(obj)
}

/// Builds one or more `/v1/interact` `direct` actions for a `type` command.
#[must_use]
pub fn build_cloud_type_actions(spec: &TypeSpec) -> Value {
    let primary = match &spec.target {
        Some(Target::Ref { r#ref, seq }) => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".to_string(), json!("fill"));
            obj.insert("ref".to_string(), json!(r#ref));
            if let Some(s) = seq {
                obj.insert("seq".to_string(), json!(s));
            }
            obj.insert("text".to_string(), json!(spec.text));
            obj.insert("clear".to_string(), json!(spec.clear));
            Value::Object(obj)
        }
        Some(Target::Selector(sel)) => {
            let mut sel_obj = serde_json::Map::new();
            sel_obj.insert(sel.kind.as_str().to_string(), json!(sel.value));
            if let Some(i) = sel.index {
                sel_obj.insert("index".to_string(), json!(i));
            }
            json!({
                "type": "fill",
                "selector": Value::Object(sel_obj),
                "text": spec.text,
                "clear": spec.clear,
            })
        }
        Some(Target::Coords(_)) | None => json!({
            "type": "type",
            "text": spec.text,
            "clear": spec.clear,
        }),
    };

    if spec.submit {
        json!([primary, { "type": "key", "key": "Enter" }])
    } else {
        primary
    }
}

/// Builds a `/v1/interact` `direct` action for a `press` command.
///
/// # Errors
///
/// Returns [`CliError`] for keys not exposed by Cloud `direct` turns.
pub fn build_cloud_press_action(key: &str) -> Result<Value, CliError> {
    match key {
        "home" => Ok(json!({ "type": "home" })),
        "back" => Ok(json!({ "type": "back" })),
        "recent" => Ok(json!({ "type": "recent" })),
        "enter" => Ok(json!({ "type": "key", "key": "Enter" })),
        "backspace" => Ok(json!({ "type": "key", "key": "Backspace" })),
        "tab" => Ok(json!({ "type": "key", "key": "Tab" })),
        "escape" => Ok(json!({ "type": "key", "key": "Escape" })),
        "up" => Ok(json!({ "type": "key", "key": "ArrowUp" })),
        "down" => Ok(json!({ "type": "key", "key": "ArrowDown" })),
        "left" => Ok(json!({ "type": "key", "key": "ArrowLeft" })),
        "right" => Ok(json!({ "type": "key", "key": "ArrowRight" })),
        "search" => Ok(json!({ "type": "key", "key": "Search" })),
        "volume-up" => Ok(json!({ "type": "key", "keyCode": 24 })),
        "volume-down" => Ok(json!({ "type": "key", "keyCode": 25 })),
        "power" => Ok(json!({ "type": "key", "keyCode": 26 })),
        other => {
            if let Some(code) = lusor_drivers::adb::android_keycode_for_name(other) {
                Ok(json!({ "type": "key", "keyCode": code }))
            } else {
                Err(CliError::bad_request(
                    "unsupported_key",
                    format!("unsupported cloud key \"{other}\""),
                ))
            }
        }
    }
}

/// Resolves a cloud `open` target for `platform`, preserving URLs and explicit
/// package/bundle IDs (targets containing `.`) unchanged while mapping friendly
/// app names (such as `settings` or `safari`) via [`resolve_app_target`].
#[must_use]
pub fn resolve_cloud_open_target(target: &str, platform: Platform) -> String {
    let trimmed = target.trim();
    if is_url_target(trimmed) || trimmed.contains('.') {
        return trimmed.to_string();
    }
    resolve_app_target(trimmed, platform)
}

/// Builds a `/v1/interact` `direct` action for an `open` command.
#[must_use]
pub fn build_cloud_open_action(target: &str) -> Value {
    if is_url_target(target) {
        json!({ "type": "openUrl", "url": target })
    } else {
        json!({ "type": "openApp", "app": target })
    }
}

/// Builds a `/v1/interact` `direct` action for an `open` command on `platform`,
/// resolving friendly app names while preserving URLs and explicit package/bundle IDs.
#[must_use]
pub fn build_cloud_open_action_for_platform(target: &str, platform: Platform) -> Value {
    let resolved = resolve_cloud_open_target(target, platform);
    build_cloud_open_action(&resolved)
}

/// Formats a non-2xx `POST /v1/interact` error, attaching an actionable hint when
/// an `openApp` request is rejected with HTTP 400 (for example an unrecognized bare app name).
#[must_use]
pub fn format_cloud_interact_http_error(
    http_status: u16,
    resp_text: &str,
    direct: &Value,
) -> CliError {
    let err_detail = extract_cloud_err(resp_text);
    let mut err = CliError::runtime(
        "cloud_error",
        format!("POST /v1/interact returned HTTP {http_status}: {err_detail}"),
    );
    if http_status == 400 && direct.get("type").and_then(Value::as_str) == Some("openApp") {
        let app = direct
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let hint = if app.is_empty() {
            "pass the full package or bundle ID (e.g. `com.android.settings` or `com.apple.Preferences`) or run `phone apps`".to_string()
        } else {
            format!(
                "\"{app}\" was not recognized as a package or bundle ID; pass the full package/bundle ID (e.g. `com.android.settings` or `com.apple.Preferences`) or run `phone apps`"
            )
        };
        err = err.with_hint(hint);
    }
    err
}

/// Builds the full `POST /v1/interact` or `POST /v1/interact/{id}` request body.
#[must_use]
pub fn build_cloud_interact_body(
    device: Option<&str>,
    is_continuation: bool,
    direct: Value,
) -> Value {
    let mut obj = serde_json::Map::new();
    if !is_continuation {
        if let Some(dev) = device {
            obj.insert("device".to_string(), json!(dev));
        }
    }
    obj.insert("direct".to_string(), direct);
    Value::Object(obj)
}

/// Parses a `SnapshotScreen` out of a Cloud `/v1/interact` `output` JSON string.
#[must_use]
pub fn parse_cloud_snapshot_output(output: &str) -> Option<SnapshotScreen> {
    let parsed: Value = serde_json::from_str(output).ok()?;
    let root = parsed
        .get("screen")
        .filter(|v| v.get("elements").is_some() && v.get("seq").is_some())
        .or_else(|| {
            parsed
                .get("result")
                .and_then(|r| r.get("screen"))
                .filter(|v| v.get("elements").is_some() && v.get("seq").is_some())
        })
        .unwrap_or(&parsed);

    let seq = root.get("seq").and_then(Value::as_u64)?;
    let elems_val = root.get("elements").and_then(Value::as_array)?;
    let mut elements = Vec::with_capacity(elems_val.len());
    for item in elems_val {
        if let Ok(el) = serde_json::from_value::<InteractElement>(item.clone()) {
            elements.push(el);
        }
    }
    let size = root
        .get("size")
        .or_else(|| root.get("screen"))
        .and_then(|s| {
            let w = s.get("width")?.as_u64()?;
            let h = s.get("height")?.as_u64()?;
            Some(ScreenSize::new(
                u32::try_from(w).ok()?,
                u32::try_from(h).ok()?,
            ))
        });
    let app = root
        .get("app")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Some(SnapshotScreen {
        seq,
        size,
        app,
        elements,
        formatted: None,
    })
}

fn normalize_concrete_cloud_device_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
        .map(ToString::to_string)
}

fn extract_cloud_assigned_device_id(
    start_device: Option<&str>,
    status: &CloudInteractStatus,
) -> Option<String> {
    if let Some(id) = normalize_concrete_cloud_device_id(status.device_id.as_deref())
        .or_else(|| normalize_concrete_cloud_device_id(status.device.as_deref()))
        .or_else(|| normalize_concrete_cloud_device_id(start_device))
    {
        return Some(id);
    }
    let out = status.output.as_deref()?;
    let parsed: Value = serde_json::from_str(out).ok()?;
    let candidate = parsed
        .get("deviceId")
        .or_else(|| parsed.get("device_id"))
        .or_else(|| parsed.get("result").and_then(|r| r.get("deviceId")))
        .or_else(|| parsed.get("result").and_then(|r| r.get("device_id")))
        .and_then(Value::as_str);
    normalize_concrete_cloud_device_id(candidate)
}

fn resolve_unique_ready_cloud_device(
    cfg: &CloudConfig,
    platform: Option<TargetPlatform>,
) -> Option<(String, TargetPlatform)> {
    let mut devices = fetch_cloud_devices(cfg).ok()?;
    if let Some(plat) = platform {
        let want = plat.as_str();
        devices.retain(|d| d.platform == want);
    }
    devices.retain(|d| d.ready);
    if devices.len() == 1 {
        let id = normalize_concrete_cloud_device_id(Some(&devices[0].id))?;
        let dev_platform =
            parse_cloud_platform(devices[0].platform).unwrap_or(TargetPlatform::Android);
        Some((id, dev_platform))
    } else {
        None
    }
}

fn dispatch_cloud_direct(
    global: &GlobalOptions,
    direct: Value,
) -> Result<(CloudInteractStatus, PersistedSession), CliError> {
    let prechecked_key = precheck_explicit_device_lease(global)?;
    let cfg = resolve_cloud_config()?;
    let sessions_dir = default_sessions_dir();
    let leases_path = default_leases_file();
    dispatch_cloud_direct_at(
        &cfg,
        global,
        direct,
        &sessions_dir,
        &leases_path,
        prechecked_key.as_deref(),
    )
}

pub(crate) fn dispatch_cloud_direct_at(
    cfg: &CloudConfig,
    global: &GlobalOptions,
    direct: Value,
    sessions_dir: &Path,
    leases_path: &Path,
    prechecked_key: Option<&str>,
) -> Result<(CloudInteractStatus, PersistedSession), CliError> {
    dispatch_cloud_direct_with_at(
        cfg,
        global,
        false,
        |_| direct,
        sessions_dir,
        leases_path,
        prechecked_key,
    )
}

#[allow(clippy::too_many_lines)]
fn dispatch_cloud_direct_with_at<F>(
    cfg: &CloudConfig,
    global: &GlobalOptions,
    needs_platform: bool,
    build_direct: F,
    sessions_dir: &Path,
    leases_path: &Path,
    prechecked_key: Option<&str>,
) -> Result<(CloudInteractStatus, PersistedSession), CliError>
where
    F: FnOnce(Platform) -> Value,
{
    let (resolved_device, device_platform) = match global.device.as_deref() {
        Some(raw) => {
            let resolved = resolve_cloud_device_and_platform(cfg, raw)?;
            (Some(resolved.id), resolved.platform)
        }
        None => (None, None),
    };
    if let Some(dev_id) = resolved_device.as_deref() {
        let resolved_key = canonical_device_key(dev_id);
        if prechecked_key != Some(resolved_key.as_str()) {
            enforce_device_lease_at(
                leases_path,
                dev_id,
                global.lease.as_deref(),
                global.wait_secs.unwrap_or(0),
            )?;
        }
    }
    reject_macos_cloud_target(global)?;
    let session_device_key = resolved_device.as_deref().unwrap_or("default");
    let platform = global
        .platform
        .or(device_platform)
        .unwrap_or(TargetPlatform::Android);
    let session_key = global
        .session
        .clone()
        .unwrap_or_else(|| default_session_key(true, platform, session_device_key));
    let _lock = SessionLockGuard::acquire(sessions_dir, &session_key)?;

    let mut session = match load_session_optional(sessions_dir, &session_key)? {
        Some(existing)
            if existing.cloud
                && (resolved_device.is_none() || existing.device == session_device_key) =>
        {
            existing
        }
        _ => PersistedSession {
            key: session_key.clone(),
            platform,
            device: session_device_key.to_string(),
            endpoint: None,
            cloud: true,
            cloud_task_id: None,
            seq: 0,
            snapshot: None,
            screen_size: None,
        },
    };

    let mut effective_device = resolved_device
        .clone()
        .or_else(|| normalize_concrete_cloud_device_id(Some(&session.device)));
    let mut resolved_platform = global.platform.or(device_platform);

    if effective_device.is_none() {
        if let Some(tok) = global
            .lease
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(leased_dev) = resolve_device_for_lease_token_at(leases_path, tok)? {
                effective_device = Some(leased_dev);
            } else {
                return Err(CliError::runtime(
                    "lease_not_found",
                    "provided --lease token does not match any active cloud device lease (expired or released)",
                )
                .with_hint("re-acquire with `phone lease acquire -d <device>` before retrying"));
            }
        } else if let Some((dev_id, dev_platform)) =
            resolve_unique_ready_cloud_device(cfg, global.platform)
        {
            effective_device = Some(dev_id);
            if resolved_platform.is_none() {
                resolved_platform = Some(dev_platform);
            }
        }
    }

    if needs_platform && resolved_platform.is_none() {
        if let Some(dev_id) = effective_device.as_deref() {
            resolved_platform = lookup_cloud_device_platform(cfg, dev_id);
        }
    }

    if let Some(plat) = resolved_platform {
        session.platform = plat;
    }

    if let Some(dev_id) = effective_device.as_deref() {
        // INVARIANT: recheck lease against the concrete cloud device ID after acquiring the session lock.
        enforce_device_lease_at(
            leases_path,
            dev_id,
            global.lease.as_deref(),
            global.wait_secs.unwrap_or(0),
        )?;
        session.device = dev_id.to_string();
    }

    let effective_platform = resolved_platform
        .unwrap_or(session.platform)
        .as_mobile_platform()
        .unwrap_or(Platform::Android);
    let direct = build_direct(effective_platform);

    let status = send_and_poll_interact(
        cfg,
        effective_device.as_deref(),
        &mut session,
        direct,
        global,
        leases_path,
    )?;

    if let Some(out) = &status.output {
        if let Some(screen) = parse_cloud_snapshot_output(out) {
            session.seq = session.seq.max(screen.seq);
            session.snapshot = Some(screen);
        }
    }
    save_session(sessions_dir, &session)?;

    if status.status == "failed" || status.status == "cancelled" || !status.success {
        let err_msg = status
            .error
            .clone()
            .unwrap_or_else(|| format!("cloud interact turn {}", status.status));
        if let Some(out) = &status.output {
            if let Ok(parsed) = serde_json::from_str::<Value>(out) {
                let code = parsed
                    .get("code")
                    .or_else(|| parsed.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if code == "stale_ref" || err_msg.contains("stale_ref") {
                    let fresh = parse_cloud_snapshot_output(out);
                    return Err(CliError {
                        exit_code: crate::output::EXIT_RUNTIME,
                        code: "stale_ref".to_string(),
                        message: err_msg,
                        screen: fresh.map(Box::new),
                        hint: Some("reselect a ref from the fresh snapshot and retry".to_string()),
                    });
                }
            }
        }
        return Err(CliError::runtime("cloud_interact_failed", err_msg));
    }

    Ok((status, session))
}

#[allow(clippy::too_many_lines)]
fn send_and_poll_interact(
    cfg: &CloudConfig,
    device: Option<&str>,
    session: &mut PersistedSession,
    direct: Value,
    global: &GlobalOptions,
    leases_path: &Path,
) -> Result<CloudInteractStatus, CliError> {
    let agent = cloud_agent();
    let auth = format!("Bearer {}", cfg.api_key);
    let is_continuation = session.cloud_task_id.is_some();
    let endpoint = match &session.cloud_task_id {
        Some(task_id) => format!("{}/v1/interact/{task_id}", cfg.api_url),
        None => format!("{}/v1/interact", cfg.api_url),
    };
    let body = build_cloud_interact_body(device, is_continuation, direct.clone());

    let mut resp = agent
        .post(&endpoint)
        .header("Authorization", &auth)
        .header("Accept", "application/json")
        .send_json(&body)
        .map_err(|err| {
            CliError::runtime("cloud_error", format!("POST {endpoint} failed: {err}"))
        })?;
    let http_status = resp.status().as_u16();
    let resp_text = resp.body_mut().read_to_string().unwrap_or_default();

    if is_continuation && (http_status == 404 || http_status == 410) {
        session.cloud_task_id = None;
        let retry_device = device
            .map(ToString::to_string)
            .or_else(|| normalize_concrete_cloud_device_id(Some(&session.device)));
        if let Some(dev_id) = retry_device.as_deref() {
            enforce_device_lease_at(
                leases_path,
                dev_id,
                global.lease.as_deref(),
                global.wait_secs.unwrap_or(0),
            )?;
        }
        return send_and_poll_interact(
            cfg,
            retry_device.as_deref(),
            session,
            direct,
            global,
            leases_path,
        );
    }
    if http_status == 401 || http_status == 403 {
        return Err(CliError::runtime(
            "unauthorized",
            format!("Lusor Cloud rejected LUSOR_API_KEY (HTTP {http_status}); check your key at {CLOUD_SIGNUP_URL}"),
        ));
    }
    if !(200..300).contains(&http_status) {
        return Err(format_cloud_interact_http_error(
            http_status,
            &resp_text,
            &direct,
        ));
    }

    let started: CloudInteractStartResponse = serde_json::from_str(&resp_text).map_err(|err| {
        CliError::runtime(
            "cloud_error",
            format!("invalid POST /v1/interact response: {err}"),
        )
    })?;
    let start_device = normalize_concrete_cloud_device_id(started.device_id.as_deref())
        .or_else(|| normalize_concrete_cloud_device_id(started.device.as_deref()));
    if let Some(assigned) = start_device.as_deref() {
        let already_checked =
            device.is_some_and(|d| canonical_device_key(d) == canonical_device_key(assigned));
        if !already_checked {
            enforce_device_lease_at(
                leases_path,
                assigned,
                global.lease.as_deref(),
                global.wait_secs.unwrap_or(0),
            )?;
        }
        session.device = assigned.to_string();
    }
    session.cloud_task_id = Some(started.id.clone());

    let poll_url = format!("{}/v1/interact/{}", cfg.api_url, started.id);
    let deadline = Instant::now() + CLOUD_POLL_TIMEOUT;
    loop {
        let mut poll_resp = agent
            .get(&poll_url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .call()
            .map_err(|err| {
                CliError::runtime("cloud_error", format!("GET /v1/interact failed: {err}"))
            })?;
        let p_status = poll_resp.status().as_u16();
        let p_body = poll_resp.body_mut().read_to_string().unwrap_or_default();
        if !(200..300).contains(&p_status) {
            return Err(CliError::runtime(
                "cloud_error",
                format!(
                    "GET /v1/interact returned HTTP {p_status}: {}",
                    extract_cloud_err(&p_body)
                ),
            ));
        }
        let parsed: CloudInteractStatus = serde_json::from_str(&p_body).map_err(|err| {
            CliError::runtime("cloud_error", format!("invalid /v1/interact status: {err}"))
        })?;
        if parsed.status != "processing" {
            if let Some(assigned) =
                extract_cloud_assigned_device_id(start_device.as_deref(), &parsed)
            {
                let checked_target = start_device.as_deref().or(device);
                let already_checked = checked_target
                    .is_some_and(|d| canonical_device_key(d) == canonical_device_key(&assigned));
                if !already_checked {
                    enforce_device_lease_at(
                        leases_path,
                        &assigned,
                        global.lease.as_deref(),
                        global.wait_secs.unwrap_or(0),
                    )?;
                }
                session.device = assigned;
            }
            return Ok(parsed);
        }
        if Instant::now() >= deadline {
            return Err(CliError::runtime(
                "timeout",
                format!("cloud interact task {} timed out", started.id),
            ));
        }
        thread::sleep(CLOUD_POLL_INTERVAL);
    }
}

/// Runs `phone --cloud snapshot` honoring `--format`, optional `--screenshot`, and optional `--som`.
///
/// # Errors
///
/// Returns [`CliError`] on auth, Cloud API, screenshot, or `SoM` rendering failure.
pub fn run_cloud_snapshot(
    global: &GlobalOptions,
    interactive: bool,
    read: SnapshotReadMode,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
) -> Result<CommandOutput, CliError> {
    run_cloud_snapshot_with_format(
        global,
        interactive,
        read,
        global.output_format(),
        false,
        screenshot,
        som,
    )
}

/// Runs `phone --cloud read` (Markdown by default unless overridden by `--format`/`--json`),
/// with optional simultaneous `--screenshot` and `--som`.
///
/// # Errors
///
/// Returns [`CliError`] on auth, Cloud API, screenshot, or `SoM` rendering failure.
pub fn run_cloud_read(
    global: &GlobalOptions,
    interactive: bool,
    read: SnapshotReadMode,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
) -> Result<CommandOutput, CliError> {
    run_cloud_snapshot_with_format(
        global,
        interactive,
        read,
        global.read_output_format(),
        true,
        screenshot,
        som,
    )
}

fn extract_cloud_read_mode(output: Option<&str>) -> Option<String> {
    let raw = output?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    parsed
        .get("read")
        .or_else(|| parsed.get("readMode"))
        .or_else(|| parsed.get("screen").and_then(|s| s.get("read")))
        .or_else(|| parsed.get("screen").and_then(|s| s.get("readMode")))
        .or_else(|| parsed.get("result").and_then(|r| r.get("read")))
        .or_else(|| parsed.get("result").and_then(|r| r.get("readMode")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn validate_cloud_snapshot_options(
    read: SnapshotReadMode,
    som: Option<&SnapshotSomSpec>,
) -> Result<(), CliError> {
    if som.is_some() {
        return Err(CliError::bad_request(
            "unsupported_cloud_option",
            "--som is not supported with --cloud because Cloud state and screenshot requests are separate captures and cannot guarantee atomic frame alignment; use local `phone snapshot --som` or a single-frame capture",
        ));
    }
    if read != SnapshotReadMode::Tree {
        return Err(CliError::bad_request(
            "unsupported_cloud_option",
            format!(
                "--read {} is a local vision option and is not supported with --cloud; omit --read on --cloud to use the server's configured read mode",
                read.as_str()
            ),
        ));
    }
    Ok(())
}

fn run_cloud_snapshot_with_format(
    global: &GlobalOptions,
    interactive: bool,
    read: SnapshotReadMode,
    format: OutputFormat,
    include_markdown_field: bool,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
) -> Result<CommandOutput, CliError> {
    validate_cloud_snapshot_options(read, som)?;
    let (status, session) = dispatch_cloud_direct(global, json!({ "type": "state" }))?;
    let server_read = extract_cloud_read_mode(status.output.as_deref());
    let screen_opt = session.snapshot;
    let mut output = if let Some(screen) = &screen_opt {
        let text = match format {
            OutputFormat::Markdown => format_snapshot_markdown(screen, interactive),
            OutputFormat::Compact | OutputFormat::Json => {
                format_snapshot_compact(screen, interactive)
            }
        };
        let mut payload = snapshot_to_json(screen, interactive);
        if let Value::Object(map) = &mut payload {
            map.insert("mode".to_string(), json!("cloud"));
            if let Some(read_mode) = server_read {
                map.insert("read".to_string(), json!(read_mode));
            }
            map.insert("interactive".to_string(), json!(interactive));
            map.insert("format".to_string(), json!(format.as_str()));
            if include_markdown_field || format == OutputFormat::Markdown {
                map.insert(
                    "markdown".to_string(),
                    json!(format_snapshot_markdown(screen, interactive)),
                );
            }
            if let Some(id) = session.cloud_task_id {
                map.insert("taskId".to_string(), json!(id));
            }
        }
        CommandOutput::ok(text, payload)
    } else {
        let raw_out = status.output.unwrap_or_default();
        let mut payload = json!({
            "mode": "cloud",
            "output": raw_out,
            "taskId": session.cloud_task_id,
        });
        if let (Some(read_mode), Value::Object(map)) = (server_read, &mut payload) {
            map.insert("read".to_string(), json!(read_mode));
        }
        CommandOutput::ok(raw_out, payload)
    };

    if let Some(shot_spec) = screenshot {
        let png_bytes = fetch_cloud_screenshot_png(global)?;
        attach_snapshot_screenshot(&mut output, session.seq, &png_bytes, shot_spec)?;
    }

    Ok(output)
}

/// Runs `phone --cloud tap`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, auth, or Cloud API failure.
pub fn run_cloud_tap(global: &GlobalOptions, spec: &TapSpec) -> Result<CommandOutput, CliError> {
    let action = build_cloud_tap_action(spec);
    let (status, session) = dispatch_cloud_direct(global, action)?;
    let label = match &spec.target {
        Target::Ref { r#ref, .. } => r#ref.clone(),
        Target::Coords(p) => format!("({}, {})", p.x, p.y),
        Target::Selector(sel) => format!("{} \"{}\"", sel.kind.as_str(), sel.value),
    };
    Ok(CommandOutput::ok(
        format!("ok: tapped {label} (cloud)"),
        json!({
            "mode": "cloud",
            "action": "tap",
            "taskId": session.cloud_task_id,
            "recordingUrl": status.recording_url,
        }),
    ))
}

/// Runs `phone --cloud long-tap`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, auth, or Cloud API failure.
pub fn run_cloud_long_tap(
    global: &GlobalOptions,
    spec: &LongTapSpec,
) -> Result<CommandOutput, CliError> {
    let action = build_cloud_long_tap_action(spec);
    let (status, session) = dispatch_cloud_direct(global, action)?;
    let label = match &spec.target {
        Target::Ref { r#ref, .. } => r#ref.clone(),
        Target::Coords(p) => format!("({}, {})", p.x, p.y),
        Target::Selector(sel) => format!("{} \"{}\"", sel.kind.as_str(), sel.value),
    };
    Ok(CommandOutput::ok(
        format!("ok: long-tapped {label} ({}ms, cloud)", spec.duration_ms),
        json!({
            "mode": "cloud",
            "action": "longTap",
            "durationMs": spec.duration_ms,
            "taskId": session.cloud_task_id,
            "recordingUrl": status.recording_url,
        }),
    ))
}

/// Runs `phone --cloud type`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, auth, or Cloud API failure.
pub fn run_cloud_type(global: &GlobalOptions, spec: &TypeSpec) -> Result<CommandOutput, CliError> {
    let actions = build_cloud_type_actions(spec);
    let (status, session) = dispatch_cloud_direct(global, actions)?;
    Ok(CommandOutput::ok(
        "ok: typed text (cloud)",
        json!({
            "mode": "cloud",
            "action": "type",
            "clear": spec.clear,
            "submit": spec.submit,
            "taskId": session.cloud_task_id,
            "recordingUrl": status.recording_url,
        }),
    ))
}

/// Runs `phone --cloud swipe`.
///
/// # Errors
///
/// Returns [`CliError`] on auth or Cloud API failure.
pub fn run_cloud_swipe(
    global: &GlobalOptions,
    spec: &SwipeSpec,
) -> Result<CommandOutput, CliError> {
    let screen = ScreenSize::new(1080, 2400);
    let (start, end, duration_ms) = match spec {
        SwipeSpec::Coords {
            start,
            end,
            duration_ms,
        } => (*start, *end, *duration_ms),
        SwipeSpec::Directed {
            direction,
            duration_ms,
        } => {
            let (s, e) = swipe_points_for_direction(*direction, screen, 0.65);
            (s, e, *duration_ms)
        }
    };
    let action = json!({
        "type": "swipe",
        "startX": start.x,
        "startY": start.y,
        "endX": end.x,
        "endY": end.y,
        "durationMs": duration_ms,
    });
    let (_, session) = dispatch_cloud_direct(global, action)?;
    Ok(CommandOutput::ok(
        format!(
            "ok: swiped ({},{})->({},{}) (cloud)",
            start.x, start.y, end.x, end.y
        ),
        json!({
            "mode": "cloud",
            "action": "swipe",
            "start": { "x": start.x, "y": start.y },
            "end": { "x": end.x, "y": end.y },
            "durationMs": duration_ms,
            "taskId": session.cloud_task_id,
        }),
    ))
}

/// Runs `phone --cloud scroll`.
///
/// # Errors
///
/// Returns [`CliError`] on auth or Cloud API failure.
pub fn run_cloud_scroll(
    global: &GlobalOptions,
    direction: Direction,
    amount: f64,
) -> Result<CommandOutput, CliError> {
    let screen = ScreenSize::new(1080, 2400);
    let (start, end) = scroll_points_for_direction(direction, screen, amount);
    let action = json!({
        "type": "swipe",
        "startX": start.x,
        "startY": start.y,
        "endX": end.x,
        "endY": end.y,
        "durationMs": 350,
    });
    let (_, session) = dispatch_cloud_direct(global, action)?;
    Ok(CommandOutput::ok(
        format!("ok: scrolled {} (cloud)", direction.as_str()),
        json!({
            "mode": "cloud",
            "action": "scroll",
            "direction": direction.as_str(),
            "amount": amount,
            "taskId": session.cloud_task_id,
        }),
    ))
}

/// Runs `phone --cloud press`.
///
/// # Errors
///
/// Returns [`CliError`] on unsupported key, auth, or Cloud API failure.
pub fn run_cloud_press(global: &GlobalOptions, key: &str) -> Result<CommandOutput, CliError> {
    let action = build_cloud_press_action(key)?;
    let (_, session) = dispatch_cloud_direct(global, action)?;
    Ok(CommandOutput::ok(
        format!("ok: pressed {key} (cloud)"),
        json!({
            "mode": "cloud",
            "action": "press",
            "key": key,
            "taskId": session.cloud_task_id,
        }),
    ))
}

/// Runs `phone --cloud open`.
///
/// # Errors
///
/// Returns [`CliError`] on auth or Cloud API failure.
pub fn run_cloud_open(global: &GlobalOptions, target: &str) -> Result<CommandOutput, CliError> {
    let prechecked_key = precheck_explicit_device_lease(global)?;
    let cfg = resolve_cloud_config()?;
    let sessions_dir = default_sessions_dir();
    let leases_path = default_leases_file();
    run_cloud_open_at(
        &cfg,
        global,
        target,
        &sessions_dir,
        &leases_path,
        prechecked_key.as_deref(),
    )
}

pub(crate) fn run_cloud_open_at(
    cfg: &CloudConfig,
    global: &GlobalOptions,
    target: &str,
    sessions_dir: &Path,
    leases_path: &Path,
    prechecked_key: Option<&str>,
) -> Result<CommandOutput, CliError> {
    let trimmed = target.trim();
    let needs_platform = !is_url_target(trimmed) && !trimmed.contains('.');
    let mut resolved_target = trimmed.to_string();
    let (_, session) = dispatch_cloud_direct_with_at(
        cfg,
        global,
        needs_platform,
        |platform| {
            resolved_target = resolve_cloud_open_target(trimmed, platform);
            build_cloud_open_action(&resolved_target)
        },
        sessions_dir,
        leases_path,
        prechecked_key,
    )?;
    Ok(CommandOutput::ok(
        format!("ok: opened {resolved_target} (cloud)"),
        json!({
            "mode": "cloud",
            "action": "open",
            "target": resolved_target,
            "taskId": session.cloud_task_id,
        }),
    ))
}

fn fetch_cloud_screenshot_png(global: &GlobalOptions) -> Result<Vec<u8>, CliError> {
    reject_macos_cloud_target(global)?;
    let (status, _) = dispatch_cloud_direct(global, json!({ "type": "screenshot" }))?;
    let raw_out = status.output.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw_out).unwrap_or(Value::String(raw_out));
    let screenshot_val = parsed
        .get("screenshot")
        .or_else(|| parsed.get("data"))
        .and_then(Value::as_str)
        .or_else(|| parsed.as_str())
        .ok_or_else(|| {
            CliError::runtime(
                "screenshot_error",
                "cloud screenshot response contained no image data",
            )
        })?;

    if let Some(b64) = screenshot_val.strip_prefix("data:image/png;base64,") {
        decode_base64(b64).map_err(|e| CliError::runtime("screenshot_error", e))
    } else if screenshot_val.starts_with("https://") || screenshot_val.starts_with("http://") {
        let mut resp = cloud_agent()
            .get(screenshot_val)
            .call()
            .map_err(|e| CliError::runtime("screenshot_error", format!("download failed: {e}")))?;
        resp.body_mut()
            .read_to_vec()
            .map_err(|e| CliError::runtime("screenshot_error", format!("read failed: {e}")))
    } else {
        decode_base64(screenshot_val).map_err(|e| CliError::runtime("screenshot_error", e))
    }
}

/// Runs `phone --cloud screenshot`.
///
/// # Errors
///
/// Returns [`CliError`] on auth, Cloud API, or download failure.
pub fn run_cloud_screenshot(
    global: &GlobalOptions,
    path: Option<&str>,
    base64_flag: bool,
) -> Result<CommandOutput, CliError> {
    let png_bytes = fetch_cloud_screenshot_png(global)?;
    finalize_screenshot_output(&png_bytes, path, base64_flag)
}

/// Builds the Lusor Cloud browser CDP WebSocket endpoint for `device_id`.
///
/// Defaults to `wss://device.lusor.ai` when `explicit_api_url` is unset (or matches
/// [`DEFAULT_CLOUD_API_URL`]), while preserving any custom `LUSOR_API_URL` origin.
#[must_use]
pub fn build_cloud_browser_ws_url(explicit_api_url: Option<&str>, device_id: &str) -> String {
    let origin = match explicit_api_url.map(|s| s.trim().trim_end_matches('/')) {
        Some(raw) if !raw.is_empty() && raw != DEFAULT_CLOUD_API_URL => raw,
        _ => DEFAULT_CLOUD_DEVICE_URL,
    };
    let ws_base = origin
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    format!("{ws_base}/v1/devices/{device_id}/browser/cdp")
}

/// Runs `phone --cloud browser` (alias `phone --cloud cdp`) returning the Cloud CDP WebSocket URL.
///
/// # Errors
///
/// Returns [`CliError`] if `--device` is omitted or auth fails.
pub fn run_cloud_cdp(
    global: &GlobalOptions,
    action: &CdpAction,
) -> Result<CommandOutput, CliError> {
    reject_macos_cloud_target(global)?;
    let prechecked_key = precheck_explicit_device_lease(global)?;
    let cfg = resolve_cloud_config()?;
    let raw_device = global.device.as_deref().ok_or_else(|| {
        CliError::bad_request(
            "device_required",
            "pass --device <cloud-device-id> for `phone --cloud browser`",
        )
    })?;
    let device_id = resolve_cloud_device_target(&cfg, raw_device)?;
    if prechecked_key.as_deref() != Some(canonical_device_key(&device_id).as_str()) {
        enforce_default_device_lease(&device_id, global)?;
    }
    let explicit_env = std::env::var("LUSOR_API_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ws_url = build_cloud_browser_ws_url(
        explicit_env.as_deref().map(|_| cfg.api_url.as_str()),
        &device_id,
    );

    match action {
        CdpAction::Ws { .. } => Ok(CommandOutput::ok(
            format!("{ws_url}\nheader: Authorization: Bearer $LUSOR_API_KEY"),
            json!({
                "mode": "cloud",
                "protocol": "cdp",
                "device": device_id,
                "wsUrl": ws_url,
                "authHeader": "Authorization: Bearer $LUSOR_API_KEY",
            }),
        )),
        _ => Err(CliError::bad_request(
            "unsupported",
            format!(
                "connect directly to {ws_url} with `Authorization: Bearer $LUSOR_API_KEY` (use `phone --cloud browser ws` to print the endpoint)"
            ),
        )),
    }
}

fn extract_cloud_err(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("message")
            .or_else(|| val.get("error"))
            .and_then(Value::as_str)
        {
            return msg.to_string();
        }
    }
    body.chars().take(200).collect()
}
