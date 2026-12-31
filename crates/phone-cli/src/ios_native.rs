//! Native iOS backend trait and pluggable driver adapters.
//!
//! Defines [`IosNativeBackend`] with [`InProcessIosNativeDriver`] wired directly to
//! `lusor-ios-native` for zero-Xcode iOS 27+ control over USB, Wi-Fi, and Tailscale.
//! [`ExternalIosDriver`] keeps the `PHONE_IOS_DRIVER_BIN` override available for mock or
//! external binary tests, while [`WdaIosAdapter`] supports explicit `--wda-url`
//! (`WebDriverAgent` over tunnel, `iproxy`, or iOS Simulator).

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lusor_drivers::interact::{InteractElement, Point, RawScreen};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_drivers::wda::{normalize_wda_url, parse_wda_a11y_tree, WdaClient, WdaStatus};
use lusor_format::{app_id_for, Platform};
use lusor_ios_native::webinspector::{parse_target_frame, wrap_target_message, TargetFrame};
use lusor_ios_native::{
    same_udid, Button, ConnectOptions, DeviceConnection, DeviceEntry, DeviceSummary, DoctorReport,
    RemoteDoctorReport, RemoteIosHost, RemotePairOutcome, RemotePairingRecord, RemotePairingStore,
    Session, SwipeOpts, WebInspectorClient, WebTarget, WifiEnableReport,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::is_url_target;
use crate::browser_bridge::{BridgeShutdown, WebInspectorTransport};
use crate::device_aliases::{
    load_default_device_registry_best_effort, record_wifi_enabled_best_effort,
};
use crate::output::decode_base64;

/// Environment variable naming an explicit paired iOS 27+ `RemotePairing` host (`<ip-or-host>[:port]`).
pub const IOS_HOST_ENV: &str = "PHONE_CLI_IOS_HOST";

const DEFAULT_WDA_URL: &str = "http://127.0.0.1:8100";
/// Minimum tap hold duration enforced by WDA (`/gestures/longPress`) and `lusor-ios-native` (`swipe.rs`).
pub const IOS_MIN_TAP_HOLD_MS: u32 = 50;
const WDA_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
const WDA_SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(15);
/// Screenshot routes tried in order on a `WebDriverAgent` base URL.
///
/// The Lusor iOS runner serves screenshots on `/vision/screenshot` and answers
/// every route outside its allowlist with HTTP 403, while a stock
/// `WebDriverAgent` reached through `--wda-url` serves `/screenshot`.
const WDA_SCREENSHOT_PATHS: [&str; 2] = ["/vision/screenshot", "/screenshot"];
const WDA_OPEN_URL_PRIMARY_PATH: &str = "/inputs/open_url";
const WDA_OPEN_URL_FALLBACK_PATH: &str = "/url";
const WDA_ALLOWLIST_ERROR_MARKER: &str = "outside the Lusor endpoint allowlist";
const WEBINSPECTOR_TARGET_WAIT: Duration = Duration::from_secs(3);
const WEBINSPECTOR_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const SAFARI_LAUNCH_SETTLE: Duration = Duration::from_millis(400);

/// Common iOS system app aliases mapped to Apple bundle identifiers.
pub const IOS_APP_ALIASES: &[(&str, &str)] = &[
    ("settings", "com.apple.Preferences"),
    ("safari", "com.apple.mobilesafari"),
    ("messages", "com.apple.MobileSMS"),
    ("photos", "com.apple.mobileslideshow"),
    ("notes", "com.apple.mobilenotes"),
    ("calendar", "com.apple.mobilecal"),
    ("maps", "com.apple.Maps"),
    ("phone", "com.apple.mobilephone"),
    ("mail", "com.apple.mobilemail"),
    ("clock", "com.apple.mobiletimer"),
    ("calculator", "com.apple.calculator"),
    ("app-store", "com.apple.AppStore"),
    ("appstore", "com.apple.AppStore"),
];

/// An iOS device reported by an [`IosNativeBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IosDeviceInfo {
    /// Device UDID, serial, or WDA endpoint URL.
    pub id: String,
    /// Human-readable device name or model when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Hardware model identifier when reported (for example `iPhone16,2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Connection or readiness state (`ready`, `device`, `unpaired`, `ios 26.6.2 (run phone wda start)`, ...).
    pub state: String,
    /// Transport (`usb`, `wifi`, `tailscale`, `tunnel`, `simulator`, `wda`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// iOS version string when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_version: Option<String>,
    /// Driver source (`native` or `wda`).
    pub driver: String,
    /// Whether this device is immediately ready for commands without extra setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    /// Optional actionable next step when `ready == Some(false)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_hint: Option<String>,
}

/// Diagnostic summary returned by [`IosNativeBackend::doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IosDoctorStatus {
    /// Whether the backend is ready to drive an iOS device.
    pub ok: bool,
    /// Driver name (`native` or `wda`).
    pub driver: String,
    /// Human-readable status summary.
    pub detail: String,
    /// Optional remediation hint when not ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// Request forwarded to [`IosNativeBackend::cdp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IosCdpRequest {
    /// Subcommand (`tabs`, `ws`, `eval`, `url`, or `call`).
    pub action: String,
    /// Optional expression (`eval`), target URL (`url`), or JSON-RPC method (`call`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
    /// Optional JSON object parameters for `call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    /// Optional tab identifier or 0-based index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    /// Optional local port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// Mapped native iOS action for a `phone press <key>` input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IosPressAction {
    /// Hardware button dispatched via [`Session::press_button`].
    Button(Button),
    /// Keyboard key dispatched via [`Session::press_key`].
    Key(&'static str),
}

/// Unified native iOS control contract implemented by native iOS 27 drivers and WDA adapters.
pub trait IosNativeBackend {
    /// Lists discoverable iOS devices (USB, Wi-Fi, Tailscale, tunnel, or simulator).
    ///
    /// # Errors
    ///
    /// Returns an error description when device discovery fails.
    fn list_devices(&self) -> Result<Vec<IosDeviceInfo>, String>;

    /// Reports driver readiness and actionable setup diagnostics.
    fn doctor(&self) -> IosDoctorStatus;

    /// Reports driver readiness scoped to an optional device UDID.
    fn doctor_for(&self, _device: Option<&str>) -> IosDoctorStatus {
        self.doctor()
    }

    /// Captures the current accessibility tree and screen bounds.
    ///
    /// # Errors
    ///
    /// Returns an error description when capturing the UI tree fails.
    fn snapshot(&mut self, device: Option<&str>) -> Result<RawScreen, String>;

    /// Taps a screen coordinate in points.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn tap(&mut self, device: Option<&str>, point: Point) -> Result<(), String>;

    /// Taps a screen coordinate in points and holds contact for `hold_ms` milliseconds.
    ///
    /// Returns `Ok(Some(effective_hold_ms))` when a hold was applied (clamped to the driver's
    /// minimum hold duration, e.g. `50 ms` on WDA and `lusor-ios-native`), or `Ok(None)` when
    /// the driver fell back to a plain tap without honoring `hold_ms`. Defaults to a stationary
    /// press-and-hold via [`Self::swipe`].
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn tap_with_hold(
        &mut self,
        device: Option<&str>,
        point: Point,
        hold_ms: u32,
    ) -> Result<Option<u32>, String> {
        let effective_ms = hold_ms.max(IOS_MIN_TAP_HOLD_MS);
        self.swipe(device, point, point, effective_ms)?;
        Ok(Some(effective_ms))
    }

    /// Types text into the focused field, optionally clearing existing contents first.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn type_text(&mut self, device: Option<&str>, text: &str, clear: bool) -> Result<(), String>;

    /// Swipes from `start` to `end` over `duration_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn swipe(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String>;

    /// Dispatches a multi-point touch path when natively supported by the iOS driver.
    ///
    /// Returns `Ok(true)` when intermediate waypoints were dispatched continuously, or `Ok(false)`
    /// when the transport only supports 2-point swipes and dispatched `first -> last`.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn swipe_waypoints(
        &mut self,
        device: Option<&str>,
        waypoints: &[lusor_drivers::humanize::SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        let (Some(first), Some(last)) = (waypoints.first(), waypoints.last()) else {
            return Ok(true);
        };
        self.swipe(device, first.point, last.point, fallback_duration_ms.max(1))?;
        Ok(false)
    }

    /// Performs a guarded flick-catch gesture (`swipe_catch`) when natively supported by the iOS
    /// driver (`lusor-ios-native` stop-before-lift hold or WDA `catch_after_ms`/`catch_hold_ms`).
    ///
    /// Returns `Ok(None)` when the backend has no native catch primitive so the caller runs the
    /// host-side fallback.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn swipe_catch(
        &mut self,
        _device: Option<&str>,
        _start: Point,
        _end: Point,
        _opts: lusor_drivers::humanize::SwipeCatchOpts,
    ) -> Result<Option<lusor_drivers::humanize::SwipeCatchOutcome>, String> {
        Ok(None)
    }

    /// Presses a named key (`home`, `enter`, `backspace`, `tab`, `escape`, arrow keys,
    /// `volume-up`, `volume-down`, `power`).
    ///
    /// # Errors
    ///
    /// Returns an error description on unsupported key or driver failure.
    fn press_key(&mut self, device: Option<&str>, key: &str) -> Result<(), String>;

    /// Launches an app by alias or bundle identifier, or opens a URL.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn open_app(&mut self, device: Option<&str>, app_or_url: &str) -> Result<(), String>;

    /// Captures a PNG screenshot and returns raw PNG bytes.
    ///
    /// # Errors
    ///
    /// Returns an error description on driver failure.
    fn screenshot(&mut self, device: Option<&str>) -> Result<Vec<u8>, String>;

    /// Runs a Web Inspector / CDP inspection subcommand (`tabs`, `ws`, `eval`, `url`).
    ///
    /// # Errors
    ///
    /// Returns an error description when CDP/Web Inspector is unavailable or fails.
    fn cdp(&mut self, device: Option<&str>, request: &IosCdpRequest) -> Result<Value, String>;
}

/// Maps a common iOS app alias (such as `settings`, `notes`, or `app-store`) to its bundle ID.
#[must_use]
pub fn ios_app_alias(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    IOS_APP_ALIASES
        .iter()
        .find_map(|(alias, bundle)| (*alias == lower).then_some(*bundle))
}

/// Resolves an iOS `open` target (alias, catalog app name, raw bundle ID, or URL).
#[must_use]
pub fn resolve_ios_app_target(target: &str) -> String {
    let trimmed = target.trim();
    if is_url_target(trimmed) {
        return trimmed.to_string();
    }
    if let Some(bundle) = ios_app_alias(trimmed) {
        return bundle.to_string();
    }
    if let Some(bundle) = app_id_for(trimmed, Platform::Ios) {
        return bundle.to_string();
    }
    trimmed.to_string()
}

/// Maps a CLI press key name into a native iOS hardware button or keyboard key action.
///
/// # Errors
///
/// Returns an error description if the key is unsupported on native iOS.
pub fn map_ios_press_action(key: &str) -> Result<IosPressAction, String> {
    match key.trim().to_ascii_lowercase().as_str() {
        "home" => Ok(IosPressAction::Button(Button::Home)),
        "volume-up" | "volume_up" | "vol-up" | "volup" => {
            Ok(IosPressAction::Button(Button::VolumeUp))
        }
        "volume-down" | "volume_down" | "vol-down" | "voldown" => {
            Ok(IosPressAction::Button(Button::VolumeDown))
        }
        "power" | "lock" => Ok(IosPressAction::Button(Button::Lock)),
        "enter" | "return" | "search" | "dpad_center" | "dpad-center" | "dpadcenter"
        | "select" | "ok" => Ok(IosPressAction::Key("enter")),
        "backspace" | "delete" | "del" => Ok(IosPressAction::Key("backspace")),
        "tab" => Ok(IosPressAction::Key("tab")),
        "escape" | "esc" => Ok(IosPressAction::Key("escape")),
        "up" | "arrow-up" | "arrow_up" | "arrowup" | "dpad_up" | "dpad-up" => {
            Ok(IosPressAction::Key("up"))
        }
        "down" | "arrow-down" | "arrow_down" | "arrowdown" | "dpad_down" | "dpad-down" => {
            Ok(IosPressAction::Key("down"))
        }
        "left" | "arrow-left" | "arrow_left" | "arrowleft" | "dpad_left" | "dpad-left" => {
            Ok(IosPressAction::Key("left"))
        }
        "right" | "arrow-right" | "arrow_right" | "arrowright" | "dpad_right" | "dpad-right" => {
            Ok(IosPressAction::Key("right"))
        }
        "back" => Err(
            "iOS has no hardware back button; tap an in-app Back button by ref or swipe right from the left edge"
                .to_string(),
        ),
        "recent" | "recents" | "app_switcher" | "app-switcher" => Err(
            "app switcher key is not supported on native iOS; use `phone press home` or `phone open <app>`"
                .to_string(),
        ),
        other => Err(format!("unsupported iOS key \"{other}\"")),
    }
}

/// Parses and validates an `--ios-host` / `PHONE_CLI_IOS_HOST` target (`<ip-or-host>[:port]`).
///
/// Defaults the port to `49152` when omitted.
///
/// # Errors
///
/// Returns an error description when `raw` is malformed or contains invalid characters.
pub fn parse_ios_host(raw: &str) -> Result<RemoteIosHost, String> {
    lusor_ios_native::parse_remote_ios_host(raw).map_err(|e| e.message)
}

/// Resolves an iOS `RemotePairing` host from an explicit CLI/MCP value or `PHONE_CLI_IOS_HOST`.
///
/// # Errors
///
/// Returns an error description when the configured host value is invalid.
pub fn resolve_ios_host(explicit: Option<&str>) -> Result<Option<RemoteIosHost>, String> {
    if let Some(raw) = explicit {
        return parse_ios_host(raw).map(Some);
    }
    if let Ok(env_val) = std::env::var(IOS_HOST_ENV) {
        if !env_val.trim().is_empty() {
            return parse_ios_host(&env_val).map(Some);
        }
    }
    Ok(None)
}

/// Converts a saved [`RemotePairingRecord`] into [`IosDeviceInfo`].
///
/// When `active_endpoint` is `Some`, the record is marked ready for the targeted `--ios-host`.
/// When `None`, the record is listed passively with an explicit `--ios-host` connect hint so it
/// does not hijack implicit local device auto-selection.
#[must_use]
pub fn ios_device_from_remote_record(
    record: &RemotePairingRecord,
    active_endpoint: Option<&RemoteIosHost>,
) -> IosDeviceInfo {
    let ep_display = active_endpoint
        .map(RemoteIosHost::normalized)
        .or_else(|| record.endpoint().map(|ep| ep.normalized()));
    let state = match &ep_display {
        Some(ep) => format!("remote ({ep})"),
        None => "remote (paired)".to_string(),
    };
    let (ready, recovery_hint) = if active_endpoint.is_some() {
        (Some(true), None)
    } else {
        let hint = record.cli_host().map_or_else(
            || format!("Connect with --device {} --ios-host <ip>", record.udid),
            |host| format!("Connect with --ios-host {host}"),
        );
        (Some(false), Some(hint))
    };
    IosDeviceInfo {
        id: record.udid.clone(),
        name: record.name.clone().or_else(|| record.model.clone()),
        model: record.model.clone(),
        state,
        transport: Some("remote-pairing".to_string()),
        ios_version: None,
        driver: "native".to_string(),
        ready,
        recovery_hint,
    }
}

/// Converts a single [`lusor_ios_native::DeviceEntry`] into [`IosDeviceInfo`].
#[must_use]
pub fn ios_device_from_entry(entry: &DeviceEntry) -> IosDeviceInfo {
    let transport = match &entry.connection {
        DeviceConnection::Usb => "usb".to_string(),
        DeviceConnection::Network { .. } => "wifi".to_string(),
        DeviceConnection::Unknown { description } if !description.is_empty() => description.clone(),
        DeviceConnection::Unknown { .. } => "unknown".to_string(),
    };
    IosDeviceInfo {
        id: entry.udid.clone(),
        name: None,
        model: None,
        state: "device".to_string(),
        transport: Some(transport),
        ios_version: None,
        driver: "native".to_string(),
        ready: None,
        recovery_hint: None,
    }
}

/// Converts a bounded lockdown [`DeviceSummary`] into [`IosDeviceInfo`] with platform-aware
/// readiness state and remediation guidance.
#[must_use]
pub fn ios_device_from_summary_for_os(summary: &DeviceSummary, is_macos: bool) -> IosDeviceInfo {
    let transport = match &summary.connection {
        DeviceConnection::Usb => "usb".to_string(),
        DeviceConnection::Network { .. } => "wifi".to_string(),
        DeviceConnection::Unknown { description } if !description.is_empty() => description.clone(),
        DeviceConnection::Unknown { .. } => "unknown".to_string(),
    };
    let name = summary.name.clone().or_else(|| summary.model.clone());

    let (state, ready, recovery_hint) = if summary.ios_supported == Some(false) {
        let ver = summary.ios_version.as_deref().unwrap_or("pre-27");
        let st = if is_macos {
            format!("ios {ver} (run phone wda start)")
        } else {
            format!("ios {ver} (needs WDA)")
        };
        let hint = if is_macos {
            "Run `phone wda start` to launch WebDriverAgent for this pre-iOS 27 iPhone, or pass --wda-url <url>."
        } else {
            "Pre-iOS 27 iPhones require WebDriverAgent; run `phone wda start` on a Mac and pass --wda-url <url>, or use --cloud."
        };
        (st, Some(false), Some(hint.to_string()))
    } else if !summary.paired {
        (
            "unpaired".to_string(),
            Some(false),
            Some("Unlock the iPhone and tap Trust on connect.".to_string()),
        )
    } else if summary.developer_mode == Some(false) {
        (
            "developer_mode_off".to_string(),
            Some(false),
            Some(
                "Enable Settings > Privacy & Security > Developer Mode on the iPhone.".to_string(),
            ),
        )
    } else if summary.ios_supported == Some(true) {
        ("ready".to_string(), Some(true), None)
    } else {
        ("device".to_string(), Some(true), None)
    };

    IosDeviceInfo {
        id: summary.udid.clone(),
        name,
        model: summary.model.clone(),
        state,
        transport: Some(transport),
        ios_version: summary.ios_version.clone(),
        driver: "native".to_string(),
        ready,
        recovery_hint,
    }
}

/// Converts a [`DeviceSummary`] into [`IosDeviceInfo`] for the current host OS.
#[must_use]
pub fn ios_device_from_summary(summary: &DeviceSummary) -> IosDeviceInfo {
    ios_device_from_summary_for_os(summary, cfg!(target_os = "macos"))
}

/// Converts and deduplicates [`DeviceEntry`] rows by UDID, preferring USB over Wi-Fi.
#[must_use]
pub fn ios_devices_from_entries(entries: &[DeviceEntry]) -> Vec<IosDeviceInfo> {
    let mut deduped: Vec<IosDeviceInfo> = Vec::with_capacity(entries.len());
    for entry in entries {
        let info = ios_device_from_entry(entry);
        if let Some(existing) = deduped.iter_mut().find(|d| same_udid(&d.id, &info.id)) {
            if entry.is_usb() && existing.transport.as_deref() != Some("usb") {
                *existing = info;
            }
        } else {
            deduped.push(info);
        }
    }
    deduped
}

/// Converts a [`lusor_ios_native::DoctorReport`] into [`IosDoctorStatus`].
#[must_use]
pub fn ios_doctor_from_report(report: &DoctorReport) -> IosDoctorStatus {
    ios_doctor_from_report_for_os(report, cfg!(target_os = "macos"))
}

/// Converts a [`lusor_ios_native::DoctorReport`] into [`IosDoctorStatus`] with platform-aware
/// remediation guidance for pre-iOS 27 devices.
#[must_use]
pub fn ios_doctor_from_report_for_os(report: &DoctorReport, is_macos: bool) -> IosDoctorStatus {
    if !report.usbmuxd_reachable {
        return IosDoctorStatus {
            ok: false,
            driver: "native".to_string(),
            detail: format!("built-in iOS 27+ driver active; {}", report.summary),
            fix: Some(
                "Start usbmuxd (built-in on macOS; `usbmuxd` service on Linux; Apple Mobile Device Service on Windows), pair over Wi-Fi or Tailscale with `phone devices pair-remote <host>` and `--ios-host <host>`, or pass --wda-url <url>."
                    .to_string(),
            ),
        };
    }

    if report.devices.is_empty() {
        return IosDoctorStatus {
            ok: false,
            driver: "native".to_string(),
            detail: format!("built-in iOS 27+ driver active; {}", report.summary),
            fix: Some(if is_macos {
                "Connect an iOS 27+ iPhone over USB or Wi-Fi, pair over Wi-Fi/Tailscale with `phone devices pair-remote <host>` and `--ios-host <host>`, run `phone wda start` (iOS 26) or `phone wda start --simulator`, or pass --wda-url <url>."
                    .to_string()
            } else {
                "Connect an iOS 27+ iPhone over USB or Wi-Fi, pair over Wi-Fi/Tailscale with `phone devices pair-remote <host>` and `--ios-host <host>`, or pass --wda-url <url>."
                    .to_string()
            }),
        };
    }

    let device_notes: Vec<String> = report
        .devices
        .iter()
        .map(|d| {
            let label = d
                .device_name
                .as_deref()
                .or(d.model.as_deref())
                .unwrap_or(&d.udid);
            let ver = d.ios_version.as_deref().unwrap_or("unknown");
            let transport = match &d.connection {
                DeviceConnection::Usb => "usb",
                DeviceConnection::Network { .. } => "wifi",
                DeviceConnection::Unknown { .. } => "unknown",
            };
            format!("{label} (iOS {ver}, {transport})")
        })
        .collect();

    let detail = format!(
        "built-in iOS 27+ driver: {} [{}]",
        report.summary,
        device_notes.join("; ")
    );

    let has_pre_ios27 = report
        .devices
        .iter()
        .any(|d| d.ios_supported == Some(false));

    let fix = if report.ready {
        None
    } else {
        let mut issues: Vec<String> = Vec::new();
        for dev in &report.devices {
            for issue in &dev.issues {
                if !issues.contains(issue) {
                    issues.push(issue.clone());
                }
            }
        }
        if has_pre_ios27 {
            let wda_hint = if is_macos {
                "Run `phone wda start` on this Mac to auto-build and launch WebDriverAgent for pre-iOS 27 iPhones, or pass --wda-url <url>."
            } else {
                "Pre-iOS 27 iPhones require WebDriverAgent; run `phone wda start` on a Mac and pass --wda-url <url>, or use --cloud."
            };
            if !issues.iter().any(|item| item == wda_hint) {
                issues.push(wda_hint.to_string());
            }
        }
        if issues.is_empty() {
            Some(
                "Verify pairing and Developer Mode on your iPhone, then rerun `phone doctor ios`."
                    .to_string(),
            )
        } else {
            let mut joined = String::new();
            for item in &issues {
                if !joined.is_empty() {
                    if !joined.ends_with(['.', '!', '?']) {
                        joined.push('.');
                    }
                    joined.push(' ');
                }
                joined.push_str(item);
            }
            Some(joined)
        }
    };

    IosDoctorStatus {
        ok: report.ready,
        driver: "native".to_string(),
        detail,
        fix,
    }
}

/// Converts a [`WebTarget`] into the JSON tab shape emitted by `phone cdp tabs`.
#[must_use]
pub fn web_target_to_tab_json(target: &WebTarget) -> Value {
    json!({
        "id": target.target_id(),
        "appId": target.app_id,
        "bundleId": target.app_bundle_id,
        "appName": target.app_name,
        "pageId": target.page_id,
        "title": target.title,
        "url": target.url,
        "type": target.target_type,
        "inspectable": target.is_inspectable(),
    })
}

/// Selects a [`WebTarget`] by exact `<appId>:<pageId>`, 0-based index, `pageId`, or Safari default.
///
/// # Errors
///
/// Returns an error if no inspectable target exists or `selector` matches none.
pub fn select_web_target<'a>(
    targets: &'a [WebTarget],
    selector: Option<&str>,
) -> Result<&'a WebTarget, String> {
    let inspectable: Vec<&WebTarget> = targets.iter().filter(|t| t.is_inspectable()).collect();
    if inspectable.is_empty() {
        return Err(
            "no inspectable Safari or WebView tabs found; open a page and enable Settings > Apps > Safari > Advanced > Web Inspector"
                .to_string(),
        );
    }

    if let Some(sel) = selector {
        if let Some(found) = inspectable.iter().find(|t| t.target_id() == sel) {
            return Ok(found);
        }
        if let Ok(idx) = sel.parse::<usize>() {
            if let Some(found) = inspectable.get(idx) {
                return Ok(found);
            }
        }
        if let Ok(page_id) = sel.parse::<u64>() {
            if let Some(found) = inspectable.iter().find(|t| t.page_id == page_id) {
                return Ok(found);
            }
        }
        return Err(format!("tab \"{sel}\" not found; run `phone browser tabs`"));
    }

    if let Some(safari) = select_safari_target(targets) {
        return Ok(safari);
    }
    Ok(inspectable
        .iter()
        .copied()
        .find(|t| t.uses_target_routing())
        .unwrap_or(inspectable[0]))
}

fn select_safari_target(targets: &[WebTarget]) -> Option<&WebTarget> {
    targets
        .iter()
        .find(|t| {
            t.is_inspectable()
                && t.app_bundle_id == "com.apple.mobilesafari"
                && t.uses_target_routing()
                && !t.url.is_empty()
        })
        .or_else(|| {
            targets
                .iter()
                .find(|t| t.is_inspectable() && t.app_bundle_id == "com.apple.mobilesafari")
        })
}

/// Extracts the JS result value from a `WebKit` Inspector `Runtime.evaluate` reply frame.
///
/// # Errors
///
/// Returns an error if the page threw a JavaScript exception.
pub fn extract_webinspector_eval_value(message: &Value) -> Result<Value, String> {
    let result = message.get("result").unwrap_or(message);
    if let Some(exc) = result.get("exceptionDetails") {
        return Err(format!("JavaScript exception: {exc}"));
    }
    if result.get("wasThrown").and_then(Value::as_bool) == Some(true) {
        let desc = result
            .pointer("/result/description")
            .or_else(|| result.pointer("/result/value"))
            .and_then(Value::as_str)
            .map_or_else(|| result.to_string(), ToString::to_string);
        return Err(format!("JavaScript exception: {desc}"));
    }
    if let Some(val) = result.pointer("/result/value") {
        return Ok(val.clone());
    }
    if let Some(desc) = result
        .pointer("/result/description")
        .and_then(Value::as_str)
    {
        return Ok(Value::String(desc.to_string()));
    }
    Ok(Value::Null)
}

struct ActiveNativeSession {
    requested_udid: Option<String>,
    remote_host: Option<RemoteIosHost>,
    session: Session,
    webinspector: Option<WebInspectorClient>,
}

impl ActiveNativeSession {
    fn close_all(mut self) -> impl std::future::Future<Output = ()> {
        if let Some(client) = self.webinspector.take() {
            client.close();
        }
        self.session.close()
    }
}

/// Built-in in-process zero-Xcode iOS 27+ driver backed directly by `lusor-ios-native`.
pub struct InProcessIosNativeDriver {
    rt: tokio::runtime::Runtime,
    session: Option<ActiveNativeSession>,
}

impl fmt::Debug for InProcessIosNativeDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InProcessIosNativeDriver")
            .field("connected", &self.session.is_some())
            .field(
                "udid",
                &self.session.as_ref().map(|s| s.session.phone.udid.as_str()),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for InProcessIosNativeDriver {
    fn drop(&mut self) {
        if let Some(active) = self.session.take() {
            self.rt.block_on(active.close_all());
        }
    }
}

impl InProcessIosNativeDriver {
    /// Creates a new in-process native iOS 27+ driver with a dedicated Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the Tokio runtime cannot be initialized.
    pub fn new() -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| format!("failed to initialize iOS async runtime: {err}"))?;
        Ok(Self { rt, session: None })
    }

    /// Long-presses a screen coordinate in points for `duration_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error description on connect or HID failure.
    pub fn long_press(
        &mut self,
        device: Option<&str>,
        point: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        self.long_press_on(device, None, point, duration_ms)
    }

    /// Long-presses a screen coordinate in points, optionally targeting an explicit `RemotePairing` host.
    ///
    /// # Errors
    ///
    /// Returns an error description on connect or HID failure.
    pub fn long_press_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        point: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.long_press(f64::from(point.x), f64::from(point.y), duration_ms))
            .map_err(|e| e.to_string())
    }

    /// Lists installed apps (bundle identifiers and display names) on the connected iOS 27+ device.
    ///
    /// # Errors
    ///
    /// Returns an error description on connect or service query failure.
    pub fn list_installed_apps_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
    ) -> Result<Vec<lusor_ios_native::InstalledApp>, String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.list_installed_apps())
            .map_err(|e| e.to_string())
    }

    /// Returns `true` when `bundle_id` is installed on the connected iOS 27+ device.
    ///
    /// # Errors
    ///
    /// Returns an error description on connect or service query failure.
    pub fn is_app_installed_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        bundle_id: &str,
    ) -> Result<bool, String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.is_app_installed(bundle_id))
            .map_err(|e| e.to_string())
    }

    /// Uninstalls `bundle_id` on the connected iOS 27+ device via `installation_proxy` / `CoreDevice`.
    ///
    /// # Errors
    ///
    /// Returns an error description on connect or uninstall failure.
    pub fn uninstall_app_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        bundle_id: &str,
    ) -> Result<(), String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.uninstall_app(bundle_id))
            .map_err(|e| e.to_string())
    }

    /// Opens or reuses the live `WebInspector` RSD client and wraps it as a
    /// [`LiveWebInspectorTransport`] for [`crate::browser_bridge::BrowserBridgeServer`].
    ///
    /// # Errors
    ///
    /// Returns an error description if connecting to the iPhone or `WebInspector` fails.
    pub fn open_webinspector_transport(
        &mut self,
        device: Option<&str>,
    ) -> Result<Arc<LiveWebInspectorTransport>, String> {
        self.open_webinspector_transport_on(device, None)
    }

    /// Opens or reuses the live `WebInspector` RSD client, optionally over `RemotePairing`.
    ///
    /// # Errors
    ///
    /// Returns an error description if connecting to the iPhone or `WebInspector` fails.
    pub fn open_webinspector_transport_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
    ) -> Result<Arc<LiveWebInspectorTransport>, String> {
        let active = ensure_active_session(&self.rt, &mut self.session, device, ios_host)?;
        let udid = active.session.phone.udid.clone();
        let client = self
            .rt
            .block_on(ensure_webinspector_client(active))?
            .clone();
        Ok(Arc::new(LiveWebInspectorTransport::new(
            self.rt.handle().clone(),
            client,
            udid,
        )))
    }

    /// Runs explicit user-approved `RemotePairing` setup over Wi-Fi or Tailscale.
    ///
    /// # Errors
    ///
    /// Returns a structured [`lusor_ios_native::Error`] when pairing fails.
    pub fn pair_remote<F>(
        &self,
        endpoint: &RemoteIosHost,
        expected_udid: Option<&str>,
        store: &RemotePairingStore,
        on_wait_user: impl Fn(&str) + Send + Sync + 'static,
        on_pin_prompt: F,
    ) -> Result<RemotePairOutcome, lusor_ios_native::Error>
    where
        F: Fn() -> Result<String, lusor_ios_native::Error> + Send + Sync + 'static,
    {
        self.rt.block_on(lusor_ios_native::pair_remote(
            endpoint,
            expected_udid,
            store,
            on_wait_user,
            move || {
                let res = on_pin_prompt();
                async move { res }
            },
        ))
    }

    /// Runs explicit user-approved USB-seeded `RemotePairing` setup.
    ///
    /// # Errors
    ///
    /// Returns a structured [`lusor_ios_native::Error`] when USB seeding fails.
    pub fn seed_remote_pairing_usb<F>(
        &self,
        udid: Option<&str>,
        host_hint: Option<&RemoteIosHost>,
        store: &RemotePairingStore,
        on_wait_user: impl Fn(&str) + Send + Sync + 'static,
        on_pin_prompt: F,
    ) -> Result<RemotePairOutcome, lusor_ios_native::Error>
    where
        F: Fn() -> Result<String, lusor_ios_native::Error> + Send + Sync + 'static,
    {
        self.rt.block_on(lusor_ios_native::seed_remote_pairing_usb(
            udid,
            host_hint,
            store,
            on_wait_user,
            move || {
                let res = on_pin_prompt();
                async move { res }
            },
        ))
    }

    /// Probes readiness of an explicitly targeted `RemotePairing` iOS host without auto-pairing.
    #[must_use]
    pub fn doctor_remote(
        &self,
        endpoint: &RemoteIosHost,
        udid: Option<&str>,
        store: &RemotePairingStore,
    ) -> RemoteDoctorReport {
        self.rt
            .block_on(lusor_ios_native::doctor_remote(endpoint, udid, store))
    }
}

struct AttachedWebTarget {
    app_id: String,
    page_id: u64,
    uses_target_routing: bool,
    sender_key: String,
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    webkit_target_id: Option<String>,
    next_inner_id: u64,
    next_outer_id: u64,
}

/// Live [`WebInspectorTransport`] backed by a connected iOS 27+ [`WebInspectorClient`].
pub struct LiveWebInspectorTransport {
    rt: tokio::runtime::Handle,
    client: WebInspectorClient,
    udid: String,
    sessions: Mutex<HashMap<String, Arc<Mutex<Option<AttachedWebTarget>>>>>,
}

impl LiveWebInspectorTransport {
    /// Wraps a live [`WebInspectorClient`] and Tokio runtime handle.
    #[must_use]
    pub fn new(rt: tokio::runtime::Handle, client: WebInspectorClient, udid: String) -> Self {
        Self {
            rt,
            client,
            udid,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn slot_for_target(&self, target_id: &str) -> Arc<Mutex<Option<AttachedWebTarget>>> {
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            map.entry(target_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    }
}

impl Drop for LiveWebInspectorTransport {
    fn drop(&mut self) {
        if self.client.is_closed() {
            return;
        }
        let slots: Vec<Arc<Mutex<Option<AttachedWebTarget>>>> = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            if let Some(attached) = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = self.rt.block_on(self.client.detach_target(
                    &attached.app_id,
                    attached.page_id,
                    &attached.sender_key,
                ));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WebInspectorSendError {
    PreSend(String),
    PostSend(String),
}

impl WebInspectorSendError {
    fn into_message(self) -> String {
        match self {
            Self::PreSend(msg) | Self::PostSend(msg) => msg,
        }
    }

    const fn is_retryable_on_fresh_attach(&self) -> bool {
        matches!(self, Self::PreSend(_))
    }
}

pub(crate) fn run_with_reusable_attachment<A, FDrain, FAttach, FDetach, FSend>(
    slot: &mut Option<A>,
    mut is_healthy: FDrain,
    mut attach: FAttach,
    mut detach: FDetach,
    mut send: FSend,
) -> Result<Value, String>
where
    FDrain: FnMut(&mut A) -> bool,
    FAttach: FnMut() -> Result<A, String>,
    FDetach: FnMut(A),
    FSend: FnMut(&mut A) -> Result<Value, WebInspectorSendError>,
{
    if let Some(attached) = slot.as_mut() {
        if is_healthy(attached) {
            match send(attached) {
                Ok(reply) => return Ok(reply),
                Err(err) => {
                    if let Some(stale) = slot.take() {
                        detach(stale);
                    }
                    if !err.is_retryable_on_fresh_attach() {
                        return Err(err.into_message());
                    }
                }
            }
        } else if let Some(stale) = slot.take() {
            detach(stale);
        }
    }

    let mut fresh = attach()?;
    match send(&mut fresh) {
        Ok(reply) => {
            *slot = Some(fresh);
            Ok(reply)
        }
        Err(err) => {
            detach(fresh);
            Err(err.into_message())
        }
    }
}

impl WebInspectorTransport for LiveWebInspectorTransport {
    fn device_id(&self) -> &str {
        &self.udid
    }

    fn list_targets(&self) -> Result<Vec<WebTarget>, String> {
        self.rt
            .block_on(self.client.list_targets())
            .map_err(|e| e.to_string())
    }

    fn send_command(
        &self,
        target: &WebTarget,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let slot = self.slot_for_target(&target.target_id());
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run_with_reusable_attachment(
            &mut guard,
            drain_attached_events,
            || {
                self.rt
                    .block_on(attach_webinspector_target(&self.client, target))
            },
            |stale| {
                let _ = self.rt.block_on(self.client.detach_target(
                    &stale.app_id,
                    stale.page_id,
                    &stale.sender_key,
                ));
            },
            |attached| {
                self.rt.block_on(send_on_attached(
                    &self.client,
                    attached,
                    method,
                    params.clone(),
                ))
            },
        )
    }
}

fn drain_attached_events(attached: &mut AttachedWebTarget) -> bool {
    loop {
        match attached.rx.try_recv() {
            Ok(bytes) => {
                if let Ok(frame) = parse_target_frame(&bytes) {
                    match frame {
                        TargetFrame::TargetCreated {
                            target_id,
                            target_type,
                            is_provisional,
                            ..
                        } if (target_type == "page" || target_type.is_empty())
                            && (!is_provisional || attached.webkit_target_id.is_none()) =>
                        {
                            attached.webkit_target_id = Some(target_id);
                        }
                        TargetFrame::ProvisionalCommitted { new_target_id, .. } => {
                            attached.webkit_target_id = Some(new_target_id);
                        }
                        TargetFrame::TargetDestroyed { target_id } => {
                            if attached.webkit_target_id.as_deref() == Some(target_id.as_str()) {
                                attached.webkit_target_id = None;
                            }
                        }
                        TargetFrame::TargetCreated { .. }
                        | TargetFrame::DispatchedMessage { .. }
                        | TargetFrame::Direct(_) => {}
                    }
                }
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                return !attached.uses_target_routing || attached.webkit_target_id.is_some();
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return false,
        }
    }
}

async fn attach_webinspector_target(
    client: &WebInspectorClient,
    target: &WebTarget,
) -> Result<AttachedWebTarget, String> {
    let (sender_key, mut rx) = client
        .attach_target(&target.app_id, target.page_id)
        .await
        .map_err(|e| format!("webinspector attach: {e}"))?;

    let mut webkit_target_id: Option<String> = None;
    if target.uses_target_routing() {
        let wait_until = Instant::now() + WEBINSPECTOR_TARGET_WAIT;
        while webkit_target_id.is_none() {
            let Some(remaining) = wait_until.checked_duration_since(Instant::now()) else {
                break;
            };
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(bytes)) => {
                    if let Ok(TargetFrame::TargetCreated {
                        target_id,
                        target_type,
                        is_provisional,
                        ..
                    }) = parse_target_frame(&bytes)
                    {
                        if (target_type == "page" || target_type.is_empty())
                            && (!is_provisional || webkit_target_id.is_none())
                        {
                            webkit_target_id = Some(target_id);
                        }
                    }
                }
                Ok(None) => {
                    let _ = client
                        .detach_target(&target.app_id, target.page_id, &sender_key)
                        .await;
                    return Err("webinspector target stream closed before ready".to_string());
                }
                Err(_) => break,
            }
        }
    }

    Ok(AttachedWebTarget {
        app_id: target.app_id.clone(),
        page_id: target.page_id,
        uses_target_routing: target.uses_target_routing(),
        sender_key,
        rx,
        webkit_target_id,
        next_inner_id: 1,
        next_outer_id: 1001,
    })
}

async fn send_on_attached(
    client: &WebInspectorClient,
    attached: &mut AttachedWebTarget,
    method: &str,
    params: Value,
) -> Result<Value, WebInspectorSendError> {
    let inner_id = attached.next_inner_id;
    attached.next_inner_id = attached.next_inner_id.saturating_add(1);
    let outer_id = attached.next_outer_id;
    attached.next_outer_id = attached.next_outer_id.saturating_add(1);

    let inner = json!({ "id": inner_id, "method": method, "params": params }).to_string();
    let (wire, sent_outer_id) = match attached.webkit_target_id.as_deref() {
        Some(tid) => (wrap_target_message(outer_id, tid, &inner), Some(outer_id)),
        None => (inner.into_bytes(), None),
    };

    client
        .send_json(
            &attached.app_id,
            attached.page_id,
            &attached.sender_key,
            &wire,
        )
        .await
        .map_err(|e| WebInspectorSendError::PreSend(format!("{method} send failed: {e}")))?;

    let deadline = Instant::now() + WEBINSPECTOR_CMD_TIMEOUT;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(WebInspectorSendError::PostSend(format!(
                "{method} timed out"
            )));
        };
        let bytes = tokio::time::timeout(remaining, attached.rx.recv())
            .await
            .map_err(|_| WebInspectorSendError::PostSend(format!("{method} timed out")))?
            .ok_or_else(|| {
                WebInspectorSendError::PostSend(format!("{method}: webinspector target closed"))
            })?;

        match parse_target_frame(&bytes)
            .map_err(|e| WebInspectorSendError::PostSend(e.to_string()))?
        {
            TargetFrame::TargetCreated {
                target_id,
                target_type,
                ..
            } if target_type == "page" && attached.webkit_target_id.is_none() => {
                attached.webkit_target_id = Some(target_id);
            }
            TargetFrame::ProvisionalCommitted { new_target_id, .. } => {
                attached.webkit_target_id = Some(new_target_id);
            }
            TargetFrame::TargetDestroyed { target_id } => {
                if attached.webkit_target_id.as_deref() == Some(target_id.as_str()) {
                    attached.webkit_target_id = None;
                }
            }
            TargetFrame::DispatchedMessage { message, .. } => {
                if message.get("id").and_then(Value::as_u64) == Some(inner_id) {
                    return Ok(message);
                }
            }
            TargetFrame::Direct(message) => {
                let msg_id = message.get("id").and_then(Value::as_u64);
                if sent_outer_id.is_some() && msg_id == sent_outer_id {
                    if let Some(err) = message.get("error") {
                        return Err(WebInspectorSendError::PostSend(format!(
                            "{method} target envelope error: {err}"
                        )));
                    }
                    continue;
                }
                if msg_id == Some(inner_id) {
                    return Ok(message);
                }
            }
            TargetFrame::TargetCreated { .. } => {}
        }
    }
}

fn maybe_auto_enable_ios_wifi(rt: &tokio::runtime::Runtime, udid: &str) {
    let registry = load_default_device_registry_best_effort();
    if registry.is_wifi_enabled(udid) {
        return;
    }
    if let Ok(report) = rt.block_on(lusor_ios_native::enable_wifi_connections(udid)) {
        if report.wifi_connections {
            record_wifi_enabled_best_effort(&report.udid);
        }
    }
}

/// Best-effort automatic Wi-Fi lockdown enablement for a paired USB iPhone, cached in
/// `~/.phone-cli/devices.json` so repeated commands add zero device round-trips.
pub(crate) fn auto_enable_ios_wifi_best_effort(udid: &str) {
    let registry = load_default_device_registry_best_effort();
    if registry.is_wifi_enabled(udid) {
        return;
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    if let Ok(report) = rt.block_on(lusor_ios_native::enable_wifi_connections(udid)) {
        if report.wifi_connections {
            record_wifi_enabled_best_effort(&report.udid);
        }
    }
}

fn ensure_active_session<'a>(
    rt: &tokio::runtime::Runtime,
    slot: &'a mut Option<ActiveNativeSession>,
    device: Option<&str>,
    ios_host: Option<&RemoteIosHost>,
) -> Result<&'a mut ActiveNativeSession, String> {
    let reuse = slot.as_ref().is_some_and(|active| {
        if !active.session.tunnel_alive() || active.remote_host.as_ref() != ios_host {
            return false;
        }
        match device {
            Some(want) => {
                same_udid(&active.session.phone.udid, want)
                    || active
                        .requested_udid
                        .as_deref()
                        .is_some_and(|req| same_udid(req, want))
            }
            None => active.requested_udid.is_none(),
        }
    });

    if !reuse {
        if let Some(old) = slot.take() {
            rt.block_on(old.close_all());
        }
        let mut opts = ConnectOptions::system();
        if let Some(host) = ios_host {
            let store = RemotePairingStore::from_env();
            let record = store
                .resolve_for_endpoint(host, device)
                .map_err(|e| e.to_string())?;
            let opener =
                lusor_ios_native::remote_net_opener(host.clone(), Some(record.udid.clone()), store)
                    .map_err(|e| e.to_string())?;
            opts.udid = Some(record.udid);
            opts.network = Some(opener);
        } else {
            opts.udid = device.map(ToString::to_string);
        }
        let session = rt
            .block_on(lusor_ios_native::connect(opts))
            .map_err(|e| e.to_string())?;
        if ios_host.is_none() {
            maybe_auto_enable_ios_wifi(rt, &session.phone.udid);
        }
        *slot = Some(ActiveNativeSession {
            requested_udid: device.map(ToString::to_string),
            remote_host: ios_host.cloned(),
            session,
            webinspector: None,
        });
    }

    slot.as_mut()
        .ok_or_else(|| "iOS native session unavailable".to_string())
}

fn ensure_native_session<'a>(
    rt: &tokio::runtime::Runtime,
    slot: &'a mut Option<ActiveNativeSession>,
    device: Option<&str>,
    ios_host: Option<&RemoteIosHost>,
) -> Result<&'a mut Session, String> {
    ensure_active_session(rt, slot, device, ios_host).map(|active| &mut active.session)
}

impl InProcessIosNativeDriver {
    /// Lists raw `usbmuxd` entries without lockdown metadata probes (fast path for routing).
    ///
    /// # Errors
    ///
    /// Returns an error description if `usbmuxd` cannot be reached.
    pub fn list_devices_fast(&self) -> Result<Vec<IosDeviceInfo>, String> {
        let entries = self
            .rt
            .block_on(lusor_ios_native::list_devices())
            .map_err(|e| e.to_string())?;
        Ok(ios_devices_from_entries(&entries))
    }

    /// Enables wireless lockdown connections on a paired USB-attached iPhone.
    ///
    /// # Errors
    ///
    /// Returns a structured [`lusor_ios_native::Error`] when USB attachment, pairing, or
    /// lockdown fails.
    pub fn enable_wifi(&self, udid: &str) -> Result<WifiEnableReport, lusor_ios_native::Error> {
        self.rt
            .block_on(lusor_ios_native::enable_wifi_connections(udid))
    }

    fn snapshot_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
    ) -> Result<RawScreen, String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        let raw = self
            .rt
            .block_on(session.snapshot(false, None))
            .map_err(|e| e.to_string())?;
        let (w, h) = session.active_screen_points();
        let fallback_size = points_to_screen_size(w, h);
        let _guard = self.rt.enter();
        let front_bundle = session
            .front_reader()
            .front_app()
            .ok()
            .flatten()
            .map(|app| app.bundle_id);
        parse_native_snapshot_json(&raw, fallback_size, front_bundle.as_deref())
    }

    fn tap_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        point: Point,
    ) -> Result<(), String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.tap(f64::from(point.x), f64::from(point.y)))
            .map_err(|e| e.to_string())
    }

    fn type_text_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        text: &str,
        clear: bool,
    ) -> Result<(), String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.type_text(text, clear, None))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn swipe_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        let opts = SwipeOpts {
            duration_ms: Some(f64::from(duration_ms)),
            ..SwipeOpts::default()
        };
        self.rt
            .block_on(session.swipe(
                f64::from(start.x),
                f64::from(start.y),
                f64::from(end.x),
                f64::from(end.y),
                opts,
            ))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn swipe_catch_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    ) -> Result<Option<lusor_drivers::humanize::SwipeCatchOutcome>, String> {
        let norm = opts.clamped();
        // `lusor-ios-native` stop-before-lift holds at `end` and cannot step back by `catch_back_px`.
        if norm.catch_back_px > 0 {
            return Ok(None);
        }
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        let swipe_opts = SwipeOpts {
            duration_ms: Some(f64::from(norm.duration_ms)),
            hold_ms: None,
            catch_after_ms: Some(f64::from(norm.catch_after_ms)),
            catch_hold_ms: Some(f64::from(norm.catch_hold_ms)),
        };
        let hold = self
            .rt
            .block_on(session.swipe(
                f64::from(start.x),
                f64::from(start.y),
                f64::from(end.x),
                f64::from(end.y),
                swipe_opts,
            ))
            .map_err(|e| e.to_string())?;
        Ok(Some(lusor_drivers::humanize::SwipeCatchOutcome {
            start,
            end,
            duration_ms: norm.duration_ms,
            catch_after_ms: norm.catch_after_ms,
            catch_hold_ms: norm.catch_hold_ms,
            catch_back_px: 0,
            lift_ms: hold.and_then(|h| h.lift_after_ms.map(u64::from)),
            catch_gap_ms: Some(0),
            late_ms: None,
            catch_moved_px: Some(0.0),
            skip_reason: None,
            mode: "ios-native-hold".to_string(),
        }))
    }

    fn press_key_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        key: &str,
    ) -> Result<(), String> {
        let action = map_ios_press_action(key)?;
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        match action {
            IosPressAction::Button(button) => self
                .rt
                .block_on(session.press_button(button))
                .map_err(|e| e.to_string()),
            IosPressAction::Key(name) => self
                .rt
                .block_on(session.press_key(name))
                .map(|_| ())
                .map_err(|e| e.to_string()),
        }
    }

    fn open_app_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        app_or_url: &str,
    ) -> Result<(), String> {
        let resolved = resolve_ios_app_target(app_or_url);
        let active = ensure_active_session(&self.rt, &mut self.session, device, ios_host)?;
        if is_url_target(&resolved) {
            return self.rt.block_on(open_ios_url(active, &resolved));
        }
        self.rt
            .block_on(active.session.open_app(&resolved))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn screenshot_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
    ) -> Result<Vec<u8>, String> {
        let session = ensure_native_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(session.screenshot())
            .map_err(|e| e.to_string())
    }

    fn cdp_on(
        &mut self,
        device: Option<&str>,
        ios_host: Option<&RemoteIosHost>,
        request: &IosCdpRequest,
    ) -> Result<Value, String> {
        let active = ensure_active_session(&self.rt, &mut self.session, device, ios_host)?;
        self.rt
            .block_on(run_native_webinspector_cdp(active, request))
    }
}

impl IosNativeBackend for InProcessIosNativeDriver {
    fn list_devices(&self) -> Result<Vec<IosDeviceInfo>, String> {
        let summaries = self
            .rt
            .block_on(lusor_ios_native::list_device_summaries())
            .map_err(|e| e.to_string())?;
        Ok(summaries.iter().map(ios_device_from_summary).collect())
    }

    fn doctor(&self) -> IosDoctorStatus {
        self.doctor_for(None)
    }

    fn doctor_for(&self, device: Option<&str>) -> IosDoctorStatus {
        let report = self.rt.block_on(lusor_ios_native::doctor(device));
        ios_doctor_from_report(&report)
    }

    fn snapshot(&mut self, device: Option<&str>) -> Result<RawScreen, String> {
        self.snapshot_on(device, None)
    }

    fn tap(&mut self, device: Option<&str>, point: Point) -> Result<(), String> {
        self.tap_on(device, None, point)
    }

    fn type_text(&mut self, device: Option<&str>, text: &str, clear: bool) -> Result<(), String> {
        self.type_text_on(device, None, text, clear)
    }

    fn swipe(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        self.swipe_on(device, None, start, end, duration_ms)
    }

    fn swipe_catch(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    ) -> Result<Option<lusor_drivers::humanize::SwipeCatchOutcome>, String> {
        self.swipe_catch_on(device, None, start, end, opts)
    }

    fn press_key(&mut self, device: Option<&str>, key: &str) -> Result<(), String> {
        self.press_key_on(device, None, key)
    }

    fn open_app(&mut self, device: Option<&str>, app_or_url: &str) -> Result<(), String> {
        self.open_app_on(device, None, app_or_url)
    }

    fn screenshot(&mut self, device: Option<&str>) -> Result<Vec<u8>, String> {
        self.screenshot_on(device, None)
    }

    fn cdp(&mut self, device: Option<&str>, request: &IosCdpRequest) -> Result<Value, String> {
        self.cdp_on(device, None, request)
    }
}

/// Builds a `Runtime.evaluate` expression that navigates Safari/WKWebView safely.
///
/// iOS 27 `WebKit` Inspector rejects `Page.navigate` with `-32601`, so URL navigation
/// runs via `window.location.href` with a JSON-escaped URL literal.
pub(crate) fn build_webinspector_navigate_expression(url: &str) -> Result<String, String> {
    let encoded = serde_json::to_string(url).map_err(|e| format!("failed to encode URL: {e}"))?;
    Ok(format!("window.location.href = {encoded}; {encoded}"))
}

async fn ensure_webinspector_client(
    active: &mut ActiveNativeSession,
) -> Result<&WebInspectorClient, String> {
    let alive = active
        .webinspector
        .as_ref()
        .is_some_and(|client| !client.is_closed());
    if !alive {
        if let Some(old) = active.webinspector.take() {
            old.close();
        }
        let client = active.session.cdp().await.map_err(|e| e.to_string())?;
        active.webinspector = Some(client);
    }
    active
        .webinspector
        .as_ref()
        .ok_or_else(|| "webinspector client unavailable".to_string())
}

async fn navigate_webinspector_url(
    client: &WebInspectorClient,
    target: &WebTarget,
    url: &str,
) -> Result<Value, String> {
    let expr = build_webinspector_navigate_expression(url)?;
    let raw = send_webinspector_command(
        client,
        target,
        "Runtime.evaluate",
        json!({
            "expression": expr,
            "returnByValue": true,
        }),
    )
    .await?;
    let _ = extract_webinspector_eval_value(&raw)?;
    Ok(raw)
}

async fn open_ios_url(active: &mut ActiveNativeSession, url: &str) -> Result<(), String> {
    if url.contains('\0') || url.chars().any(char::is_control) {
        return Err("URL contains invalid control characters".to_string());
    }
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(format!(
            "native iOS open supports app aliases, bundle IDs, and http(s):// URLs (got \"{url}\")"
        ));
    }

    active
        .session
        .open_app("com.apple.mobilesafari")
        .await
        .map_err(|e| e.to_string())?;

    let Ok(client) = ensure_webinspector_client(active).await else {
        return Ok(());
    };

    let mut targets = client.list_targets().await.unwrap_or_default();
    if select_safari_target(&targets).is_none() {
        tokio::time::sleep(SAFARI_LAUNCH_SETTLE).await;
        targets = client.list_targets().await.unwrap_or_default();
    }

    let outcome = if let Some(target) = select_safari_target(&targets) {
        navigate_webinspector_url(client, target, url)
            .await
            .map(|_| ())
    } else {
        Ok(())
    };
    if outcome.is_err()
        && active
            .webinspector
            .as_ref()
            .is_some_and(WebInspectorClient::is_closed)
    {
        if let Some(old) = active.webinspector.take() {
            old.close();
        }
    }
    outcome
}

async fn run_native_webinspector_cdp(
    active: &mut ActiveNativeSession,
    request: &IosCdpRequest,
) -> Result<Value, String> {
    if request.action == "ws" {
        return Err(
            "use `phone browser ws` to launch the loopback iOS WebInspector WebSocket bridge"
                .to_string(),
        );
    }

    let udid = active.session.phone.udid.clone();
    let client = ensure_webinspector_client(active).await?;
    let outcome = execute_webinspector_request(client, &udid, request).await;
    if outcome.is_err()
        && active
            .webinspector
            .as_ref()
            .is_some_and(WebInspectorClient::is_closed)
    {
        if let Some(old) = active.webinspector.take() {
            old.close();
        }
    }
    outcome
}

async fn execute_webinspector_request(
    client: &WebInspectorClient,
    udid: &str,
    request: &IosCdpRequest,
) -> Result<Value, String> {
    let targets = client.list_targets().await.map_err(|e| e.to_string())?;
    match request.action.as_str() {
        "tabs" => {
            let tabs: Vec<Value> = targets
                .iter()
                .filter(|t| t.is_inspectable())
                .map(web_target_to_tab_json)
                .collect();
            Ok(json!({
                "mode": "local",
                "platform": "ios",
                "protocol": "webkit",
                "device": udid,
                "tabs": tabs,
            }))
        }
        "eval" => execute_webinspector_eval(client, udid, &targets, request).await,
        "url" => execute_webinspector_url(client, udid, &targets, request).await,
        "call" => execute_webinspector_call(client, udid, &targets, request).await,
        other => Err(format!("unsupported iOS browser action \"{other}\"")),
    }
}

async fn execute_webinspector_eval(
    client: &WebInspectorClient,
    udid: &str,
    targets: &[WebTarget],
    request: &IosCdpRequest,
) -> Result<Value, String> {
    let expr = request
        .arg
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "browser eval requires a JavaScript expression".to_string())?;
    let target = select_web_target(targets, request.tab.as_deref())?;
    let raw = send_webinspector_command(
        client,
        target,
        "Runtime.evaluate",
        json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
    )
    .await?;
    let value = extract_webinspector_eval_value(&raw)?;
    Ok(json!({
        "mode": "local",
        "platform": "ios",
        "protocol": "webkit",
        "device": udid,
        "action": "eval",
        "tabId": target.target_id(),
        "value": value,
        "raw": raw,
    }))
}

async fn execute_webinspector_url(
    client: &WebInspectorClient,
    udid: &str,
    targets: &[WebTarget],
    request: &IosCdpRequest,
) -> Result<Value, String> {
    let target = select_web_target(targets, request.tab.as_deref())?;
    if let Some(new_url) = request.arg.as_deref() {
        if new_url.contains('\0') || new_url.chars().any(char::is_control) {
            return Err("URL contains invalid control characters".to_string());
        }
        let res = navigate_webinspector_url(client, target, new_url).await?;
        Ok(json!({
            "mode": "local",
            "platform": "ios",
            "protocol": "webkit",
            "device": udid,
            "action": "url",
            "tabId": target.target_id(),
            "url": new_url,
            "result": res,
        }))
    } else {
        Ok(json!({
            "mode": "local",
            "platform": "ios",
            "protocol": "webkit",
            "device": udid,
            "action": "url",
            "tabId": target.target_id(),
            "title": target.title,
            "url": target.url,
        }))
    }
}

async fn execute_webinspector_call(
    client: &WebInspectorClient,
    udid: &str,
    targets: &[WebTarget],
    request: &IosCdpRequest,
) -> Result<Value, String> {
    let method = request
        .arg
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "browser call requires a JSON-RPC method name".to_string())?;
    let params = request.params.clone().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err("browser call params must be a JSON object".to_string());
    }
    let target = select_web_target(targets, request.tab.as_deref())?;
    let raw = send_webinspector_command(client, target, method, params).await?;
    let result = raw.get("result").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "mode": "local",
        "platform": "ios",
        "protocol": "webkit",
        "device": udid,
        "action": "call",
        "tabId": target.target_id(),
        "method": method,
        "result": result,
        "raw": raw,
    }))
}

async fn send_webinspector_command(
    client: &WebInspectorClient,
    target: &WebTarget,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut attached = attach_webinspector_target(client, target).await?;
    let outcome = send_on_attached(client, &mut attached, method, params).await;
    let _ = client
        .detach_target(&attached.app_id, attached.page_id, &attached.sender_key)
        .await;
    let message = outcome.map_err(WebInspectorSendError::into_message)?;
    if let Some(err) = message.get("error") {
        return Err(format!("{method} error: {err}"));
    }
    Ok(message)
}

thread_local! {
    static SCOPED_IOS_DRIVER: RefCell<Option<Rc<RefCell<InProcessIosNativeDriver>>>> =
        const { RefCell::new(None) };
    static SCOPED_BRIDGES: RefCell<Vec<(BridgeShutdown, JoinHandle<()>)>> =
        const { RefCell::new(Vec::new()) };
}

/// RAII guard that keeps one in-process [`InProcessIosNativeDriver`] alive across
/// multiple commands on the current thread (used by `phone mcp` so `CoreDevice` tunnels
/// and `WebInspectorClient` stay hot across consecutive tool calls, then close cleanly on drop).
pub struct IosNativeSessionScope {
    active: bool,
}

impl IosNativeSessionScope {
    /// Starts a scoped in-process native iOS driver reuse window on the current thread.
    ///
    /// When `PHONE_IOS_DRIVER_BIN` is set or a scope is already active, returns an inert guard.
    #[must_use]
    pub fn enter() -> Self {
        if ExternalIosDriver::from_env().is_some() {
            return Self { active: false };
        }
        let already_active = SCOPED_IOS_DRIVER.with(|slot| slot.borrow().is_some());
        if already_active {
            return Self { active: false };
        }
        match InProcessIosNativeDriver::new() {
            Ok(driver) => {
                let shared = Rc::new(RefCell::new(driver));
                SCOPED_IOS_DRIVER.with(|slot| {
                    *slot.borrow_mut() = Some(shared);
                });
                Self { active: true }
            }
            Err(_) => Self { active: false },
        }
    }

    /// Registers a background loopback bridge to be stopped and joined before the scoped driver drops.
    pub(crate) fn register_bridge(shutdown: BridgeShutdown, handle: JoinHandle<()>) {
        SCOPED_BRIDGES.with(|slot| {
            slot.borrow_mut().push((shutdown, handle));
        });
    }
}

impl Drop for IosNativeSessionScope {
    fn drop(&mut self) {
        if self.active {
            let bridges: Vec<(BridgeShutdown, JoinHandle<()>)> =
                SCOPED_BRIDGES.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
            for (shutdown, handle) in bridges {
                shutdown.stop();
                let _ = handle.join();
            }
            let driver = SCOPED_IOS_DRIVER.with(|slot| slot.borrow_mut().take());
            drop(driver);
        }
    }
}

/// Resolved native iOS 27+ driver (in-process by default, or external when
/// `PHONE_IOS_DRIVER_BIN` is set).
#[derive(Debug)]
pub enum NativeIosDriver {
    /// Built-in in-process `lusor-ios-native` driver (owned by a single CLI invocation).
    InProcess {
        /// Underlying Tokio-backed native iOS driver.
        driver: Box<InProcessIosNativeDriver>,
        /// Optional explicit `RemotePairing` network host (`--ios-host`).
        ios_host: Option<RemoteIosHost>,
    },
    /// Scoped shared in-process `lusor-ios-native` driver (reused across `phone mcp` calls).
    SharedInProcess {
        /// Shared scoped native iOS driver.
        driver: Rc<RefCell<InProcessIosNativeDriver>>,
        /// Optional explicit `RemotePairing` network host (`--ios-host`).
        ios_host: Option<RemoteIosHost>,
    },
    /// External driver binary configured via `PHONE_IOS_DRIVER_BIN`.
    External(ExternalIosDriver),
}

impl NativeIosDriver {
    /// Resolves the active native iOS driver without a `RemotePairing` host override.
    ///
    /// Uses `PHONE_IOS_DRIVER_BIN` when set to an existing file, reuses the active
    /// [`IosNativeSessionScope`] driver when inside `phone mcp`, and defaults to a fresh
    /// [`InProcessIosNativeDriver`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if the built-in driver runtime fails to initialize.
    pub fn discover() -> Result<Self, String> {
        Self::discover_with_ios_host(None)
    }

    /// Resolves the active native iOS driver, optionally bound to an explicit `RemotePairing` host.
    ///
    /// # Errors
    ///
    /// Returns an error if the built-in driver runtime fails to initialize.
    pub fn discover_with_ios_host(ios_host: Option<RemoteIosHost>) -> Result<Self, String> {
        if ios_host.is_none() {
            if let Some(ext) = ExternalIosDriver::from_env() {
                return Ok(Self::External(ext));
            }
        }
        if let Some(shared) = SCOPED_IOS_DRIVER.with(|slot| slot.borrow().clone()) {
            return Ok(Self::SharedInProcess {
                driver: shared,
                ios_host,
            });
        }
        InProcessIosNativeDriver::new().map(|driver| Self::InProcess {
            driver: Box::new(driver),
            ios_host,
        })
    }

    /// Returns `true` when this driver is backed by an active [`IosNativeSessionScope`].
    #[must_use]
    pub const fn is_scoped_shared(&self) -> bool {
        matches!(self, Self::SharedInProcess { .. })
    }

    /// Lists raw `usbmuxd` entries without lockdown metadata probes on in-process drivers.
    ///
    /// # Errors
    ///
    /// Returns an error description when device discovery fails.
    pub fn list_devices_fast(&self) -> Result<Vec<IosDeviceInfo>, String> {
        match self {
            Self::InProcess { driver, .. } => driver.list_devices_fast(),
            Self::SharedInProcess { driver, .. } => {
                borrow_shared_driver(driver)?.list_devices_fast()
            }
            Self::External(d) => d.list_devices(),
        }
    }

    /// Enables wireless lockdown connections on a paired USB-attached iPhone.
    ///
    /// # Errors
    ///
    /// Returns a structured `(code, message)` error if the driver is external or lockdown fails.
    pub fn enable_wifi(&self, udid: &str) -> Result<WifiEnableReport, (&'static str, String)> {
        match self {
            Self::InProcess { driver, .. } => {
                driver.enable_wifi(udid).map_err(|e| (e.code, e.message))
            }
            Self::SharedInProcess { driver, .. } => borrow_shared_driver(driver)
                .map_err(|msg| ("ios_driver", msg))?
                .enable_wifi(udid)
                .map_err(|e| (e.code, e.message)),
            Self::External(_) => Err((
                "unsupported_driver",
                "external iOS driver does not support built-in Wi-Fi lockdown enablement"
                    .to_string(),
            )),
        }
    }

    /// Long-presses a screen coordinate in points on in-process drivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver is external or HID fails.
    pub fn long_press(
        &mut self,
        device: Option<&str>,
        point: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.long_press_on(device, ios_host.as_ref(), point, duration_ms)
            }
            Self::SharedInProcess { driver, ios_host } => borrow_shared_driver(driver)?
                .long_press_on(device, ios_host.as_ref(), point, duration_ms),
            Self::External(_) => {
                Err("external iOS driver does not support built-in native long-press".to_string())
            }
        }
    }

    /// Lists installed apps on in-process iOS 27+ drivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver is external or the query fails.
    pub fn list_installed_apps(
        &mut self,
        device: Option<&str>,
    ) -> Result<Vec<lusor_ios_native::InstalledApp>, String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.list_installed_apps_on(device, ios_host.as_ref())
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.list_installed_apps_on(device, ios_host.as_ref())
            }
            Self::External(_) => Err(
                "external iOS driver does not support built-in installed-app listing".to_string(),
            ),
        }
    }

    /// Checks whether `bundle_id` is installed on in-process iOS 27+ drivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver is external or the query fails.
    pub fn is_app_installed(
        &mut self,
        device: Option<&str>,
        bundle_id: &str,
    ) -> Result<bool, String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.is_app_installed_on(device, ios_host.as_ref(), bundle_id)
            }
            Self::SharedInProcess { driver, ios_host } => borrow_shared_driver(driver)?
                .is_app_installed_on(device, ios_host.as_ref(), bundle_id),
            Self::External(_) => Err(
                "external iOS driver does not support built-in installed-app lookup".to_string(),
            ),
        }
    }

    /// Uninstalls `bundle_id` directly on in-process iOS 27+ drivers.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver is external or uninstallation fails.
    pub fn uninstall_app(&mut self, device: Option<&str>, bundle_id: &str) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.uninstall_app_on(device, ios_host.as_ref(), bundle_id)
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.uninstall_app_on(device, ios_host.as_ref(), bundle_id)
            }
            Self::External(_) => {
                Err("external iOS driver does not support built-in app uninstallation".to_string())
            }
        }
    }

    /// Opens a live [`LiveWebInspectorTransport`] when backed by the in-process driver.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver is external or connecting `WebInspector` fails.
    pub fn open_webinspector_transport(
        &mut self,
        device: Option<&str>,
    ) -> Result<Arc<LiveWebInspectorTransport>, String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.open_webinspector_transport_on(device, ios_host.as_ref())
            }
            Self::SharedInProcess { driver, ios_host } => borrow_shared_driver(driver)?
                .open_webinspector_transport_on(device, ios_host.as_ref()),
            Self::External(_) => Err(
                "external iOS driver does not support the built-in loopback WebInspector bridge"
                    .to_string(),
            ),
        }
    }
}

fn borrow_shared_driver(
    shared: &Rc<RefCell<InProcessIosNativeDriver>>,
) -> Result<RefMut<'_, InProcessIosNativeDriver>, String> {
    shared
        .try_borrow_mut()
        .map_err(|_| "iOS native driver is already in use".to_string())
}

impl IosNativeBackend for NativeIosDriver {
    fn list_devices(&self) -> Result<Vec<IosDeviceInfo>, String> {
        match self {
            Self::InProcess { driver, .. } => driver.list_devices(),
            Self::SharedInProcess { driver, .. } => borrow_shared_driver(driver)?.list_devices(),
            Self::External(d) => d.list_devices(),
        }
    }

    fn doctor(&self) -> IosDoctorStatus {
        match self {
            Self::InProcess { driver, .. } => driver.doctor(),
            Self::SharedInProcess { driver, .. } => match borrow_shared_driver(driver) {
                Ok(d) => d.doctor(),
                Err(msg) => IosDoctorStatus {
                    ok: false,
                    driver: "native".to_string(),
                    detail: msg,
                    fix: None,
                },
            },
            Self::External(d) => d.doctor(),
        }
    }

    fn doctor_for(&self, device: Option<&str>) -> IosDoctorStatus {
        match self {
            Self::InProcess { driver, .. } => driver.doctor_for(device),
            Self::SharedInProcess { driver, .. } => match borrow_shared_driver(driver) {
                Ok(d) => d.doctor_for(device),
                Err(msg) => IosDoctorStatus {
                    ok: false,
                    driver: "native".to_string(),
                    detail: msg,
                    fix: None,
                },
            },
            Self::External(d) => d.doctor_for(device),
        }
    }

    fn snapshot(&mut self, device: Option<&str>) -> Result<RawScreen, String> {
        match self {
            Self::InProcess { driver, ios_host } => driver.snapshot_on(device, ios_host.as_ref()),
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.snapshot_on(device, ios_host.as_ref())
            }
            Self::External(d) => d.snapshot(device),
        }
    }

    fn tap(&mut self, device: Option<&str>, point: Point) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => driver.tap_on(device, ios_host.as_ref(), point),
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.tap_on(device, ios_host.as_ref(), point)
            }
            Self::External(d) => d.tap(device, point),
        }
    }

    fn tap_with_hold(
        &mut self,
        device: Option<&str>,
        point: Point,
        hold_ms: u32,
    ) -> Result<Option<u32>, String> {
        let effective_ms = hold_ms.max(IOS_MIN_TAP_HOLD_MS);
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.swipe_on(device, ios_host.as_ref(), point, point, effective_ms)?;
                Ok(Some(effective_ms))
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.swipe_on(
                    device,
                    ios_host.as_ref(),
                    point,
                    point,
                    effective_ms,
                )?;
                Ok(Some(effective_ms))
            }
            Self::External(d) => d.tap_with_hold(device, point, hold_ms),
        }
    }

    fn type_text(&mut self, device: Option<&str>, text: &str, clear: bool) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.type_text_on(device, ios_host.as_ref(), text, clear)
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.type_text_on(device, ios_host.as_ref(), text, clear)
            }
            Self::External(d) => d.type_text(device, text, clear),
        }
    }

    fn swipe(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.swipe_on(device, ios_host.as_ref(), start, end, duration_ms)
            }
            Self::SharedInProcess { driver, ios_host } => borrow_shared_driver(driver)?.swipe_on(
                device,
                ios_host.as_ref(),
                start,
                end,
                duration_ms,
            ),
            Self::External(d) => d.swipe(device, start, end, duration_ms),
        }
    }

    fn swipe_catch(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    ) -> Result<Option<lusor_drivers::humanize::SwipeCatchOutcome>, String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.swipe_catch_on(device, ios_host.as_ref(), start, end, opts)
            }
            Self::SharedInProcess { driver, ios_host } => borrow_shared_driver(driver)?
                .swipe_catch_on(device, ios_host.as_ref(), start, end, opts),
            Self::External(d) => d.swipe_catch(device, start, end, opts),
        }
    }

    fn press_key(&mut self, device: Option<&str>, key: &str) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.press_key_on(device, ios_host.as_ref(), key)
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.press_key_on(device, ios_host.as_ref(), key)
            }
            Self::External(d) => d.press_key(device, key),
        }
    }

    fn open_app(&mut self, device: Option<&str>, app_or_url: &str) -> Result<(), String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.open_app_on(device, ios_host.as_ref(), app_or_url)
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.open_app_on(device, ios_host.as_ref(), app_or_url)
            }
            Self::External(d) => d.open_app(device, app_or_url),
        }
    }

    fn screenshot(&mut self, device: Option<&str>) -> Result<Vec<u8>, String> {
        match self {
            Self::InProcess { driver, ios_host } => driver.screenshot_on(device, ios_host.as_ref()),
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.screenshot_on(device, ios_host.as_ref())
            }
            Self::External(d) => d.screenshot(device),
        }
    }

    fn cdp(&mut self, device: Option<&str>, request: &IosCdpRequest) -> Result<Value, String> {
        match self {
            Self::InProcess { driver, ios_host } => {
                driver.cdp_on(device, ios_host.as_ref(), request)
            }
            Self::SharedInProcess { driver, ios_host } => {
                borrow_shared_driver(driver)?.cdp_on(device, ios_host.as_ref(), request)
            }
            Self::External(d) => d.cdp(device, request),
        }
    }
}

/// Finds an executable binary by name on `PATH`.
#[must_use]
pub fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// External binary adapter delegating [`IosNativeBackend`] calls to `PHONE_IOS_DRIVER_BIN`
/// (or an explicit binary path).
#[derive(Debug, Clone)]
pub struct ExternalIosDriver {
    bin_path: PathBuf,
}

impl ExternalIosDriver {
    /// Creates an adapter pointing at a specific binary path.
    #[must_use]
    pub fn new(bin_path: PathBuf) -> Self {
        Self { bin_path }
    }

    /// Discovers an external iOS driver override exclusively from `PHONE_IOS_DRIVER_BIN`.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("PHONE_IOS_DRIVER_BIN").ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(trimmed);
        candidate.is_file().then(|| Self::new(candidate))
    }

    /// Discovers an external iOS driver via `PHONE_IOS_DRIVER_BIN` or `phone-ios` on `PATH`.
    #[must_use]
    pub fn discover() -> Option<Self> {
        Self::from_env().or_else(|| find_executable_on_path("phone-ios").map(Self::new))
    }

    /// Returns the resolved binary path.
    #[must_use]
    pub fn bin_path(&self) -> &std::path::Path {
        &self.bin_path
    }

    fn run_json(&self, device: Option<&str>, args: &[&str]) -> Result<Value, String> {
        let mut cmd = Command::new(&self.bin_path);
        cmd.arg("--json");
        if let Some(dev) = device {
            cmd.args(["--device", dev]);
        }
        cmd.args(args);

        let output = cmd.output().map_err(|err| {
            format!(
                "failed to spawn iOS native driver {}: {err}",
                self.bin_path.display()
            )
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if !output.status.success() {
            if let Ok(parsed) = serde_json::from_str::<Value>(&stdout) {
                if let Some(msg) = parsed.get("error").and_then(Value::as_str) {
                    return Err(msg.to_string());
                }
            }
            let detail = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("exited with status {}", output.status)
            };
            return Err(format!("iOS native driver error: {detail}"));
        }

        if stdout.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_str(&stdout)
            .map_err(|err| format!("invalid JSON from iOS native driver: {err}"))
    }
}

impl IosNativeBackend for ExternalIosDriver {
    fn list_devices(&self) -> Result<Vec<IosDeviceInfo>, String> {
        let val = self.run_json(None, &["devices"])?;
        let arr = val
            .get("devices")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        let mut devices = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(id) = item
                .get("id")
                .or_else(|| item.get("udid"))
                .or_else(|| item.get("serial"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            devices.push(IosDeviceInfo {
                id: id.to_string(),
                name: item
                    .get("name")
                    .or_else(|| item.get("model"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                model: item
                    .get("model")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                state: item
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("device")
                    .to_string(),
                transport: item
                    .get("transport")
                    .or_else(|| item.get("connection"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                ios_version: item
                    .get("iosVersion")
                    .or_else(|| item.get("ios_version"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                driver: "native".to_string(),
                ready: item.get("ready").and_then(Value::as_bool),
                recovery_hint: item
                    .get("recoveryHint")
                    .or_else(|| item.get("recovery_hint"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            });
        }
        Ok(devices)
    }

    fn doctor(&self) -> IosDoctorStatus {
        self.doctor_for(None)
    }

    fn doctor_for(&self, device: Option<&str>) -> IosDoctorStatus {
        match self.run_json(device, &["doctor"]) {
            Ok(val) => {
                let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let detail = val
                    .get("detail")
                    .or_else(|| val.get("summary"))
                    .and_then(Value::as_str)
                    .map_or_else(
                        || format!("native driver found at {}", self.bin_path.display()),
                        ToString::to_string,
                    );
                let fix = val
                    .get("fix")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                IosDoctorStatus {
                    ok,
                    driver: "native".to_string(),
                    detail,
                    fix,
                }
            }
            Err(err) => IosDoctorStatus {
                ok: false,
                driver: "native".to_string(),
                detail: err,
                fix: Some(
                    "Verify your iPhone pairing over USB, Wi-Fi, or Tailscale and rerun `phone doctor ios`."
                        .to_string(),
                ),
            },
        }
    }

    fn snapshot(&mut self, device: Option<&str>) -> Result<RawScreen, String> {
        let val = self.run_json(device, &["snapshot"])?;
        parse_raw_screen_json(&val)
    }

    fn tap(&mut self, device: Option<&str>, point: Point) -> Result<(), String> {
        let xs = point.x.to_string();
        let ys = point.y.to_string();
        self.run_json(device, &["tap", &xs, &ys])?;
        Ok(())
    }

    fn type_text(&mut self, device: Option<&str>, text: &str, clear: bool) -> Result<(), String> {
        let mut args = vec!["type", text];
        if clear {
            args.push("--clear");
        }
        self.run_json(device, &args)?;
        Ok(())
    }

    fn swipe(
        &mut self,
        device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        let x1 = start.x.to_string();
        let y1 = start.y.to_string();
        let x2 = end.x.to_string();
        let y2 = end.y.to_string();
        let ms = duration_ms.to_string();
        self.run_json(device, &["swipe", &x1, &y1, &x2, &y2, "--ms", &ms])?;
        Ok(())
    }

    fn press_key(&mut self, device: Option<&str>, key: &str) -> Result<(), String> {
        self.run_json(device, &["press", key])?;
        Ok(())
    }

    fn open_app(&mut self, device: Option<&str>, app_or_url: &str) -> Result<(), String> {
        self.run_json(device, &["open", app_or_url])?;
        Ok(())
    }

    fn screenshot(&mut self, device: Option<&str>) -> Result<Vec<u8>, String> {
        let val = self.run_json(device, &["screenshot", "--base64"])?;
        let b64 = val
            .get("base64")
            .or_else(|| val.get("data"))
            .or_else(|| val.get("screenshot"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                "iOS native driver screenshot response missing base64 data".to_string()
            })?;
        let stripped = b64.strip_prefix("data:image/png;base64,").unwrap_or(b64);
        decode_base64(stripped)
    }

    fn cdp(&mut self, device: Option<&str>, request: &IosCdpRequest) -> Result<Value, String> {
        let mut args: Vec<String> = vec!["browser".to_string(), request.action.clone()];
        if let Some(arg) = &request.arg {
            args.push(arg.clone());
        }
        if let Some(params) = &request.params {
            if let Ok(encoded) = serde_json::to_string(params) {
                args.push(encoded);
            }
        }
        if let Some(tab) = &request.tab {
            args.push("--tab".to_string());
            args.push(tab.clone());
        }
        if let Some(port) = request.port {
            args.push("--port".to_string());
            args.push(port.to_string());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run_json(device, &refs)
    }
}

/// Parses a JSON screen payload returned by an external or in-process native iOS driver into
/// [`RawScreen`].
///
/// # Errors
///
/// Returns an error if the JSON payload omits both `elements` and `a11y_tree`.
pub fn parse_raw_screen_json(val: &Value) -> Result<RawScreen, String> {
    parse_native_snapshot_json(val, None, None)
}

/// Parses a native iOS `/state` or snapshot JSON payload into [`RawScreen`], applying optional
/// fallback screen dimensions and foreground app bundle identifier.
///
/// # Errors
///
/// Returns an error if the payload omits both `elements` and `a11y_tree`.
pub fn parse_native_snapshot_json(
    val: &Value,
    fallback_size: Option<ScreenSize>,
    fallback_app: Option<&str>,
) -> Result<RawScreen, String> {
    let root = val
        .get("screen")
        .filter(|v| v.get("elements").is_some() || v.get("a11y_tree").is_some())
        .unwrap_or(val);

    let size = root
        .pointer("/device_context/screen_bounds")
        .or_else(|| root.get("size"))
        .or_else(|| root.get("screen"))
        .and_then(parse_screen_size_json)
        .or(fallback_size);

    let app = root
        .pointer("/phone_state/packageName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_app.filter(|s| !s.is_empty()))
        .or_else(|| {
            root.pointer("/phone_state/currentApp")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            root.get("app")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(ToString::to_string);

    if let Some(elems_val) = root.get("elements").and_then(Value::as_array) {
        let mut elements = Vec::with_capacity(elems_val.len());
        for item in elems_val {
            let el: InteractElement = serde_json::from_value(item.clone())
                .map_err(|err| format!("invalid element in iOS snapshot: {err}"))?;
            elements.push(el);
        }
        return Ok(RawScreen {
            size,
            app,
            elements,
            formatted: root
                .get("formatted")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        });
    }

    if let Some(tree) = root.get("a11y_tree").and_then(Value::as_str) {
        return Ok(RawScreen {
            size,
            app,
            elements: parse_wda_a11y_tree(tree),
            formatted: Some(tree.to_string()),
        });
    }

    Err("iOS native driver snapshot response missing `elements` or `a11y_tree`".to_string())
}

fn parse_screen_size_json(val: &Value) -> Option<ScreenSize> {
    let w = val.get("width")?.as_f64()?;
    let h = val.get("height")?.as_f64()?;
    points_to_screen_size(w, h)
}

fn points_to_screen_size(w: f64, h: f64) -> Option<ScreenSize> {
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(ScreenSize::new(w.round() as u32, h.round() as u32))
}

/// Resolves the configured WDA URL from explicit flag, `PHONE_WDA_URL`, `LUSOR_WDA_URL`, or default.
///
/// # Errors
///
/// Returns an error string if an explicit or env URL fails WDA URL validation.
pub fn resolve_wda_url(explicit: Option<&str>) -> Result<String, String> {
    if let Some(raw) = explicit {
        return normalize_wda_url(raw).map_err(|e| e.to_string());
    }
    for env_key in ["PHONE_WDA_URL", "LUSOR_WDA_URL"] {
        if let Ok(raw) = std::env::var(env_key) {
            if !raw.trim().is_empty() {
                return normalize_wda_url(&raw).map_err(|e| format!("{env_key}: {e}"));
            }
        }
    }
    Ok(DEFAULT_WDA_URL.to_string())
}

/// Probes a `WebDriverAgent` URL with a short timeout, returning `Some` only when ready.
#[must_use]
pub fn probe_wda_ready(url: &str) -> Option<WdaStatus> {
    let client = WdaClient::with_timeout(url, WDA_PROBE_TIMEOUT).ok()?;
    let status = client.status().ok()?;
    status.ready.then_some(status)
}

/// [`IosNativeBackend`] implementation backed by `lusor_drivers::WdaClient`.
#[derive(Debug)]
pub struct WdaIosAdapter {
    url: String,
    client: WdaClient,
}

impl WdaIosAdapter {
    /// Creates a WDA adapter targeting `wda_url`.
    ///
    /// # Errors
    ///
    /// Returns an error if `wda_url` is invalid or rejected by WDA safety checks.
    pub fn new(wda_url: &str) -> Result<Self, String> {
        let normalized = normalize_wda_url(wda_url).map_err(|e| e.to_string())?;
        let client = WdaClient::new(&normalized).map_err(|e| e.to_string())?;
        Ok(Self {
            url: normalized,
            client,
        })
    }

    /// Returns the normalized WDA base URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Borrows the underlying [`WdaClient`].
    #[must_use]
    pub const fn client(&self) -> &WdaClient {
        &self.client
    }
}

impl IosNativeBackend for WdaIosAdapter {
    fn list_devices(&self) -> Result<Vec<IosDeviceInfo>, String> {
        let Some(status) = probe_wda_ready(&self.url) else {
            return Ok(Vec::new());
        };
        Ok(vec![IosDeviceInfo {
            id: status.udid.unwrap_or_else(|| self.url.clone()),
            name: status.model.clone(),
            model: status.model,
            state: "ready".to_string(),
            transport: Some("wda".to_string()),
            ios_version: status.ios_version,
            driver: "wda".to_string(),
            ready: Some(true),
            recovery_hint: None,
        }])
    }

    fn doctor(&self) -> IosDoctorStatus {
        match probe_wda_ready(&self.url) {
            Some(status) => {
                let model = status.model.as_deref().unwrap_or("iPhone");
                let ver = status.ios_version.as_deref().unwrap_or("unknown");
                IosDoctorStatus {
                    ok: true,
                    driver: "wda".to_string(),
                    detail: format!("WebDriverAgent ready at {} ({model}, iOS {ver})", self.url),
                    fix: None,
                }
            }
            None => IosDoctorStatus {
                ok: false,
                driver: "wda".to_string(),
                detail: format!("WebDriverAgent did not respond at {}", self.url),
                fix: Some(wda_unavailable_fix(cfg!(target_os = "macos")).to_string()),
            },
        }
    }

    fn snapshot(&mut self, _device: Option<&str>) -> Result<RawScreen, String> {
        let state = self.client.state().map_err(|e| e.to_string())?;
        let elements = parse_wda_a11y_tree(&state.a11y_tree);
        Ok(RawScreen {
            size: state.screen_bounds,
            app: state.app,
            elements,
            formatted: Some(state.a11y_tree),
        })
    }

    fn tap(&mut self, _device: Option<&str>, point: Point) -> Result<(), String> {
        self.client
            .tap(point.x, point.y)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn tap_with_hold(
        &mut self,
        _device: Option<&str>,
        point: Point,
        hold_ms: u32,
    ) -> Result<Option<u32>, String> {
        let effective_ms = hold_ms.max(IOS_MIN_TAP_HOLD_MS);
        self.client
            .long_press(point.x, point.y, effective_ms)
            .map(|_| Some(effective_ms))
            .map_err(|e| e.to_string())
    }

    fn type_text(&mut self, _device: Option<&str>, text: &str, clear: bool) -> Result<(), String> {
        self.client
            .type_text(text, clear)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn swipe(
        &mut self,
        _device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        self.client
            .swipe(start.x, start.y, end.x, end.y, duration_ms)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn swipe_catch(
        &mut self,
        _device: Option<&str>,
        start: Point,
        end: Point,
        opts: lusor_drivers::humanize::SwipeCatchOpts,
    ) -> Result<Option<lusor_drivers::humanize::SwipeCatchOutcome>, String> {
        let norm = opts.clamped();
        // WDA `/gestures/swipe` catches at the swipe end point and does not accept `catch_back_px`.
        if norm.catch_back_px > 0 {
            return Ok(None);
        }
        let resp = self
            .client
            .swipe_catch(start.x, start.y, end.x, end.y, norm)
            .map_err(|e| e.to_string())?;
        let skip_reason = resp
            .get("catch_skipped")
            .and_then(Value::as_str)
            .or_else(|| resp.get("skip_reason").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let catch_gap_ms = resp.get("catch_gap_ms").and_then(Value::as_i64);
        Ok(Some(lusor_drivers::humanize::SwipeCatchOutcome {
            start,
            end,
            duration_ms: norm.duration_ms,
            catch_after_ms: norm.catch_after_ms,
            catch_hold_ms: norm.catch_hold_ms,
            catch_back_px: 0,
            lift_ms: resp.get("lift_ms").and_then(Value::as_u64),
            catch_gap_ms,
            late_ms: resp.get("late_ms").and_then(Value::as_u64),
            catch_moved_px: resp.get("catch_moved_px").and_then(Value::as_f64),
            skip_reason,
            mode: "wda-catch".to_string(),
        }))
    }

    fn press_key(&mut self, _device: Option<&str>, key: &str) -> Result<(), String> {
        let mapped = match key {
            "recent" => "app_switcher",
            "volume-up" => "volume_up",
            "volume-down" => "volume_down",
            "power" => "lock",
            other => other,
        };
        self.client
            .press_key(mapped)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn open_app(&mut self, _device: Option<&str>, app_or_url: &str) -> Result<(), String> {
        let resolved = resolve_ios_app_target(app_or_url);
        if is_url_target(&resolved) {
            return wda_open_url_over_http(&self.url, &resolved);
        }
        self.client
            .launch_app(&resolved)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn screenshot(&mut self, _device: Option<&str>) -> Result<Vec<u8>, String> {
        wda_screenshot_over_http(&self.url)
    }

    fn cdp(&mut self, _device: Option<&str>, _request: &IosCdpRequest) -> Result<Value, String> {
        Err(
            "WebDriverAgent does not expose WebInspector CDP; remove --wda-url to use the built-in iOS 27+ WebInspector driver"
                .to_string(),
        )
    }
}

fn wda_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(WDA_SCREENSHOT_TIMEOUT))
        .build()
        .new_agent()
}

fn wda_is_missing_open_url_route(status: u16, body: &str) -> bool {
    matches!(status, 404 | 405 | 501)
        || (status == 403 && body.contains(WDA_ALLOWLIST_ERROR_MARKER))
}

/// Opens a URL on a `WebDriverAgent` base URL.
///
/// Tries `POST /inputs/open_url` first for Lusor's allowlisted iOS runner and
/// falls back to stock `POST /url` only when `/inputs/open_url` reports a
/// missing or unallowlisted route.
fn wda_open_url_over_http(base_url: &str, url: &str) -> Result<(), String> {
    let agent = wda_http_agent();
    let base = base_url.trim_end_matches('/');
    let primary_endpoint = format!("{base}{WDA_OPEN_URL_PRIMARY_PATH}");
    let mut resp = agent
        .post(&primary_endpoint)
        .send_json(json!({ "url": url }))
        .map_err(|e| format!("WDA open URL failed: {e}"))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if !wda_is_missing_open_url_route(status, &body) {
        return Err(format!("WDA open URL returned HTTP {status}: {body}"));
    }

    let fallback_endpoint = format!("{base}{WDA_OPEN_URL_FALLBACK_PATH}");
    let mut fallback_resp = agent
        .post(&fallback_endpoint)
        .send_json(json!({ "url": url }))
        .map_err(|e| format!("WDA open URL failed: {e}"))?;
    let fallback_status = fallback_resp.status().as_u16();
    if !(200..300).contains(&fallback_status) {
        let fallback_body = fallback_resp
            .body_mut()
            .read_to_string()
            .unwrap_or_default();
        return Err(format!(
            "WDA open URL returned HTTP {fallback_status}: {fallback_body}"
        ));
    }
    Ok(())
}

/// Fetches a screenshot from a `WebDriverAgent` base URL.
///
/// Tries each route in [`WDA_SCREENSHOT_PATHS`] in order and returns the first
/// one that yields PNG bytes, so a Lusor runner and a stock `WebDriverAgent`
/// both work behind the same `--wda-url`.
fn wda_screenshot_over_http(base_url: &str) -> Result<Vec<u8>, String> {
    let agent = wda_http_agent();
    let base = base_url.trim_end_matches('/');
    let mut last_err = None;
    for path in WDA_SCREENSHOT_PATHS {
        match fetch_wda_screenshot(&agent, &format!("{base}{path}")) {
            Ok(png) => return Ok(png),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| "WDA screenshot returned no route".to_string()))
}

/// Fetches one screenshot route and decodes a raw PNG or a base64 JSON body.
fn fetch_wda_screenshot(agent: &ureq::Agent, endpoint: &str) -> Result<Vec<u8>, String> {
    let mut resp = agent
        .get(endpoint)
        .call()
        .map_err(|e| format!("WDA screenshot failed: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        return Err(format!("WDA screenshot returned HTTP {status}: {body}"));
    }
    let is_png = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("image/png"));
    let raw = resp
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("failed to read WDA screenshot body: {e}"))?;
    if is_png || raw.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Ok(raw);
    }
    let parsed: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("invalid WDA screenshot JSON: {e}"))?;
    let b64 = parsed
        .get("value")
        .or_else(|| parsed.get("screenshot"))
        .or_else(|| parsed.get("data"))
        .and_then(Value::as_str)
        .ok_or_else(|| "WDA screenshot JSON missing base64 value".to_string())?;
    decode_base64(b64.strip_prefix("data:image/png;base64,").unwrap_or(b64))
}

fn wda_unavailable_fix(is_macos: bool) -> &'static str {
    if is_macos {
        "Run `phone wda start` (physical iPhone) or `phone wda start --simulator` (booted iOS Simulator), pass --wda-url <url>, or use the built-in zero-Xcode iOS 27+ driver."
    } else {
        "Connect an iPhone over a CoreDevice tunnel, SSH loopback forward, USB iproxy, or iOS Simulator and pass --wda-url <url>, or use the built-in zero-Xcode iOS 27+ driver."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// 1x1 transparent PNG used as a screenshot fixture.
    fn fixture_png() -> Vec<u8> {
        decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .expect("decode fixture png")
    }

    /// Serves one scripted response per connection and returns the paths requested.
    fn scripted_server(
        responses: Vec<(&'static str, &'static str, Vec<u8>)>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let handle = thread::spawn(move || {
            let mut paths = Vec::new();
            for (status_line, content_type, body) in responses {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                break None;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(ref mut stream) = stream else { break };
                stream.set_nonblocking(false).expect("set stream blocking");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));

                let mut buf = [0u8; 2048];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                paths.push(
                    request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string(),
                );

                let head = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
            paths
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn wda_screenshot_tries_the_lusor_vision_route_first() {
        let png = fixture_png();
        let (base, server) = scripted_server(vec![("200 OK", "image/png", png.clone())]);

        let got = wda_screenshot_over_http(&base).expect("lusor runner screenshot");

        assert_eq!(got, png);
        assert_eq!(
            server.join().expect("join server"),
            vec!["/vision/screenshot".to_string()],
            "a Lusor runner must be served by its allowlisted route alone"
        );
    }

    #[test]
    fn wda_screenshot_falls_back_to_the_stock_route() {
        let png = fixture_png();
        let denied =
            br#"{"error":"denied_by_policy: GET /* is outside the Lusor endpoint allowlist"}"#
                .to_vec();
        let (base, server) = scripted_server(vec![
            ("403 Forbidden", "application/json", denied),
            ("200 OK", "image/png", png.clone()),
        ]);

        let got = wda_screenshot_over_http(&base).expect("stock WebDriverAgent screenshot");

        assert_eq!(got, png);
        assert_eq!(
            server.join().expect("join server"),
            vec!["/vision/screenshot".to_string(), "/screenshot".to_string()],
            "a stock WebDriverAgent must still be reached after the Lusor route is refused"
        );
    }

    #[test]
    fn wda_screenshot_decodes_a_base64_json_body() {
        let png = fixture_png();
        let encoded = format!(
            r#"{{"value":"{}"}}"#,
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
        );
        let (base, server) =
            scripted_server(vec![("200 OK", "application/json", encoded.into_bytes())]);

        let got = wda_screenshot_over_http(&base).expect("base64 json screenshot");

        assert_eq!(got, png);
        let _ = server.join();
    }

    struct RecordedRequest {
        method: String,
        path: String,
        body: String,
    }

    struct ScriptedResponse {
        status_line: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    fn scripted_http_server(
        responses: Vec<ScriptedResponse>,
    ) -> (String, thread::JoinHandle<Vec<RecordedRequest>>) {
        use std::fmt::Write as _;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let handle = thread::spawn(move || {
            let mut recorded = Vec::new();
            for ScriptedResponse {
                status_line,
                headers,
                body,
            } in responses
            {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                break None;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(ref mut stream) = stream else { break };
                stream.set_nonblocking(false).expect("set stream blocking");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));

                let mut raw = Vec::new();
                let mut buf = [0u8; 2048];
                let mut expected_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let header_str = String::from_utf8_lossy(&raw[..pos]);
                            expected_len = header_str
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .or(Some(0));
                        }
                    }
                    if let (Some(end), Some(cl)) = (header_end, expected_len) {
                        if raw.len() >= end + cl {
                            break;
                        }
                    }
                }

                let header_bytes = header_end.map_or(raw.as_slice(), |end| &raw[..end]);
                let body_bytes = header_end.map_or(&[][..], |end| &raw[end..]);
                let header_str = String::from_utf8_lossy(header_bytes);
                let mut parts = header_str.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let req_body = String::from_utf8_lossy(body_bytes).to_string();
                recorded.push(RecordedRequest {
                    method,
                    path,
                    body: req_body,
                });

                let mut head = format!("HTTP/1.1 {status_line}\r\n");
                for (name, value) in headers {
                    let _ = write!(head, "{name}: {value}\r\n");
                }
                let _ = write!(
                    head,
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
            recorded
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn wda_open_url_tries_lusor_route_first() {
        let (base, server) = scripted_http_server(vec![ScriptedResponse {
            status_line: "200 OK",
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: br#"{"ok":true}"#.to_vec(),
        }]);

        wda_open_url_over_http(&base, "https://example.com").expect("lusor open_url");

        let reqs = server.join().expect("join server");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/inputs/open_url");
        let parsed: Value = serde_json::from_str(&reqs[0].body).expect("json body");
        assert_eq!(parsed, json!({ "url": "https://example.com" }));
    }

    #[test]
    fn wda_open_url_falls_back_to_stock_url_on_404() {
        let (base, server) = scripted_http_server(vec![
            ScriptedResponse {
                status_line: "404 Not Found",
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: br#"{"error":"unknown command"}"#.to_vec(),
            },
            ScriptedResponse {
                status_line: "200 OK",
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: br#"{"value":null}"#.to_vec(),
            },
        ]);

        wda_open_url_over_http(&base, "https://example.com/path").expect("stock fallback");

        let reqs = server.join().expect("join server");
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/inputs/open_url");
        assert_eq!(reqs[1].path, "/url");
        let parsed: Value = serde_json::from_str(&reqs[1].body).expect("json body");
        assert_eq!(parsed, json!({ "url": "https://example.com/path" }));
    }

    #[test]
    fn wda_open_url_falls_back_on_allowlist_403() {
        let (base, server) = scripted_http_server(vec![
            ScriptedResponse {
                status_line: "403 Forbidden",
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: br#"{"error":"denied_by_policy: POST /inputs/open_url is outside the Lusor endpoint allowlist"}"#
                    .to_vec(),
            },
            ScriptedResponse {
                status_line: "200 OK",
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: br#"{"value":null}"#.to_vec(),
            },
        ]);

        wda_open_url_over_http(&base, "https://example.com").expect("allowlist fallback");

        let reqs = server.join().expect("join server");
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/inputs/open_url");
        assert_eq!(reqs[1].path, "/url");
    }

    #[test]
    fn wda_open_url_does_not_fall_back_on_policy_400_or_403() {
        for (status_line, body) in [
            (
                "400 Bad Request",
                br#"{"error":"unsupported URL scheme: file"}"#.to_vec(),
            ),
            (
                "403 Forbidden",
                br#"{"error":"denied_by_policy: URL scheme javascript is blocked"}"#.to_vec(),
            ),
        ] {
            let (base, server) = scripted_http_server(vec![ScriptedResponse {
                status_line,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body,
            }]);

            let err = wda_open_url_over_http(&base, "https://example.com")
                .expect_err("policy rejection must not fall back");
            assert!(err.contains("WDA open URL returned HTTP"));

            let reqs = server.join().expect("join server");
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].path, "/inputs/open_url");
        }
    }

    #[test]
    fn wda_http_calls_do_not_follow_redirects() {
        let trap = TcpListener::bind("127.0.0.1:0").expect("bind trap");
        let trap_addr = trap.local_addr().expect("trap addr");
        trap.set_nonblocking(true).expect("trap nonblocking");
        let location = format!("http://{trap_addr}/redirected");

        let (open_base, open_server) = scripted_http_server(vec![ScriptedResponse {
            status_line: "302 Found",
            headers: vec![("Location".to_string(), location.clone())],
            body: Vec::new(),
        }]);
        let open_err = wda_open_url_over_http(&open_base, "https://example.com")
            .expect_err("open_url must not follow 302");
        assert!(open_err.contains("302"));
        let open_reqs = open_server.join().expect("join open server");
        assert_eq!(open_reqs.len(), 1);

        let (shot_base, shot_server) = scripted_http_server(vec![
            ScriptedResponse {
                status_line: "302 Found",
                headers: vec![("Location".to_string(), location.clone())],
                body: Vec::new(),
            },
            ScriptedResponse {
                status_line: "302 Found",
                headers: vec![("Location".to_string(), location)],
                body: Vec::new(),
            },
        ]);
        let shot_err =
            wda_screenshot_over_http(&shot_base).expect_err("screenshot must not follow 302");
        assert!(shot_err.contains("302"));
        let shot_reqs = shot_server.join().expect("join shot server");
        assert_eq!(shot_reqs.len(), 2);

        assert!(
            matches!(trap.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "redirect target must never receive a request"
        );
    }

    #[test]
    fn parse_native_snapshot_json_preserves_unfolded_landscape_bounds() {
        let payload = serde_json::json!({
            "a11y_tree": "Application, label: 'Settings'\n  Button, {{20.0, 489.0}, {360.0, 52.0}}, label: 'Battery'\n  Button, {{420.0, 326.0}, {447.0, 52.0}}, label: 'Battery Health'",
            "phone_state": {
                "currentApp": "Settings",
                "packageName": "com.apple.Preferences"
            },
            "device_context": {
                "screen_bounds": { "width": 951, "height": 669 }
            }
        });

        let screen = parse_native_snapshot_json(
            &payload,
            Some(ScreenSize::new(466, 678)),
            Some("com.apple.Preferences"),
        )
        .expect("unfolded snapshot should parse");

        assert_eq!(screen.size, Some(ScreenSize::new(951, 669)));
        assert_eq!(screen.app.as_deref(), Some("com.apple.Preferences"));
        let right_col = screen
            .elements
            .iter()
            .find(|el| el.text.as_deref() == Some("Battery Health"))
            .expect("right-hand column button should be parsed");
        assert_eq!(right_col.frame[0], 420);
        assert_eq!(right_col.frame[0] + right_col.frame[2], 867);
    }
}
