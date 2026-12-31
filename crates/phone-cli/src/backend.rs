//! Unified local device routing across Android (`adb`), native iOS, and iOS WDA.
//!
//! Uses [`InteractEngine`] from `lusor-drivers` for generational `{ ref, seq }` snapshot refs,
//! cross-turn continuity verification, and `StaleRefError` recovery.

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lusor_drivers::adb::{
    android_keycode_for_name, android_keycode_for_press_key, android_media_session_dispatch_cmd,
    android_permission_prompt_type_error, classify_apple_device, validate_android_text,
    validate_open_url, validate_text, AdbClient, AdbConnection, AdbDevice, AdbDeviceState,
    AdbError, DeviceOs as DriverDeviceOs, FormFactor,
};
use lusor_drivers::humanize::{
    plan_host_swipe_catch, plan_humanized_swipe, plan_humanized_tap, plan_humanized_type,
    HumanizeRng, HumanizedSwipeOutcome, HumanizedTapOutcome, SwipeCatchOpts, SwipeCatchOutcome,
    SwipeWaypoint, MAX_DEX_HUMANIZED_TYPE_CHARS, SWIPE_CATCH_MAX_DURATION_MS,
};
use lusor_drivers::interact::{match_elements, InteractElement, Selector};
use lusor_drivers::interact::{
    is_android_ime_element, is_chrome_or_ime_only_screen, run_guarded_host_swipe_catch,
    FillDispatch, Frame, InteractBackend, InteractEngine, InteractError, Point, RawScreen,
    SnapshotScreen, Target,
};
use lusor_drivers::uiautomator::{parse_uiautomator_snapshot, ScreenSize};
use lusor_drivers::wda::{format_rect, WdaStatus};
use lusor_format::{app_id_for, Platform, PressKey};
use lusor_ios_native::{same_udid, RemoteIosHost, RemotePairingStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::android_dex::{AndroidDexClient, AndroidDexError, MAX_DEX_TYPE_CHARS};
use crate::cli::{
    Direction, GlobalOptions, InstallSpec, LogcatSpec, LongPressSpec, LongTapSpec,
    OutputFormat, SnapshotReadMode, SnapshotScreenshotSpec, SnapshotSomSpec, SwipeCatchSpec,
    SwipeCatchTarget, SwipeSpec, TapSpec, TargetPlatform, TypeSpec, WaitSpec,
};
use crate::cloud;
use crate::daemon::{
    probe_daemon_status, resolve_daemon_socket_path, BoxedWarmBackend, OpenedWarmTarget,
    WarmDeviceBackend,
};
use crate::device_aliases::{
    canonical_device_key, load_default_device_registry_best_effort,
    record_wifi_enabled_best_effort, resolve_device_query, update_default_device_registry,
    write_private_file_atomic, write_private_file_auto_named, DeviceLookup, DeviceRegistry,
    ResolvableDevice,
};
use crate::direct_adb::{
    direct_adb_env_enabled, is_wireless_adb_target, list_usb_devices as list_direct_adb_usb,
    pair_wireless as direct_adb_pair_wireless, probe_direct_adb_doctor, probe_usb_readiness,
    AdbKeyPair, DirectAdbError, DirectAdbSession, DirectUsbAdbDevice, DirectUsbReadiness,
};
use crate::ios_native::{
    find_executable_on_path, ios_device_from_remote_record, probe_wda_ready,
    resolve_ios_app_target, resolve_ios_host, resolve_wda_url, InProcessIosNativeDriver,
    IosDeviceInfo, IosNativeBackend, NativeIosDriver, WdaIosAdapter,
};
use crate::lease::{
    enforce_default_device_lease, enforce_default_device_lease_nonblocking,
    precheck_explicit_device_lease,
};
use crate::live::{
    execute_live_action_on_engine, format_open_action_label, record_live_action_event_best_effort,
    LiveAction, LiveActionEvent, LiveActionOutcome, LiveDevice,
};
use crate::macos::{
    discover_macos_device, is_macos_host, not_supported_on_host_error, probe_macos_doctor,
    resolve_macos_app_target, MacosBackend, MacosDoctorReport, DEFAULT_MACOS_SCREEN,
    MACOS_DEVICE_ID,
};
use crate::output::{
    encode_base64, format_snapshot_compact, format_snapshot_markdown, snapshot_to_json, CliError,
    CommandOutput,
};
use crate::record::RecordDevice;
use crate::session::{
    default_session_key, default_sessions_dir, load_session_optional, save_session,
    PersistedSession, SessionLockGuard,
};
use crate::usbmux_embedded::EmbeddedUsbmuxScope;
use crate::vision::{
    attach_hybrid_vision_metadata, attach_som_overlay, default_vision_cache_dir,
    render_som_overlay, run_local_hybrid_vision, snapshot_has_vision_elements, HybridVisionSummary,
};
use crate::vphone::{
    disambiguate_discovered_vphone_ids, discover_vphone_devices, probe_vphone_endpoint,
    resolve_explicit_vphone_endpoint, VphoneBackend, VphoneDeviceInfo, VphoneEndpoint,
};
use crate::wda::{
    list_active_managed_wda, list_booted_simulators, verify_managed_wda_ready,
    verify_wda_status_matches_target, ManagedWdaState, SimulatorDevice,
};
use crate::x86sim::{
    disambiguate_discovered_x86sim_ids, discover_x86sim_devices, probe_x86sim_endpoint,
    resolve_explicit_x86sim_endpoint, X86simBackend, X86simDeviceInfo, X86simEndpoint,
};

const DEFAULT_ANDROID_SCREEN: ScreenSize = ScreenSize {
    width: 1080,
    height: 2400,
};
const DEFAULT_IOS_SCREEN: ScreenSize = ScreenSize {
    width: 390,
    height: 844,
};
const DEFAULT_SCROLL_DURATION_MS: u32 = 350;

/// Operating system variant reported on a local or cloud device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceOs {
    /// Standard Android (phone, tablet, foldable, or desktop).
    #[serde(rename = "android")]
    Android,
    /// Android TV / Google TV.
    #[serde(rename = "android-tv")]
    AndroidTv,
    /// Amazon Fire TV / Fire OS TV.
    #[serde(rename = "fire-tv")]
    FireTv,
    /// Wear OS smartwatch.
    #[serde(rename = "wear-os")]
    WearOs,
    /// Apple iOS (iPhone).
    #[serde(rename = "ios")]
    Ios,
    /// Apple iPadOS (iPad).
    #[serde(rename = "ipados")]
    IpadOs,
    /// Apple tvOS (Apple TV).
    #[serde(rename = "tvos")]
    TvOs,
    /// Apple watchOS (Apple Watch).
    #[serde(rename = "watchos")]
    WatchOs,
    /// Apple visionOS (Apple Vision Pro).
    #[serde(rename = "visionos")]
    VisionOs,
    /// Apple macOS desktop.
    #[serde(rename = "macos")]
    MacOs,
}

impl DeviceOs {
    /// Returns the canonical wire identifier for this OS variant.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::AndroidTv => "android-tv",
            Self::FireTv => "fire-tv",
            Self::WearOs => "wear-os",
            Self::Ios => "ios",
            Self::IpadOs => "ipados",
            Self::TvOs => "tvos",
            Self::WatchOs => "watchos",
            Self::VisionOs => "visionos",
            Self::MacOs => "macos",
        }
    }

    /// Returns a human-readable OS display label (for example `macOS`, `Android TV`, `tvOS`).
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::AndroidTv => "Android TV",
            Self::FireTv => "Fire TV",
            Self::WearOs => "Wear OS",
            Self::Ios => "iOS",
            Self::IpadOs => "iPadOS",
            Self::TvOs => "tvOS",
            Self::WatchOs => "watchOS",
            Self::VisionOs => "visionOS",
            Self::MacOs => "macOS",
        }
    }
}

impl fmt::Display for DeviceOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<DriverDeviceOs> for DeviceOs {
    fn from(os: DriverDeviceOs) -> Self {
        match os {
            DriverDeviceOs::Android => Self::Android,
            DriverDeviceOs::AndroidTv => Self::AndroidTv,
            DriverDeviceOs::FireTv => Self::FireTv,
            DriverDeviceOs::WearOs => Self::WearOs,
            DriverDeviceOs::Ios => Self::Ios,
            DriverDeviceOs::IpadOs => Self::IpadOs,
            DriverDeviceOs::TvOs => Self::TvOs,
            DriverDeviceOs::WatchOs => Self::WatchOs,
            DriverDeviceOs::VisionOs => Self::VisionOs,
        }
    }
}

/// Unified local or cloud device record rendered by `phone devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedDevice {
    /// Device serial, UDID, `macos`, WDA endpoint URL, or cloud device ID.
    pub id: String,
    /// Platform (`android`, `ios`, or `macos`).
    pub platform: &'static str,
    /// Hardware or virtual form factor (`phone`, `tablet`, `tv`, `watch`, `vision`, `foldable`, `desktop`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub form_factor: Option<FormFactor>,
    /// OS variant (`android`, `android-tv`, `fire-tv`, `wear-os`, `ios`, `ipados`, `tvos`, `watchos`, `visionos`, `macos`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_os: Option<DeviceOs>,
    /// Connection or readiness state (`ready`, `device`, `offline`, `unauthorized`, ...).
    pub state: String,
    /// Transport (`wifi`, `usb`, `emulator`, `tailscale`, `tunnel`, `simulator`, `wda`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Real device display name (for example `Alex's iPhone` or `Pixel_9`) when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// User-assigned custom alias from `~/.phone-cli/devices.json`, if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Model or device name fallback if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// iOS version string when known (for example `27.2.1` or `26.6.2`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_version: Option<String>,
    /// Driver (`adb`, `native`, `wda`, or `cloud`).
    pub driver: String,
    /// Whether this device is immediately ready to accept commands.
    pub ready: bool,
    /// Recovery hint for unauthorized, offline, unpaired, or pre-iOS 27 devices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_hint: Option<String>,
}

impl UnifiedDevice {
    /// Converts an [`AdbDevice`] into a [`UnifiedDevice`].
    #[must_use]
    pub fn from_adb(dev: AdbDevice) -> Self {
        let ready = dev.state.is_authorized();
        let hint = dev.state.recovery_hint().map(ToString::to_string);
        let transport = match dev.connection {
            AdbConnection::Emulator => "emulator",
            AdbConnection::Wifi => "wifi",
            AdbConnection::Usb => "usb",
        };
        let display = dev.model.or(dev.device);
        Self {
            id: dev.serial,
            platform: "android",
            form_factor: dev.form_factor,
            device_os: dev.device_os.map(DeviceOs::from),
            state: dev.state.as_str().to_string(),
            transport: Some(transport.to_string()),
            name: display.clone(),
            alias: None,
            model: display,
            ios_version: None,
            driver: "adb".to_string(),
            ready,
            recovery_hint: hint,
        }
    }

    /// Converts an [`IosDeviceInfo`] into a [`UnifiedDevice`].
    #[must_use]
    pub fn from_ios(dev: IosDeviceInfo) -> Self {
        let ready = dev.ready.unwrap_or_else(|| {
            !ios_version_is_pre_27(dev.ios_version.as_deref())
                && !matches!(
                    dev.state.as_str(),
                    "unpaired" | "developer_mode_off" | "booted" | "offline"
                )
        });
        let classified =
            classify_apple_device(dev.model.as_deref(), None, None, dev.name.as_deref());
        let name = dev.name.clone().or_else(|| dev.model.clone());
        let model = dev.model.or(dev.name);
        Self {
            id: dev.id,
            platform: "ios",
            form_factor: classified.map(|(ff, _)| ff),
            device_os: classified.map(|(_, os)| DeviceOs::from(os)),
            state: dev.state,
            transport: dev.transport,
            name,
            alias: None,
            model,
            ios_version: dev.ios_version,
            driver: dev.driver,
            ready,
            recovery_hint: dev.recovery_hint,
        }
    }

    /// Converts a discovered [`VphoneDeviceInfo`] into a [`UnifiedDevice`].
    #[must_use]
    pub fn from_vphone(dev: VphoneDeviceInfo) -> Self {
        let transport = dev.transport().to_string();
        let name = dev.name.clone().or_else(|| dev.vm_name.clone());
        let (form_factor, device_os) = classify_apple_device(
            dev.model.as_deref(),
            dev.device_type.as_deref(),
            None,
            name.as_deref(),
        )
        .map_or((FormFactor::Phone, DeviceOs::Ios), |(ff, os)| {
            (ff, DeviceOs::from(os))
        });
        let model = dev
            .model
            .or_else(|| dev.device_type.clone())
            .or_else(|| name.clone());
        Self {
            id: dev.id,
            platform: "ios",
            form_factor: Some(form_factor),
            device_os: Some(device_os),
            state: "ready".to_string(),
            transport: Some(transport),
            name,
            alias: None,
            model,
            ios_version: dev.ios_version,
            driver: "vphone".to_string(),
            ready: true,
            recovery_hint: None,
        }
    }

    /// Converts a discovered [`X86simDeviceInfo`] into a [`UnifiedDevice`].
    #[must_use]
    pub fn from_x86sim(dev: X86simDeviceInfo) -> Self {
        let transport = dev.transport().to_string();
        let (form_factor, device_os) = dev.classify();
        let device_os = DeviceOs::from(device_os);
        let name = dev.name.clone().or_else(|| Some(dev.sim_name.clone()));
        let model = dev
            .model
            .or_else(|| dev.device_type.clone())
            .or_else(|| name.clone());
        let recovery_hint = (!dev.ready).then(|| {
            format!(
                "Start this x86sim simulator with `x86sim start {}` before running actions.",
                dev.sim_name
            )
        });
        Self {
            id: dev.id,
            platform: "ios",
            form_factor: Some(form_factor),
            device_os: Some(device_os),
            state: dev.state,
            transport: Some(transport),
            name,
            alias: None,
            model,
            ios_version: dev.os_version,
            driver: "x86sim".to_string(),
            ready: dev.ready,
            recovery_hint,
        }
    }

    /// Converts a probed [`MacosDoctorReport`] into a local desktop [`UnifiedDevice`].
    #[must_use]
    pub fn from_macos(report: MacosDoctorReport) -> Self {
        let state = if report.accessibility_trusted {
            "ready".to_string()
        } else {
            "accessibility_required".to_string()
        };
        let model = format!("Mac ({})", report.arch);
        Self {
            id: MACOS_DEVICE_ID.to_string(),
            platform: "macos",
            form_factor: Some(FormFactor::Desktop),
            device_os: Some(DeviceOs::MacOs),
            state,
            transport: Some("local".to_string()),
            name: Some(report.host_name),
            alias: None,
            model: Some(model),
            ios_version: Some(report.macos_version),
            driver: "macos".to_string(),
            ready: report.accessibility_trusted,
            recovery_hint: report.accessibility_hint,
        }
    }

    /// Formats a human-readable label combining custom alias, real name, and ID.
    #[must_use]
    pub fn friendly_label(&self) -> String {
        let base_name = self
            .name
            .as_deref()
            .or(self.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let alias = self
            .alias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (alias, base_name) {
            (Some(a), Some(n)) if a.eq_ignore_ascii_case(n) => format!("{a} ({})", self.id),
            (Some(a), Some(n)) => format!("{a} [{n}] ({})", self.id),
            (Some(a), None) => format!("{a} ({})", self.id),
            (None, Some(n)) => format!("{n} ({})", self.id),
            (None, None) => self.id.clone(),
        }
    }

    /// Converts this record into a [`ResolvableDevice`] for `-d <name-or-alias>` matching.
    #[must_use]
    pub fn to_resolvable(&self) -> ResolvableDevice {
        ResolvableDevice {
            id: self.id.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            is_ios: self.platform == "ios",
        }
    }
}

/// Attaches persisted custom aliases from `registry` onto each [`UnifiedDevice`].
pub fn attach_device_aliases(devices: &mut [UnifiedDevice], registry: &DeviceRegistry) {
    for dev in devices {
        dev.alias = registry.alias_for(&dev.id).map(ToString::to_string);
    }
}

/// Computes `(start, end)` swipe points for a cardinal [`Direction`] on `screen`.
///
/// A `swipe up` moves a finger from lower Y toward upper Y.
#[must_use]
pub fn swipe_points_for_direction(
    direction: Direction,
    screen: ScreenSize,
    amount: f64,
) -> (Point, Point) {
    let frac = amount.clamp(0.05, 0.95);
    let w = f64::from(screen.width.max(10));
    let h = f64::from(screen.height.max(10));
    let cx = w * 0.5;
    let cy = h * 0.5;
    let dx = (w * frac * 0.5).clamp(2.0, w * 0.45);
    let dy = (h * frac * 0.5).clamp(2.0, h * 0.45);

    let (x1, y1, x2, y2) = match direction {
        Direction::Up => (cx, cy + dy, cx, cy - dy),
        Direction::Down => (cx, cy - dy, cx, cy + dy),
        Direction::Left => (cx + dx, cy, cx - dx, cy),
        Direction::Right => (cx - dx, cy, cx + dx, cy),
    };

    #[allow(clippy::cast_possible_truncation)]
    (
        Point {
            x: x1.round() as i32,
            y: y1.round() as i32,
        },
        Point {
            x: x2.round() as i32,
            y: y2.round() as i32,
        },
    )
}

/// Computes `(start, end)` finger swipe points for scrolling content in `direction`.
///
/// Scrolling `down` reveals lower content by swiping the finger upward; scrolling `right`
/// reveals content to the right by swiping the finger leftward.
#[must_use]
pub fn scroll_points_for_direction(
    direction: Direction,
    screen: ScreenSize,
    amount: f64,
) -> (Point, Point) {
    let finger_dir = match direction {
        Direction::Down => Direction::Up,
        Direction::Up => Direction::Down,
        Direction::Right => Direction::Left,
        Direction::Left => Direction::Right,
    };
    swipe_points_for_direction(finger_dir, screen, amount)
}

/// Returns `true` when `target` looks like a URL with a scheme (`https://`, `mailto:`, `tel:`, ...).
#[must_use]
pub fn is_url_target(target: &str) -> bool {
    let trimmed = target.trim();
    if let Some((scheme, rest)) = trimmed.split_once(':') {
        if rest.is_empty() || scheme.is_empty() {
            return false;
        }
        let valid_scheme = scheme.bytes().enumerate().all(|(i, b)| {
            if i == 0 {
                b.is_ascii_alphabetic()
            } else {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
            }
        });
        return valid_scheme
            && (rest.starts_with("//")
                || matches!(scheme, "mailto" | "tel" | "sms" | "geo" | "spotify"));
    }
    false
}

/// Resolves a friendly app name (like `settings` or `chrome`) to a platform app ID when known.
#[must_use]
pub fn resolve_app_target(target: &str, platform: Platform) -> String {
    let trimmed = target.trim();
    if is_url_target(trimmed) {
        return trimmed.to_string();
    }
    if platform == Platform::Ios {
        return resolve_ios_app_target(trimmed);
    }
    if let Some(mapped) = app_id_for(trimmed, platform) {
        return mapped.to_string();
    }
    trimmed.to_string()
}

enum AdbTransportMode {
    System(AdbClient),
    Direct {
        serial: String,
        session: Option<DirectAdbSession>,
    },
}

const MAX_DEX_RESTARTS: u8 = 3;

/// Android local backend wrapping `lusor_drivers::AdbClient` or serverless [`DirectAdbSession`]
/// with optional resident `android-engine` DEX acceleration (`AndroidDexClient`).
pub(crate) struct LocalAdbBackend {
    transport: AdbTransportMode,
    dex: Option<AndroidDexClient>,
    dex_attempted: bool,
    dex_ever_connected: bool,
    dex_restart_attempts: u8,
    #[cfg(test)]
    dex_connector: Option<Box<dyn FnMut() -> Result<AndroidDexClient, AndroidDexError> + Send>>,
}

impl LocalAdbBackend {
    pub(crate) fn new(client: AdbClient) -> Self {
        Self {
            transport: AdbTransportMode::System(client),
            dex: None,
            dex_attempted: false,
            dex_ever_connected: false,
            dex_restart_attempts: 0,
            #[cfg(test)]
            dex_connector: None,
        }
    }

    pub(crate) fn new_with_mode(serial: String, direct_adb: bool) -> Self {
        if direct_adb {
            Self {
                transport: AdbTransportMode::Direct {
                    serial,
                    session: None,
                },
                dex: None,
                dex_attempted: false,
                dex_ever_connected: false,
                dex_restart_attempts: 0,
                #[cfg(test)]
                dex_connector: None,
            }
        } else {
            Self::new(AdbClient::new(serial))
        }
    }

    #[cfg(test)]
    pub(crate) fn with_dex(client: AdbClient, dex: AndroidDexClient) -> Self {
        Self {
            transport: AdbTransportMode::System(client),
            dex: Some(dex),
            dex_attempted: true,
            dex_ever_connected: true,
            dex_restart_attempts: 0,
            dex_connector: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_dex_connector<F>(client: AdbClient, connector: F) -> Self
    where
        F: FnMut() -> Result<AndroidDexClient, AndroidDexError> + Send + 'static,
    {
        Self {
            transport: AdbTransportMode::System(client),
            dex: None,
            dex_attempted: false,
            dex_ever_connected: false,
            dex_restart_attempts: 0,
            dex_connector: Some(Box::new(connector)),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_direct_for_test(serial: String, session: DirectAdbSession) -> Self {
        Self {
            transport: AdbTransportMode::Direct {
                serial,
                session: Some(session),
            },
            dex: None,
            dex_attempted: true,
            dex_ever_connected: false,
            dex_restart_attempts: 0,
            dex_connector: None,
        }
    }

    pub(crate) fn serial(&self) -> Option<&str> {
        match &self.transport {
            AdbTransportMode::System(client) => client.serial(),
            AdbTransportMode::Direct { serial, .. } => Some(serial.as_str()),
        }
    }

    const fn is_direct_adb(&self) -> bool {
        matches!(self.transport, AdbTransportMode::Direct { .. })
    }

    pub(crate) fn driver_name(&self) -> &'static str {
        if self.dex.is_some() {
            "android-dex"
        } else if self.is_direct_adb() {
            "direct-adb"
        } else {
            "adb"
        }
    }

    pub(crate) fn android_dex_warm(&mut self) -> bool {
        self.dex.as_mut().is_some_and(AndroidDexClient::is_alive)
    }

    fn ensure_direct_session(&mut self) -> Result<&mut DirectAdbSession, String> {
        let AdbTransportMode::Direct { serial, session } = &mut self.transport else {
            return Err("not using direct-adb transport".to_string());
        };
        if session.is_none() {
            let key = AdbKeyPair::load_or_generate_default().map_err(|e| e.to_string())?;
            let connected = DirectAdbSession::connect_auto(Some(serial.as_str()), &key)
                .map_err(|e| e.to_string())?;
            *session = Some(connected);
        }
        session
            .as_mut()
            .ok_or_else(|| "direct-adb session unavailable".to_string())
    }

    fn ensure_dex(&mut self) -> Option<&mut AndroidDexClient> {
        if let Some(dex) = self.dex.as_mut() {
            if dex.is_alive() {
                return self.dex.as_mut();
            }
            self.dex = None;
        }
        if self.dex_ever_connected {
            if self.dex_restart_attempts >= MAX_DEX_RESTARTS {
                return None;
            }
            self.dex_restart_attempts += 1;
        } else {
            if self.dex_attempted {
                return None;
            }
            self.dex_attempted = true;
        }
        #[cfg(test)]
        if let Some(connector) = self.dex_connector.as_mut() {
            if let Ok(client) = connector() {
                self.dex_ever_connected = true;
                self.dex = Some(client);
                return self.dex.as_mut();
            }
            return None;
        }
        let serial = self.serial()?.to_string();
        let prefer_direct = self.is_direct_adb();
        if let Ok(client) = AndroidDexClient::connect_auto_with_direct_adb(&serial, prefer_direct) {
            self.dex_ever_connected = true;
            self.dex = Some(client);
            return self.dex.as_mut();
        }
        None
    }

    fn drop_dex_on_transport_err(&mut self, err: &AndroidDexError) -> bool {
        if err.is_transport_broken() {
            self.dex = None;
            if matches!(err, AndroidDexError::NotStaged) {
                self.dex_restart_attempts = MAX_DEX_RESTARTS;
            }
            return true;
        }
        false
    }

    fn handle_dex_mutation_err(&mut self, op: &str, err: &AndroidDexError) -> Result<(), String> {
        let broken = self.drop_dex_on_transport_err(err);
        if err.should_fallback_to_adb_for_mutation() {
            return Ok(());
        }
        if broken {
            return Err(format!(
                "android-dex {op} failed after dispatch ({err}); refusing automatic adb retry to avoid double-applying mutation"
            ));
        }
        Err(err.to_string())
    }

    fn wm_size(&mut self) -> Option<ScreenSize> {
        match &self.transport {
            AdbTransportMode::System(client) => client.wm_size().ok(),
            AdbTransportMode::Direct { .. } => self.ensure_direct_session().ok()?.wm_size().ok(),
        }
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        if let Some(dex) = self.ensure_dex() {
            match dex.screenshot_png(None) {
                Ok(bytes) => return Ok(bytes),
                Err(err) => {
                    let _ = self.drop_dex_on_transport_err(&err);
                }
            }
        }
        if self.is_direct_adb() {
            let sess = self
                .ensure_direct_session()
                .map_err(|e| CliError::runtime("screenshot_error", e))?;
            return sess
                .screencap_png()
                .map_err(|e| CliError::runtime("screenshot_error", e.to_string()));
        }
        let serial = self.serial().ok_or_else(|| {
            CliError::runtime("screenshot_error", "missing Android device serial")
        })?;
        adb_screencap(serial)
    }

    pub(crate) fn is_package_installed(&mut self, package: &str) -> Result<bool, String> {
        match &self.transport {
            AdbTransportMode::System(client) => client
                .is_package_installed(package)
                .map_err(|e| e.to_string()),
            AdbTransportMode::Direct { .. } => self
                .ensure_direct_session()?
                .is_package_installed(package)
                .map_err(|e| e.to_string()),
        }
    }

    pub(crate) fn open_app_info(&mut self, package: &str) -> Result<(), String> {
        match &self.transport {
            AdbTransportMode::System(client) => {
                client.open_app_info(package).map_err(|e| e.to_string())
            }
            AdbTransportMode::Direct { .. } => self
                .ensure_direct_session()?
                .open_app_info(package)
                .map_err(|e| e.to_string()),
        }
    }

    pub(crate) fn uninstall_package(&mut self, package: &str) -> Result<(), String> {
        match &self.transport {
            AdbTransportMode::System(client) => {
                client.uninstall_package(package).map_err(|e| e.to_string())
            }
            AdbTransportMode::Direct { .. } => self
                .ensure_direct_session()?
                .uninstall_package(package)
                .map_err(|e| e.to_string()),
        }
    }
}

/// Formats the refusal message returned when bare untargeted Android typing hits a permission prompt.
#[must_use]
pub(crate) fn phone_permission_prompt_type_error(package: &str) -> String {
    format!(
        "{} (run `phone snapshot` and tap an explicit button with `--ref`, or target a field with `phone type --ref <eN> <text>`)",
        android_permission_prompt_type_error(package)
    )
}

impl InteractBackend for LocalAdbBackend {
    fn platform(&self) -> Platform {
        Platform::Android
    }

    fn check_untargeted_type(&mut self) -> Result<(), String> {
        match &self.transport {
            AdbTransportMode::System(client) => match client.guard_untargeted_type() {
                Ok(()) => Ok(()),
                Err(AdbError::PermissionPrompt { package }) => {
                    Err(phone_permission_prompt_type_error(&package))
                }
                Err(err) => Err(err.to_string()),
            },
            AdbTransportMode::Direct { .. } => {
                let Ok(sess) = self.ensure_direct_session() else {
                    return Ok(());
                };
                match sess.guard_untargeted_type() {
                    Ok(()) => Ok(()),
                    Err(DirectAdbError::PermissionPrompt { package }) => {
                        Err(phone_permission_prompt_type_error(&package))
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
        }
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        if let Some(dex) = self.ensure_dex() {
            match dex.snapshot() {
                Ok(mut res) => {
                    if res.screen.size.is_none() {
                        res.screen.size = self.wm_size();
                    }
                    return Ok(res.screen);
                }
                Err(err) => {
                    let _ = self.drop_dex_on_transport_err(&err);
                }
            }
        }
        if self.is_direct_adb() {
            return self
                .ensure_direct_session()?
                .capture_ui()
                .map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        let xml = client.dump_ui_xml().map_err(|e| e.to_string())?;
        Ok(parse_uiautomator_snapshot(&xml, client.wm_size().ok()))
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        if let Some(dex) = self.ensure_dex() {
            match dex.display() {
                Ok(size) => return Some(size),
                Err(err) => {
                    let _ = self.drop_dex_on_transport_err(&err);
                }
            }
        }
        match &self.transport {
            AdbTransportMode::System(client) => client.current_display_size().ok(),
            AdbTransportMode::Direct { .. } => self
                .ensure_direct_session()
                .ok()?
                .current_display_size()
                .ok(),
        }
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        if point.x >= 0 && point.y >= 0 {
            if let Some(dex) = self.ensure_dex() {
                match dex.tap(point.x, point.y) {
                    Ok(_) => return Ok(()),
                    Err(err) => self.handle_dex_mutation_err("tap", &err)?,
                }
            }
        }
        if self.is_direct_adb() {
            return self
                .ensure_direct_session()?
                .tap(point.x, point.y)
                .map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        client.tap(point.x, point.y).map_err(|e| e.to_string())
    }

    fn tap_humanized(
        &mut self,
        point: Point,
        frame: Option<Frame>,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedTapOutcome, String> {
        let mut rng = HumanizeRng::from_entropy();
        let plan = plan_humanized_tap(point, frame, screen, &mut rng);
        if point.x >= 0 && point.y >= 0 {
            if let Some(dex) = self.ensure_dex() {
                if dex.supports_humanize() {
                    match dex.tap_humanized(point.x, point.y) {
                        Ok(_) => {
                            return Ok(HumanizedTapOutcome {
                                point,
                                hold_ms: None,
                                hold_applied: true,
                            });
                        }
                        Err(err) => self.handle_dex_mutation_err("tap", &err)?,
                    }
                } else {
                    match dex.tap(plan.point.x, plan.point.y) {
                        Ok(_) => {
                            return Ok(HumanizedTapOutcome {
                                point: plan.point,
                                hold_ms: Some(plan.hold_ms),
                                hold_applied: false,
                            });
                        }
                        Err(err) => self.handle_dex_mutation_err("tap", &err)?,
                    }
                }
            }
        }
        if self.is_direct_adb() {
            self.ensure_direct_session()?
                .swipe(
                    plan.point.x,
                    plan.point.y,
                    plan.point.x,
                    plan.point.y,
                    plan.hold_ms,
                )
                .map_err(|e| e.to_string())?;
            return Ok(HumanizedTapOutcome {
                point: plan.point,
                hold_ms: Some(plan.hold_ms),
                hold_applied: true,
            });
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        client
            .long_press(plan.point.x, plan.point.y, plan.hold_ms)
            .map_err(|e| e.to_string())?;
        Ok(HumanizedTapOutcome {
            point: plan.point,
            hold_ms: Some(plan.hold_ms),
            hold_applied: true,
        })
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_android_text(text).map_err(|e| e.to_string())?;
        if text.encode_utf16().count() <= MAX_DEX_TYPE_CHARS {
            if let Some(dex) = self.ensure_dex() {
                match dex.type_text(text, clear) {
                    Ok(_) => return Ok(()),
                    Err(err) => {
                        let zero_injected = matches!(
                            &err,
                            AndroidDexError::Remote {
                                details: Some(d), ..
                            } if d.get("injected").and_then(Value::as_u64) == Some(0)
                        );
                        if !(zero_injected || matches!(err, AndroidDexError::InvalidInput(_))) {
                            self.handle_dex_mutation_err("type", &err)?;
                        }
                    }
                }
            }
        }
        if self.is_direct_adb() {
            let sess = self.ensure_direct_session()?;
            if clear {
                sess.clear_focused().map_err(|e| e.to_string())?;
            }
            return sess.text(text).map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        if clear {
            client.clear_focused().map_err(|e| e.to_string())?;
        }
        client.text(text).map_err(|e| e.to_string())
    }

    fn type_text_humanized(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_android_text(text).map_err(|e| e.to_string())?;
        if text.encode_utf16().count() <= MAX_DEX_HUMANIZED_TYPE_CHARS {
            if let Some(dex) = self.ensure_dex() {
                if dex.supports_humanize() {
                    match dex.type_text_with_options(text, clear, true, false) {
                        Ok(_) => return Ok(()),
                        Err(err) => {
                            let zero_injected = matches!(
                                &err,
                                AndroidDexError::Remote {
                                    details: Some(d), ..
                                } if d.get("injected").and_then(Value::as_u64) == Some(0)
                            );
                            if !(zero_injected || matches!(err, AndroidDexError::InvalidInput(_))) {
                                self.handle_dex_mutation_err("type", &err)?;
                            }
                        }
                    }
                }
            }
        }
        let mut rng = HumanizeRng::from_entropy();
        let steps = plan_humanized_type(text, &mut rng);
        for (idx, step) in steps.iter().enumerate() {
            if step.delay_before_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(
                    step.delay_before_ms,
                )));
            }
            self.type_text(&step.chunk, clear && idx == 0)?;
        }
        Ok(())
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Err("set_value is not supported on Android".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        if start.x >= 0 && start.y >= 0 && end.x >= 0 && end.y >= 0 {
            if let Some(dex) = self.ensure_dex() {
                match dex.swipe(start.x, start.y, end.x, end.y, duration_ms) {
                    Ok(_) => return Ok(()),
                    Err(err) => self.handle_dex_mutation_err("swipe", &err)?,
                }
            }
        }
        if self.is_direct_adb() {
            return self
                .ensure_direct_session()?
                .swipe(start.x, start.y, end.x, end.y, duration_ms)
                .map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        client
            .swipe(start.x, start.y, end.x, end.y, duration_ms)
            .map_err(|e| e.to_string())
    }

    fn swipe_waypoints(
        &mut self,
        waypoints: &[SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        if self.is_direct_adb() {
            return self
                .ensure_direct_session()?
                .swipe_waypoints(waypoints, fallback_duration_ms)
                .map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        client
            .swipe_waypoints(waypoints, fallback_duration_ms)
            .map_err(|e| e.to_string())
    }

    fn swipe_humanized(
        &mut self,
        start: Point,
        end: Point,
        duration_ms: u32,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedSwipeOutcome, String> {
        if start.x >= 0 && start.y >= 0 && end.x >= 0 && end.y >= 0 {
            if let Some(dex) = self.ensure_dex() {
                if dex.supports_humanize() {
                    match dex.swipe_humanized(start.x, start.y, end.x, end.y, duration_ms) {
                        Ok(_) => {
                            return Ok(HumanizedSwipeOutcome {
                                start,
                                end,
                                duration_ms,
                                waypoints: 0,
                                curved: true,
                                limitation: None,
                            });
                        }
                        Err(err) => self.handle_dex_mutation_err("swipe", &err)?,
                    }
                } else {
                    let mut rng = HumanizeRng::from_entropy();
                    let plan = plan_humanized_swipe(start, end, duration_ms, screen, &mut rng);
                    match dex.swipe(
                        plan.start.x,
                        plan.start.y,
                        plan.end.x,
                        plan.end.y,
                        plan.duration_ms,
                    ) {
                        Ok(_) => {
                            return Ok(HumanizedSwipeOutcome {
                                start: plan.start,
                                end: plan.end,
                                duration_ms: plan.duration_ms,
                                waypoints: plan.waypoints.len(),
                                curved: false,
                                limitation: Some(
                                    "android helper dex does not advertise curved swipe support; dispatched jittered 2-point swipe"
                                        .to_string(),
                                ),
                            });
                        }
                        Err(err) => self.handle_dex_mutation_err("swipe", &err)?,
                    }
                }
            }
        }
        let resolved_screen = screen.or_else(|| self.current_screen_size());
        let mut rng = HumanizeRng::from_entropy();
        let plan = plan_humanized_swipe(start, end, duration_ms, resolved_screen, &mut rng);
        let curved = self.swipe_waypoints(&plan.waypoints, plan.duration_ms)?;
        let limitation = (!curved && plan.waypoints.len() > 2).then(|| {
            "android device fell back to straight 2-point input swipe (input motionevent unsupported)"
                .to_string()
        });
        Ok(HumanizedSwipeOutcome {
            start: plan.start,
            end: plan.end,
            duration_ms: plan.duration_ms,
            waypoints: plan.waypoints.len(),
            curved,
            limitation,
        })
    }

    fn swipe_catch(
        &mut self,
        start: Point,
        end: Point,
        opts: SwipeCatchOpts,
        screen: Option<ScreenSize>,
        humanize: bool,
    ) -> Result<SwipeCatchOutcome, String> {
        let norm = opts.clamped();
        let (eff_start, eff_end, eff_dur, waypoints) = if humanize {
            let resolved_screen = screen.or_else(|| self.current_screen_size());
            let mut rng = HumanizeRng::from_entropy();
            let h = plan_humanized_swipe(start, end, norm.duration_ms, resolved_screen, &mut rng);
            (
                h.start,
                h.end,
                h.duration_ms.clamp(1, SWIPE_CATCH_MAX_DURATION_MS),
                Some(h.waypoints),
            )
        } else {
            (start, end, norm.duration_ms, None)
        };
        let eff_opts = SwipeCatchOpts {
            duration_ms: eff_dur,
            ..norm
        };
        if eff_start.x >= 0 && eff_start.y >= 0 && eff_end.x >= 0 && eff_end.y >= 0 {
            if let Some(dex) = self.ensure_dex() {
                if dex.supports_swipe_catch() {
                    match dex.swipe_catch(eff_start.x, eff_start.y, eff_end.x, eff_end.y, eff_opts)
                    {
                        Ok(res) => {
                            return Ok(SwipeCatchOutcome {
                                start: eff_start,
                                end: eff_end,
                                duration_ms: eff_opts.duration_ms,
                                catch_after_ms: eff_opts.catch_after_ms,
                                catch_hold_ms: eff_opts.catch_hold_ms,
                                catch_back_px: eff_opts.catch_back_px,
                                lift_ms: res.lift_ms,
                                catch_gap_ms: res.catch_gap_ms,
                                late_ms: res.late_ms,
                                catch_moved_px: res.catch_moved_px,
                                skip_reason: res.skip_reason,
                                mode: "android-dex".to_string(),
                            });
                        }
                        Err(err) => self.handle_dex_mutation_err("swipe_catch", &err)?,
                    }
                }
            }
        }
        let resolved_screen = screen.or_else(|| self.current_screen_size());
        let plan = plan_host_swipe_catch(eff_start, eff_end, eff_opts, resolved_screen)?;
        if let Some(wps) = waypoints.as_deref() {
            let _ = self.swipe_waypoints(wps, plan.duration_ms)?;
        } else {
            self.swipe(plan.start, plan.end, plan.duration_ms)?;
        }
        let flick_done = std::time::Instant::now();
        let read_res = self.read_screen();
        run_guarded_host_swipe_catch(
            plan,
            eff_opts.catch_back_px,
            flick_done,
            read_res,
            |catch_pt, hold_ms| self.swipe(catch_pt, catch_pt, hold_ms),
        )
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        let code = if let Some(kc) = key_code {
            kc
        } else if let Some(name) = key {
            android_keycode_for_cli_key(name)?
        } else {
            return Err("key requires a key name or keyCode".to_string());
        };
        if code <= 1000 && android_media_session_dispatch_cmd(code).is_none() {
            if let Some(dex) = self.ensure_dex() {
                match dex.press_key_code(code) {
                    Ok(_) => return Ok(()),
                    Err(err) => self.handle_dex_mutation_err("key", &err)?,
                }
            }
        }
        if self.is_direct_adb() {
            return self
                .ensure_direct_session()?
                .keyevent(code)
                .map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        client.keyevent(code).map_err(|e| e.to_string())
    }

    fn back(&mut self) -> Result<(), String> {
        self.key(None, Some(4))
    }

    fn home(&mut self) -> Result<(), String> {
        self.key(None, Some(3))
    }

    fn recent(&mut self) -> Result<(), String> {
        self.key(None, Some(187))
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        if let Some(dex) = self.ensure_dex() {
            match dex.open(app, activity) {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if !matches!(err, AndroidDexError::InvalidInput(_)) {
                        self.handle_dex_mutation_err("open", &err)?;
                    }
                }
            }
        }
        if self.is_direct_adb() {
            let sess = self.ensure_direct_session()?;
            if is_url_target(app) {
                return sess.open_url(app).map_err(|e| e.to_string());
            }
            return sess.am_start(app, activity).map_err(|e| e.to_string());
        }
        let AdbTransportMode::System(client) = &self.transport else {
            return Err("missing Android client".to_string());
        };
        if is_url_target(app) {
            return adb_open_url(client.serial(), app);
        }
        client.am_start(app, activity).map_err(|e| e.to_string())
    }
}

/// Maps CLI press key names (`volume-up`, `power`, `enter`, `dpad_center`, `play_pause`, `stem_primary`, ...) to Android keycodes.
fn android_keycode_for_cli_key(name: &str) -> Result<u32, String> {
    match name.to_ascii_lowercase().as_str() {
        "home" => Ok(3),
        "back" => Ok(4),
        "recent" | "app_switcher" => Ok(187),
        "volume-up" | "volume_up" => Ok(24),
        "volume-down" | "volume_down" => Ok(25),
        "power" | "lock" => Ok(26),
        "enter" => Ok(android_keycode_for_press_key(PressKey::Enter)),
        "backspace" => Ok(android_keycode_for_press_key(PressKey::Backspace)),
        "tab" => Ok(android_keycode_for_press_key(PressKey::Tab)),
        "escape" => Ok(android_keycode_for_press_key(PressKey::Escape)),
        "search" => Ok(android_keycode_for_press_key(PressKey::Search)),
        "up" | "arrow-up" | "arrow_up" | "dpad_up" | "dpad-up" => {
            Ok(android_keycode_for_press_key(PressKey::ArrowUp))
        }
        "down" | "arrow-down" | "arrow_down" | "dpad_down" | "dpad-down" => {
            Ok(android_keycode_for_press_key(PressKey::ArrowDown))
        }
        "left" | "arrow-left" | "arrow_left" | "dpad_left" | "dpad-left" => {
            Ok(android_keycode_for_press_key(PressKey::ArrowLeft))
        }
        "right" | "arrow-right" | "arrow_right" | "dpad_right" | "dpad-right" => {
            Ok(android_keycode_for_press_key(PressKey::ArrowRight))
        }
        "dpad_center" | "dpad-center" | "select" | "ok" => {
            Ok(android_keycode_for_press_key(PressKey::DpadCenter))
        }
        "menu" => Ok(android_keycode_for_press_key(PressKey::Menu)),
        "play_pause" | "play-pause" => Ok(android_keycode_for_press_key(PressKey::MediaPlayPause)),
        "media_play" | "media-play" => Ok(android_keycode_for_press_key(PressKey::MediaPlay)),
        "media_pause" | "media-pause" => Ok(android_keycode_for_press_key(PressKey::MediaPause)),
        "media_next" | "media-next" => Ok(android_keycode_for_press_key(PressKey::MediaNext)),
        "media_prev" | "media-prev" => Ok(android_keycode_for_press_key(PressKey::MediaPrevious)),
        "rewind" => Ok(android_keycode_for_press_key(PressKey::MediaRewind)),
        "fast_forward" | "fast-forward" => {
            Ok(android_keycode_for_press_key(PressKey::MediaFastForward))
        }
        "channel_up" | "channel-up" => Ok(android_keycode_for_press_key(PressKey::ChannelUp)),
        "channel_down" | "channel-down" => Ok(android_keycode_for_press_key(PressKey::ChannelDown)),
        "mute" => Ok(android_keycode_for_press_key(PressKey::VolumeMute)),
        "captions" => Ok(android_keycode_for_press_key(PressKey::Captions)),
        "guide" => Ok(android_keycode_for_press_key(PressKey::Guide)),
        "info" => Ok(android_keycode_for_press_key(PressKey::Info)),
        "stem_primary" | "stem-primary" | "crown" | "watch_button" | "watch-button" => {
            Ok(android_keycode_for_press_key(PressKey::StemPrimary))
        }
        "stem_1" | "stem-1" => Ok(android_keycode_for_press_key(PressKey::Stem1)),
        "stem_2" | "stem-2" => Ok(android_keycode_for_press_key(PressKey::Stem2)),
        "stem_3" | "stem-3" => Ok(android_keycode_for_press_key(PressKey::Stem3)),
        "sleep" => Ok(android_keycode_for_press_key(PressKey::Sleep)),
        "wakeup" => Ok(android_keycode_for_press_key(PressKey::Wakeup)),
        _ => {
            if let Ok(pk) = name.parse::<PressKey>() {
                Ok(android_keycode_for_press_key(pk))
            } else {
                android_keycode_for_name(name)
                    .ok_or_else(|| format!("unknown Android key \"{name}\""))
            }
        }
    }
}

/// Adapter bridging any [`IosNativeBackend`] into `lusor_drivers::InteractBackend`.
pub(crate) struct LocalIosBackend {
    device: Option<String>,
    driver_name: &'static str,
    inner: Box<dyn IosNativeBackend>,
    wda_client: Option<lusor_drivers::wda::WdaClient>,
}

impl LocalIosBackend {
    #[cfg(test)]
    pub(crate) fn from_inner(inner: Box<dyn IosNativeBackend>) -> Self {
        Self {
            device: Some("mock-ios".to_string()),
            driver_name: "mock",
            inner,
            wda_client: None,
        }
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        self.inner
            .screenshot(self.device.as_deref())
            .map_err(|e| map_ios_driver_error("screenshot_error", e))
    }
}

impl InteractBackend for LocalIosBackend {
    fn platform(&self) -> Platform {
        Platform::Ios
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        self.inner.snapshot(self.device.as_deref())
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.inner.tap(self.device.as_deref(), point)
    }

    fn tap_with_hold(&mut self, point: Point, hold_ms: u32) -> Result<bool, String> {
        Ok(self
            .inner
            .tap_with_hold(self.device.as_deref(), point, hold_ms)?
            .is_some())
    }

    fn tap_humanized(
        &mut self,
        point: Point,
        frame: Option<Frame>,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedTapOutcome, String> {
        let mut rng = HumanizeRng::from_entropy();
        let plan = plan_humanized_tap(point, frame, screen, &mut rng);
        let applied_hold_ms =
            self.inner
                .tap_with_hold(self.device.as_deref(), plan.point, plan.hold_ms)?;
        Ok(HumanizedTapOutcome {
            point: plan.point,
            hold_ms: applied_hold_ms.or(Some(plan.hold_ms)),
            hold_applied: applied_hold_ms.is_some(),
        })
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        validate_text(text).map_err(|e| e.to_string())?;
        self.inner.type_text(self.device.as_deref(), text, clear)
    }

    fn set_value(&mut self, frame: Frame, value: &str) -> Result<(), String> {
        if let Some(client) = &self.wda_client {
            let rect = format_rect(frame[0], frame[1], frame[2], frame[3]);
            return client
                .set_value(&rect, value)
                .map(|_| ())
                .map_err(|e| e.to_string());
        }
        Err("set_value is not supported by this iOS driver".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.inner
            .swipe(self.device.as_deref(), start, end, duration_ms)
    }

    fn swipe_waypoints(
        &mut self,
        waypoints: &[SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        self.inner
            .swipe_waypoints(self.device.as_deref(), waypoints, fallback_duration_ms)
    }

    fn swipe_humanized(
        &mut self,
        start: Point,
        end: Point,
        duration_ms: u32,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedSwipeOutcome, String> {
        let mut rng = HumanizeRng::from_entropy();
        let plan = plan_humanized_swipe(start, end, duration_ms, screen, &mut rng);
        let curved = self.inner.swipe_waypoints(
            self.device.as_deref(),
            &plan.waypoints,
            plan.duration_ms,
        )?;
        let limitation = (!curved && plan.waypoints.len() > 2).then(|| {
            "iOS transport supports 2-point swipes only; dispatched jittered endpoints and duration without intermediate curved waypoints"
                .to_string()
        });
        Ok(HumanizedSwipeOutcome {
            start: plan.start,
            end: plan.end,
            duration_ms: plan.duration_ms,
            waypoints: plan.waypoints.len(),
            curved,
            limitation,
        })
    }

    fn swipe_catch(
        &mut self,
        start: Point,
        end: Point,
        opts: SwipeCatchOpts,
        screen: Option<ScreenSize>,
        humanize: bool,
    ) -> Result<SwipeCatchOutcome, String> {
        let norm = opts.clamped();
        let (eff_start, eff_end, eff_dur, waypoints) = if humanize {
            let mut rng = HumanizeRng::from_entropy();
            let h = plan_humanized_swipe(start, end, norm.duration_ms, screen, &mut rng);
            (
                h.start,
                h.end,
                h.duration_ms.clamp(1, SWIPE_CATCH_MAX_DURATION_MS),
                Some(h.waypoints),
            )
        } else {
            (start, end, norm.duration_ms, None)
        };
        let eff_opts = SwipeCatchOpts {
            duration_ms: eff_dur,
            ..norm
        };
        let plan = plan_host_swipe_catch(eff_start, eff_end, eff_opts, screen)?;
        if let Some(outcome) =
            self.inner
                .swipe_catch(self.device.as_deref(), plan.start, plan.end, eff_opts)?
        {
            return Ok(outcome);
        }
        if let Some(wps) = waypoints.as_deref() {
            let _ = self
                .inner
                .swipe_waypoints(self.device.as_deref(), wps, plan.duration_ms)?;
        } else {
            self.inner.swipe(
                self.device.as_deref(),
                plan.start,
                plan.end,
                plan.duration_ms,
            )?;
        }
        let flick_done = std::time::Instant::now();
        let read_res = self.read_screen();
        run_guarded_host_swipe_catch(
            plan,
            eff_opts.catch_back_px,
            flick_done,
            read_res,
            |catch_pt, hold_ms| {
                self.inner
                    .swipe(self.device.as_deref(), catch_pt, catch_pt, hold_ms)
            },
        )
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        if key_code.is_some() {
            return Err("numeric keyCode is not supported on iOS".to_string());
        }
        let name = key.ok_or_else(|| "key requires a key name on iOS".to_string())?;
        self.inner.press_key(self.device.as_deref(), name)
    }

    fn back(&mut self) -> Result<(), String> {
        self.inner.press_key(self.device.as_deref(), "back")
    }

    fn home(&mut self) -> Result<(), String> {
        self.inner.press_key(self.device.as_deref(), "home")
    }

    fn recent(&mut self) -> Result<(), String> {
        self.inner.press_key(self.device.as_deref(), "recent")
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        if activity.is_some() {
            return Err("activity is not supported on iOS".to_string());
        }
        self.inner.open_app(self.device.as_deref(), app)
    }
}

pub(crate) enum ResolvedLocalTarget {
    Android {
        serial: String,
        direct_adb: bool,
    },
    IosNative {
        device_id: String,
        driver: NativeIosDriver,
        remote_host: Option<RemoteIosHost>,
    },
    IosWda {
        device_id: String,
        adapter: WdaIosAdapter,
    },
    IosVphone {
        device_id: String,
        backend: VphoneBackend,
    },
    IosX86sim {
        device_id: String,
        backend: X86simBackend,
    },
    MacOs {
        backend: MacosBackend,
    },
}

impl ResolvedLocalTarget {
    const fn platform(&self) -> TargetPlatform {
        match self {
            Self::Android { .. } => TargetPlatform::Android,
            Self::IosNative { .. }
            | Self::IosWda { .. }
            | Self::IosVphone { .. }
            | Self::IosX86sim { .. } => TargetPlatform::Ios,
            Self::MacOs { .. } => TargetPlatform::MacOs,
        }
    }

    fn device_id(&self) -> &str {
        match self {
            Self::Android { serial, .. } => serial,
            Self::IosNative { device_id, .. }
            | Self::IosWda { device_id, .. }
            | Self::IosVphone { device_id, .. }
            | Self::IosX86sim { device_id, .. } => device_id,
            Self::MacOs { .. } => MACOS_DEVICE_ID,
        }
    }

    fn endpoint_identity(&self) -> String {
        match self {
            Self::Android {
                direct_adb: true, ..
            } => "android-direct-adb".to_string(),
            Self::Android {
                direct_adb: false, ..
            } => "android-adb".to_string(),
            Self::IosNative {
                remote_host: Some(host),
                ..
            } => format!("ios-host={}", host.normalized()),
            Self::IosNative {
                remote_host: None, ..
            } => "ios-native".to_string(),
            Self::IosWda { adapter, .. } => {
                format!("wda={}", adapter.url().trim().trim_end_matches('/'))
            }
            Self::IosVphone { backend, .. } => match backend.endpoint() {
                VphoneEndpoint::UnixSocket(path) => format!("vphone-sock={}", path.display()),
                VphoneEndpoint::Http { base_url, .. } => {
                    format!("vphone-url={}", base_url.trim().trim_end_matches('/'))
                }
            },
            Self::IosX86sim { backend, .. } => match backend.endpoint() {
                X86simEndpoint::Cli(path) => format!("x86sim-cli={}", path.display()),
                X86simEndpoint::Http { base_url, .. } => {
                    format!("x86sim-url={}", base_url.trim().trim_end_matches('/'))
                }
                X86simEndpoint::UnixSocket(path) => format!("x86sim-sock={}", path.display()),
            },
            Self::MacOs { .. } => "macos-native".to_string(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ReadyWdaEndpoint {
    pub(crate) url: String,
    pub(crate) id: String,
    pub(crate) status: WdaStatus,
    pub(crate) managed: bool,
    pub(crate) managed_mode: Option<String>,
}

fn ios_version_is_pre_27(version: Option<&str>) -> bool {
    version
        .and_then(|v| v.split('.').next())
        .and_then(|m| m.parse::<u32>().ok())
        .is_some_and(|major| major > 0 && major < 27)
}

pub(crate) fn resolve_discovered_wda_endpoint(
    url: &str,
    status: WdaStatus,
    managed_state: Option<&ManagedWdaState>,
    managed_verified: bool,
    allow_unmanaged_fallback: bool,
) -> Option<ReadyWdaEndpoint> {
    if let Some(st) = managed_state {
        let status_matches = verify_wda_status_matches_target(
            &status,
            &st.udid,
            st.mode == "simulator",
            st.runner_instance_id.as_deref(),
            st.team.as_ref().and(st.bundle_id.as_deref()),
        )
        .is_ok();
        if managed_verified && status_matches {
            // INVARIANT: never prefer stale state UDID over a live responder's reported UDID.
            let id = status.udid.clone().unwrap_or_else(|| st.udid.clone());
            return Some(ReadyWdaEndpoint {
                url: url.to_string(),
                id,
                status,
                managed: true,
                managed_mode: Some(st.mode.clone()),
            });
        }
        if !allow_unmanaged_fallback {
            return None;
        }
        let id = status.udid.clone().unwrap_or_else(|| url.to_string());
        return Some(ReadyWdaEndpoint {
            url: url.to_string(),
            id,
            status,
            managed: false,
            managed_mode: None,
        });
    }

    let id = status.udid.clone().unwrap_or_else(|| url.to_string());
    Some(ReadyWdaEndpoint {
        url: url.to_string(),
        id,
        status,
        managed: false,
        managed_mode: None,
    })
}

fn discover_ready_wda_endpoints(probe_default_url: bool) -> Vec<ReadyWdaEndpoint> {
    let default_url = probe_default_url
        .then(|| resolve_wda_url(None).ok())
        .flatten();
    let managed = list_active_managed_wda();
    let mut candidates: Vec<(String, Option<ManagedWdaState>, bool)> = Vec::new();
    for st in managed {
        if !candidates.iter().any(|(u, _, _)| u == &st.wda_url) {
            let is_default = default_url.as_deref() == Some(st.wda_url.as_str());
            candidates.push((st.wda_url.clone(), Some(st), is_default));
        }
    }
    if let Some(def_url) = default_url {
        if !candidates.iter().any(|(u, _, _)| u == &def_url) {
            candidates.push((def_url, None, true));
        }
    }

    let mut ready = Vec::new();
    for (url, managed_state, is_default) in candidates {
        if let Some(status) = probe_wda_ready(&url) {
            let managed_verified = managed_state
                .as_ref()
                .is_some_and(|st| verify_managed_wda_ready(st, &status).is_ok());
            if let Some(ep) = resolve_discovered_wda_endpoint(
                &url,
                status,
                managed_state.as_ref(),
                managed_verified,
                is_default,
            ) {
                ready.push(ep);
            }
        }
    }
    ready
}

fn strip_sim_runtime_prefix(runtime: &str) -> String {
    let trimmed = runtime.trim();
    for prefix in ["iOS ", "iPadOS ", "tvOS ", "watchOS ", "visionOS ", "xrOS "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn normalize_sim_device_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tail = trimmed
        .strip_prefix("com.apple.CoreSimulator.SimDeviceType.")
        .unwrap_or(trimmed);
    let normalized = tail.replace('-', " ");
    let cleaned = normalized.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// Merges booted Apple Simulators into a `phone devices` list without duplicating live WDA entries.
pub fn merge_simulator_devices(devices: &mut Vec<UnifiedDevice>, simulators: &[SimulatorDevice]) {
    for sim in simulators {
        let effective_runtime = if sim.runtime.trim().is_empty() {
            sim.runtime_identifier
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::wda::format_sim_runtime)
        } else {
            Some(sim.runtime.trim().to_string())
        };
        let sim_ios_version = effective_runtime
            .as_deref()
            .map(strip_sim_runtime_prefix)
            .unwrap_or_default();
        let normalized_device_type = sim
            .device_type_identifier
            .as_deref()
            .and_then(normalize_sim_device_type);
        let classified = classify_apple_device(
            None,
            normalized_device_type.as_deref(),
            effective_runtime.as_deref(),
            Some(&sim.name),
        );
        let authoritative_classification =
            sim.device_type_identifier.is_some() || effective_runtime.is_some();
        if let Some(existing) = devices
            .iter_mut()
            .find(|d| d.platform == "ios" && same_udid(&d.id, &sim.udid))
        {
            existing.transport = Some("simulator".to_string());
            if let Some((ff, os)) = classified {
                if existing.form_factor.is_none() || authoritative_classification {
                    existing.form_factor = Some(ff);
                }
                if existing.device_os.is_none() || authoritative_classification {
                    existing.device_os = Some(DeviceOs::from(os));
                }
            }
            if existing.name.is_none() {
                existing.name = Some(sim.name.clone());
            }
            if existing.model.is_none() {
                existing.model = Some(sim.name.clone());
            }
            if existing.ios_version.is_none() && !sim_ios_version.is_empty() {
                existing.ios_version = Some(sim_ios_version);
            }
            continue;
        }
        devices.push(UnifiedDevice {
            id: sim.udid.clone(),
            platform: "ios",
            form_factor: classified.map(|(ff, _)| ff),
            device_os: classified.map(|(_, os)| DeviceOs::from(os)),
            state: "booted".to_string(),
            transport: Some("simulator".to_string()),
            name: Some(sim.name.clone()),
            alias: None,
            model: Some(sim.name.clone()),
            ios_version: (!sim_ios_version.is_empty()).then_some(sim_ios_version),
            driver: "wda".to_string(),
            ready: false,
            recovery_hint: Some(
                "Run `phone wda start --simulator` to start WebDriverAgent for this simulator."
                    .to_string(),
            ),
        });
    }
}

pub(crate) fn merge_vphone_devices(
    devices: &mut Vec<UnifiedDevice>,
    mut vphones: Vec<VphoneDeviceInfo>,
) {
    disambiguate_discovered_vphone_ids(&mut vphones);
    for vp in vphones {
        let vp_udid = vp.udid.clone();
        if let Some(udid) = vp_udid.as_deref() {
            if let Some(existing) = devices
                .iter_mut()
                .find(|d| d.platform == "ios" && same_udid(&d.id, udid))
            {
                if existing.driver == "vphone" {
                    continue;
                }
                if !existing.ready {
                    *existing = UnifiedDevice::from_vphone(vp);
                    continue;
                }
            }
        }
        if !devices.iter().any(|d| d.id == vp.id) {
            devices.push(UnifiedDevice::from_vphone(vp));
        }
    }
}

/// Resolves a user-supplied device selector against discovered local `vphone` instances.
///
/// Exact canonical IDs win immediately; otherwise matching a bare `vm_name`, `vphone:<name>`,
/// or UDID across two or more instances returns exit-2 `ambiguous_device` instead of
/// silently picking the first VM.
pub(crate) fn resolve_vphone_query<'a>(
    vphones: &'a [VphoneDeviceInfo],
    query: &str,
) -> Result<Option<&'a VphoneDeviceInfo>, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let exact: Vec<&VphoneDeviceInfo> = vphones
        .iter()
        .filter(|v| v.id == trimmed || v.id.eq_ignore_ascii_case(trimmed))
        .collect();
    if exact.len() == 1 {
        return Ok(Some(exact[0]));
    }
    if exact.len() > 1 {
        let labels: Vec<String> = exact
            .iter()
            .map(|v| format!("{} ({})", v.id, v.endpoint.display_target()))
            .collect();
        return Err(CliError::bad_request(
            "ambiguous_device",
            format!(
                "device \"{trimmed}\" matches {} local vphone instances ({}); pass the full device ID from `phone devices`",
                exact.len(),
                labels.join(", ")
            ),
        ));
    }

    let matches: Vec<&VphoneDeviceInfo> = vphones
        .iter()
        .filter(|v| v.matches_query(trimmed))
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0])),
        n => {
            let labels: Vec<String> = matches
                .iter()
                .map(|v| format!("{} ({})", v.id, v.endpoint.display_target()))
                .collect();
            Err(CliError::bad_request(
                "ambiguous_device",
                format!(
                    "device \"{trimmed}\" matches {n} local vphone instances ({}); pass the full disambiguated device ID from `phone devices`",
                    labels.join(", ")
                ),
            ))
        }
    }
}

/// Verifies that an explicit `--device` / MCP `device` selector matches the identity reported
/// by a probed explicit `--vphone-sock` or `--vphone-url` endpoint.
pub(crate) fn verify_explicit_vphone_device_match(
    probed: &VphoneDeviceInfo,
    requested: &str,
    registry: &DeviceRegistry,
) -> Result<(), CliError> {
    let trimmed = requested.trim();
    if probed.matches_direct_identity(trimmed) {
        return Ok(());
    }
    if let Some(entry) = registry.resolve_alias(trimmed) {
        if probed.matches_direct_identity(&entry.id) {
            return Ok(());
        }
        return Err(CliError::bad_request(
            "device_mismatch",
            format!(
                "requested device \"{trimmed}\" (alias for \"{}\") does not match vphone endpoint {} (probed id {})",
                entry.id,
                probed.endpoint.display_target(),
                probed.id,
            ),
        ));
    }
    if probed.matches_display_name(trimmed) {
        return Ok(());
    }
    Err(CliError::bad_request(
        "device_mismatch",
        format!(
            "requested device \"{trimmed}\" does not match vphone endpoint {} (probed id {})",
            probed.endpoint.display_target(),
            probed.id,
        ),
    ))
}

pub(crate) fn merge_x86sim_devices(
    devices: &mut Vec<UnifiedDevice>,
    mut sims: Vec<X86simDeviceInfo>,
) {
    disambiguate_discovered_x86sim_ids(&mut sims);
    for sim in sims {
        if let Some(udid) = sim.udid.as_deref() {
            if let Some(existing) = devices
                .iter_mut()
                .find(|d| d.platform == "ios" && same_udid(&d.id, udid))
            {
                if existing.driver == "x86sim" {
                    continue;
                }
                if !existing.ready && sim.ready {
                    *existing = UnifiedDevice::from_x86sim(sim);
                    continue;
                }
            }
        }
        if !devices.iter().any(|d| d.id == sim.id) {
            devices.push(UnifiedDevice::from_x86sim(sim));
        }
    }
}

/// Resolves a user-supplied device selector against discovered local `x86sim` simulators.
///
/// Exact canonical IDs win immediately; matching a bare simulator name, `x86sim:<name>`,
/// or UDID across two or more instances returns exit-2 `ambiguous_device`.
pub(crate) fn resolve_x86sim_query<'a>(
    sims: &'a [X86simDeviceInfo],
    query: &str,
) -> Result<Option<&'a X86simDeviceInfo>, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let exact: Vec<&X86simDeviceInfo> = sims
        .iter()
        .filter(|s| s.id == trimmed || s.id.eq_ignore_ascii_case(trimmed))
        .collect();
    if exact.len() == 1 {
        return Ok(Some(exact[0]));
    }
    if exact.len() > 1 {
        let labels: Vec<String> = exact
            .iter()
            .map(|s| format!("{} ({})", s.id, s.endpoint.display_target()))
            .collect();
        return Err(CliError::bad_request(
            "ambiguous_device",
            format!(
                "device \"{trimmed}\" matches {} x86sim simulators ({}); pass the full device ID from `phone devices`",
                exact.len(),
                labels.join(", ")
            ),
        ));
    }

    let matches: Vec<&X86simDeviceInfo> =
        sims.iter().filter(|s| s.matches_query(trimmed)).collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0])),
        n => {
            let labels: Vec<String> = matches
                .iter()
                .map(|s| format!("{} ({})", s.id, s.endpoint.display_target()))
                .collect();
            Err(CliError::bad_request(
                "ambiguous_device",
                format!(
                    "device \"{trimmed}\" matches {n} x86sim simulators ({}); pass the full device ID from `phone devices`",
                    labels.join(", ")
                ),
            ))
        }
    }
}

fn x86sim_target_from_info(info: &X86simDeviceInfo) -> Result<ResolvedLocalTarget, CliError> {
    if !info.ready {
        return Err(CliError::runtime(
            "device_unavailable",
            format!(
                "x86sim simulator {} ({}) is stopped",
                info.name.as_deref().unwrap_or(&info.sim_name),
                info.id
            ),
        )
        .with_hint(format!(
            "Start this simulator with `x86sim start {}` and retry.",
            info.sim_name
        )));
    }
    let backend = X86simBackend::new(
        info.id.clone(),
        info.sim_name.clone(),
        info.endpoint.clone(),
    );
    Ok(ResolvedLocalTarget::IosX86sim {
        device_id: info.id.clone(),
        backend,
    })
}

fn prefer_direct_adb_mode(global_direct_adb: bool) -> bool {
    global_direct_adb || direct_adb_env_enabled()
}

fn active_daemon_android_serials(daemon_sock: Option<&str>) -> HashSet<String> {
    let Ok(sock_path) = resolve_daemon_socket_path(daemon_sock) else {
        return HashSet::new();
    };
    let Some(status) = probe_daemon_status(&sock_path) else {
        return HashSet::new();
    };
    if !status.running {
        return HashSet::new();
    }
    status
        .active_sessions
        .into_iter()
        .filter(|session| session.platform == "android")
        .map(|session| session.device)
        .collect()
}

pub(crate) fn direct_usb_devices_with_readiness<F>(
    usb_devices: Vec<DirectUsbAdbDevice>,
    daemon_serials: &HashSet<String>,
    detailed: bool,
    mut probe: F,
) -> Vec<AdbDevice>
where
    F: FnMut(&str) -> DirectUsbReadiness,
{
    usb_devices
        .into_iter()
        .map(|dev| {
            if daemon_serials.contains(&dev.serial) {
                return dev.to_adb_device_with_state(AdbDeviceState::Device, None);
            }
            if detailed {
                let readiness = probe(&dev.serial);
                return dev.to_adb_device_with_state(readiness.state, readiness.banner.as_ref());
            }
            dev.to_adb_device()
        })
        .collect()
}

fn direct_usb_to_adb_devices(
    usb_devices: Vec<DirectUsbAdbDevice>,
    detailed: bool,
    daemon_sock: Option<&str>,
) -> Vec<AdbDevice> {
    if usb_devices.is_empty() {
        return Vec::new();
    }
    let daemon_serials = if detailed {
        active_daemon_android_serials(daemon_sock)
    } else {
        HashSet::new()
    };
    let key = if detailed {
        AdbKeyPair::load_existing_default()
    } else {
        None
    };
    direct_usb_devices_with_readiness(usb_devices, &daemon_serials, detailed, |serial| {
        probe_usb_readiness(serial, key.as_ref())
    })
}

fn list_android_devices_with_fallback(
    prefer_direct: bool,
    detailed: bool,
    daemon_sock: Option<&str>,
) -> Result<(Vec<AdbDevice>, bool), AdbError> {
    if prefer_direct {
        let devs = direct_usb_to_adb_devices(
            list_direct_adb_usb().unwrap_or_default(),
            detailed,
            daemon_sock,
        );
        return Ok((devs, true));
    }
    let adb_res = if detailed {
        AdbClient::global().list_devices_detailed()
    } else {
        AdbClient::global().list_devices()
    };
    match adb_res {
        Ok(list) => Ok((list, false)),
        Err(AdbError::NotFound) => {
            let devs = direct_usb_to_adb_devices(
                list_direct_adb_usb().unwrap_or_default(),
                detailed,
                daemon_sock,
            );
            Ok((devs, true))
        }
        Err(err) => {
            if let Ok(direct_usb) = list_direct_adb_usb() {
                if !direct_usb.is_empty() {
                    let devs = direct_usb_to_adb_devices(direct_usb, detailed, daemon_sock);
                    return Ok((devs, true));
                }
            }
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn discover_local_devices(
    platform_filter: Option<TargetPlatform>,
    explicit_wda: Option<&str>,
    explicit_vphone_sock: Option<&str>,
    explicit_vphone_url: Option<&str>,
    explicit_x86sim_bin: Option<&str>,
    explicit_x86sim_url: Option<&str>,
    explicit_x86sim_sock: Option<&str>,
    detailed_ios: bool,
) -> Result<Vec<UnifiedDevice>, CliError> {
    discover_local_devices_with_transport(
        platform_filter,
        None,
        explicit_wda,
        explicit_vphone_sock,
        explicit_vphone_url,
        explicit_x86sim_bin,
        explicit_x86sim_url,
        explicit_x86sim_sock,
        detailed_ios,
        direct_adb_env_enabled(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn discover_local_devices_with_transport(
    platform_filter: Option<TargetPlatform>,
    explicit_ios_host: Option<&RemoteIosHost>,
    explicit_wda: Option<&str>,
    explicit_vphone_sock: Option<&str>,
    explicit_vphone_url: Option<&str>,
    explicit_x86sim_bin: Option<&str>,
    explicit_x86sim_url: Option<&str>,
    explicit_x86sim_sock: Option<&str>,
    detailed_ios: bool,
    prefer_direct_adb: bool,
    daemon_sock: Option<&str>,
) -> Result<Vec<UnifiedDevice>, CliError> {
    let explicit_vphone =
        resolve_explicit_vphone_endpoint(explicit_vphone_sock, explicit_vphone_url)
            .map_err(|e| CliError::bad_request("bad_request", e))?;
    let explicit_x86sim = resolve_explicit_x86sim_endpoint(
        explicit_x86sim_bin,
        explicit_x86sim_url,
        explicit_x86sim_sock,
    )
    .map_err(|e| CliError::bad_request("bad_request", e))?;

    if platform_filter == Some(TargetPlatform::MacOs) {
        if explicit_ios_host.is_some()
            || explicit_wda.is_some()
            || explicit_vphone.is_some()
            || explicit_x86sim.is_some()
        {
            return Err(CliError::bad_request(
                "bad_request",
                "--platform macos cannot be combined with --ios-host, --wda-url, --vphone-*, or --x86sim-*",
            ));
        }
        if !is_macos_host() {
            return Err(not_supported_on_host_error());
        }
        let report = probe_macos_doctor()?;
        let mut devices = vec![UnifiedDevice::from_macos(report)];
        let registry = load_default_device_registry_best_effort();
        attach_device_aliases(&mut devices, &registry);
        return Ok(devices);
    }

    if explicit_ios_host.is_some() && platform_filter == Some(TargetPlatform::Android) {
        return Err(CliError::bad_request(
            "bad_request",
            "--ios-host targets iOS 27+ RemotePairing and cannot be combined with --platform android",
        ));
    }
    if explicit_vphone.is_some() && platform_filter == Some(TargetPlatform::Android) {
        return Err(CliError::bad_request(
            "bad_request",
            "--vphone-sock / --vphone-url target iOS virtual devices and cannot be combined with --platform android",
        ));
    }
    if explicit_x86sim.is_some() && platform_filter == Some(TargetPlatform::Android) {
        return Err(CliError::bad_request(
            "bad_request",
            "--x86sim-bin / --x86sim-url / --x86sim-sock target Apple simulators and cannot be combined with --platform android",
        ));
    }

    let mut devices: Vec<UnifiedDevice> = Vec::new();

    if platform_filter != Some(TargetPlatform::Ios)
        && explicit_ios_host.is_none()
        && explicit_wda.is_none()
        && explicit_vphone.is_none()
        && explicit_x86sim.is_none()
    {
        if let Ok((adb_list, used_direct)) =
            list_android_devices_with_fallback(prefer_direct_adb, detailed_ios, daemon_sock)
        {
            devices.extend(adb_list.into_iter().map(|dev| {
                let mut u = UnifiedDevice::from_adb(dev);
                if used_direct {
                    u.driver = "direct-adb".to_string();
                }
                u
            }));
        }
    }

    if platform_filter != Some(TargetPlatform::Android) {
        discover_local_ios_devices(
            &mut devices,
            explicit_ios_host,
            explicit_wda,
            explicit_vphone.as_ref(),
            explicit_x86sim.as_ref(),
            detailed_ios,
        )?;
    }

    if platform_filter.is_none()
        && explicit_ios_host.is_none()
        && explicit_wda.is_none()
        && explicit_vphone.is_none()
        && explicit_x86sim.is_none()
    {
        if let Some(report) = discover_macos_device() {
            devices.push(UnifiedDevice::from_macos(report));
        }
    }

    let registry = load_default_device_registry_best_effort();
    attach_device_aliases(&mut devices, &registry);
    Ok(devices)
}

#[allow(clippy::too_many_lines)]
fn discover_local_ios_devices(
    devices: &mut Vec<UnifiedDevice>,
    explicit_ios_host: Option<&RemoteIosHost>,
    explicit_wda: Option<&str>,
    explicit_vphone: Option<&crate::vphone::VphoneEndpoint>,
    explicit_x86sim: Option<&X86simEndpoint>,
    detailed_ios: bool,
) -> Result<(), CliError> {
    if let Some(host) = explicit_ios_host {
        let store = RemotePairingStore::from_env();
        match store.resolve_for_endpoint(host, None) {
            Ok(rec) => {
                devices.push(UnifiedDevice::from_ios(ios_device_from_remote_record(
                    &rec,
                    Some(host),
                )));
            }
            Err(_) => {
                devices.push(UnifiedDevice::from_ios(IosDeviceInfo {
                    id: host.normalized(),
                    name: None,
                    model: None,
                    state: "unpaired".to_string(),
                    transport: Some("remote-pairing".to_string()),
                    ios_version: None,
                    driver: "native".to_string(),
                    ready: Some(false),
                    recovery_hint: Some(format!(
                        "Run `phone devices pair-remote {}` to pair explicitly.",
                        host.display_for_cli()
                    )),
                }));
            }
        }
        return Ok(());
    }
    if let Some(endpoint) = explicit_x86sim {
        let sims = probe_x86sim_endpoint(endpoint).map_err(|err| {
            CliError::runtime(
                "device_unavailable",
                format!(
                    "x86sim endpoint {} is not reachable: {err}",
                    endpoint.display_target()
                ),
            )
        })?;
        merge_x86sim_devices(devices, sims);
        return Ok(());
    }
    if let Some(endpoint) = explicit_vphone {
        if let Ok(info) = probe_vphone_endpoint(endpoint, None) {
            devices.push(UnifiedDevice::from_vphone(info));
        }
        return Ok(());
    }
    if let Some(raw_wda) = explicit_wda {
        let normalized =
            resolve_wda_url(Some(raw_wda)).map_err(|e| CliError::bad_request("bad_request", e))?;
        if let Ok(adapter) = WdaIosAdapter::new(&normalized) {
            if let Ok(list) = adapter.list_devices() {
                devices.extend(list.into_iter().map(UnifiedDevice::from_ios));
            }
        }
        return Ok(());
    }

    if let Ok(driver) = NativeIosDriver::discover() {
        let list_res = if detailed_ios {
            driver.list_devices()
        } else {
            driver.list_devices_fast()
        };
        if let Ok(list) = list_res {
            devices.extend(list.into_iter().map(UnifiedDevice::from_ios));
        }
    }
    for endpoint in discover_ready_wda_endpoints(true) {
        if let Some(existing) = devices
            .iter_mut()
            .find(|d| d.platform == "ios" && same_udid(&d.id, &endpoint.id))
        {
            if endpoint.managed || ios_version_is_pre_27(endpoint.status.ios_version.as_deref()) {
                existing.driver = "wda".to_string();
                existing.state = "ready".to_string();
                existing.ready = true;
                existing.recovery_hint = None;
                if endpoint.managed_mode.as_deref() == Some("simulator") {
                    existing.transport = Some("simulator".to_string());
                }
                if existing.name.is_none() {
                    existing.name.clone_from(&endpoint.status.model);
                }
                if existing.model.is_none() {
                    existing.model = endpoint.status.model;
                }
                if existing.ios_version.is_none() {
                    existing.ios_version = endpoint.status.ios_version;
                }
            }
        } else {
            let transport = if endpoint.managed_mode.as_deref() == Some("simulator") {
                "simulator".to_string()
            } else {
                "wda".to_string()
            };
            let classified =
                classify_apple_device(endpoint.status.model.as_deref(), None, None, None);
            devices.push(UnifiedDevice {
                id: endpoint.id,
                platform: "ios",
                form_factor: classified.map(|(ff, _)| ff),
                device_os: classified.map(|(_, os)| DeviceOs::from(os)),
                state: "ready".to_string(),
                transport: Some(transport),
                name: endpoint.status.model.clone(),
                alias: None,
                model: endpoint.status.model,
                ios_version: endpoint.status.ios_version,
                driver: "wda".to_string(),
                ready: true,
                recovery_hint: None,
            });
        }
    }
    merge_vphone_devices(devices, discover_vphone_devices());
    merge_x86sim_devices(devices, discover_x86sim_devices());
    merge_simulator_devices(devices, &list_booted_simulators());
    if let Ok(saved_remote) = lusor_ios_native::list_remote_pairings() {
        for rec in saved_remote {
            if !devices
                .iter()
                .any(|d| d.platform == "ios" && same_udid(&d.id, &rec.udid))
            {
                devices.push(UnifiedDevice::from_ios(ios_device_from_remote_record(
                    &rec, None,
                )));
            }
        }
    }
    Ok(())
}

/// Lists all local Android (`adb` / serverless `direct-adb`) and iOS (`native` / `wda` /
/// `vphone` / `x86sim` / booted simulators / saved `RemotePairing`) devices.
///
/// # Errors
///
/// Returns [`CliError`] if `--ios-host`, `--wda-url`, `--vphone-*`, or `--x86sim-*` is invalid.
pub fn run_local_devices(global: &GlobalOptions) -> Result<CommandOutput, CliError> {
    let effective_ios_host = resolve_effective_ios_host(global)?;
    let usbmux_scope = (effective_ios_host.is_none())
        .then(|| EmbeddedUsbmuxScope::maybe_activate(global.embedded_usbmuxd));
    let prefer_direct = prefer_direct_adb_mode(global.direct_adb);
    let adb_on_path = find_executable_on_path("adb").is_some();
    let direct_report = probe_direct_adb_doctor();
    let devices = discover_local_devices_with_transport(
        global.platform,
        effective_ios_host.as_ref(),
        global.wda_url.as_deref(),
        global.vphone_sock.as_deref(),
        global.vphone_url.as_deref(),
        global.x86sim_bin.as_deref(),
        global.x86sim_url.as_deref(),
        global.x86sim_sock.as_deref(),
        true,
        prefer_direct,
        global.daemon_sock.as_deref(),
    )?;
    let text = match global.output_format() {
        OutputFormat::Markdown => format_devices_markdown(&devices),
        OutputFormat::Compact | OutputFormat::Json => format_devices_compact(&devices),
    };
    let ios_usbmux_json = match usbmux_scope.as_ref() {
        Some(scope) => {
            let report = scope.report();
            json!({
                "mode": report.mode,
                "embeddedActive": report.embedded_active,
                "systemReachable": report.system_reachable,
                "usbAppleDevices": report.usb_apple_devices,
            })
        }
        None => json!({
            "mode": "remote-pairing",
            "embeddedActive": false,
            "systemReachable": false,
            "usbAppleDevices": 0,
        }),
    };
    Ok(CommandOutput::ok(
        text,
        json!({
            "mode": "local",
            "devices": devices,
            "transports": {
                "android": {
                    "mode": if prefer_direct || !adb_on_path { "direct-adb" } else { "adb" },
                    "adbOnPath": adb_on_path,
                    "directAdbAvailable": direct_report.usb_available,
                    "directAdbUsbDevices": direct_report.usb_devices.len(),
                },
                "iosUsbmuxd": ios_usbmux_json,
                "iosRemoteHost": effective_ios_host.as_ref().map(RemoteIosHost::normalized),
            }
        }),
    ))
}

/// Pairs this host's ADB RSA key with an Android Wireless Debugging pairing port over TLS 1.3 +
/// BoringSSL-compatible Ed25519 SPAKE2 (`phone android pair <host:port> <code>`).
///
/// Never echoes the pairing code in stdout, JSON output, or error messages.
///
/// # Errors
///
/// Returns [`CliError`] on invalid address/code, key failure, network failure, or SPAKE2 auth failure.
pub fn run_android_pair(
    _global: &GlobalOptions,
    host_port: &str,
    code: &str,
) -> Result<CommandOutput, CliError> {
    let key = AdbKeyPair::load_or_generate_default()
        .map_err(|err| CliError::runtime("adb_key_error", err.to_string()))?;
    let paired = direct_adb_pair_wireless(host_port, code, &key)
        .map_err(|err| CliError::runtime("android_pair_failed", err.to_string()))?;
    let text = format!(
        "ok: paired with {} (guid: {}) via serverless Direct ADB TLS 1.3 + SPAKE2",
        paired.host_port, paired.device_guid
    );
    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "pair",
            "hostPort": paired.host_port,
            "deviceGuid": paired.device_guid,
            "certSha256": paired.cert_sha256,
            "keyPath": paired.key_path.map(|p| p.display().to_string()),
            "transport": "direct-adb-tls-spake2",
        }),
    ))
}

/// Assigns or clears a custom device alias in `~/.phone-cli/devices.json`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid alias, duplicate alias conflict, ambiguous display name,
/// or filesystem error.
pub fn run_devices_rename(
    global: &GlobalOptions,
    target: &str,
    new_alias: Option<&str>,
) -> Result<CommandOutput, CliError> {
    let vphone_live = if global.cloud
        || matches!(
            global.platform,
            Some(TargetPlatform::Android | TargetPlatform::MacOs)
        ) {
        Vec::new()
    } else {
        discover_vphone_devices()
    };
    let x86sim_live = if global.cloud
        || matches!(
            global.platform,
            Some(TargetPlatform::Android | TargetPlatform::MacOs)
        ) {
        Vec::new()
    } else {
        discover_x86sim_devices()
    };
    let visible = if global.cloud {
        let cfg = cloud::resolve_cloud_config()?;
        cloud::fetch_cloud_devices(&cfg)?
    } else {
        discover_local_devices_with_transport(
            global.platform,
            None,
            global.wda_url.as_deref(),
            global.vphone_sock.as_deref(),
            global.vphone_url.as_deref(),
            global.x86sim_bin.as_deref(),
            global.x86sim_url.as_deref(),
            global.x86sim_sock.as_deref(),
            true,
            prefer_direct_adb_mode(global.direct_adb),
            global.daemon_sock.as_deref(),
        )?
    };
    let resolvable: Vec<ResolvableDevice> =
        visible.iter().map(UnifiedDevice::to_resolvable).collect();

    if let Some(raw_alias) = new_alias {
        let (canonical_id, alias) = update_default_device_registry(|registry| {
            let canonical_id = if let Some(vp) = resolve_vphone_query(&vphone_live, target)? {
                vp.id.clone()
            } else if let Some(sim) = resolve_x86sim_query(&x86sim_live, target)? {
                sim.id.clone()
            } else {
                match resolve_device_query(target, &resolvable, registry)? {
                    DeviceLookup::MatchedLive(id) | DeviceLookup::MatchedStoredAlias { id, .. } => {
                        id
                    }
                    DeviceLookup::NotFound => target.trim().to_string(),
                }
            };
            let alias = registry.set_alias(&canonical_id, raw_alias)?;
            Ok(((canonical_id, alias), true))
        })?;
        let text = format!("ok: renamed {canonical_id} to \"{alias}\"");
        return Ok(CommandOutput::ok(
            text,
            json!({
                "action": "rename",
                "id": canonical_id,
                "alias": alias,
            }),
        ));
    }

    let (canonical_id, cleared) = update_default_device_registry(|registry| {
        let canonical_id = if let Some(vp) = resolve_vphone_query(&vphone_live, target)? {
            vp.id.clone()
        } else if let Some(sim) = resolve_x86sim_query(&x86sim_live, target)? {
            sim.id.clone()
        } else {
            match resolve_device_query(target, &resolvable, registry)? {
                DeviceLookup::MatchedLive(id) | DeviceLookup::MatchedStoredAlias { id, .. } => id,
                DeviceLookup::NotFound => target.trim().to_string(),
            }
        };
        let cleared = registry.clear_alias(&canonical_id);
        let changed = cleared.is_some();
        Ok(((canonical_id, cleared), changed))
    })?;
    let resolved_id = cleared
        .as_ref()
        .map_or(canonical_id.as_str(), |prev| prev.id.as_str());
    let prev_alias = cleared.as_ref().and_then(|prev| prev.alias.clone());
    let text = if let Some(prev) = &prev_alias {
        format!("ok: cleared alias \"{prev}\" for {resolved_id}")
    } else {
        format!("ok: no alias was set for {resolved_id}")
    };
    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "unname",
            "id": resolved_id,
            "cleared": cleared.is_some(),
            "previousAlias": prev_alias,
        }),
    ))
}

/// Enables iPhone wireless lockdown connections (`EnableWifiConnections = true`) over USB so
/// unplugging USB keeps the iPhone reachable over Wi-Fi without Finder or Xcode.
///
/// # Errors
///
/// Returns [`CliError`] if `--cloud` is passed, no matching USB iPhone is attached,
/// multiple USB iPhones require disambiguation, or lockdown fails.
#[allow(clippy::too_many_lines)]
pub fn run_devices_wifi(
    global: &GlobalOptions,
    target: Option<&str>,
) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices wifi` is only for local USB-attached iPhones (omit --cloud)",
        ));
    }
    if global.platform == Some(TargetPlatform::MacOs) {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices wifi` is only for local USB-attached iPhones, not --platform macos",
        ));
    }

    let driver = NativeIosDriver::discover().map_err(|e| CliError::runtime("ios_driver", e))?;
    let ios_infos = driver.list_devices().unwrap_or_default();
    let registry = load_default_device_registry_best_effort();
    let mut ios_devices: Vec<UnifiedDevice> =
        ios_infos.into_iter().map(UnifiedDevice::from_ios).collect();
    attach_device_aliases(&mut ios_devices, &registry);

    let want = target.or(global.device.as_deref());
    let udid = if let Some(query) = want {
        let resolvable: Vec<ResolvableDevice> = ios_devices
            .iter()
            .map(UnifiedDevice::to_resolvable)
            .collect();
        match resolve_device_query(query, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) | DeviceLookup::MatchedStoredAlias { id, .. } => id,
            DeviceLookup::NotFound => query.trim().to_string(),
        }
    } else {
        let usb_only: Vec<&UnifiedDevice> = ios_devices
            .iter()
            .filter(|d| d.transport.as_deref() == Some("usb"))
            .collect();
        match usb_only.len() {
            0 => {
                if !ios_devices.is_empty() {
                    return Err(CliError::runtime(
                        "usb_required",
                        "no USB-attached iPhone found (only Wi-Fi iPhone(s) visible); connect your iPhone over USB once to enable wireless lockdown",
                    ));
                }
                return Err(CliError::runtime(
                    "no_device",
                    "no USB-attached iPhone found; connect your iPhone over USB and retry `phone devices wifi`",
                ));
            }
            1 => usb_only[0].id.clone(),
            n => {
                let labels: Vec<String> = usb_only.iter().map(|d| d.friendly_label()).collect();
                return Err(CliError::bad_request(
                    "device_required",
                    format!(
                        "{n} USB iPhones connected ({}); pass `phone devices wifi <id-or-name>`",
                        labels.join(", ")
                    ),
                ));
            }
        }
    };

    let report = driver.enable_wifi(&udid).map_err(|(code, message)| {
        if code == "bad_request" {
            CliError::bad_request(code, message)
        } else {
            let cli_err = CliError::runtime(code, message);
            if code == "untrusted" {
                cli_err.with_hint(
                    "Unlock the iPhone, tap Trust on the device prompt, and retry `phone devices wifi`.",
                )
            } else {
                cli_err
            }
        }
    })?;
    if report.wifi_connections {
        record_wifi_enabled_best_effort(&report.udid);
    }

    let matched_dev = ios_devices.iter().find(|d| same_udid(&d.id, &report.udid));
    let label = matched_dev.map_or_else(|| report.udid.clone(), UnifiedDevice::friendly_label);
    let mut text = if report.already_enabled {
        format!("ok: Wi-Fi connections already enabled on {label}")
    } else {
        format!(
            "ok: enabled Wi-Fi connections on {label}; unplugging USB will keep this iPhone reachable over Wi-Fi"
        )
    };
    if let Some(warn) = &report.warning {
        let _ = write!(text, "\nwarning: {warn}");
    }

    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "wifi",
            "udid": report.udid,
            "name": matched_dev.and_then(|d| d.name.clone()),
            "alias": matched_dev.and_then(|d| d.alias.clone()),
            "wifiConnections": report.wifi_connections,
            "wifiDebugging": report.wifi_debugging,
            "alreadyEnabled": report.already_enabled,
            "warning": report.warning,
        }),
    ))
}

/// Explicitly pairs this host with an iOS 27+ iPhone over Wi-Fi or Tailscale `RemotePairing`
/// (or seeds a `RemotePairing` credential over USB when `usb == true`).
///
/// Requires explicit user approval on the iPhone (Trust prompt or 6-digit PIN). Never echoes
/// PIN values or pairing keys in stdout, stderr, JSON output, or error messages.
///
/// # Errors
///
/// Returns [`CliError`] on conflicting flags, invalid host/PIN, network error, user rejection,
/// or storage failure.
#[allow(clippy::too_many_lines)]
pub fn run_devices_pair_remote(
    global: &GlobalOptions,
    host: Option<&str>,
    pin: Option<&str>,
    pin_env: Option<&str>,
    udid: Option<&str>,
    usb: bool,
) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices pair-remote` is only for local Wi-Fi or Tailscale iPhones (omit --cloud)",
        ));
    }
    if matches!(
        global.platform,
        Some(TargetPlatform::Android | TargetPlatform::MacOs)
    ) {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices pair-remote` targets iOS 27+ iPhones and cannot be combined with --platform android or --platform macos",
        ));
    }

    let endpoint = match host {
        Some(raw) => Some(
            crate::ios_native::parse_ios_host(raw)
                .map_err(|e| CliError::bad_request("bad_request", e))?,
        ),
        None if usb => None,
        None => {
            return Err(CliError::bad_request(
                "bad_request",
                "devices pair-remote requires <host[:port]> (or pass --usb to seed RemotePairing over USB)",
            ));
        }
    };

    let resolved_pin: Option<String> = if let Some(raw_pin) = pin {
        Some(
            lusor_ios_native::validate_remote_pin(raw_pin)
                .map_err(|e| CliError::bad_request("bad_request", e.message))?,
        )
    } else if let Some(var_name) = pin_env {
        let raw_val = std::env::var(var_name).map_err(|_| {
            CliError::bad_request(
                "bad_request",
                format!("environment variable \"{var_name}\" passed to --pin-env is not set"),
            )
        })?;
        Some(
            lusor_ios_native::validate_remote_pin(&raw_val)
                .map_err(|e| CliError::bad_request("bad_request", e.message))?,
        )
    } else {
        None
    };

    let expected_udid = udid.or(global.device.as_deref()).map(|raw| {
        let registry = load_default_device_registry_best_effort();
        registry
            .resolve_alias(raw)
            .map_or_else(|| raw.trim().to_string(), |entry| entry.id.clone())
    });

    let store = RemotePairingStore::from_env();
    let driver = InProcessIosNativeDriver::new().map_err(|e| CliError::runtime("ios_driver", e))?;
    let json_mode = global.output_format() == OutputFormat::Json;

    let wait_cb = move |msg: &str| {
        if !json_mode {
            eprintln!("{msg}");
        }
    };
    let pin_cb = move || -> Result<String, lusor_ios_native::Error> {
        use std::io::{BufRead, IsTerminal, Write as _};
        if let Some(p) = resolved_pin.as_deref() {
            return Ok(p.to_string());
        }
        if !std::io::stdin().is_terminal() {
            return Err(lusor_ios_native::Error {
                code: "pairing_pin_required",
                message: "device requested a 6-digit RemotePairing PIN; rerun with --pin <6-digits> or --pin-env <VAR>".to_string(),
            });
        }
        eprint!("Enter 6-digit PIN shown on iPhone: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|_| lusor_ios_native::Error {
                code: "pairing_pin_required",
                message: "failed to read 6-digit RemotePairing PIN from terminal".to_string(),
            })?;
        lusor_ios_native::validate_remote_pin(&line)
    };

    let outcome_res = if usb {
        driver.seed_remote_pairing_usb(
            expected_udid.as_deref(),
            endpoint.as_ref(),
            &store,
            wait_cb,
            pin_cb,
        )
    } else {
        let ep = endpoint.as_ref().ok_or_else(|| {
            CliError::bad_request("bad_request", "devices pair-remote requires <host[:port]>")
        })?;
        driver.pair_remote(ep, expected_udid.as_deref(), &store, wait_cb, pin_cb)
    };

    let outcome = outcome_res.map_err(|err| {
        if err.code == "bad_request" || err.code == "device_mismatch" {
            CliError::bad_request(err.code, err.message)
        } else {
            CliError::runtime(err.code, err.message)
        }
    })?;

    let rec = &outcome.record;
    let label = rec
        .name
        .as_deref()
        .or(rec.model.as_deref())
        .unwrap_or(&rec.udid);
    let cli_host = rec.cli_host();
    let connect_hint = cli_host.as_deref().map_or_else(
        || format!("phone --device {} --ios-host <ip> snapshot", rec.udid),
        |h| format!("phone --ios-host {h} snapshot"),
    );
    let text = if outcome.already_paired {
        format!(
            "ok: RemotePairing credential already verified for {label} ({}); run `{connect_hint}`",
            rec.udid
        )
    } else {
        format!(
            "ok: paired with {label} ({}) via RemotePairing; run `{connect_hint}`",
            rec.udid
        )
    };

    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "pair-remote",
            "udid": rec.udid,
            "host": rec.host,
            "port": rec.port,
            "name": rec.name,
            "model": rec.model,
            "pairedAtUnix": rec.paired_at_unix,
            "alreadyPaired": outcome.already_paired,
            "transport": "remote-pairing",
        }),
    ))
}

/// Removes a stored iOS 27+ `RemotePairing` credential by UDID, custom alias, or remote host.
///
/// # Errors
///
/// Returns [`CliError`] on conflicting flags, missing/ambiguous target, or storage error.
pub fn run_devices_unpair_remote(
    global: &GlobalOptions,
    target: &str,
) -> Result<CommandOutput, CliError> {
    if global.cloud {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices unpair-remote` is only for local RemotePairing credentials (omit --cloud)",
        ));
    }
    if matches!(
        global.platform,
        Some(TargetPlatform::Android | TargetPlatform::MacOs)
    ) {
        return Err(CliError::bad_request(
            "bad_request",
            "`phone devices unpair-remote` targets iOS 27+ RemotePairing credentials",
        ));
    }

    let registry = load_default_device_registry_best_effort();
    let query = registry
        .resolve_alias(target)
        .map_or_else(|| target.trim().to_string(), |entry| entry.id.clone());
    let store = RemotePairingStore::from_env();
    let removed = store.remove(&query).map_err(|err| {
        if err.code == "bad_request" || err.code == "not_found" || err.code == "ambiguous_device" {
            CliError::bad_request(err.code, err.message)
        } else {
            CliError::runtime(err.code, err.message)
        }
    })?;

    let label = removed
        .name
        .as_deref()
        .or(removed.model.as_deref())
        .unwrap_or(&removed.udid);
    let text = format!(
        "ok: removed RemotePairing credential for {label} ({})",
        removed.udid
    );
    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "unpair-remote",
            "udid": removed.udid,
            "host": removed.host,
            "port": removed.port,
            "removed": true,
        }),
    ))
}

/// Formats a list of devices into compact plain-text lines showing real names,
/// OS versions, form-factor / OS tags, and custom aliases.
#[must_use]
pub fn format_devices_compact(devices: &[UnifiedDevice]) -> String {
    if devices.is_empty() {
        return "no devices found".to_string();
    }
    let mut out = String::new();
    for (idx, dev) in devices.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let transport = dev.transport.as_deref().unwrap_or("-");
        let label = format_device_display_label(dev);
        let form_tag = match (dev.form_factor, dev.device_os) {
            (Some(ff), Some(os)) => format!("  [{ff}/{os}]"),
            (Some(ff), None) => format!("  [{ff}]"),
            (None, Some(os)) => format!("  [{os}]"),
            (None, None) => String::new(),
        };
        let _ = write!(
            out,
            "{}  {}  {}  {}  {}{form_tag}  ({})",
            dev.platform, dev.id, dev.state, transport, label, dev.driver
        );
    }
    out
}

/// Formats a list of devices as a clean Markdown table including `formFactor` and `deviceOs`.
#[must_use]
pub fn format_devices_markdown(devices: &[UnifiedDevice]) -> String {
    if devices.is_empty() {
        return "# Devices\n\n_(no devices found)_".to_string();
    }
    let mut out = String::from(
        "# Devices\n\n| Platform | Form Factor | OS | ID | State | Transport | Name | Driver |\n| --- | --- | --- | --- | --- | --- | --- | --- |",
    );
    for dev in devices {
        let ff = dev.form_factor.map_or("-", FormFactor::as_str);
        let os = dev.device_os.map_or("-", DeviceOs::as_str);
        let transport = dev.transport.as_deref().unwrap_or("-");
        let label = format_device_display_label(dev);
        let _ = write!(
            out,
            "\n| {} | {} | {} | {} | {} | {} | {} | {} |",
            dev.platform,
            ff,
            os,
            escape_md_cell(&dev.id),
            escape_md_cell(&dev.state),
            escape_md_cell(transport),
            escape_md_cell(&label),
            escape_md_cell(&dev.driver),
        );
    }
    out
}

fn format_device_display_label(dev: &UnifiedDevice) -> String {
    let base_name = dev
        .name
        .as_deref()
        .or(dev.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let alias = dev
        .alias
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut label = match (alias, base_name) {
        (Some(a), Some(n)) if a.eq_ignore_ascii_case(n) => a.to_string(),
        (Some(a), Some(n)) => format!("{a} [{n}]"),
        (Some(a), None) => a.to_string(),
        (None, Some(n)) => n.to_string(),
        (None, None) => "-".to_string(),
    };
    if let Some(ver) = dev
        .ios_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let os_name = dev.device_os.map_or("iOS", DeviceOs::display_label);
        if label == "-" {
            label = format!("{os_name} {ver}");
        } else {
            let _ = write!(label, " ({os_name} {ver})");
        }
    }
    label
}

fn escape_md_cell(raw: &str) -> String {
    raw.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// Smart default selection when no `--device` flag is passed.
///
/// Separates ready devices from non-ready devices (such as pre-iOS 27 iPhones without WDA,
/// unauthorized Androids, or unstarted Simulators):
/// - Exactly 1 ready device -> auto-select it.
/// - 2+ ready devices -> return exit-2 `device_required` listing friendly names/aliases and IDs.
/// - 0 ready devices and exactly 1 non-ready device that is a detected Direct ADB USB Android
///   (`platform == "android"`, `driver == "direct-adb"`, `state == "detected"`,
///   `transport == Some("usb")`) -> auto-select it so the Direct ADB handshake can proceed.
/// - 0 ready devices and any other 1+ non-ready devices -> return actionable `device_unavailable`
///   naming the device(s) and next command.
/// - 0 total devices -> return `device_unavailable`.
///
/// # Errors
///
/// Returns [`CliError`] when zero or multiple ready devices are available (other than the sole
/// detected Direct ADB USB exception above).
pub fn select_default_local_device(devices: &[UnifiedDevice]) -> Result<&UnifiedDevice, CliError> {
    // INVARIANT: never hijack the user's Mac desktop during implicit phone auto-selection;
    // macOS desktop requires explicit `--platform macos` or `-d macos`.
    let phone_devices: Vec<&UnifiedDevice> =
        devices.iter().filter(|d| d.platform != "macos").collect();
    let ready: Vec<&UnifiedDevice> = phone_devices.iter().copied().filter(|d| d.ready).collect();
    let non_ready: Vec<&UnifiedDevice> =
        phone_devices.iter().copied().filter(|d| !d.ready).collect();

    match ready.len() {
        1 => Ok(ready[0]),
        n if n > 1 => {
            let labels: Vec<String> = ready
                .iter()
                .map(|d| format!("{} [{}]", d.friendly_label(), d.platform))
                .collect();
            Err(CliError::bad_request(
                "device_required",
                format!(
                    "{n} ready devices connected ({}); pass --device <id-or-name> or --platform <ios|android>",
                    labels.join(", ")
                ),
            ))
        }
        _ => {
            if non_ready.is_empty() {
                return Err(CliError::runtime(
                    "device_unavailable",
                    "no connected iPhone or Android device found; run `phone doctor` or pass --cloud",
                ));
            }
            if non_ready.len() == 1 {
                let dev = non_ready[0];
                if dev.platform == "android"
                    && dev.driver == "direct-adb"
                    && dev.state == "detected"
                    && dev.transport.as_deref() == Some("usb")
                {
                    return Ok(dev);
                }
                let mut err = CliError::runtime(
                    "device_unavailable",
                    format!(
                        "{} device {} is not ready ({})",
                        dev.platform,
                        dev.friendly_label(),
                        dev.state
                    ),
                );
                if let Some(hint) = &dev.recovery_hint {
                    err = err.with_hint(hint.clone());
                }
                return Err(err);
            }
            let summary: Vec<String> = non_ready
                .iter()
                .map(|d| format!("{}: {}", d.friendly_label(), d.state))
                .collect();
            let mut hints: Vec<String> = Vec::new();
            for dev in &non_ready {
                if let Some(hint) = &dev.recovery_hint {
                    if !hints.contains(hint) {
                        hints.push(hint.clone());
                    }
                }
            }
            let mut err = CliError::runtime(
                "device_unavailable",
                format!(
                    "{} local devices detected, but none are ready ({})",
                    non_ready.len(),
                    summary.join("; ")
                ),
            );
            if !hints.is_empty() {
                err = err.with_hint(hints.join(" "));
            }
            Err(err)
        }
    }
}

/// Resolves a user-supplied `-d <id-or-name>` argument to a canonical local device ID
/// (using Priority 1 exact ID / `same_udid`, Priority 2 custom alias, Priority 3 display name),
/// avoiding extra iOS lockdown round-trips whenever an exact ID or custom alias matches.
///
/// # Errors
///
/// Returns exit-2 `ambiguous_device` if two or more local devices share the same display name.
pub fn resolve_local_device_id(
    explicit: &str,
    platform: Option<TargetPlatform>,
) -> Result<String, CliError> {
    let trimmed = explicit.trim();
    if platform == Some(TargetPlatform::MacOs)
        || (platform.is_none() && trimmed.eq_ignore_ascii_case(MACOS_DEVICE_ID))
    {
        return Ok(MACOS_DEVICE_ID.to_string());
    }
    let registry = load_default_device_registry_best_effort();
    if let Some(entry) = registry.resolve_alias(trimmed) {
        if entry.id.eq_ignore_ascii_case(MACOS_DEVICE_ID) && platform.is_none() {
            return Ok(MACOS_DEVICE_ID.to_string());
        }
    }
    if !matches!(
        platform,
        Some(TargetPlatform::Android | TargetPlatform::MacOs)
    ) {
        let vphones = discover_vphone_devices();
        if let Some(vp) = resolve_vphone_query(&vphones, explicit)? {
            return Ok(vp.id.clone());
        }
        let x86sims = discover_x86sim_devices();
        if let Some(sim) = resolve_x86sim_query(&x86sims, explicit)? {
            return Ok(sim.id.clone());
        }
        if let Some(entry) = registry.resolve_alias(explicit) {
            if let Some(vp) = resolve_vphone_query(&vphones, &entry.id)? {
                return Ok(vp.id.clone());
            }
            if let Some(sim) = resolve_x86sim_query(&x86sims, &entry.id)? {
                return Ok(sim.id.clone());
            }
        }
    }
    let fast_devices = discover_local_devices(platform, None, None, None, None, None, None, false)?;
    let fast_resolvable: Vec<ResolvableDevice> = fast_devices
        .iter()
        .map(UnifiedDevice::to_resolvable)
        .collect();

    if let Some(found) = fast_resolvable
        .iter()
        .find(|d| d.id == explicit || (d.is_ios && same_udid(&d.id, explicit)))
    {
        return Ok(found.id.clone());
    }
    if let Some(entry) = registry.resolve_alias(explicit) {
        if let Some(found) = fast_resolvable
            .iter()
            .find(|d| d.id == entry.id || (d.is_ios && same_udid(&d.id, &entry.id)))
        {
            return Ok(found.id.clone());
        }
        return Ok(entry.id.clone());
    }

    let detailed = discover_local_devices(platform, None, None, None, None, None, None, true)?;
    let resolvable: Vec<ResolvableDevice> =
        detailed.iter().map(UnifiedDevice::to_resolvable).collect();
    match resolve_device_query(explicit, &resolvable, &registry)? {
        DeviceLookup::MatchedLive(id) | DeviceLookup::MatchedStoredAlias { id, .. } => Ok(id),
        DeviceLookup::NotFound => Ok(explicit.trim().to_string()),
    }
}

fn resolve_explicit_x86sim_target(
    endpoint: &X86simEndpoint,
    global: &GlobalOptions,
) -> Result<ResolvedLocalTarget, CliError> {
    if matches!(
        global.platform,
        Some(TargetPlatform::Android | TargetPlatform::MacOs)
    ) {
        return Err(CliError::bad_request(
            "bad_request",
            "--x86sim-bin / --x86sim-url / --x86sim-sock target Apple simulators and cannot be combined with --platform android or --platform macos",
        ));
    }
    let sims = probe_x86sim_endpoint(endpoint).map_err(|err| {
        CliError::runtime(
            "device_unavailable",
            format!(
                "x86sim endpoint {} is not reachable: {err}",
                endpoint.display_target()
            ),
        )
    })?;
    let registry = load_default_device_registry_best_effort();
    if let Some(raw_device) = global.device.as_deref() {
        if let Some(found) = resolve_x86sim_query(&sims, raw_device)? {
            return x86sim_target_from_info(found);
        }
        if let Some(entry) = registry.resolve_alias(raw_device) {
            if let Some(found) = resolve_x86sim_query(&sims, &entry.id)? {
                return x86sim_target_from_info(found);
            }
        }
        let by_name: Vec<&X86simDeviceInfo> = sims
            .iter()
            .filter(|s| s.matches_display_name(raw_device))
            .collect();
        return match by_name.len() {
            1 => x86sim_target_from_info(by_name[0]),
            n if n > 1 => Err(CliError::bad_request(
                "ambiguous_device",
                format!(
                    "device \"{raw_device}\" matches {n} x86sim simulators; pass the full ID from `phone devices`"
                ),
            )),
            _ => Err(CliError::bad_request(
                "device_not_found",
                format!(
                    "x86sim simulator \"{raw_device}\" not found on {}; run `phone devices`",
                    endpoint.display_target()
                ),
            )),
        };
    }
    let mut unified: Vec<UnifiedDevice> = sims
        .iter()
        .cloned()
        .map(UnifiedDevice::from_x86sim)
        .collect();
    attach_device_aliases(&mut unified, &registry);
    let selected = select_default_local_device(&unified)?;
    if let Some(found) = sims.iter().find(|s| s.id == selected.id) {
        return x86sim_target_from_info(found);
    }
    Err(CliError::runtime(
        "device_unavailable",
        format!(
            "no running x86sim simulator found on {}",
            endpoint.display_target()
        ),
    ))
}

fn resolve_macos_target(explicit: Option<&str>) -> Result<ResolvedLocalTarget, CliError> {
    if !is_macos_host() {
        return Err(not_supported_on_host_error());
    }
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let registry = load_default_device_registry_best_effort();
        let resolved = registry
            .resolve_alias(raw)
            .map_or(raw, |entry| entry.id.as_str());
        if !resolved.eq_ignore_ascii_case(MACOS_DEVICE_ID) {
            return Err(CliError::bad_request(
                "device_not_found",
                format!(
                    "macOS desktop target \"{raw}\" not found; omit --device or pass `-d macos` with `--platform macos`"
                ),
            ));
        }
    }
    let backend = MacosBackend::new()?;
    Ok(ResolvedLocalTarget::MacOs { backend })
}

/// Returns `true` when `raw_device` is `"macos"` (case-insensitive) or resolves to `"macos"`
/// through the local device alias registry.
pub(crate) fn device_resolves_to_macos(raw_device: Option<&str>) -> bool {
    let Some(raw) = raw_device.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw.eq_ignore_ascii_case(MACOS_DEVICE_ID) {
        return true;
    }
    let registry = load_default_device_registry_best_effort();
    registry
        .resolve_alias(raw)
        .is_some_and(|entry| entry.id.eq_ignore_ascii_case(MACOS_DEVICE_ID))
}

/// Resolves the active iOS `RemotePairing` host from `--ios-host` (highest priority) or
/// `PHONE_CLI_IOS_HOST` when no conflicting platform or transport override is selected.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if the host is malformed or conflicts with explicit flags.
pub(crate) fn resolve_effective_ios_host(
    global: &GlobalOptions,
) -> Result<Option<RemoteIosHost>, CliError> {
    if let Some(raw) = global.ios_host.as_deref() {
        let host = crate::ios_native::parse_ios_host(raw)
            .map_err(|e| CliError::bad_request("bad_request", e))?;
        if global.cloud {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine --ios-host with --cloud; pass only one",
            ));
        }
        if matches!(
            global.platform,
            Some(TargetPlatform::Android | TargetPlatform::MacOs)
        ) {
            return Err(CliError::bad_request(
                "bad_request",
                "--ios-host targets iOS 27+ RemotePairing and cannot be combined with --platform android or --platform macos",
            ));
        }
        if global.wda_url.is_some()
            || global.vphone_sock.is_some()
            || global.vphone_url.is_some()
            || global.x86sim_bin.is_some()
            || global.x86sim_url.is_some()
            || global.x86sim_sock.is_some()
            || global.direct_adb
            || global.embedded_usbmuxd
        {
            return Err(CliError::bad_request(
                "bad_request",
                "cannot combine --ios-host with --wda-url, --vphone-*, --x86sim-*, --direct-adb, or --embedded-usbmuxd",
            ));
        }
        return Ok(Some(host));
    }

    if global.cloud
        || matches!(
            global.platform,
            Some(TargetPlatform::Android | TargetPlatform::MacOs)
        )
        || (global.platform.is_none() && device_resolves_to_macos(global.device.as_deref()))
        || global.wda_url.is_some()
        || global.vphone_sock.is_some()
        || global.vphone_url.is_some()
        || global.x86sim_bin.is_some()
        || global.x86sim_url.is_some()
        || global.x86sim_sock.is_some()
        || global.direct_adb
        || global.embedded_usbmuxd
    {
        return Ok(None);
    }

    resolve_ios_host(None).map_err(|e| CliError::bad_request("bad_request", e))
}

/// Returns `true` when `global` explicitly sets any mobile-only transport flag.
#[must_use]
pub(crate) fn has_mobile_transport_flags(global: &GlobalOptions) -> bool {
    global.ios_host.is_some()
        || global.wda_url.is_some()
        || global.vphone_sock.is_some()
        || global.vphone_url.is_some()
        || global.x86sim_bin.is_some()
        || global.x86sim_url.is_some()
        || global.x86sim_sock.is_some()
        || global.direct_adb
        || global.embedded_usbmuxd
}

/// Error returned when an unauthenticated Streamable HTTP MCP request targets macOS desktop.
#[must_use]
pub(crate) fn macos_http_auth_required_error() -> CliError {
    CliError::bad_request(
        "auth_required",
        "macOS desktop control over Streamable HTTP MCP requires Bearer authentication; restart `phone mcp --http --bearer-token-env <VAR>` with a configured token or use stdio `phone mcp`",
    )
}

/// Error returned when macOS desktop targeting is combined with mobile-only transport flags.
#[must_use]
pub(crate) fn macos_mobile_transport_conflict_error() -> CliError {
    CliError::bad_request(
        "bad_request",
        "cannot combine macOS desktop target (--platform macos or -d macos) with mobile transport flags (--ios-host, --wda-url, --vphone-*, --x86sim-*, --direct-adb, or --embedded-usbmuxd)",
    )
}

/// Enforces HTTP auth and mobile transport-flag policies whenever target resolution selects macOS.
///
/// # Errors
///
/// Returns `auth_required` when unauthenticated HTTP MCP resolves to macOS desktop, or
/// `bad_request` when mobile transport flags conflict with the resolved macOS desktop target.
pub(crate) fn enforce_macos_policy_for_global(global: &GlobalOptions) -> Result<(), CliError> {
    if global.disallow_macos_desktop {
        return Err(macos_http_auth_required_error());
    }
    if has_mobile_transport_flags(global) {
        return Err(macos_mobile_transport_conflict_error());
    }
    Ok(())
}

/// Enforces macOS HTTP auth and mobile transport-flag policies on a resolved local target.
///
/// # Errors
///
/// Returns `auth_required` or `bad_request` if `target` is [`ResolvedLocalTarget::MacOs`] and
/// violates the caller's policy.
pub(crate) fn enforce_resolved_macos_policy(
    global: &GlobalOptions,
    target: &ResolvedLocalTarget,
) -> Result<(), CliError> {
    if matches!(target, ResolvedLocalTarget::MacOs { .. }) {
        enforce_macos_policy_for_global(global)?;
    }
    Ok(())
}

/// Validates that an effective macOS desktop target (`--platform macos`, `-d macos`, or an alias
/// pointing to `macos`) is not combined with mobile-only transport flags.
///
/// # Errors
///
/// Returns exit-2 [`CliError`] if macOS desktop targeting conflicts with mobile transport flags.
pub(crate) fn validate_effective_macos_target_conflicts(
    global: &GlobalOptions,
) -> Result<(), CliError> {
    let targets_macos = global.platform == Some(TargetPlatform::MacOs)
        || (global.platform.is_none() && device_resolves_to_macos(global.device.as_deref()));
    if targets_macos && has_mobile_transport_flags(global) {
        return Err(macos_mobile_transport_conflict_error());
    }
    Ok(())
}

pub(crate) fn resolve_local_target_for_no_thanks(
    global: &GlobalOptions,
) -> Result<ResolvedLocalTarget, CliError> {
    resolve_local_target(global)
}

pub(crate) fn resolve_auto_local_device_id(global: &GlobalOptions) -> Result<String, CliError> {
    let target = resolve_local_target(global)?;
    Ok(target.device_id().to_string())
}

#[allow(clippy::too_many_lines)]
fn resolve_local_target(global: &GlobalOptions) -> Result<ResolvedLocalTarget, CliError> {
    validate_effective_macos_target_conflicts(global)?;
    if global.platform == Some(TargetPlatform::MacOs)
        || (global.platform.is_none() && device_resolves_to_macos(global.device.as_deref()))
    {
        enforce_macos_policy_for_global(global)?;
        return resolve_macos_target(global.device.as_deref());
    }

    if let Some(ios_host) = resolve_effective_ios_host(global)? {
        let explicit_udid = global.device.as_deref().map(|raw| {
            let registry = load_default_device_registry_best_effort();
            registry
                .resolve_alias(raw)
                .map_or_else(|| raw.trim().to_string(), |entry| entry.id.clone())
        });
        let store = RemotePairingStore::from_env();
        let record = store
            .resolve_for_endpoint(&ios_host, explicit_udid.as_deref())
            .map_err(|err| {
                let mut cli_err = CliError::runtime(err.code, err.message);
                if err.code == "unpaired" {
                    cli_err = cli_err.with_hint(format!(
                        "Pair explicitly with `phone devices pair-remote {}` before connecting with `--ios-host {}`.",
                        ios_host.display_for_cli(),
                        ios_host.display_for_cli()
                    ));
                }
                cli_err
            })?;
        let driver = NativeIosDriver::discover_with_ios_host(Some(ios_host.clone()))
            .map_err(|e| CliError::runtime("ios_driver", e))?;
        return Ok(ResolvedLocalTarget::IosNative {
            device_id: record.udid,
            driver,
            remote_host: Some(ios_host),
        });
    }

    if let Some(endpoint) = resolve_explicit_x86sim_endpoint(
        global.x86sim_bin.as_deref(),
        global.x86sim_url.as_deref(),
        global.x86sim_sock.as_deref(),
    )
    .map_err(|e| CliError::bad_request("bad_request", e))?
    {
        return resolve_explicit_x86sim_target(&endpoint, global);
    }

    if let Some(endpoint) = resolve_explicit_vphone_endpoint(
        global.vphone_sock.as_deref(),
        global.vphone_url.as_deref(),
    )
    .map_err(|e| CliError::bad_request("bad_request", e))?
    {
        if matches!(
            global.platform,
            Some(TargetPlatform::Android | TargetPlatform::MacOs)
        ) {
            return Err(CliError::bad_request(
                "bad_request",
                "--vphone-sock / --vphone-url target iOS virtual devices and cannot be combined with --platform android or --platform macos",
            ));
        }
        let probed = probe_vphone_endpoint(&endpoint, None).map_err(|err| {
            CliError::runtime(
                "device_unavailable",
                format!(
                    "vphone endpoint {} is not reachable: {err}",
                    endpoint.display_target()
                ),
            )
        })?;
        if let Some(raw_device) = global.device.as_deref() {
            let registry = load_default_device_registry_best_effort();
            verify_explicit_vphone_device_match(&probed, raw_device, &registry)?;
        }
        let device_id = probed.id;
        let backend = VphoneBackend::new(device_id.clone(), endpoint);
        return Ok(ResolvedLocalTarget::IosVphone { device_id, backend });
    }

    if let Some(raw_wda) = &global.wda_url {
        let normalized =
            resolve_wda_url(Some(raw_wda)).map_err(|e| CliError::bad_request("bad_request", e))?;
        let adapter =
            WdaIosAdapter::new(&normalized).map_err(|e| CliError::bad_request("bad_request", e))?;
        let device_id = match global.device.as_deref() {
            Some(raw) => {
                let registry = load_default_device_registry_best_effort();
                registry
                    .resolve_alias(raw)
                    .map_or_else(|| raw.to_string(), |e| e.id.clone())
            }
            None => normalized,
        };
        return Ok(ResolvedLocalTarget::IosWda { device_id, adapter });
    }

    let prefer_direct = prefer_direct_adb_mode(global.direct_adb);
    let target = match global.platform {
        Some(TargetPlatform::Android) => {
            resolve_android_target(global.device.as_deref(), prefer_direct)?
        }
        Some(TargetPlatform::Ios) => resolve_ios_target(global, global.device.as_deref())?,
        Some(TargetPlatform::MacOs) => {
            enforce_macos_policy_for_global(global)?;
            resolve_macos_target(global.device.as_deref())?
        }
        None => resolve_auto_target(global, global.device.as_deref(), prefer_direct)?,
    };
    enforce_resolved_macos_policy(global, &target)?;
    Ok(target)
}

/// Opens the Android device named by `-d`, or explains why it is not usable.
///
/// Direct ADB lists a phone as `detected`, because USB enumeration alone does not prove that
/// debugging is authorized. The handshake checks that later.
pub(crate) fn explicit_android_target(
    dev: &AdbDevice,
    used_direct_adb: bool,
) -> Result<ResolvedLocalTarget, CliError> {
    let is_direct_detected = used_direct_adb && dev.state.as_str() == "detected";
    if !dev.state.is_authorized() && !is_direct_detected {
        return Err(CliError::runtime(
            "device_unavailable",
            format!(
                "Android device \"{}\" is {}; {}",
                dev.serial,
                dev.state.as_str(),
                dev.state
                    .recovery_hint()
                    .unwrap_or("unlock and authorize debugging on the phone")
            ),
        ));
    }
    Ok(ResolvedLocalTarget::Android {
        serial: dev.serial.clone(),
        direct_adb: used_direct_adb,
    })
}

fn resolve_android_target(
    explicit: Option<&str>,
    prefer_direct_adb: bool,
) -> Result<ResolvedLocalTarget, CliError> {
    if let Some(query) = explicit {
        if is_wireless_adb_target(query)
            && (prefer_direct_adb || find_executable_on_path("adb").is_none())
        {
            return Ok(ResolvedLocalTarget::Android {
                serial: query.trim().to_string(),
                direct_adb: true,
            });
        }
    }
    let (devices, used_direct) = list_android_devices_with_fallback(prefer_direct_adb, false, None)
        .map_err(|err| match err {
            AdbError::NotFound => CliError::runtime(
                "adb_not_found",
                "adb not found on PATH and no USB Android device detected via built-in Direct ADB",
            ),
            other => CliError::runtime("device_unavailable", other.to_string()),
        })?;
    let registry = load_default_device_registry_best_effort();
    let mut unified: Vec<UnifiedDevice> = devices
        .iter()
        .cloned()
        .map(|d| {
            let mut u = UnifiedDevice::from_adb(d);
            if used_direct {
                u.driver = "direct-adb".to_string();
            }
            u
        })
        .collect();
    attach_device_aliases(&mut unified, &registry);

    if let Some(query) = explicit {
        let resolvable: Vec<ResolvableDevice> =
            unified.iter().map(UnifiedDevice::to_resolvable).collect();
        let serial = match resolve_device_query(query, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) => id,
            DeviceLookup::MatchedStoredAlias { alias, id } => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!(
                        "Android device \"{alias}\" ({id}) is not attached; run `phone devices`"
                    ),
                ));
            }
            DeviceLookup::NotFound => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!("Android device \"{query}\" is not attached; run `phone devices`"),
                ));
            }
        };
        let Some(found) = devices.iter().find(|d| d.serial == serial) else {
            return Err(CliError::bad_request(
                "device_not_found",
                format!("Android device \"{serial}\" is not attached; run `phone devices`"),
            ));
        };
        return explicit_android_target(found, used_direct);
    }

    if unified.is_empty() {
        return Err(CliError::runtime(
            "device_unavailable",
            "no authorized Android device connected over Wi-Fi, USB, or Android Emulator",
        ));
    }
    let selected = select_default_local_device(&unified)?;
    Ok(ResolvedLocalTarget::Android {
        serial: selected.id.clone(),
        direct_adb: selected.driver == "direct-adb" || used_direct,
    })
}

fn wda_target_from_endpoint(
    ep: &ReadyWdaEndpoint,
    override_id: Option<&str>,
) -> Result<ResolvedLocalTarget, CliError> {
    let adapter = WdaIosAdapter::new(&ep.url).map_err(|e| CliError::runtime("ios_driver", e))?;
    Ok(ResolvedLocalTarget::IosWda {
        device_id: override_id.map_or_else(|| ep.id.clone(), ToString::to_string),
        adapter,
    })
}

fn prefers_wda(ep: &ReadyWdaEndpoint) -> bool {
    ep.managed || ios_version_is_pre_27(ep.status.ios_version.as_deref())
}

pub(crate) fn target_from_selected_unified(
    global: &GlobalOptions,
    selected: &UnifiedDevice,
    ready_wda: &[ReadyWdaEndpoint],
    vphones: &[VphoneDeviceInfo],
    x86sims: &[X86simDeviceInfo],
    native_driver: Option<NativeIosDriver>,
) -> Result<ResolvedLocalTarget, CliError> {
    if selected.platform == "android" {
        let is_direct_detected = selected.driver == "direct-adb" && selected.state == "detected";
        if !selected.ready && !is_direct_detected {
            let mut err = CliError::runtime(
                "device_unavailable",
                format!(
                    "Android device {} is not ready ({})",
                    selected.friendly_label(),
                    selected.state
                ),
            );
            if let Some(hint) = &selected.recovery_hint {
                err = err.with_hint(hint.clone());
            }
            return Err(err);
        }
        return Ok(ResolvedLocalTarget::Android {
            serial: selected.id.clone(),
            direct_adb: selected.driver == "direct-adb",
        });
    }

    if selected.platform == "macos" {
        enforce_macos_policy_for_global(global)?;
        return resolve_macos_target(Some(&selected.id));
    }

    if selected.driver == "vphone" {
        let matched = match vphones.iter().find(|v| v.id == selected.id) {
            Some(vp) => Some(vp),
            None => resolve_vphone_query(vphones, &selected.id)?,
        };
        if let Some(vp) = matched {
            let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
            return Ok(ResolvedLocalTarget::IosVphone {
                device_id: vp.id.clone(),
                backend,
            });
        }
        return Err(CliError::runtime(
            "device_unavailable",
            format!(
                "vphone device {} is no longer reachable",
                selected.friendly_label()
            ),
        ));
    }

    if selected.driver == "x86sim" {
        let matched = match x86sims.iter().find(|s| s.id == selected.id) {
            Some(sim) => Some(sim),
            None => resolve_x86sim_query(x86sims, &selected.id)?,
        };
        if let Some(sim) = matched {
            return x86sim_target_from_info(sim);
        }
        return Err(CliError::runtime(
            "device_unavailable",
            format!(
                "x86sim simulator {} is no longer reachable",
                selected.friendly_label()
            ),
        ));
    }

    if selected.driver == "wda" {
        if let Some(ep) = ready_wda
            .iter()
            .find(|ep| same_udid(&ep.id, &selected.id) || ep.url == selected.id)
        {
            return wda_target_from_endpoint(ep, None);
        }
        let mut err = CliError::runtime(
            "device_unavailable",
            format!(
                "iOS device {} is not ready ({})",
                selected.friendly_label(),
                selected.state
            ),
        );
        if let Some(hint) = &selected.recovery_hint {
            err = err.with_hint(hint.clone());
        }
        return Err(err);
    }

    let driver = match native_driver {
        Some(d) => d,
        None => NativeIosDriver::discover().map_err(|e| CliError::runtime("ios_driver", e))?,
    };
    Ok(ResolvedLocalTarget::IosNative {
        device_id: selected.id.clone(),
        driver,
        remote_host: None,
    })
}

#[allow(clippy::too_many_lines)]
fn resolve_ios_target(
    global: &GlobalOptions,
    explicit: Option<&str>,
) -> Result<ResolvedLocalTarget, CliError> {
    let registry = load_default_device_registry_best_effort();
    let ready_wda = discover_ready_wda_endpoints(true);
    let vphones = discover_vphone_devices();
    let x86sims = discover_x86sim_devices();
    let mut native_driver = NativeIosDriver::discover().ok();
    let fast_ios = native_driver
        .as_ref()
        .and_then(|d| d.list_devices_fast().ok())
        .unwrap_or_default();

    if let Some(query) = explicit {
        if let Some(vp) = resolve_vphone_query(&vphones, query)? {
            let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
            return Ok(ResolvedLocalTarget::IosVphone {
                device_id: vp.id.clone(),
                backend,
            });
        }
        if let Some(sim) = resolve_x86sim_query(&x86sims, query)? {
            return x86sim_target_from_info(sim);
        }

        // Fast path: exact ID / same_udid or custom alias resolved without extra lockdown probes.
        let fast_target_id = if ready_wda
            .iter()
            .any(|ep| same_udid(&ep.id, query) || ep.url == query)
            || fast_ios.iter().any(|d| same_udid(&d.id, query))
        {
            Some((query.to_string(), None))
        } else {
            registry
                .resolve_alias(query)
                .map(|entry| (entry.id.clone(), entry.alias.clone()))
        };

        if let Some((id, alias_label)) = fast_target_id {
            if let Some(vp) = resolve_vphone_query(&vphones, &id)? {
                let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
                return Ok(ResolvedLocalTarget::IosVphone {
                    device_id: vp.id.clone(),
                    backend,
                });
            }
            if let Some(sim) = resolve_x86sim_query(&x86sims, &id)? {
                return x86sim_target_from_info(sim);
            }
            if let Some(ep) = ready_wda
                .iter()
                .find(|ep| (same_udid(&ep.id, &id) || ep.url == id) && prefers_wda(ep))
            {
                return wda_target_from_endpoint(ep, None);
            }
            if let Some(found) = fast_ios.iter().find(|d| same_udid(&d.id, &id)) {
                let driver = match native_driver.take() {
                    Some(d) => d,
                    None => NativeIosDriver::discover()
                        .map_err(|e| CliError::runtime("ios_driver", e))?,
                };
                return Ok(ResolvedLocalTarget::IosNative {
                    device_id: found.id.clone(),
                    driver,
                    remote_host: None,
                });
            }
            if let Some(ep) = ready_wda
                .iter()
                .find(|ep| same_udid(&ep.id, &id) || ep.url == id)
            {
                return wda_target_from_endpoint(ep, None);
            }
            let booted = list_booted_simulators();
            if let Some(sim) = booted.iter().find(|s| same_udid(&s.udid, &id)) {
                return Err(CliError::runtime(
                    "device_unavailable",
                    format!(
                        "iOS Simulator {} ({}) is booted, but WebDriverAgent is not running",
                        sim.name, sim.udid
                    ),
                )
                .with_hint(
                    "Run `phone wda start --simulator` to start WebDriverAgent for this simulator.",
                ));
            }
            if let Some(alias) = alias_label {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!("iOS device \"{alias}\" ({id}) is not connected; run `phone devices`"),
                ));
            }
        }

        // Slow path: resolve by real display name via enriched lockdown metadata + vphones + x86sim + simulators.
        let detailed = discover_local_devices(
            Some(TargetPlatform::Ios),
            None,
            None,
            None,
            None,
            None,
            None,
            true,
        )?;
        let resolvable: Vec<ResolvableDevice> =
            detailed.iter().map(UnifiedDevice::to_resolvable).collect();
        match resolve_device_query(query, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) => {
                if let Some(dev) = detailed
                    .iter()
                    .find(|d| same_udid(&d.id, &id) || d.id == id)
                {
                    return target_from_selected_unified(
                        global,
                        dev,
                        &ready_wda,
                        &vphones,
                        &x86sims,
                        native_driver.take(),
                    );
                }
            }
            DeviceLookup::MatchedStoredAlias { alias, id } => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!("iOS device \"{alias}\" ({id}) is not connected; run `phone devices`"),
                ));
            }
            DeviceLookup::NotFound => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!("iOS device \"{query}\" not found; run `phone devices`"),
                ));
            }
        }
    }

    // No explicit device: check single-device fast path before running lockdown summaries.
    let booted_sims = list_booted_simulators();
    let mut distinct_ids: Vec<String> = Vec::new();
    for dev in &fast_ios {
        if !distinct_ids
            .iter()
            .any(|existing| same_udid(existing, &dev.id))
        {
            distinct_ids.push(dev.id.clone());
        }
    }
    for ep in &ready_wda {
        if !distinct_ids
            .iter()
            .any(|existing| same_udid(existing, &ep.id))
        {
            distinct_ids.push(ep.id.clone());
        }
    }
    for vp in &vphones {
        let already = distinct_ids.iter().any(|existing| {
            existing == &vp.id || vp.udid.as_deref().is_some_and(|u| same_udid(existing, u))
        });
        if !already {
            distinct_ids.push(vp.id.clone());
        }
    }
    for sim in &x86sims {
        let already = distinct_ids.iter().any(|existing| {
            existing == &sim.id || sim.udid.as_deref().is_some_and(|u| same_udid(existing, u))
        });
        if !already {
            distinct_ids.push(sim.id.clone());
        }
    }
    for sim in &booted_sims {
        if !distinct_ids
            .iter()
            .any(|existing| same_udid(existing, &sim.udid))
        {
            distinct_ids.push(sim.udid.clone());
        }
    }

    if distinct_ids.is_empty() {
        let msg = if cfg!(target_os = "macos") {
            "no iOS device found; connect an iOS 27+ iPhone over USB, Wi-Fi, or Tailscale, start a local vphone-cli 3.x VM, run `phone wda start` (iOS 26) or `phone wda start --simulator`, or pass --wda-url <url>"
        } else {
            "no iOS device found; connect an iOS 27+ iPhone over USB, Wi-Fi, or Tailscale, start a local vphone-cli 3.x VM or x86sim Linux simulator, or pass --wda-url <url>"
        };
        return Err(CliError::runtime("device_unavailable", msg));
    }

    if distinct_ids.len() == 1 {
        let only_id = &distinct_ids[0];
        if let Some(vp) = vphones.iter().find(|v| v.matches_query(only_id)) {
            let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
            return Ok(ResolvedLocalTarget::IosVphone {
                device_id: vp.id.clone(),
                backend,
            });
        }
        if let Some(sim) = x86sims.iter().find(|s| s.matches_query(only_id)) {
            return x86sim_target_from_info(sim);
        }
        if let Some(ep) = ready_wda
            .iter()
            .find(|ep| same_udid(&ep.id, only_id) && (prefers_wda(ep) || fast_ios.is_empty()))
        {
            return wda_target_from_endpoint(ep, None);
        }
        if let Some(dev) = fast_ios.iter().find(|d| same_udid(&d.id, only_id)) {
            if dev.ready != Some(false) {
                let driver = match native_driver.take() {
                    Some(d) => d,
                    None => NativeIosDriver::discover()
                        .map_err(|e| CliError::runtime("ios_driver", e))?,
                };
                return Ok(ResolvedLocalTarget::IosNative {
                    device_id: dev.id.clone(),
                    driver,
                    remote_host: None,
                });
            }
        }
    }

    let detailed = discover_local_devices(
        Some(TargetPlatform::Ios),
        None,
        None,
        None,
        None,
        None,
        None,
        true,
    )?;
    let selected = select_default_local_device(&detailed)?;
    target_from_selected_unified(
        global,
        selected,
        &ready_wda,
        &vphones,
        &x86sims,
        native_driver.take(),
    )
}

#[allow(clippy::too_many_lines)]
fn resolve_auto_target(
    global: &GlobalOptions,
    explicit: Option<&str>,
    prefer_direct_adb: bool,
) -> Result<ResolvedLocalTarget, CliError> {
    let registry = load_default_device_registry_best_effort();
    let (adb_list, used_direct_adb) =
        list_android_devices_with_fallback(prefer_direct_adb, false, global.daemon_sock.as_deref())
            .unwrap_or((Vec::new(), false));
    let vphones = discover_vphone_devices();
    let x86sims = discover_x86sim_devices();
    let mut native_driver = NativeIosDriver::discover().ok();
    let fast_ios = native_driver
        .as_ref()
        .and_then(|d| d.list_devices_fast().ok())
        .unwrap_or_default();
    let probe_default_wda = adb_list.iter().all(|d| !d.state.is_authorized())
        || explicit.is_some()
        || !fast_ios.is_empty();
    let ready_wda = discover_ready_wda_endpoints(probe_default_wda);

    if let Some(query) = explicit {
        if is_wireless_adb_target(query)
            && (prefer_direct_adb || find_executable_on_path("adb").is_none())
            && !adb_list.iter().any(|d| d.serial == query)
        {
            return Ok(ResolvedLocalTarget::Android {
                serial: query.trim().to_string(),
                direct_adb: true,
            });
        }
        if let Some(vp) = resolve_vphone_query(&vphones, query)? {
            let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
            return Ok(ResolvedLocalTarget::IosVphone {
                device_id: vp.id.clone(),
                backend,
            });
        }
        if let Some(sim) = resolve_x86sim_query(&x86sims, query)? {
            return x86sim_target_from_info(sim);
        }

        // Fast path: exact ID / same_udid or custom alias resolved without extra lockdown probes.
        let alias_entry = if adb_list.iter().any(|d| d.serial == query)
            || fast_ios.iter().any(|d| same_udid(&d.id, query))
            || ready_wda
                .iter()
                .any(|ep| same_udid(&ep.id, query) || ep.url == query)
        {
            None
        } else {
            registry.resolve_alias(query)
        };
        let lookup_id = alias_entry.map_or(query, |e| e.id.as_str());

        if let Some(vp) = resolve_vphone_query(&vphones, lookup_id)? {
            let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
            return Ok(ResolvedLocalTarget::IosVphone {
                device_id: vp.id.clone(),
                backend,
            });
        }
        if let Some(sim) = resolve_x86sim_query(&x86sims, lookup_id)? {
            return x86sim_target_from_info(sim);
        }
        if let Some(dev) = adb_list.iter().find(|d| d.serial == lookup_id) {
            return explicit_android_target(dev, used_direct_adb);
        }
        if let Some(ep) = ready_wda
            .iter()
            .find(|ep| (same_udid(&ep.id, lookup_id) || ep.url == lookup_id) && prefers_wda(ep))
        {
            return wda_target_from_endpoint(ep, None);
        }
        if let Some(dev) = fast_ios.iter().find(|d| same_udid(&d.id, lookup_id)) {
            let driver = match native_driver.take() {
                Some(d) => d,
                None => {
                    NativeIosDriver::discover().map_err(|e| CliError::runtime("ios_driver", e))?
                }
            };
            return Ok(ResolvedLocalTarget::IosNative {
                device_id: dev.id.clone(),
                driver,
                remote_host: None,
            });
        }
        if let Some(ep) = ready_wda
            .iter()
            .find(|ep| same_udid(&ep.id, lookup_id) || ep.url == lookup_id)
        {
            return wda_target_from_endpoint(ep, None);
        }
        if let Some(entry) = alias_entry {
            let booted = list_booted_simulators();
            if let Some(sim) = booted.iter().find(|s| same_udid(&s.udid, &entry.id)) {
                return Err(CliError::runtime(
                    "device_unavailable",
                    format!(
                        "iOS Simulator {} ({}) is booted, but WebDriverAgent is not running",
                        sim.name, sim.udid
                    ),
                )
                .with_hint(
                    "Run `phone wda start --simulator` to start WebDriverAgent for this simulator.",
                ));
            }
            let alias = entry.alias.as_deref().unwrap_or(query);
            return Err(CliError::bad_request(
                "device_not_found",
                format!(
                    "device \"{alias}\" ({}) is not connected; run `phone devices` to list connected phones",
                    entry.id
                ),
            ));
        }

        // Slow path: resolve by real display name across Android + enriched iOS + vphones + x86sim + simulators.
        let detailed = discover_local_devices_with_transport(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            true,
            prefer_direct_adb,
            global.daemon_sock.as_deref(),
        )?;
        let resolvable: Vec<ResolvableDevice> =
            detailed.iter().map(UnifiedDevice::to_resolvable).collect();
        match resolve_device_query(query, &resolvable, &registry)? {
            DeviceLookup::MatchedLive(id) => {
                if let Some(dev) = detailed
                    .iter()
                    .find(|d| d.id == id || (d.platform == "ios" && same_udid(&d.id, &id)))
                {
                    return target_from_selected_unified(
                        global,
                        dev,
                        &ready_wda,
                        &vphones,
                        &x86sims,
                        native_driver.take(),
                    );
                }
            }
            DeviceLookup::MatchedStoredAlias { alias, id } => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!(
                        "device \"{alias}\" ({id}) is not connected; run `phone devices` to list connected phones"
                    ),
                ));
            }
            DeviceLookup::NotFound => {
                return Err(CliError::bad_request(
                    "device_not_found",
                    format!(
                        "device \"{query}\" not found; run `phone devices` to list connected phones"
                    ),
                ));
            }
        }
    }

    // No explicit device: preserve zero-extra-round-trip fast path when only 1 local device exists.
    let booted_sims = list_booted_simulators();
    if let Some(target) = try_resolve_auto_target_fast_path(
        &adb_list,
        used_direct_adb,
        &fast_ios,
        &ready_wda,
        &vphones,
        &x86sims,
        &booted_sims,
        &mut native_driver,
    )? {
        return Ok(target);
    }

    // Multiple local devices (or single non-ready device): enrich and run smart default selection.
    let detailed = discover_local_devices_with_transport(
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        true,
        prefer_direct_adb,
        global.daemon_sock.as_deref(),
    )?;
    let selected = select_default_local_device(&detailed)?;
    target_from_selected_unified(
        global,
        selected,
        &ready_wda,
        &vphones,
        &x86sims,
        native_driver.take(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_resolve_auto_target_fast_path(
    adb_list: &[lusor_drivers::adb::AdbDevice],
    used_direct_adb: bool,
    fast_ios: &[IosDeviceInfo],
    ready_wda: &[ReadyWdaEndpoint],
    vphones: &[VphoneDeviceInfo],
    x86sims: &[X86simDeviceInfo],
    booted_sims: &[SimulatorDevice],
    native_driver: &mut Option<NativeIosDriver>,
) -> Result<Option<ResolvedLocalTarget>, CliError> {
    let mut distinct_ios: Vec<String> = Vec::new();
    for dev in fast_ios {
        if !distinct_ios
            .iter()
            .any(|existing| same_udid(existing, &dev.id))
        {
            distinct_ios.push(dev.id.clone());
        }
    }
    for ep in ready_wda {
        if !distinct_ios
            .iter()
            .any(|existing| same_udid(existing, &ep.id))
        {
            distinct_ios.push(ep.id.clone());
        }
    }
    for vp in vphones {
        let already = distinct_ios.iter().any(|existing| {
            existing == &vp.id || vp.udid.as_deref().is_some_and(|u| same_udid(existing, u))
        });
        if !already {
            distinct_ios.push(vp.id.clone());
        }
    }
    for sim in x86sims {
        let already = distinct_ios.iter().any(|existing| {
            existing == &sim.id || sim.udid.as_deref().is_some_and(|u| same_udid(existing, u))
        });
        if !already {
            distinct_ios.push(sim.id.clone());
        }
    }
    for sim in booted_sims {
        if !distinct_ios
            .iter()
            .any(|existing| same_udid(existing, &sim.udid))
        {
            distinct_ios.push(sim.udid.clone());
        }
    }

    let total_visible = adb_list.len() + distinct_ios.len();
    if total_visible == 0 {
        return Err(CliError::runtime(
            "device_unavailable",
            "no connected iPhone or Android device found; run `phone doctor` or pass --cloud",
        ));
    }

    if total_visible == 1 {
        if let Some(dev) = adb_list.first() {
            if dev.state.is_authorized() || (used_direct_adb && dev.state.as_str() == "detected") {
                return Ok(Some(ResolvedLocalTarget::Android {
                    serial: dev.serial.clone(),
                    direct_adb: used_direct_adb,
                }));
            }
        } else if let Some(only_id) = distinct_ios.first() {
            if let Some(vp) = vphones.iter().find(|v| v.matches_query(only_id)) {
                let backend = VphoneBackend::new(vp.id.clone(), vp.endpoint.clone());
                return Ok(Some(ResolvedLocalTarget::IosVphone {
                    device_id: vp.id.clone(),
                    backend,
                }));
            }
            if let Some(sim) = x86sims.iter().find(|s| s.matches_query(only_id)) {
                return x86sim_target_from_info(sim).map(Some);
            }
            if let Some(ep) = ready_wda
                .iter()
                .find(|ep| same_udid(&ep.id, only_id) && (prefers_wda(ep) || fast_ios.is_empty()))
            {
                return wda_target_from_endpoint(ep, None).map(Some);
            }
            if let Some(dev) = fast_ios.iter().find(|d| same_udid(&d.id, only_id)) {
                if dev.ready != Some(false) {
                    let driver = match native_driver.take() {
                        Some(d) => d,
                        None => NativeIosDriver::discover()
                            .map_err(|e| CliError::runtime("ios_driver", e))?,
                    };
                    return Ok(Some(ResolvedLocalTarget::IosNative {
                        device_id: dev.id.clone(),
                        driver,
                        remote_host: None,
                    }));
                }
            }
        }
    }

    Ok(None)
}

pub(crate) fn with_local_engine<F>(global: &GlobalOptions, f: F) -> Result<CommandOutput, CliError>
where
    F: FnOnce(
        &mut InteractEngine<LocalEngineBackend>,
        &mut PersistedSession,
    ) -> Result<CommandOutput, CliError>,
{
    let prechecked_key = precheck_explicit_device_lease(global)?;
    let target = resolve_local_target(global)?;
    let platform = target.platform();
    let device_id = target.device_id().to_string();
    let resolved_key = canonical_device_key(&device_id);
    if prechecked_key.as_deref() != Some(resolved_key.as_str()) {
        enforce_default_device_lease(&device_id, global)?;
    }
    let session_key = global
        .session
        .clone()
        .unwrap_or_else(|| default_session_key(false, platform, &device_id));
    let endpoint_key = Some(target.endpoint_identity());
    let sessions_dir = default_sessions_dir();
    let _lock = SessionLockGuard::acquire(&sessions_dir, &session_key)?;
    // INVARIANT: recheck lease after acquiring the session lock so waiters cannot act after transfer.
    enforce_default_device_lease(&device_id, global)?;

    let mut session = match load_session_optional(&sessions_dir, &session_key)? {
        Some(existing)
            if !existing.cloud && existing.device == device_id && existing.platform == platform =>
        {
            if existing.endpoint == endpoint_key {
                existing
            } else {
                PersistedSession {
                    key: session_key.clone(),
                    platform,
                    device: device_id.clone(),
                    endpoint: endpoint_key.clone(),
                    cloud: false,
                    cloud_task_id: None,
                    seq: existing.seq,
                    snapshot: None,
                }
            }
        }
        _ => PersistedSession {
            key: session_key.clone(),
            platform,
            device: device_id.clone(),
            endpoint: endpoint_key.clone(),
            cloud: false,
            cloud_task_id: None,
            seq: 0,
            snapshot: None,
            screen_size: None,
        },
    };

    let inner = match target {
        ResolvedLocalTarget::Android { serial, direct_adb } => {
            BoxedLocalBackend::Android(LocalAdbBackend::new_with_mode(serial, direct_adb))
        }
        ResolvedLocalTarget::IosNative {
            device_id, driver, ..
        } => BoxedLocalBackend::Ios(LocalIosBackend {
            device: Some(device_id),
            driver_name: "native",
            inner: Box::new(driver),
            wda_client: None,
        }),
        ResolvedLocalTarget::IosWda { device_id, adapter } => {
            let wda_client = lusor_drivers::wda::WdaClient::new(adapter.url()).ok();
            BoxedLocalBackend::Ios(LocalIosBackend {
                device: Some(device_id),
                driver_name: "wda",
                inner: Box::new(adapter),
                wda_client,
            })
        }
        ResolvedLocalTarget::IosVphone { backend, .. } => BoxedLocalBackend::Vphone(backend),
        ResolvedLocalTarget::IosX86sim { backend, .. } => BoxedLocalBackend::X86sim(backend),
        ResolvedLocalTarget::MacOs { backend } => BoxedLocalBackend::MacOs(backend),
    };

    let restore_hybrid = session
        .snapshot
        .as_ref()
        .is_some_and(snapshot_has_vision_elements);
    let backend = LocalEngineBackend::new(inner, restore_hybrid, device_id, global.lease.clone());

    let mut engine = InteractEngine::new(backend);
    engine.restore_persisted(session.seq, session.snapshot.clone());

    let result = f(&mut engine, &mut session);

    if sync_session_after_turn(&mut session, &mut engine, &result) {
        save_session(&sessions_dir, &session)?;
    }

    result
}

pub(crate) fn sync_session_after_turn<B: InteractBackend>(
    session: &mut PersistedSession,
    engine: &mut InteractEngine<B>,
    result: &Result<CommandOutput, CliError>,
) -> bool {
    // INVARIANT: failed read-only/selector lookups that returned no fresh screen must not
    // overwrite the caller's last persisted snapshot with an unseen transient read.
    let should_persist = match result {
        Ok(_) => true,
        Err(err) => err.screen.is_some() || engine.active_snapshot().is_none(),
    };
    if !should_persist {
        return false;
    }
    session.seq = engine.seq();
    if let Some(size) = engine.active_snapshot().and_then(|s| s.size) {
        session.screen_size = Some(size);
    }
    session.snapshot = engine.take_active_snapshot();
    true
}

pub(crate) struct LocalEngineBackend {
    inner: BoxedLocalBackend,
    hybrid_vision: bool,
    device_id: String,
    lease_token: Option<String>,
    vision_cache_dir: std::path::PathBuf,
    last_screenshot_png: Option<Vec<u8>>,
    last_hybrid_summary: Option<HybridVisionSummary>,
}

impl LocalEngineBackend {
    pub(crate) fn new(
        inner: BoxedLocalBackend,
        hybrid_vision: bool,
        device_id: String,
        lease_token: Option<String>,
    ) -> Self {
        Self {
            inner,
            hybrid_vision,
            device_id,
            lease_token,
            vision_cache_dir: default_vision_cache_dir(),
            last_screenshot_png: None,
            last_hybrid_summary: None,
        }
    }

    fn check_active_lease(&self) -> Result<(), String> {
        enforce_default_device_lease_nonblocking(&self.device_id, self.lease_token.as_deref())
            .map_err(|err| err.message)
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

    fn system_adb_serial(&self) -> Option<&str> {
        self.inner.system_adb_serial()
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        enforce_default_device_lease_nonblocking(&self.device_id, self.lease_token.as_deref())?;
        self.inner.screenshot()
    }
}

impl InteractBackend for LocalEngineBackend {
    fn platform(&self) -> Platform {
        self.inner.platform()
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        self.check_active_lease()?;
        self.last_screenshot_png = None;
        self.last_hybrid_summary = None;
        if !self.hybrid_vision {
            return self.inner.read_screen();
        }
        let system_adb_serial = self.inner.system_adb_serial().map(ToString::to_string);
        let (ax_screen, png_bytes) = if let Some(serial) = system_adb_serial {
            std::thread::scope(|scope| {
                let shot_handle = scope.spawn(|| adb_screencap(&serial));
                let ax_res = self.inner.read_screen();
                let shot_res = shot_handle.join().map_err(|_| {
                    "screenshot capture thread panicked during hybrid vision read".to_string()
                })?;
                let png = shot_res.map_err(|e| e.message)?;
                Ok::<_, String>((ax_res?, png))
            })?
        } else {
            let ax = self.inner.read_screen()?;
            let png = self.inner.screenshot().map_err(|e| e.message)?;
            (ax, png)
        };
        let hybrid = run_local_hybrid_vision(ax_screen, &png_bytes, &self.vision_cache_dir)
            .map_err(|e| e.message)?;
        self.last_hybrid_summary = Some(hybrid.summary());
        self.last_screenshot_png = Some(png_bytes);
        Ok(hybrid.fusion.screen)
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        self.check_active_lease().ok()?;
        self.inner.current_screen_size()
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.tap(point)
    }

    fn tap_with_hold(&mut self, point: Point, hold_ms: u32) -> Result<bool, String> {
        self.check_active_lease()?;
        self.inner.tap_with_hold(point, hold_ms)
    }

    fn tap_humanized(
        &mut self,
        point: Point,
        frame: Option<Frame>,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedTapOutcome, String> {
        self.check_active_lease()?;
        self.inner.tap_humanized(point, frame, screen)
    }

    fn check_untargeted_type(&mut self) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.check_untargeted_type()
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.type_text(text, clear)
    }

    fn type_text_humanized(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.type_text_humanized(text, clear)
    }

    fn set_value(&mut self, frame: Frame, value: &str) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.set_value(frame, value)
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.swipe(start, end, duration_ms)
    }

    fn swipe_waypoints(
        &mut self,
        waypoints: &[SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        self.check_active_lease()?;
        self.inner.swipe_waypoints(waypoints, fallback_duration_ms)
    }

    fn swipe_humanized(
        &mut self,
        start: Point,
        end: Point,
        duration_ms: u32,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedSwipeOutcome, String> {
        self.check_active_lease()?;
        self.inner.swipe_humanized(start, end, duration_ms, screen)
    }

    fn swipe_catch(
        &mut self,
        start: Point,
        end: Point,
        opts: SwipeCatchOpts,
        screen: Option<ScreenSize>,
        humanize: bool,
    ) -> Result<SwipeCatchOutcome, String> {
        self.check_active_lease()?;
        self.inner.swipe_catch(start, end, opts, screen, humanize)
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.key(key, key_code)
    }

    fn back(&mut self) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.back()
    }

    fn home(&mut self) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.home()
    }

    fn recent(&mut self) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.recent()
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        self.check_active_lease()?;
        self.inner.open_app(app, activity)
    }
}

pub(crate) enum BoxedLocalBackend {
    Android(LocalAdbBackend),
    Ios(LocalIosBackend),
    Vphone(VphoneBackend),
    X86sim(X86simBackend),
    MacOs(MacosBackend),
}

impl BoxedLocalBackend {
    pub(crate) fn driver_name(&self) -> &'static str {
        match self {
            Self::Android(b) => b.driver_name(),
            Self::Ios(ios) => ios.driver_name,
            Self::Vphone(_) => "vphone",
            Self::X86sim(_) => "x86sim",
            Self::MacOs(_) => "macos",
        }
    }

    pub(crate) fn android_dex_warm(&mut self) -> bool {
        match self {
            Self::Android(b) => b.android_dex_warm(),
            Self::Ios(_) | Self::Vphone(_) | Self::X86sim(_) | Self::MacOs(_) => false,
        }
    }

    pub(crate) fn system_adb_serial(&self) -> Option<&str> {
        match self {
            Self::Android(b) if !b.is_direct_adb() => b.serial(),
            Self::Android(_)
            | Self::Ios(_)
            | Self::Vphone(_)
            | Self::X86sim(_)
            | Self::MacOs(_) => None,
        }
    }

    pub(crate) fn scroll_wheel(
        &mut self,
        direction: Direction,
        amount: f64,
        screen: ScreenSize,
    ) -> Option<Result<(), String>> {
        match self {
            Self::MacOs(b) => Some(b.scroll_wheel(direction, amount, screen)),
            Self::Android(_) | Self::Ios(_) | Self::Vphone(_) | Self::X86sim(_) => None,
        }
    }

    pub(crate) fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        match self {
            Self::Android(b) => b.screenshot(),
            Self::Ios(b) => b.screenshot(),
            Self::Vphone(b) => b
                .screenshot()
                .map_err(|e| CliError::runtime("screenshot_error", e)),
            Self::X86sim(b) => b
                .screenshot()
                .map_err(|e| CliError::runtime("screenshot_error", e)),
            Self::MacOs(b) => b
                .screenshot()
                .map_err(|e| CliError::runtime("screenshot_error", e)),
        }
    }
}

/// Long-lived local device owner backing `phone live` on a dedicated actor thread.
pub(crate) struct LocalLiveDevice {
    device_id: String,
    driver_name: &'static str,
    lease_token: Option<String>,
    engine: InteractEngine<BoxedLocalBackend>,
    last_screen_size: Option<ScreenSize>,
}

pub(crate) fn open_local_live_device(global: &GlobalOptions) -> Result<LocalLiveDevice, CliError> {
    let prechecked_key = precheck_explicit_device_lease(global)?;
    let target = resolve_local_target(global)?;
    let device_id = target.device_id().to_string();
    let resolved_key = canonical_device_key(&device_id);
    if prechecked_key.as_deref() != Some(resolved_key.as_str()) {
        enforce_default_device_lease(&device_id, global)?;
    }
    let mut initial_size: Option<ScreenSize> = None;

    let backend = match target {
        ResolvedLocalTarget::Android { serial, direct_adb } => {
            let mut adb = LocalAdbBackend::new_with_mode(serial, direct_adb);
            initial_size = adb.wm_size();
            BoxedLocalBackend::Android(adb)
        }
        ResolvedLocalTarget::IosNative {
            device_id, driver, ..
        } => BoxedLocalBackend::Ios(LocalIosBackend {
            device: Some(device_id),
            driver_name: "native",
            inner: Box::new(driver),
            wda_client: None,
        }),
        ResolvedLocalTarget::IosWda { device_id, adapter } => {
            let wda_client = lusor_drivers::wda::WdaClient::new(adapter.url()).ok();
            BoxedLocalBackend::Ios(LocalIosBackend {
                device: Some(device_id),
                driver_name: "wda",
                inner: Box::new(adapter),
                wda_client,
            })
        }
        ResolvedLocalTarget::IosVphone { backend, .. } => {
            initial_size = backend.last_screen_size();
            BoxedLocalBackend::Vphone(backend)
        }
        ResolvedLocalTarget::IosX86sim { backend, .. } => {
            initial_size = backend.last_screen_size();
            BoxedLocalBackend::X86sim(backend)
        }
        ResolvedLocalTarget::MacOs { backend } => {
            initial_size = backend.last_screen_size();
            BoxedLocalBackend::MacOs(backend)
        }
    };

    let driver_name = backend.driver_name();
    let engine = InteractEngine::new(backend);
    Ok(LocalLiveDevice {
        device_id,
        driver_name,
        lease_token: global.lease.clone(),
        engine,
        last_screen_size: initial_size,
    })
}

impl LiveDevice for LocalLiveDevice {
    fn platform(&self) -> Platform {
        self.engine.platform()
    }

    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn driver_name(&self) -> &str {
        self.driver_name
    }

    fn screen_size(&self) -> Option<ScreenSize> {
        self.last_screen_size
    }

    fn capture_frame(&mut self) -> Result<Vec<u8>, CliError> {
        enforce_default_device_lease_nonblocking(&self.device_id, self.lease_token.as_deref())?;
        self.engine.backend_mut().screenshot()
    }

    fn snapshot(&mut self) -> Result<SnapshotScreen, CliError> {
        enforce_default_device_lease_nonblocking(&self.device_id, self.lease_token.as_deref())?;
        let screen = self.engine.state().map_err(map_interact_error)?;
        if let Some(size) = screen.size {
            if size.width > 0 && size.height > 0 {
                self.last_screen_size = Some(size);
            }
        }
        Ok(screen)
    }

    fn perform_action(&mut self, action: &LiveAction) -> Result<LiveActionOutcome, CliError> {
        enforce_default_device_lease_nonblocking(&self.device_id, self.lease_token.as_deref())?;
        execute_live_action_on_engine(&mut self.engine, action)
    }
}

impl RecordDevice for LocalLiveDevice {
    fn platform(&self) -> Platform {
        LiveDevice::platform(self)
    }

    fn device_id(&self) -> &str {
        LiveDevice::device_id(self)
    }

    fn driver_name(&self) -> &str {
        LiveDevice::driver_name(self)
    }

    fn snapshot(&mut self) -> Result<SnapshotScreen, CliError> {
        LiveDevice::snapshot(self)
    }

    fn capture_frame(&mut self) -> Result<Vec<u8>, CliError> {
        LiveDevice::capture_frame(self)
    }
}

impl InteractBackend for BoxedLocalBackend {
    fn platform(&self) -> Platform {
        match self {
            Self::Android(b) => b.platform(),
            Self::Ios(b) => b.platform(),
            Self::Vphone(b) => b.platform(),
            Self::X86sim(b) => b.platform(),
            Self::MacOs(b) => b.platform(),
        }
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        match self {
            Self::Android(b) => b.read_screen(),
            Self::Ios(b) => b.read_screen(),
            Self::Vphone(b) => b.read_screen(),
            Self::X86sim(b) => b.read_screen(),
            Self::MacOs(b) => b.read_screen(),
        }
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        match self {
            Self::Android(b) => b.current_screen_size(),
            Self::Ios(b) => b.current_screen_size(),
            Self::Vphone(b) => b.current_screen_size(),
            Self::X86sim(b) => b.current_screen_size(),
            Self::MacOs(b) => b.current_screen_size(),
        }
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        match self {
            Self::Android(b) => b.tap(point),
            Self::Ios(b) => b.tap(point),
            Self::Vphone(b) => b.tap(point),
            Self::X86sim(b) => b.tap(point),
            Self::MacOs(b) => b.tap(point),
        }
    }

    fn tap_with_hold(&mut self, point: Point, hold_ms: u32) -> Result<bool, String> {
        match self {
            Self::Android(b) => b.tap_with_hold(point, hold_ms),
            Self::Ios(b) => b.tap_with_hold(point, hold_ms),
            Self::Vphone(b) => b.tap_with_hold(point, hold_ms),
            Self::X86sim(b) => b.tap_with_hold(point, hold_ms),
            Self::MacOs(b) => b.tap_with_hold(point, hold_ms),
        }
    }

    fn tap_humanized(
        &mut self,
        point: Point,
        frame: Option<Frame>,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedTapOutcome, String> {
        match self {
            Self::Android(b) => b.tap_humanized(point, frame, screen),
            Self::Ios(b) => b.tap_humanized(point, frame, screen),
            Self::Vphone(b) => b.tap_humanized(point, frame, screen),
            Self::X86sim(b) => b.tap_humanized(point, frame, screen),
            Self::MacOs(b) => b.tap_humanized(point, frame, screen),
        }
    }

    fn check_untargeted_type(&mut self) -> Result<(), String> {
        match self {
            Self::Android(b) => b.check_untargeted_type(),
            Self::Ios(b) => b.check_untargeted_type(),
            Self::Vphone(b) => b.check_untargeted_type(),
            Self::X86sim(b) => b.check_untargeted_type(),
            Self::MacOs(b) => b.check_untargeted_type(),
        }
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        match self {
            Self::Android(b) => b.type_text(text, clear),
            Self::Ios(b) => b.type_text(text, clear),
            Self::Vphone(b) => b.type_text(text, clear),
            Self::X86sim(b) => b.type_text(text, clear),
            Self::MacOs(b) => b.type_text(text, clear),
        }
    }

    fn type_text_humanized(&mut self, text: &str, clear: bool) -> Result<(), String> {
        match self {
            Self::Android(b) => b.type_text_humanized(text, clear),
            Self::Ios(b) => b.type_text_humanized(text, clear),
            Self::Vphone(b) => b.type_text_humanized(text, clear),
            Self::X86sim(b) => b.type_text_humanized(text, clear),
            Self::MacOs(b) => b.type_text_humanized(text, clear),
        }
    }

    fn set_value(&mut self, frame: Frame, value: &str) -> Result<(), String> {
        match self {
            Self::Android(b) => b.set_value(frame, value),
            Self::Ios(b) => b.set_value(frame, value),
            Self::Vphone(b) => b.set_value(frame, value),
            Self::X86sim(b) => b.set_value(frame, value),
            Self::MacOs(b) => b.set_value(frame, value),
        }
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        match self {
            Self::Android(b) => b.swipe(start, end, duration_ms),
            Self::Ios(b) => b.swipe(start, end, duration_ms),
            Self::Vphone(b) => b.swipe(start, end, duration_ms),
            Self::X86sim(b) => b.swipe(start, end, duration_ms),
            Self::MacOs(b) => b.swipe(start, end, duration_ms),
        }
    }

    fn swipe_waypoints(
        &mut self,
        waypoints: &[SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, String> {
        match self {
            Self::Android(b) => b.swipe_waypoints(waypoints, fallback_duration_ms),
            Self::Ios(b) => b.swipe_waypoints(waypoints, fallback_duration_ms),
            Self::Vphone(b) => b.swipe_waypoints(waypoints, fallback_duration_ms),
            Self::X86sim(b) => b.swipe_waypoints(waypoints, fallback_duration_ms),
            Self::MacOs(b) => b.swipe_waypoints(waypoints, fallback_duration_ms),
        }
    }

    fn swipe_humanized(
        &mut self,
        start: Point,
        end: Point,
        duration_ms: u32,
        screen: Option<ScreenSize>,
    ) -> Result<HumanizedSwipeOutcome, String> {
        match self {
            Self::Android(b) => b.swipe_humanized(start, end, duration_ms, screen),
            Self::Ios(b) => b.swipe_humanized(start, end, duration_ms, screen),
            Self::Vphone(b) => b.swipe_humanized(start, end, duration_ms, screen),
            Self::X86sim(b) => b.swipe_humanized(start, end, duration_ms, screen),
            Self::MacOs(b) => b.swipe_humanized(start, end, duration_ms, screen),
        }
    }

    fn swipe_catch(
        &mut self,
        start: Point,
        end: Point,
        opts: SwipeCatchOpts,
        screen: Option<ScreenSize>,
        humanize: bool,
    ) -> Result<SwipeCatchOutcome, String> {
        match self {
            Self::Android(b) => b.swipe_catch(start, end, opts, screen, humanize),
            Self::Ios(b) => b.swipe_catch(start, end, opts, screen, humanize),
            Self::Vphone(b) => b.swipe_catch(start, end, opts, screen, humanize),
            Self::X86sim(b) => b.swipe_catch(start, end, opts, screen, humanize),
            Self::MacOs(b) => b.swipe_catch(start, end, opts, screen, humanize),
        }
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        match self {
            Self::Android(b) => b.key(key, key_code),
            Self::Ios(b) => b.key(key, key_code),
            Self::Vphone(b) => b.key(key, key_code),
            Self::X86sim(b) => b.key(key, key_code),
            Self::MacOs(b) => b.key(key, key_code),
        }
    }

    fn back(&mut self) -> Result<(), String> {
        match self {
            Self::Android(b) => b.back(),
            Self::Ios(b) => b.back(),
            Self::Vphone(b) => b.back(),
            Self::X86sim(b) => b.back(),
            Self::MacOs(b) => b.back(),
        }
    }

    fn home(&mut self) -> Result<(), String> {
        match self {
            Self::Android(b) => b.home(),
            Self::Ios(b) => b.home(),
            Self::Vphone(b) => b.home(),
            Self::X86sim(b) => b.home(),
            Self::MacOs(b) => b.home(),
        }
    }

    fn recent(&mut self) -> Result<(), String> {
        match self {
            Self::Android(b) => b.recent(),
            Self::Ios(b) => b.recent(),
            Self::Vphone(b) => b.recent(),
            Self::X86sim(b) => b.recent(),
            Self::MacOs(b) => b.recent(),
        }
    }

    fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
        match self {
            Self::Android(b) => b.open_app(app, activity),
            Self::Ios(b) => b.open_app(app, activity),
            Self::Vphone(b) => b.open_app(app, activity),
            Self::X86sim(b) => b.open_app(app, activity),
            Self::MacOs(b) => b.open_app(app, activity),
        }
    }
}

impl WarmDeviceBackend for BoxedLocalBackend {
    fn driver_name(&self) -> &'static str {
        Self::driver_name(self)
    }

    fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
        Self::screenshot(self)
    }

    fn android_dex_warm(&mut self) -> bool {
        Self::android_dex_warm(self)
    }

    fn scroll_wheel(
        &mut self,
        direction: Direction,
        amount: f64,
        screen: ScreenSize,
    ) -> Option<Result<(), String>> {
        Self::scroll_wheel(self, direction, amount, screen)
    }
}

/// Resolves the live local target's `(TargetPlatform, device_id, resolved_endpoint_key)` without
/// starting resident DEX helpers.
///
/// # Errors
///
/// Returns [`CliError`] if device discovery fails or multiple devices are ambiguous.
pub(crate) fn resolve_warm_local_identity(
    global: &GlobalOptions,
) -> Result<(TargetPlatform, String, Option<String>), CliError> {
    let target = resolve_local_target(global)?;
    Ok((
        target.platform(),
        target.device_id().to_string(),
        Some(target.endpoint_identity()),
    ))
}

/// Resolves and opens a warm local device backend for the persistent daemon.
///
/// # Errors
///
/// Returns [`CliError`] if device discovery or backend initialization fails.
pub(crate) fn open_warm_local_target(global: &GlobalOptions) -> Result<OpenedWarmTarget, CliError> {
    let target = resolve_local_target(global)?;
    let platform = target.platform();
    let device_id = target.device_id().to_string();
    let endpoint_key = Some(target.endpoint_identity());
    let backend = match target {
        ResolvedLocalTarget::Android { serial, direct_adb } => {
            let mut adb = LocalAdbBackend::new_with_mode(serial, direct_adb);
            let _ = adb.ensure_dex();
            BoxedLocalBackend::Android(adb)
        }
        ResolvedLocalTarget::IosNative {
            device_id, driver, ..
        } => BoxedLocalBackend::Ios(LocalIosBackend {
            device: Some(device_id),
            driver_name: "native",
            inner: Box::new(driver),
            wda_client: None,
        }),
        ResolvedLocalTarget::IosWda { device_id, adapter } => {
            let wda_client = lusor_drivers::wda::WdaClient::new(adapter.url()).ok();
            BoxedLocalBackend::Ios(LocalIosBackend {
                device: Some(device_id),
                driver_name: "wda",
                inner: Box::new(adapter),
                wda_client,
            })
        }
        ResolvedLocalTarget::IosVphone { backend, .. } => BoxedLocalBackend::Vphone(backend),
        ResolvedLocalTarget::IosX86sim { backend, .. } => BoxedLocalBackend::X86sim(backend),
        ResolvedLocalTarget::MacOs { backend } => BoxedLocalBackend::MacOs(backend),
    };
    Ok(OpenedWarmTarget {
        device_id,
        platform,
        endpoint_key,
        backend: BoxedWarmBackend::new(backend),
    })
}

/// Maps a native iOS driver error message into a structured [`CliError`], preserving
/// active-call (`call_in_progress`), `RemotePairing` (`unpaired` / `pairing_rejected`),
/// and pre-iOS 27 WDA remediation hints.
#[must_use]
pub(crate) fn map_ios_driver_error(default_code: &'static str, msg: String) -> CliError {
    if msg.contains("call_in_progress") {
        return CliError::runtime("call_in_progress", msg)
            .with_hint("End the active phone or VoIP call on the iPhone and retry.");
    }
    if msg.contains("pairing_rejected:") {
        return CliError::runtime("pairing_rejected", msg);
    }
    if msg.contains("unpaired:") {
        return CliError::runtime("unpaired", msg);
    }
    let is_pre_27 = msg.contains("ios_unsupported");
    let err = CliError::runtime(default_code, msg);
    if is_pre_27 {
        if cfg!(target_os = "macos") {
            err.with_hint(
                "Run `phone wda start` on this Mac to auto-build and launch WebDriverAgent for pre-iOS 27 iPhones, or pass --wda-url <url>.",
            )
        } else {
            err.with_hint(
                "Pre-iOS 27 iPhones require WebDriverAgent; run `phone wda start` on a Mac and pass --wda-url <url>, or use --cloud.",
            )
        }
    } else {
        err
    }
}

/// Maps an [`InteractError`] into a structured [`CliError`], preserving `stale_ref` fresh screens.
#[must_use]
pub fn map_interact_error(err: InteractError) -> CliError {
    match err {
        InteractError::StaleRef(stale) => CliError::from_stale_ref(*stale),
        InteractError::InvalidRef(msg) => CliError::bad_request("invalid_ref", msg),
        InteractError::InvalidTarget(msg) => CliError::bad_request("bad_request", msg),
        InteractError::NotFound(msg) => CliError::runtime("not_found", msg),
        InteractError::AmbiguousMatch { selector, count } => CliError::bad_request(
            "ambiguous_match",
            format!("{selector} matched {count} elements; pass --index <n> or use a snapshot ref"),
        ),
        InteractError::InvalidFrame(msg) => CliError::runtime("invalid_frame", msg),
        InteractError::Unsupported(msg) => CliError::bad_request("unsupported", msg),
        InteractError::Driver(msg) => map_ios_driver_error("driver_error", msg),
    }
}

/// Runs `snapshot` on an [`InteractEngine`], returning compact text and JSON payloads.
///
/// # Errors
///
/// Returns [`CliError`] on driver read failure.
pub fn execute_engine_snapshot<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    interactive: bool,
) -> Result<CommandOutput, CliError> {
    execute_engine_snapshot_with_format(engine, interactive, OutputFormat::Compact, false)
}

/// Formats a [`SnapshotScreen`] into compact or Markdown text plus structured JSON.
#[must_use]
pub fn format_snapshot_output(
    screen: &SnapshotScreen,
    interactive: bool,
    format: OutputFormat,
    include_markdown_field: bool,
) -> CommandOutput {
    let text = match format {
        OutputFormat::Markdown => format_snapshot_markdown(screen, interactive),
        OutputFormat::Compact | OutputFormat::Json => format_snapshot_compact(screen, interactive),
    };
    let mut json_val = snapshot_to_json(screen, interactive);
    if let Value::Object(map) = &mut json_val {
        map.insert("interactive".to_string(), json!(interactive));
        map.insert("format".to_string(), json!(format.as_str()));
        if include_markdown_field || format == OutputFormat::Markdown {
            map.insert(
                "markdown".to_string(),
                json!(format_snapshot_markdown(screen, interactive)),
            );
        }
    }
    CommandOutput::ok(text, json_val)
}

/// Runs `snapshot` or `read` on an [`InteractEngine`] using an explicit [`OutputFormat`].
///
/// # Errors
///
/// Returns [`CliError`] on driver read failure.
pub fn execute_engine_snapshot_with_format<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    interactive: bool,
    format: OutputFormat,
    include_markdown_field: bool,
) -> Result<CommandOutput, CliError> {
    let screen: SnapshotScreen = engine.state().map_err(map_interact_error)?;
    Ok(format_snapshot_output(
        &screen,
        interactive,
        format,
        include_markdown_field,
    ))
}

/// Parses `(width, height)` from a valid PNG IHDR chunk header.
#[must_use]
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < 24 || bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

/// Saves (when requested) and attaches PNG screenshot metadata to a snapshot or read
/// [`CommandOutput`].
///
/// # Errors
///
/// Returns [`CliError`] on symlink violation or filesystem write failure.
pub fn attach_snapshot_screenshot(
    output: &mut CommandOutput,
    seq: u64,
    png_bytes: &[u8],
    spec: &SnapshotScreenshotSpec,
) -> Result<(), CliError> {
    attach_snapshot_screenshot_in_dir(output, seq, png_bytes, spec, Path::new("."))
}

pub(crate) fn attach_snapshot_screenshot_in_dir(
    output: &mut CommandOutput,
    seq: u64,
    png_bytes: &[u8],
    spec: &SnapshotScreenshotSpec,
    auto_dir: &Path,
) -> Result<(), CliError> {
    let written_path = if let Some(dest) = &spec.path {
        write_png_file(Path::new(dest), png_bytes)?;
        Some(dest.clone())
    } else if !spec.base64 {
        let stem = format!("snapshot-seq-{seq}");
        let created = write_private_file_auto_named(auto_dir, &stem, "png", png_bytes)?;
        Some(created.to_string_lossy().into_owned())
    } else {
        None
    };

    let b64 = spec.base64.then(|| encode_base64(png_bytes));
    let dims = png_dimensions(png_bytes);

    if let Some(path) = &written_path {
        let _ = write!(
            output.text,
            "\nscreenshot: {path} ({} bytes)",
            png_bytes.len()
        );
    } else {
        let _ = write!(
            output.text,
            "\nscreenshot: {} bytes (base64)",
            png_bytes.len()
        );
    }
    if let Some(encoded) = &b64 {
        let _ = write!(output.text, "\nscreenshot_base64: {encoded}");
    }

    let mut shot_obj = serde_json::Map::new();
    if let Some(path) = written_path {
        shot_obj.insert("path".to_string(), json!(path));
    }
    shot_obj.insert("mimeType".to_string(), json!("image/png"));
    shot_obj.insert("bytes".to_string(), json!(png_bytes.len()));
    if let Some((w, h)) = dims {
        shot_obj.insert("width".to_string(), json!(w));
        shot_obj.insert("height".to_string(), json!(h));
    }
    if let Some(encoded) = b64 {
        shot_obj.insert("base64".to_string(), json!(encoded));
    }

    if let Value::Object(map) = &mut output.json {
        map.insert("screenshot".to_string(), Value::Object(shot_obj));
    }
    Ok(())
}

/// Runs `tap` on an [`InteractEngine`], surfacing `stale_ref` + fresh snapshot when stale.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing target, ambiguous match, or driver error.
pub fn execute_engine_tap<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &TapSpec,
) -> Result<CommandOutput, CliError> {
    execute_engine_tap_with_humanize(engine, spec, false)
}

/// Runs `tap` on an [`InteractEngine`] with optional natural touch motion (`humanize`).
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing target, ambiguous match, or driver error.
pub fn execute_engine_tap_with_humanize<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &TapSpec,
    humanize: bool,
) -> Result<CommandOutput, CliError> {
    let (resolved, hold_info) = if humanize {
        let dispatch = engine
            .tap_humanized(&spec.target)
            .map_err(map_interact_error)?;
        (
            dispatch.resolved,
            Some((dispatch.hold_ms, dispatch.hold_applied)),
        )
    } else {
        let resolved = engine.tap(&spec.target).map_err(map_interact_error)?;
        (resolved, None)
    };
    let label = match &spec.target {
        Target::Ref { r#ref, .. } => resolved.r#ref.clone().unwrap_or_else(|| r#ref.clone()),
        Target::Coords(p) => format!("({}, {})", p.x, p.y),
        Target::Selector(sel) => format!("{} \"{}\"", sel.kind.as_str(), sel.value),
    };
    let text = format!("ok: tapped {label}");
    let mut payload = json!({
        "action": "tap",
        "x": resolved.point.x,
        "y": resolved.point.y,
        "ref": resolved.r#ref,
        "label": resolved.semantic_label,
    });
    if let Some((hold_ms, hold_applied)) = hold_info {
        payload["humanize"] = json!(true);
        if let Some(ms) = hold_ms {
            payload["holdMs"] = json!(ms);
        }
        payload["holdApplied"] = json!(hold_applied);
    }
    Ok(CommandOutput::ok(text, payload))
}

/// Runs `long-tap` on an [`InteractEngine`], resolving generational refs/selectors and
/// dispatching a stationary press-and-hold gesture.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing target, ambiguous match, or driver error.
pub fn execute_engine_long_tap<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &LongTapSpec,
) -> Result<CommandOutput, CliError> {
    let resolved = engine
        .resolve_target(&spec.target)
        .map_err(map_interact_error)?;
    engine
        .swipe(resolved.point, resolved.point, spec.duration_ms)
        .map_err(map_interact_error)?;
    let label = match &spec.target {
        Target::Ref { r#ref, .. } => resolved.r#ref.clone().unwrap_or_else(|| r#ref.clone()),
        Target::Coords(p) => format!("({}, {})", p.x, p.y),
        Target::Selector(sel) => format!("{} \"{}\"", sel.kind.as_str(), sel.value),
    };
    let text = format!("ok: long-tapped {label} ({}ms)", spec.duration_ms);
    Ok(CommandOutput::ok(
        text,
        json!({
            "action": "longTap",
            "x": resolved.point.x,
            "y": resolved.point.y,
            "durationMs": spec.duration_ms,
            "ref": resolved.r#ref,
            "label": resolved.semantic_label,
        }),
    ))
}

/// Runs `type` (direct or targeted `fill`) on an [`InteractEngine`], optionally submitting with Enter.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, invalid text, or driver failure.
pub fn execute_engine_type<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &TypeSpec,
) -> Result<CommandOutput, CliError> {
    execute_engine_type_with_humanize(engine, spec, false)
}

/// Runs `type` on an [`InteractEngine`] with optional natural typing cadence (`humanize`).
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, invalid text, or driver failure.
pub fn execute_engine_type_with_humanize<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &TypeSpec,
    humanize: bool,
) -> Result<CommandOutput, CliError> {
    let (out, _) = execute_engine_type_with_point(engine, spec, humanize)?;
    Ok(out)
}

const UNFOCUSED_TYPE_WARNING: &str = "no element was focused in the last snapshot; keystrokes may be ignored. Target a field with --ref (e.g. phone type --ref <ref> \"<text>\").";

fn unfocused_snapshot_warning<B: InteractBackend>(
    engine: &InteractEngine<B>,
) -> Option<&'static str> {
    let snap = engine.active_snapshot()?;
    let platform = engine.platform();
    if is_chrome_or_ime_only_screen(platform, snap.app.as_deref(), &snap.elements) {
        return None;
    }
    if snap
        .elements
        .iter()
        .any(|el| el.focused == Some(true) || is_android_ime_element(platform, el))
    {
        return None;
    }
    Some(UNFOCUSED_TYPE_WARNING)
}

fn execute_engine_type_with_point<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &TypeSpec,
    humanize: bool,
) -> Result<(CommandOutput, Option<Point>), CliError> {
    let validation = match engine.platform() {
        Platform::Android => validate_android_text(&spec.text),
        Platform::Ios => validate_text(&spec.text),
    };
    validation.map_err(|err| CliError::bad_request("bad_request", err.to_string()))?;
    let mut target_ref: Option<String> = None;
    let mut target_label: Option<String> = None;
    let mut target_point: Option<Point> = None;
    let mut warning: Option<&'static str> = None;

    if let Some(target) = &spec.target {
        let dispatch = if humanize {
            engine.fill_humanized(target, &spec.text, spec.clear)
        } else {
            engine.fill(target, &spec.text, spec.clear)
        }
        .map_err(map_interact_error)?;
        let resolved = match dispatch {
            FillDispatch::SetValue { resolved, .. } | FillDispatch::TapAndType { resolved } => {
                resolved
            }
        };
        target_point = Some(resolved.point);
        target_ref = resolved.r#ref;
        target_label = resolved.semantic_label;
    } else {
        warning = unfocused_snapshot_warning(engine);
        if humanize {
            engine.type_text_humanized(&spec.text, spec.clear)
        } else {
            engine.type_text(&spec.text, spec.clear)
        }
        .map_err(map_interact_error)?;
    }

    if spec.submit {
        engine
            .key(Some("Enter"), None)
            .map_err(map_interact_error)?;
    }

    let mut text = if let Some(r) = &target_ref {
        format!("ok: typed into {r}")
    } else if let Some(lbl) = &target_label {
        format!("ok: typed into \"{lbl}\"")
    } else {
        "ok: typed text".to_string()
    };
    if let Some(warn) = warning {
        let _ = write!(text, "\nwarning: {warn}");
    }

    let mut payload = json!({
        "action": "type",
        "ref": target_ref,
        "label": target_label,
        "clear": spec.clear,
        "submit": spec.submit,
    });
    if humanize {
        payload["humanize"] = json!(true);
    }
    if let Some(warn) = warning {
        payload["warning"] = json!(warn);
    }

    Ok((CommandOutput::ok(text, payload), target_point))
}

/// Runs `swipe` on an [`InteractEngine`].
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn execute_engine_swipe<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &SwipeSpec,
) -> Result<CommandOutput, CliError> {
    execute_engine_swipe_with_humanize(engine, spec, false)
}

/// Runs `swipe` on an [`InteractEngine`] with optional natural touch motion (`humanize`).
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn execute_engine_swipe_with_humanize<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &SwipeSpec,
    humanize: bool,
) -> Result<CommandOutput, CliError> {
    let (start, end, duration_ms, desc, screen) = match spec {
        SwipeSpec::Coords {
            start,
            end,
            duration_ms,
        } => (
            *start,
            *end,
            *duration_ms,
            format!(
                "({},{})->({},{}) in {duration_ms}ms",
                start.x, start.y, end.x, end.y
            ),
            active_screen_size(engine),
        ),
        SwipeSpec::Directed {
            direction,
            duration_ms,
        } => {
            let sz = gesture_screen_size(engine);
            let (s, e) = swipe_points_for_direction(*direction, sz, 0.65);
            (s, e, *duration_ms, direction.as_str().to_string(), Some(sz))
        }
    };
    let (actual_start, actual_end, actual_dur, swipe_meta) = if humanize {
        let outcome = engine
            .swipe_humanized(start, end, duration_ms, screen)
            .map_err(map_interact_error)?;
        (
            outcome.start,
            outcome.end,
            outcome.duration_ms,
            Some((outcome.curved, outcome.limitation)),
        )
    } else {
        engine
            .swipe(start, end, duration_ms)
            .map_err(map_interact_error)?;
        (start, end, duration_ms, None)
    };
    let mut payload = json!({
        "action": "swipe",
        "start": { "x": actual_start.x, "y": actual_start.y },
        "end": { "x": actual_end.x, "y": actual_end.y },
        "durationMs": actual_dur,
    });
    if let Some((curved, limitation)) = swipe_meta {
        payload["humanize"] = json!(true);
        payload["curved"] = json!(curved);
        if let Some(lim) = limitation {
            payload["limitation"] = json!(lim);
        }
    }
    Ok(CommandOutput::ok(format!("ok: swiped {desc}"), payload))
}

/// Runs `swipe-catch` on an [`InteractEngine`].
///
/// # Errors
///
/// Returns [`CliError`] on invalid bounds or driver failure.
pub fn execute_engine_swipe_catch<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    spec: &SwipeCatchSpec,
    humanize: bool,
) -> Result<CommandOutput, CliError> {
    let (start, end, desc, screen) = match &spec.target {
        SwipeCatchTarget::Coords { start, end } => (
            *start,
            *end,
            format!(
                "({},{})->({},{}) in {}ms",
                start.x, start.y, end.x, end.y, spec.opts.duration_ms
            ),
            active_screen_size(engine),
        ),
        SwipeCatchTarget::Directed { direction } => {
            let sz = gesture_screen_size(engine);
            let (s, e) = swipe_points_for_direction(*direction, sz, 0.65);
            (s, e, direction.as_str().to_string(), Some(sz))
        }
    };
    let outcome = engine
        .swipe_catch(start, end, spec.opts, screen, humanize)
        .map_err(map_interact_error)?;
    let mut text = format!("ok: swipe-catch {desc}");
    if let Some(reason) = &outcome.skip_reason {
        let _ = write!(text, " (catch skipped: {reason})");
    }
    let mut payload = json!({
        "action": "swipe_catch",
        "start": { "x": outcome.start.x, "y": outcome.start.y },
        "end": { "x": outcome.end.x, "y": outcome.end.y },
        "durationMs": outcome.duration_ms,
        "catchAfterMs": outcome.catch_after_ms,
        "catchHoldMs": outcome.catch_hold_ms,
        "catchBackPx": outcome.catch_back_px,
        "catchSkipped": outcome.catch_skipped(),
        "mode": outcome.mode,
    });
    if humanize {
        payload["humanize"] = json!(true);
    }
    if let Some(v) = outcome.lift_ms {
        payload["liftMs"] = json!(v);
    }
    if let Some(v) = outcome.catch_gap_ms {
        payload["catchGapMs"] = json!(v);
    }
    if let Some(v) = outcome.late_ms {
        payload["lateMs"] = json!(v);
    }
    if let Some(v) = outcome.catch_moved_px {
        payload["catchMovedPx"] = json!(v);
    }
    if let Some(reason) = &outcome.skip_reason {
        payload["skipReason"] = json!(reason);
    }
    Ok(CommandOutput::ok(text, payload))
}

/// Runs `scroll` on an [`InteractEngine`].
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn execute_engine_scroll<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    direction: Direction,
    amount: f64,
) -> Result<CommandOutput, CliError> {
    execute_engine_scroll_with_humanize(engine, direction, amount, false)
}

/// Runs `scroll` on an [`InteractEngine`] with optional natural touch motion (`humanize`).
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn execute_engine_scroll_with_humanize<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    direction: Direction,
    amount: f64,
    humanize: bool,
) -> Result<CommandOutput, CliError> {
    let screen = gesture_screen_size(engine);
    let (start, end) = scroll_points_for_direction(direction, screen, amount);
    let (actual_start, actual_end, swipe_meta) = if humanize {
        let outcome = engine
            .swipe_humanized(start, end, DEFAULT_SCROLL_DURATION_MS, Some(screen))
            .map_err(map_interact_error)?;
        (
            outcome.start,
            outcome.end,
            Some((outcome.curved, outcome.limitation)),
        )
    } else {
        engine
            .swipe(start, end, DEFAULT_SCROLL_DURATION_MS)
            .map_err(map_interact_error)?;
        (start, end, None)
    };
    let mut payload = json!({
        "action": "scroll",
        "direction": direction.as_str(),
        "amount": amount,
        "start": { "x": actual_start.x, "y": actual_start.y },
        "end": { "x": actual_end.x, "y": actual_end.y },
    });
    if let Some((curved, limitation)) = swipe_meta {
        payload["humanize"] = json!(true);
        payload["curved"] = json!(curved);
        if let Some(lim) = limitation {
            payload["limitation"] = json!(lim);
        }
    }
    Ok(CommandOutput::ok(
        format!("ok: scrolled {}", direction.as_str()),
        payload,
    ))
}

/// Runs `press` on an [`InteractEngine`].
///
/// # Errors
///
/// Returns [`CliError`] on unsupported key or driver failure.
pub fn execute_engine_press<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    key: &str,
) -> Result<CommandOutput, CliError> {
    match key {
        "home" => engine.home().map_err(map_interact_error)?,
        "back" => engine.back().map_err(map_interact_error)?,
        "recent" => engine.recent().map_err(map_interact_error)?,
        other => engine.key(Some(other), None).map_err(map_interact_error)?,
    }
    Ok(CommandOutput::ok(
        format!("ok: pressed {key}"),
        json!({
            "action": "press",
            "key": key,
        }),
    ))
}

/// Runs `open` on an [`InteractEngine`], resolving friendly app names for the active platform.
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn execute_engine_open<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
    target: &str,
) -> Result<CommandOutput, CliError> {
    let resolved = resolve_app_target(target, engine.platform());
    engine
        .open_app(&resolved, None)
        .map_err(map_interact_error)?;
    Ok(CommandOutput::ok(
        format!("ok: opened {resolved}"),
        json!({
            "action": "open",
            "target": resolved,
        }),
    ))
}

pub(crate) fn active_screen_size<B: InteractBackend>(
    engine: &InteractEngine<B>,
) -> Option<ScreenSize> {
    engine
        .active_snapshot()
        .and_then(|s| s.size)
        .filter(|s| s.width > 0 && s.height > 0)
}

/// Screen size used to place directional swipes and scrolls.
///
/// Every action drops the active snapshot, so a second scroll in a row has no snapshot to take the
/// size from. Asks the device then, and assumes a platform default only when it cannot answer.
pub(crate) fn gesture_screen_size<B: InteractBackend>(
    engine: &mut InteractEngine<B>,
) -> ScreenSize {
    if let Some(size) = active_screen_size(engine) {
        return size;
    }
    if let Some(size) = engine
        .backend_mut()
        .current_screen_size()
        .filter(|s| s.width > 0 && s.height > 0)
    {
        return size;
    }
    match engine.platform() {
        Platform::Android => DEFAULT_ANDROID_SCREEN,
        Platform::Ios => DEFAULT_IOS_SCREEN,
    }
}

fn execute_local_snapshot_or_read(
    engine: &mut InteractEngine<LocalEngineBackend>,
    interactive: bool,
    read: SnapshotReadMode,
    format: OutputFormat,
    include_markdown_field: bool,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
) -> Result<CommandOutput, CliError> {
    let want_hybrid = read == SnapshotReadMode::Hybrid;
    engine.backend_mut().set_hybrid_vision(want_hybrid);

    if !want_hybrid && screenshot.is_none() && som.is_none() {
        let mut out = execute_engine_snapshot_with_format(
            engine,
            interactive,
            format,
            include_markdown_field,
        )?;
        attach_hybrid_vision_metadata(&mut out, read, None);
        return Ok(out);
    }

    let (screen, png_bytes, hybrid_summary) = if want_hybrid {
        let screen = engine.state().map_err(map_interact_error)?;
        let summary = engine.backend_mut().take_last_hybrid_summary();
        let png = match engine.backend_mut().take_last_screenshot_png() {
            Some(bytes) => bytes,
            None => engine.backend_mut().screenshot()?,
        };
        (screen, png, summary)
    } else {
        let system_adb_serial = engine
            .backend()
            .system_adb_serial()
            .map(ToString::to_string);
        let (screen, png) = if let Some(serial) = system_adb_serial {
            std::thread::scope(|scope| {
                let shot_handle = scope.spawn(|| adb_screencap(&serial));
                let screen_res = engine.state().map_err(map_interact_error);
                let shot_res = shot_handle.join().map_err(|_| {
                    CliError::runtime("screenshot_error", "screenshot capture thread panicked")
                })?;
                Ok::<_, CliError>((screen_res?, shot_res?))
            })?
        } else {
            let screen = engine.state().map_err(map_interact_error)?;
            let png = engine.backend_mut().screenshot()?;
            (screen, png)
        };
        (screen, png, None)
    };

    let mut out = format_snapshot_output(&screen, interactive, format, include_markdown_field);
    attach_hybrid_vision_metadata(&mut out, read, hybrid_summary.as_ref());
    if let Some(shot_spec) = screenshot {
        attach_snapshot_screenshot(&mut out, screen.seq, &png_bytes, shot_spec)?;
    }
    if let Some(som_spec) = som {
        let som_png = render_som_overlay(&png_bytes, &screen)?;
        attach_som_overlay(
            &mut out,
            screen.seq,
            &som_png,
            som_spec.out_path.as_deref(),
            som_spec.base64,
        )?;
    }
    Ok(out)
}

/// Executes local `phone snapshot`, honoring `--format`, `--read`, optional `--screenshot`,
/// and optional `--som`.
///
/// # Errors
///
/// Returns [`CliError`] if device routing, UI tree capture, vision fusion, screenshot capture,
/// or `SoM` rendering fails.
pub fn run_local_snapshot(
    global: &GlobalOptions,
    interactive: bool,
    read: SnapshotReadMode,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
    diff: bool,
) -> Result<CommandOutput, CliError> {
    let fmt = global.output_format();
    with_local_engine(global, |engine, session| {
        if diff {
            let previous = session.snapshot.clone();
            let screen = engine.state().map_err(map_interact_error)?;
            return Ok(format_snapshot_diff(previous.as_ref(), &screen));
        }
        execute_local_snapshot_or_read(engine, interactive, read, fmt, false, screenshot, som)
    })
}

/// Stable identity signature for one element in snapshot diffs (ref excluded: refs shift).
fn element_signature(el: &InteractElement) -> String {
    format!(
        "{:?}|{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        el.text, el.desc, el.id, el.class, el.frame, el.value, el.checked, el.selected,
        el.disabled, el.focused
    )
}

fn element_diff_label(el: &InteractElement) -> String {
    let label = el.semantic_label().unwrap_or_else(|| el.class.clone());
    match &el.r#ref {
        Some(r) => format!("[{r}] {label}"),
        None => label,
    }
}

/// Multiset diff of two snapshots: `(added, removed)` element labels.
///
/// Elements are matched by content signature, so identical repeated rows count
/// correctly and pure ref renumbering produces no diff.
#[must_use]
pub fn snapshot_diff(
    previous: Option<&SnapshotScreen>,
    current: &SnapshotScreen,
) -> (Vec<String>, Vec<String>) {
    let mut prev_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Some(prev) = previous {
        for el in &prev.elements {
            *prev_counts.entry(element_signature(el)).or_insert(0) += 1;
        }
    }
    let mut added = Vec::new();
    for el in &current.elements {
        let sig = element_signature(el);
        match prev_counts.get_mut(&sig) {
            Some(n) if *n > 0 => *n -= 1,
            _ => added.push(element_diff_label(el)),
        }
    }
    let mut removed = Vec::new();
    if let Some(prev) = previous {
        let mut cur_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for el in &current.elements {
            *cur_counts.entry(element_signature(el)).or_insert(0) += 1;
        }
        for el in &prev.elements {
            let sig = element_signature(el);
            match cur_counts.get_mut(&sig) {
                Some(n) if *n > 0 => *n -= 1,
                _ => removed.push(element_diff_label(el)),
            }
        }
    }
    (added, removed)
}

/// Formats `snapshot --diff` output (text + JSON) vs the previous persisted snapshot.
#[must_use]
pub fn format_snapshot_diff(
    previous: Option<&SnapshotScreen>,
    current: &SnapshotScreen,
) -> CommandOutput {
    let (added, removed) = snapshot_diff(previous, current);
    let prev_seq = previous.map(|s| s.seq);
    let mut text = format!(
        "seq={} diff vs {}: +{} -{}",
        current.seq,
        prev_seq.map_or_else(|| "none".to_string(), |s| format!("seq {s}")),
        added.len(),
        removed.len()
    );
    for label in &added {
        let _ = write!(text, "\n+ {label}");
    }
    for label in &removed {
        let _ = write!(text, "\n- {label}");
    }
    CommandOutput::ok(
        text,
        json!({"action": "snapshot_diff", "seq": current.seq, "previousSeq": prev_seq,
               "added": added, "removed": removed}),
    )
}

/// Executes local `phone read` (Markdown by default unless overridden by `--format`/`--json`),
/// with optional `--read hybrid`, `--screenshot`, and `--som`.
///
/// # Errors
///
/// Returns [`CliError`] if device routing, UI tree capture, vision fusion, screenshot capture,
/// or `SoM` rendering fails.
pub fn run_local_read(
    global: &GlobalOptions,
    interactive: bool,
    read: SnapshotReadMode,
    screenshot: Option<&SnapshotScreenshotSpec>,
    som: Option<&SnapshotSomSpec>,
) -> Result<CommandOutput, CliError> {
    let fmt = global.read_output_format();
    with_local_engine(global, |engine, _| {
        execute_local_snapshot_or_read(engine, interactive, read, fmt, true, screenshot, som)
    })
}

/// Executes local `phone tap`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing element, or driver failure.
pub fn run_local_tap(global: &GlobalOptions, spec: &TapSpec) -> Result<CommandOutput, CliError> {
    let humanize = global.effective_humanize();
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        let out = execute_engine_tap_with_humanize(engine, spec, humanize)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            if let (Some(x), Some(y)) = (
                out.json["x"].as_i64().and_then(|v| i32::try_from(v).ok()),
                out.json["y"].as_i64().and_then(|v| i32::try_from(v).ok()),
            ) {
                let label = out
                    .text
                    .strip_prefix("ok: tapped ")
                    .map_or_else(|| format!("tap ({x}, {y})"), |rest| format!("tap {rest}"));
                let event = LiveActionEvent::tap("cli", label, Point { x, y }, screen);
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
        }
        Ok(out)
    })
}

/// Executes local `phone long-tap` / `phone tap --long`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing element, or driver failure.
pub fn run_local_long_tap(
    global: &GlobalOptions,
    spec: &LongTapSpec,
) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        let out = execute_engine_long_tap(engine, spec)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            if let (Some(x), Some(y)) = (
                out.json["x"].as_i64().and_then(|v| i32::try_from(v).ok()),
                out.json["y"].as_i64().and_then(|v| i32::try_from(v).ok()),
            ) {
                let label = out.text.strip_prefix("ok: long-tapped ").map_or_else(
                    || format!("long-tap ({x}, {y})"),
                    |rest| format!("long-tap {rest}"),
                );
                let event = LiveActionEvent::tap("cli", label, Point { x, y }, screen);
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
        }
        Ok(out)
    })
}

/// Executes local `phone type`.
///
/// # Errors
///
/// Returns [`CliError`] on stale ref, missing target, or driver failure.
pub fn run_local_type(global: &GlobalOptions, spec: &TypeSpec) -> Result<CommandOutput, CliError> {
    let humanize = global.effective_humanize();
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        let (out, point) = execute_engine_type_with_point(engine, spec, humanize)?;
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
            let event = LiveActionEvent::type_action("cli", label, point, screen);
            record_live_action_event_best_effort(mobile_plat, &session.device, &event);
        }
        Ok(out)
    })
}

/// Executes local `phone swipe`.
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn run_local_swipe(
    global: &GlobalOptions,
    spec: &SwipeSpec,
) -> Result<CommandOutput, CliError> {
    let humanize = global.effective_humanize();
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        let out = execute_engine_swipe_with_humanize(engine, spec, humanize)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                out.json["start"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["start"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
            ) {
                let label = out
                    .text
                    .strip_prefix("ok: swiped ")
                    .map_or_else(|| "swipe".to_string(), |rest| format!("swipe {rest}"));
                let event = LiveActionEvent::gesture(
                    "cli",
                    "swipe",
                    label,
                    Point { x: x1, y: y1 },
                    Point { x: x2, y: y2 },
                    screen,
                );
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
        }
        Ok(out)
    })
}

/// Executes local `phone swipe-catch`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid bounds or driver failure.
pub fn run_local_swipe_catch(
    global: &GlobalOptions,
    spec: &SwipeCatchSpec,
) -> Result<CommandOutput, CliError> {
    let humanize = global.effective_humanize();
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        let out = execute_engine_swipe_catch(engine, spec, humanize)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                out.json["start"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["start"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
            ) {
                let label = out.text.strip_prefix("ok: swipe-catch ").map_or_else(
                    || "swipe-catch".to_string(),
                    |rest| format!("swipe-catch {rest}"),
                );
                let event = LiveActionEvent::gesture(
                    "cli",
                    "swipe_catch",
                    label,
                    Point { x: x1, y: y1 },
                    Point { x: x2, y: y2 },
                    screen,
                );
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
        }
        Ok(out)
    })
}

/// Executes local `phone scroll`.
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn run_local_scroll(
    global: &GlobalOptions,
    direction: Direction,
    amount: f64,
) -> Result<CommandOutput, CliError> {
    let humanize = global.effective_humanize();
    with_local_engine(global, |engine, session| {
        let screen = active_screen_size(engine);
        if session.platform == TargetPlatform::MacOs {
            engine
                .backend()
                .check_active_lease()
                .map_err(|msg| CliError::runtime("device_leased", msg))?;
            let desktop_screen = screen.unwrap_or(DEFAULT_MACOS_SCREEN);
            if let Some(wheel_res) =
                engine
                    .backend_mut()
                    .inner
                    .scroll_wheel(direction, amount, desktop_screen)
            {
                wheel_res.map_err(|e| CliError::runtime("driver_error", e))?;
                engine.invalidate();
                return Ok(CommandOutput::ok(
                    format!("ok: scrolled {}", direction.as_str()),
                    json!({
                        "action": "scroll",
                        "direction": direction.as_str(),
                        "amount": amount,
                    }),
                ));
            }
        }
        let out = execute_engine_scroll_with_humanize(engine, direction, amount, humanize)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                out.json["start"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["start"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["x"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
                out.json["end"]["y"]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok()),
            ) {
                let event = LiveActionEvent::gesture(
                    "cli",
                    "scroll",
                    format!("scroll {}", direction.as_str()),
                    Point { x: x1, y: y1 },
                    Point { x: x2, y: y2 },
                    screen,
                );
                record_live_action_event_best_effort(mobile_plat, &session.device, &event);
            }
        }
        Ok(out)
    })
}

/// Executes local `phone press`.
///
/// # Errors
///
/// Returns [`CliError`] on unsupported key or driver failure.
pub fn run_local_press(global: &GlobalOptions, key: &str) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, session| {
        let out = execute_engine_press(engine, key)?;
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            let event = LiveActionEvent::banner("cli", "press", format!("press {key}"));
            record_live_action_event_best_effort(mobile_plat, &session.device, &event);
        }
        Ok(out)
    })
}

/// Executes local `phone open`.
///
/// # Errors
///
/// Returns [`CliError`] on driver failure.
pub fn run_local_open(global: &GlobalOptions, target: &str) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, session| {
        let out = if session.platform == TargetPlatform::MacOs {
            let resolved = resolve_macos_app_target(target);
            engine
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
            execute_engine_open(engine, target)?
        };
        if let Some(mobile_plat) = session.platform.as_mobile_platform() {
            let event = LiveActionEvent::banner("cli", "open", format_open_action_label(target));
            record_live_action_event_best_effort(mobile_plat, &session.device, &event);
        }
        Ok(out)
    })
}

fn selector_label(selector: &Selector) -> String {
    format!("{} \"{}\"", selector.kind.as_str(), selector.value)
}

/// Pure predicate for `wait`/`assert`: satisfied when presence matches `gone`.
#[must_use]
pub fn wait_satisfied(match_count: usize, gone: bool) -> bool {
    if gone { match_count == 0 } else { match_count > 0 }
}

/// Executes local `phone wait`: poll snapshots until the selector appears (or disappears).
///
/// # Errors
/// Returns exit-1 `wait_timeout` when the deadline passes, or driver errors.
pub fn run_local_wait(global: &GlobalOptions, spec: &WaitSpec) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, _| {
        let deadline = Instant::now() + Duration::from_secs(spec.timeout_secs);
        let mut polls = 0u64;
        loop {
            polls += 1;
            let screen = engine.state().map_err(map_interact_error)?;
            let count = match_elements(&screen.elements, &spec.selector).len();
            if wait_satisfied(count, spec.gone) {
                let label = selector_label(&spec.selector);
                let state = if spec.gone { "gone" } else { "present" };
                return Ok(CommandOutput::ok(
                    format!("ok: {label} {state} (seq {}, {polls} poll(s))", screen.seq),
                    json!({"action": "wait", "selector": label, "gone": spec.gone,
                           "matches": count, "seq": screen.seq, "polls": polls}),
                ));
            }
            if Instant::now() >= deadline {
                let label = selector_label(&spec.selector);
                let state = if spec.gone { "still present" } else { "not present" };
                return Err(CliError::runtime(
                    "wait_timeout",
                    format!("{label} {state} after {}s ({polls} poll(s), seq {})", spec.timeout_secs, screen.seq),
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    })
}

/// Executes local `phone assert` / `assert-text`: one snapshot, exit 0 or 1.
///
/// # Errors
/// Returns exit-1 `assert_failed` when the condition does not hold, or driver errors.
pub fn run_local_assert(global: &GlobalOptions, spec: &WaitSpec) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, _| {
        let screen = engine.state().map_err(map_interact_error)?;
        let count = match_elements(&screen.elements, &spec.selector).len();
        let label = selector_label(&spec.selector);
        if wait_satisfied(count, spec.gone) {
            let state = if spec.gone { "gone" } else { "present" };
            Ok(CommandOutput::ok(
                format!("ok: {label} {state} (seq {})", screen.seq),
                json!({"action": "assert", "selector": label, "gone": spec.gone,
                       "matches": count, "seq": screen.seq}),
            ))
        } else {
            let state = if spec.gone { "still present" } else { "not present" };
            Err(CliError::runtime(
                "assert_failed",
                format!("assert failed: {label} {state} (seq {})", screen.seq),
            ))
        }
    })
}

/// Executes local `phone long-press`.
///
/// # Errors
/// Returns [`CliError`] on stale ref, missing element, or driver failure.
pub fn run_local_long_press(
    global: &GlobalOptions,
    spec: &LongPressSpec,
) -> Result<CommandOutput, CliError> {
    with_local_engine(global, |engine, _| {
        let resolved = engine
            .long_press(&spec.target, spec.duration_ms)
            .map_err(map_interact_error)?;
        Ok(CommandOutput::ok(
            format!("ok: long-pressed ({}, {}) for {}ms", resolved.point.x, resolved.point.y, spec.duration_ms),
            json!({"action": "long_press", "x": resolved.point.x, "y": resolved.point.y,
                   "durationMs": spec.duration_ms, "ref": resolved.r#ref,
                   "label": resolved.semantic_label}),
        ))
    })
}

fn android_client(global: &GlobalOptions, verb: &str) -> Result<AdbClient, CliError> {
    match resolve_local_target(global)? {
        ResolvedLocalTarget::Android { serial } => Ok(AdbClient::new(serial)),
        _ => Err(CliError::bad_request(
            "unsupported",
            format!("{verb} is Android-only"),
        )),
    }
}

/// Executes local `phone install <apk>` (Android).
///
/// # Errors
/// Returns [`CliError`] on non-Android target or install failure.
pub fn run_local_install(global: &GlobalOptions, spec: &InstallSpec) -> Result<CommandOutput, CliError> {
    if !Path::new(&spec.path).is_file() {
        return Err(CliError::bad_request("bad_request", format!("APK not found: {}", spec.path)));
    }
    let client = android_client(global, "install")?;
    let out = client.install_apk(&spec.path, spec.replace)
        .map_err(|e| CliError::runtime("install_error", e.to_string()))?;
    Ok(CommandOutput::ok(
        format!("ok: installed {} ({out})", spec.path),
        json!({"action": "install", "path": spec.path, "replace": spec.replace, "output": out}),
    ))
}

/// Executes local `phone uninstall <package>` (Android).
///
/// # Errors
/// Returns [`CliError`] on non-Android target or uninstall failure.
pub fn run_local_uninstall(global: &GlobalOptions, package: &str, keep_data: bool) -> Result<CommandOutput, CliError> {
    let client = android_client(global, "uninstall")?;
    let out = client.uninstall_package_with_options(package, keep_data)
        .map_err(|e| CliError::runtime("uninstall_error", e.to_string()))?;
    Ok(CommandOutput::ok(
        format!("ok: uninstalled {package} ({out})"),
        json!({"action": "uninstall", "package": package, "keepData": keep_data, "output": out}),
    ))
}

/// Executes local `phone clear-data <package>` (Android).
///
/// # Errors
/// Returns [`CliError`] on non-Android target or `pm clear` failure.
pub fn run_local_clear_data(global: &GlobalOptions, package: &str) -> Result<CommandOutput, CliError> {
    let client = android_client(global, "clear-data")?;
    let out = client.clear_data(package)
        .map_err(|e| CliError::runtime("clear_data_error", e.to_string()))?;
    Ok(CommandOutput::ok(
        format!("ok: cleared data for {package} ({out})"),
        json!({"action": "clear_data", "package": package, "output": out}),
    ))
}

/// Executes local `phone logcat [--tail <n>] [--grep <text>]` (Android, read-only).
///
/// # Errors
/// Returns [`CliError`] on non-Android target or logcat failure.
pub fn run_local_logcat(global: &GlobalOptions, spec: &LogcatSpec) -> Result<CommandOutput, CliError> {
    let client = android_client(global, "logcat")?;
    let text = client.logcat_tail(spec.tail, spec.grep.as_deref())
        .map_err(|e| CliError::runtime("logcat_error", e.to_string()))?;
    let lines = if text.is_empty() { 0 } else { text.lines().count() };
    Ok(CommandOutput::ok(
        text.clone(),
        json!({"action": "logcat", "tail": spec.tail, "grep": spec.grep, "lines": lines, "log": text}),
    ))
}

/// Executes local `phone screenshot`.
///
/// # Errors
///
/// Returns [`CliError`] on device capture or file write failure.
pub fn run_local_screenshot(
    global: &GlobalOptions,
    path: Option<&str>,
    base64_flag: bool,
) -> Result<CommandOutput, CliError> {
    let target = resolve_local_target(global)?;
    let png_bytes = match target {
        ResolvedLocalTarget::Android { serial, direct_adb } => {
            if direct_adb {
                let key = AdbKeyPair::load_or_generate_default()
                    .map_err(|e| CliError::runtime("screenshot_error", e.to_string()))?;
                let mut sess = DirectAdbSession::connect_auto(Some(&serial), &key)
                    .map_err(|e| CliError::runtime("screenshot_error", e.to_string()))?;
                sess.screencap_png()
                    .map_err(|e| CliError::runtime("screenshot_error", e.to_string()))?
            } else {
                adb_screencap(&serial)?
            }
        }
        ResolvedLocalTarget::IosNative {
            device_id,
            mut driver,
            ..
        } => driver
            .screenshot(Some(&device_id))
            .map_err(|e| map_ios_driver_error("screenshot_error", e))?,
        ResolvedLocalTarget::IosWda {
            device_id,
            mut adapter,
        } => adapter
            .screenshot(Some(&device_id))
            .map_err(|e| CliError::runtime("screenshot_error", e))?,
        ResolvedLocalTarget::IosVphone { mut backend, .. } => backend
            .screenshot()
            .map_err(|e| CliError::runtime("screenshot_error", e))?,
        ResolvedLocalTarget::IosX86sim { mut backend, .. } => backend
            .screenshot()
            .map_err(|e| CliError::runtime("screenshot_error", e))?,
        ResolvedLocalTarget::MacOs { mut backend } => backend
            .screenshot()
            .map_err(|e| CliError::runtime("screenshot_error", e))?,
    };

    finalize_screenshot_output(&png_bytes, path, base64_flag)
}

/// Formats and optionally writes PNG screenshot bytes to disk.
///
/// # Errors
///
/// Returns [`CliError`] if writing to `path` fails.
pub fn finalize_screenshot_output(
    png_bytes: &[u8],
    path: Option<&str>,
    base64_flag: bool,
) -> Result<CommandOutput, CliError> {
    let b64 = base64_flag.then(|| encode_base64(png_bytes));
    let written_path = if let Some(dest) = path {
        write_png_file(Path::new(dest), png_bytes)?;
        Some(dest.to_string())
    } else if !base64_flag {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let auto_name = format!("phone-screenshot-{ts}.png");
        write_png_file(Path::new(&auto_name), png_bytes)?;
        Some(auto_name)
    } else {
        None
    };

    let text = match (&written_path, &b64) {
        (Some(p), None) => format!("ok: saved screenshot to {p} ({} bytes)", png_bytes.len()),
        (Some(p), Some(encoded)) => {
            format!(
                "ok: saved screenshot to {p} ({} bytes)\n{encoded}",
                png_bytes.len()
            )
        }
        (None, Some(encoded)) => encoded.clone(),
        (None, None) => format!("ok: captured screenshot ({} bytes)", png_bytes.len()),
    };

    let mut payload = serde_json::Map::new();
    payload.insert("bytes".to_string(), json!(png_bytes.len()));
    payload.insert("mimeType".to_string(), json!("image/png"));
    if let Some((width, height)) = png_dimensions(png_bytes) {
        payload.insert("width".to_string(), json!(width));
        payload.insert("height".to_string(), json!(height));
    }
    if let Some(p) = written_path {
        payload.insert("path".to_string(), json!(p));
    }
    if let Some(encoded) = b64 {
        payload.insert("base64".to_string(), json!(encoded));
    }
    Ok(CommandOutput::ok(text, Value::Object(payload)))
}

fn write_png_file(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    write_private_file_atomic(path, bytes)
}

fn adb_screencap(serial: &str) -> Result<Vec<u8>, CliError> {
    let out = Command::new("adb")
        .args(["-s", serial, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|err| {
            CliError::runtime("adb_error", format!("failed to run adb screencap: {err}"))
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CliError::runtime(
            "screenshot_error",
            format!("adb screencap failed: {}", stderr.trim()),
        ));
    }
    if !out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Err(CliError::runtime(
            "screenshot_error",
            "adb screencap returned non-PNG output",
        ));
    }
    Ok(out.stdout)
}

pub(crate) fn single_quote_sh(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub(crate) fn adb_open_url_args(serial: Option<&str>, url: &str) -> Result<Vec<String>, String> {
    if url.contains('\0') || url.chars().any(char::is_control) {
        return Err("URL contains invalid control characters".to_string());
    }
    validate_open_url(url).map_err(|err| err.to_string())?;
    let mut args = Vec::with_capacity(if serial.is_some() { 9 } else { 7 });
    if let Some(s) = serial {
        args.push("-s".to_string());
        args.push(s.to_string());
    }
    args.extend([
        "shell".to_string(),
        "am".to_string(),
        "start".to_string(),
        "-a".to_string(),
        "android.intent.action.VIEW".to_string(),
        "-d".to_string(),
        single_quote_sh(url),
    ]);
    Ok(args)
}

fn adb_open_url(serial: Option<&str>, url: &str) -> Result<(), String> {
    let args = adb_open_url_args(serial, url)?;
    let out = Command::new("adb")
        .args(&args)
        .output()
        .map_err(|err| format!("failed to run adb am start: {err}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("adb open URL failed: {}", stderr.trim()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lusor_drivers::{InteractElement, RawScreen, ScreenSize, Target};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct RecordingBackend {
        platform: Platform,
        taps: Arc<AtomicUsize>,
        types: Arc<AtomicUsize>,
    }

    impl InteractBackend for RecordingBackend {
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
                    class: "android.widget.EditText".to_string(),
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
    fn execute_engine_type_refuses_tab_before_tap_clear_or_type() {
        let taps = Arc::new(AtomicUsize::new(0));
        let types = Arc::new(AtomicUsize::new(0));
        let mut engine = InteractEngine::new(RecordingBackend {
            platform: Platform::Android,
            taps: Arc::clone(&taps),
            types: Arc::clone(&types),
        });
        engine.state_ref().expect("snapshot");

        let spec = TypeSpec {
            target: Some(Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            }),
            text: "hello\tworld".to_string(),
            clear: true,
            submit: false,
        };
        let err = execute_engine_type_with_humanize(&mut engine, &spec, false)
            .expect_err("tab must be rejected before tapping target");
        assert!(err.message.contains("phone press tab"), "{}", err.message);
        assert_eq!(
            taps.load(Ordering::SeqCst),
            0,
            "must not tap before refusing tab"
        );
        assert_eq!(
            types.load(Ordering::SeqCst),
            0,
            "must not type when refusing tab"
        );
    }

    #[test]
    fn execute_engine_type_allows_tab_on_apple_platform() {
        let taps = Arc::new(AtomicUsize::new(0));
        let types = Arc::new(AtomicUsize::new(0));
        let mut engine = InteractEngine::new(RecordingBackend {
            platform: Platform::Ios,
            taps: Arc::clone(&taps),
            types: Arc::clone(&types),
        });
        engine.state_ref().expect("snapshot");

        let spec = TypeSpec {
            target: Some(Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            }),
            text: "hello\tworld".to_string(),
            clear: false,
            submit: false,
        };
        execute_engine_type_with_humanize(&mut engine, &spec, false)
            .expect("Apple platforms must preserve tab acceptance");
        assert_eq!(taps.load(Ordering::SeqCst), 1);
        assert_eq!(types.load(Ordering::SeqCst), 1);
    }

    struct ScriptedDexTransport {
        fail_first_with_timeout: bool,
        alive: bool,
    }

    impl crate::android_dex::DexLineTransport for ScriptedDexTransport {
        fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
            if self.fail_first_with_timeout {
                self.fail_first_with_timeout = false;
                self.alive = false;
                return Err(AndroidDexError::Timeout(
                    "simulated stdio timeout".to_string(),
                ));
            }
            let req: Value = serde_json::from_str(request_line).expect("json");
            let id = req.get("id").and_then(Value::as_u64).unwrap_or(1);
            let len = req["args"]["text"]
                .as_str()
                .map_or(0, |s| s.encode_utf16().count());
            Ok(json!({
                "id": id,
                "ok": true,
                "seq": 1,
                "data": { "injected": len, "expected": len }
            })
            .to_string())
        }

        fn transport_label(&self) -> &'static str {
            "mock-scripted"
        }

        fn is_alive(&mut self) -> bool {
            self.alive
        }
    }

    #[test]
    fn local_adb_backend_restarts_dex_after_timeout_and_bounds_retries() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_cb = Arc::clone(&connects);
        let mut backend =
            LocalAdbBackend::with_dex_connector(AdbClient::new("emulator-5554"), move || {
                let n = connects_cb.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(AndroidDexClient::from_transport(
                    "emulator-5554".to_string(),
                    Box::new(ScriptedDexTransport {
                        fail_first_with_timeout: n == 1,
                        alive: true,
                    }),
                ))
            });

        let err = backend
            .type_text("hello", false)
            .expect_err("first call times out and refuses double-apply fallback");
        assert!(err.contains("refusing automatic adb retry"), "{err}");
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert_eq!(backend.driver_name(), "adb");

        backend
            .type_text("world", false)
            .expect("second call automatically restarts Helper DEX");
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert_eq!(backend.driver_name(), "android-dex");

        for expected_connects in 3..=(usize::from(MAX_DEX_RESTARTS) + 1) {
            assert!(
                backend.drop_dex_on_transport_err(&AndroidDexError::Timeout("timeout".to_string()))
            );
            assert!(backend.ensure_dex().is_some());
            assert_eq!(connects.load(Ordering::SeqCst), expected_connects);
        }

        assert!(backend.drop_dex_on_transport_err(&AndroidDexError::Timeout("timeout".to_string())));
        assert!(backend.ensure_dex().is_none());
        assert_eq!(
            connects.load(Ordering::SeqCst),
            usize::from(MAX_DEX_RESTARTS) + 1
        );
    }

    #[test]
    fn local_adb_backend_does_not_retry_when_initial_dex_connect_fails() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_cb = Arc::clone(&connects);
        let mut backend =
            LocalAdbBackend::with_dex_connector(AdbClient::new("emulator-5554"), move || {
                connects_cb.fetch_add(1, Ordering::SeqCst);
                Err(AndroidDexError::NotStaged)
            });

        assert!(backend.ensure_dex().is_none());
        assert!(backend.ensure_dex().is_none());
        assert_eq!(connects.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn local_adb_backend_restarts_dex_when_transport_dies_between_calls() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_cb = Arc::clone(&connects);
        let mut backend =
            LocalAdbBackend::with_dex_connector(AdbClient::new("emulator-5554"), move || {
                let n = connects_cb.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(AndroidDexClient::from_transport(
                    "emulator-5554".to_string(),
                    Box::new(ScriptedDexTransport {
                        fail_first_with_timeout: false,
                        alive: n > 1,
                    }),
                ))
            });

        assert!(backend.ensure_dex().is_some());
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert!(backend.ensure_dex().is_some());
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert!(backend.android_dex_warm());
    }

    #[test]
    fn local_adb_backend_retries_remaining_restart_budget_after_transient_reconnect_failure() {
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_cb = Arc::clone(&connects);
        let mut backend =
            LocalAdbBackend::with_dex_connector(AdbClient::new("emulator-5554"), move || {
                let n = connects_cb.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 2 || n == 4 {
                    return Err(AndroidDexError::LaunchFailed(
                        "transient reconnect failure".to_string(),
                    ));
                }
                Ok(AndroidDexClient::from_transport(
                    "emulator-5554".to_string(),
                    Box::new(ScriptedDexTransport {
                        fail_first_with_timeout: false,
                        alive: true,
                    }),
                ))
            });

        assert!(backend.ensure_dex().is_some());
        assert_eq!(connects.load(Ordering::SeqCst), 1);

        assert!(backend.drop_dex_on_transport_err(&AndroidDexError::Timeout("timeout".to_string())));

        assert!(backend.ensure_dex().is_none());
        assert_eq!(connects.load(Ordering::SeqCst), 2);

        assert!(backend.ensure_dex().is_some());
        assert_eq!(connects.load(Ordering::SeqCst), 3);
        assert!(backend.android_dex_warm());

        assert!(backend.drop_dex_on_transport_err(&AndroidDexError::Timeout("timeout".to_string())));
        assert!(backend.ensure_dex().is_none());
        assert_eq!(connects.load(Ordering::SeqCst), 4);

        assert!(backend.ensure_dex().is_none());
        assert_eq!(connects.load(Ordering::SeqCst), 4);
    }
}
