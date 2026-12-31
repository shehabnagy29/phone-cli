//! `phone doctor [ios|android|cloud]` diagnostics.
//!
//! Local diagnostics (`doctor`, `doctor ios`, `doctor android`) make zero cloud network
//! requests. Cloud authentication is checked only when `doctor cloud` or `--cloud` is passed.

use std::fmt::Write as _;

use lusor_drivers::adb::{
    adb_recovery_steps, classify_apple_device, AdbClient, AdbError, DeviceOs, FormFactor,
};
use lusor_drivers::wda::WdaStatus;
use lusor_ios_native::same_udid;
use serde::Serialize;
use serde_json::json;

use crate::backend::{resolve_effective_ios_host, resolve_local_device_id};
use crate::cli::{DoctorTarget, GlobalOptions, TargetPlatform, VERSION};
use crate::cloud::{
    fetch_cloud_devices, load_cloud_api_key, resolve_cloud_api_url, CloudConfig, CLOUD_SIGNUP_URL,
};
use crate::direct_adb::{direct_adb_env_enabled, probe_direct_adb_doctor, DirectAdbDoctorReport};
use crate::ios_native::{
    find_executable_on_path, probe_wda_ready, resolve_wda_url, IosNativeBackend, NativeIosDriver,
    WdaIosAdapter,
};
use crate::macos::{is_macos_host, not_supported_on_host_error, probe_macos_doctor};
use crate::output::{CliError, CommandOutput, EXIT_OK, EXIT_RUNTIME};
use crate::usbmux_embedded::EmbeddedUsbmuxScope;
use crate::vision::{default_vision_cache_dir, probe_vision_status};
use crate::vphone::{
    discover_vphone_devices, probe_vphone_endpoint, resolve_explicit_vphone_endpoint,
    validate_vphone_http_url, VPHONE_API_URL_ENV,
};
use crate::wda::{list_active_managed_wda, list_booted_simulators, SimulatorDevice};
use crate::x86sim::{
    discover_x86sim_devices, probe_x86sim_endpoint, resolve_env_or_path_x86sim_bin,
    resolve_explicit_x86sim_endpoint, validate_x86sim_bin_path, validate_x86sim_http_url,
    validate_x86sim_socket_path, X86simEndpoint, X86SIM_BIN_ENV, X86SIM_SOCK_ENV, X86SIM_URL_ENV,
};

/// Status of an individual diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// Check passed.
    Ok,
    /// Optional or partial issue.
    Warn,
    /// Required check failed.
    Fail,
}

impl CheckStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One diagnostic check item returned by `phone doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    /// Machine-readable check identifier.
    pub id: String,
    /// Check outcome (`ok`, `warn`, `fail`).
    pub status: CheckStatus,
    /// Human-readable status summary.
    pub detail: String,
    /// Optional actionable fix hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// Returns `true` when `run_doctor` should probe the local macOS desktop helper.
#[must_use]
pub(crate) const fn should_run_macos_doctor_checks(
    global: &GlobalOptions,
    effective_target: DoctorTarget,
    on_macos_host: bool,
) -> bool {
    !global.cloud
        && !global.disallow_macos_desktop
        && (matches!(effective_target, DoctorTarget::MacOs)
            || (matches!(effective_target, DoctorTarget::All) && on_macos_host))
}

/// Executes `phone doctor [ios|android|macos|cloud]`.
///
/// # Errors
///
/// Returns [`CliError`] if explicit flags such as `--wda-url` or `LUSOR_API_URL` are invalid,
/// or `not_supported_on_host` when macOS desktop diagnostics are requested on Linux/Windows.
#[allow(clippy::too_many_lines)]
pub fn run_doctor(global: &GlobalOptions, target: DoctorTarget) -> Result<CommandOutput, CliError> {
    let effective_target = if target == DoctorTarget::All && !global.cloud {
        match global.platform {
            Some(TargetPlatform::Android) => DoctorTarget::Android,
            Some(TargetPlatform::Ios) => DoctorTarget::Ios,
            Some(TargetPlatform::MacOs) => DoctorTarget::MacOs,
            None => DoctorTarget::All,
        }
    } else {
        target
    };

    if effective_target == DoctorTarget::MacOs {
        if global.disallow_macos_desktop {
            return Err(crate::backend::macos_http_auth_required_error());
        }
        if global.cloud {
            return Err(CliError::bad_request(
                "unsupported_cloud_platform",
                "--platform macos targets a local macOS host and cannot be combined with --cloud",
            ));
        }
        if !is_macos_host() {
            return Err(not_supported_on_host_error());
        }
    }

    let check_android =
        matches!(effective_target, DoctorTarget::All | DoctorTarget::Android) && !global.cloud;
    let check_ios =
        matches!(effective_target, DoctorTarget::All | DoctorTarget::Ios) && !global.cloud;
    let check_macos = should_run_macos_doctor_checks(global, effective_target, is_macos_host());
    let check_cloud = matches!(effective_target, DoctorTarget::Cloud) || global.cloud;

    let mut checks: Vec<DoctorCheck> = Vec::new();
    let mut android_ready = false;
    let mut ios_ready = false;
    let mut macos_ready = false;
    let mut cloud_ready = false;
    let mut direct_adb_meta = serde_json::Value::Null;
    let mut embedded_usbmux_meta = serde_json::Value::Null;
    let mut macos_meta = serde_json::Value::Null;

    if check_android {
        let (ok, android_checks, meta) = run_android_checks(global);
        android_ready = ok;
        direct_adb_meta = meta;
        checks.extend(android_checks);
    }

    if check_ios {
        let (ok, ios_checks, meta) = run_ios_checks(global)?;
        ios_ready = ok;
        embedded_usbmux_meta = meta;
        checks.extend(ios_checks);
    }

    if check_macos {
        let (ok, macos_checks, meta) = run_macos_checks();
        macos_ready = ok;
        macos_meta = meta;
        checks.extend(macos_checks);
    }

    if check_cloud {
        let (ok, cloud_checks) = run_cloud_checks()?;
        cloud_ready = ok;
        checks.extend(cloud_checks);
    }

    let (vision_meta, vision_check) = run_local_vision_check();
    if !global.cloud && !matches!(effective_target, DoctorTarget::Cloud) {
        checks.push(vision_check);
    }

    let ok = match effective_target {
        DoctorTarget::Android => android_ready,
        DoctorTarget::Ios => ios_ready,
        DoctorTarget::MacOs => macos_ready,
        DoctorTarget::Cloud => cloud_ready,
        DoctorTarget::All if global.cloud => cloud_ready,
        DoctorTarget::All => android_ready || ios_ready || macos_ready,
    };

    let summary = if ok {
        match effective_target {
            DoctorTarget::Cloud => "Lusor Cloud is ready.".to_string(),
            DoctorTarget::Ios => "iOS local driver is ready.".to_string(),
            DoctorTarget::Android => "Android local driver is ready.".to_string(),
            DoctorTarget::MacOs => {
                "Native macOS desktop control (--platform macos) is ready.".to_string()
            }
            DoctorTarget::All if global.cloud => "Lusor Cloud is ready.".to_string(),
            DoctorTarget::All => {
                "Ready for local phone control (zero LLM API key required).".to_string()
            }
        }
    } else if effective_target == DoctorTarget::MacOs {
        "macOS desktop control requires Accessibility permission in System Settings > Privacy & Security > Accessibility."
            .to_string()
    } else if check_cloud {
        format!("Lusor Cloud is not ready. Get an API key at {CLOUD_SIGNUP_URL}")
    } else {
        "No ready local phone found. Connect an iPhone (USB, Wi-Fi, Tailscale, or WDA tunnel), start a local vphone-cli 3.x VM or x86sim Linux simulator, connect Android (Wi-Fi, Wireless Debugging via `phone android pair`, USB, or emulator), or use --cloud."
            .to_string()
    };

    let mut text = String::new();
    for check in &checks {
        let _ = writeln!(
            text,
            "[{}] {}: {}",
            check.status.as_str(),
            check.id,
            check.detail
        );
        if let Some(fix) = &check.fix {
            let _ = writeln!(text, "     fix: {fix}");
        }
    }
    let _ = write!(text, "{summary}");

    let exit_code = if ok { EXIT_OK } else { EXIT_RUNTIME };
    Ok(CommandOutput::ok(
        text,
        json!({
            "ok": ok,
            "version": VERSION,
            "platform": std::env::consts::OS,
            "summary": summary,
            "ready": {
                "android": android_ready,
                "ios": ios_ready,
                "macos": macos_ready,
                "cloud": cloud_ready,
            },
            "macos": macos_meta,
            "serverless": {
                "directAdb": direct_adb_meta,
                "embeddedUsbmuxd": embedded_usbmux_meta,
            },
            "vision": vision_meta,
            "checks": checks,
        }),
    )
    .with_exit_code(exit_code))
}

/// Builds macOS desktop permission checks from a parsed [`crate::macos::MacosDoctorReport`].
#[must_use]
pub fn build_macos_doctor_checks(
    report: &crate::macos::MacosDoctorReport,
) -> (bool, Vec<DoctorCheck>, serde_json::Value) {
    let front = report
        .frontmost_app
        .as_deref()
        .or(report.frontmost_app_name.as_deref())
        .unwrap_or("none");
    let ax_check = DoctorCheck {
        id: "macos.accessibility".to_string(),
        status: if report.accessibility_trusted {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        detail: if report.accessibility_trusted {
            format!(
                "macOS {} ({}, {}) Accessibility trusted ({}x{}, frontmost: {front})",
                report.macos_version,
                report.host_name,
                report.arch,
                report.display_width,
                report.display_height
            )
        } else {
            format!(
                "macOS {} ({}, {}) Accessibility NOT trusted ({}x{}, frontmost: {front})",
                report.macos_version,
                report.host_name,
                report.arch,
                report.display_width,
                report.display_height
            )
        },
        fix: if report.accessibility_trusted {
            None
        } else {
            report.accessibility_hint.clone()
        },
    };

    let screen_check = DoctorCheck {
        id: "macos.screen_recording".to_string(),
        status: if report.screen_recording_granted {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        detail: if report.screen_recording_granted {
            "Screen Recording permission granted (screencapture, snapshot --screenshot, and --som ready)"
                .to_string()
        } else {
            "Screen Recording permission not granted (snapshots work with Accessibility; screenshots and --som require Screen Recording)"
                .to_string()
        },
        fix: if report.screen_recording_granted {
            None
        } else {
            report.screen_recording_hint.clone()
        },
    };

    let meta = json!({
        "accessibilityTrusted": report.accessibility_trusted,
        "screenRecordingGranted": report.screen_recording_granted,
        "frontmostApp": report.frontmost_app,
        "frontmostAppName": report.frontmost_app_name,
        "displayWidth": report.display_width,
        "displayHeight": report.display_height,
        "macosVersion": report.macos_version,
        "hostName": report.host_name,
        "arch": report.arch,
    });

    (
        report.accessibility_trusted,
        vec![ax_check, screen_check],
        meta,
    )
}

fn run_macos_checks() -> (bool, Vec<DoctorCheck>, serde_json::Value) {
    match probe_macos_doctor() {
        Ok(report) => build_macos_doctor_checks(&report),
        Err(err) => (
            false,
            vec![DoctorCheck {
                id: "macos.helper".to_string(),
                status: CheckStatus::Fail,
                detail: err.message.clone(),
                fix: err.hint,
            }],
            json!({ "error": err.message, "code": err.code }),
        ),
    }
}

#[allow(clippy::too_many_lines)]
fn run_android_checks(global: &GlobalOptions) -> (bool, Vec<DoctorCheck>, serde_json::Value) {
    let mut checks = Vec::new();
    let prefer_direct = global.direct_adb || direct_adb_env_enabled();
    let adb_on_path = find_executable_on_path("adb").is_some();
    let direct_report = probe_direct_adb_doctor();
    let direct_active = prefer_direct || !adb_on_path;

    let direct_meta = build_direct_adb_meta(direct_active, adb_on_path, &direct_report);

    if direct_active {
        let (ready, direct_checks) = build_direct_adb_active_checks(adb_on_path, &direct_report);
        checks.extend(direct_checks);
        return (ready, checks, direct_meta);
    }

    let (ready, mut adb_checks) = match AdbClient::global().list_devices_detailed() {
        Ok(devices) => {
            let ready: Vec<_> = devices.iter().filter(|d| d.state.is_authorized()).collect();
            let ready_count = ready.len();
            if ready_count > 0 {
                let labels: Vec<String> = ready
                    .iter()
                    .take(3)
                    .filter_map(|d| {
                        let name = d
                            .model
                            .as_deref()
                            .or(d.device.as_deref())
                            .unwrap_or(&d.serial);
                        match (d.form_factor, d.device_os) {
                            (Some(ff), Some(os)) => Some(format!("{name} [{ff}/{os}]")),
                            (Some(ff), None) => Some(format!("{name} [{ff}]")),
                            (None, Some(os)) => Some(format!("{name} [{os}]")),
                            (None, None) => None,
                        }
                    })
                    .collect();
                let detail = if labels.is_empty() {
                    format!("{ready_count} authorized Android device(s) connected")
                } else {
                    let suffix = if ready_count > 3 {
                        format!(", +{} more", ready_count - 3)
                    } else {
                        String::new()
                    };
                    format!(
                        "{ready_count} authorized Android device(s) connected ({}{})",
                        labels.join(", "),
                        suffix
                    )
                };
                (
                    true,
                    vec![DoctorCheck {
                        id: "android.devices".to_string(),
                        status: CheckStatus::Ok,
                        detail,
                        fix: None,
                    }],
                )
            } else {
                let steps = adb_recovery_steps(&devices);
                let fix = if steps.is_empty() {
                    "Connect an Android phone over Wi-Fi (`adb connect` or `phone android pair <host:port> <code>`), USB, or launch an Android Emulator.".to_string()
                } else {
                    steps.join(" ")
                };
                (
                    false,
                    vec![DoctorCheck {
                        id: "android.devices".to_string(),
                        status: CheckStatus::Warn,
                        detail: if devices.is_empty() {
                            "adb is installed, but no Android devices are connected".to_string()
                        } else {
                            format!(
                                "{} Android device(s) detected, none authorized yet",
                                devices.len()
                            )
                        },
                        fix: Some(fix),
                    }],
                )
            }
        }
        Err(AdbError::NotFound) => (
            false,
            vec![DoctorCheck {
                id: "android.adb".to_string(),
                status: CheckStatus::Warn,
                detail: "adb not found on PATH".to_string(),
                fix: Some(
                    "Use built-in --direct-adb or install Android Platform Tools.".to_string(),
                ),
            }],
        ),
        Err(err) => (
            false,
            vec![DoctorCheck {
                id: "android.adb".to_string(),
                status: CheckStatus::Fail,
                detail: format!("adb error: {err}"),
                fix: Some(
                    "Run `adb start-server` or pass `--direct-adb` to bypass the system adb daemon."
                        .to_string(),
                ),
            }],
        ),
    };
    checks.append(&mut adb_checks);
    checks.extend(build_direct_adb_fallback_checks(&direct_report));
    (ready, checks, direct_meta)
}

/// Builds the `ios.simulator` diagnostic check when one or more iOS Simulators are booted.
#[must_use]
pub fn build_simulator_doctor_check(
    booted: &[SimulatorDevice],
    wda_ready: Option<&WdaStatus>,
    managed_sim_udid: Option<&str>,
) -> Option<DoctorCheck> {
    if booted.is_empty() {
        return None;
    }
    let names: Vec<String> = booted
        .iter()
        .take(3)
        .map(|s| format!("{} ({})", s.name, s.runtime))
        .collect();
    let suffix = if booted.len() > 3 {
        format!(", +{} more", booted.len() - 3)
    } else {
        String::new()
    };
    let served = wda_ready.is_some_and(|st| {
        managed_sim_udid.is_some_and(|u| booted.iter().any(|sim| same_udid(&sim.udid, u)))
            || st
                .udid
                .as_deref()
                .is_some_and(|u| booted.iter().any(|sim| same_udid(&sim.udid, u)))
            || st
                .model
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("simulator"))
    });
    if served {
        Some(DoctorCheck {
            id: "ios.simulator".to_string(),
            status: CheckStatus::Ok,
            detail: format!(
                "{} booted iOS Simulator(s) ({}{}); WebDriverAgent ready",
                booted.len(),
                names.join(", "),
                suffix
            ),
            fix: None,
        })
    } else {
        Some(DoctorCheck {
            id: "ios.simulator".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "{} booted iOS Simulator(s) detected ({}{})",
                booted.len(),
                names.join(", "),
                suffix
            ),
            fix: Some(
                "Run `phone wda start --simulator` to auto-build and launch WebDriverAgent for a booted iOS Simulator."
                    .to_string(),
            ),
        })
    }
}

#[allow(clippy::too_many_lines)]
fn run_ios_checks(
    global: &GlobalOptions,
) -> Result<(bool, Vec<DoctorCheck>, serde_json::Value), CliError> {
    if let Some(ios_host) = resolve_effective_ios_host(global)? {
        let explicit_udid = global.device.as_deref().map(|raw| {
            let registry = crate::device_aliases::load_default_device_registry_best_effort();
            registry
                .resolve_alias(raw)
                .map_or_else(|| raw.trim().to_string(), |entry| entry.id.clone())
        });
        let store = lusor_ios_native::RemotePairingStore::from_env();
        let driver = crate::ios_native::InProcessIosNativeDriver::new()
            .map_err(|e| CliError::runtime("ios_driver", e))?;
        let report = driver.doctor_remote(&ios_host, explicit_udid.as_deref(), &store);
        let status = if report.ready {
            CheckStatus::Ok
        } else if report.paired_locally {
            CheckStatus::Fail
        } else {
            CheckStatus::Warn
        };
        let checks = vec![DoctorCheck {
            id: "ios.remote".to_string(),
            status,
            detail: report.summary,
            fix: report.fix,
        }];
        let usbmux_meta = json!({
            "mode": "remote-pairing",
            "active": false,
            "systemReachable": false,
            "usbAppleDevices": 0,
            "socket": serde_json::Value::Null,
        });
        return Ok((report.ready, checks, usbmux_meta));
    }

    let usbmux_scope = EmbeddedUsbmuxScope::maybe_activate(global.embedded_usbmuxd);
    let usbmux_report = usbmux_scope.report().clone();
    let usbmux_meta = json!({
        "mode": usbmux_report.mode,
        "active": usbmux_report.embedded_active,
        "systemReachable": usbmux_report.system_reachable,
        "usbAppleDevices": usbmux_report.usb_apple_devices,
        "socket": usbmux_report.socket_address,
    });

    let explicit_wda = global.wda_url.as_deref();
    let explicit_vphone_sock = global.vphone_sock.as_deref();
    let explicit_vphone_url = global.vphone_url.as_deref();
    let explicit_x86sim_bin = global.x86sim_bin.as_deref();
    let explicit_x86sim_url = global.x86sim_url.as_deref();
    let explicit_x86sim_sock = global.x86sim_sock.as_deref();
    let explicit_device = global.device.as_deref();

    let mut checks = Vec::new();
    let mut ios_ready = false;

    checks.push(DoctorCheck {
        id: "ios.usbmuxd".to_string(),
        status: match usbmux_report.mode {
            "system" | "embedded" => CheckStatus::Ok,
            _ => CheckStatus::Warn,
        },
        detail: usbmux_report.detail.clone(),
        fix: (usbmux_report.mode == "unavailable").then(|| {
            if cfg!(unix) {
                "Pass --embedded-usbmuxd (or set PHONE_CLI_EMBEDDED_USBMUXD=1) or start system usbmuxd."
                    .to_string()
            } else {
                "Start Apple Mobile Device Service or pass --wda-url <url>.".to_string()
            }
        }),
    });

    let explicit_vphone =
        resolve_explicit_vphone_endpoint(explicit_vphone_sock, explicit_vphone_url)
            .map_err(|e| CliError::bad_request("bad_request", e))?;
    let explicit_x86sim = resolve_explicit_x86sim_endpoint(
        explicit_x86sim_bin,
        explicit_x86sim_url,
        explicit_x86sim_sock,
    )
    .map_err(|e| CliError::bad_request("bad_request", e))?;

    let resolved_device = match explicit_device {
        Some(raw) => Some(resolve_local_device_id(raw, Some(TargetPlatform::Ios))?),
        None => None,
    };

    match NativeIosDriver::discover() {
        Ok(driver) => {
            let status = driver.doctor_for(resolved_device.as_deref());
            if status.ok {
                ios_ready = true;
            }
            checks.push(DoctorCheck {
                id: "ios.native".to_string(),
                status: if status.ok {
                    CheckStatus::Ok
                } else {
                    CheckStatus::Warn
                },
                detail: status.detail,
                fix: status.fix,
            });
        }
        Err(err) => {
            checks.push(DoctorCheck {
                id: "ios.native".to_string(),
                status: CheckStatus::Fail,
                detail: err,
                fix: Some(
                    "Rerun `phone doctor ios` or pass --wda-url <url> for WebDriverAgent."
                        .to_string(),
                ),
            });
        }
    }

    let mut wda_url =
        resolve_wda_url(explicit_wda).map_err(|e| CliError::bad_request("bad_request", e))?;
    let mut active_wda_status = probe_wda_ready(&wda_url);
    let mut managed_sim_udid: Option<String> = None;

    if explicit_wda.is_none() {
        let managed = list_active_managed_wda();
        if let Some(found) = managed.iter().find(|st| st.wda_url == wda_url) {
            if found.mode == "simulator" {
                managed_sim_udid = Some(found.udid.clone());
            }
        }
        if active_wda_status.is_none() {
            for st in managed {
                if let Some(probed) = probe_wda_ready(&st.wda_url) {
                    wda_url = st.wda_url;
                    if st.mode == "simulator" {
                        managed_sim_udid = Some(st.udid);
                    }
                    active_wda_status = Some(probed);
                    break;
                }
            }
        }
    }

    if let Ok(adapter) = WdaIosAdapter::new(&wda_url) {
        let status = adapter.doctor();
        if status.ok {
            ios_ready = true;
        }
        checks.push(DoctorCheck {
            id: "ios.wda".to_string(),
            status: if status.ok {
                CheckStatus::Ok
            } else {
                CheckStatus::Warn
            },
            detail: status.detail,
            fix: status.fix,
        });
    }

    let booted_sims = list_booted_simulators();
    if let Some(sim_check) = build_simulator_doctor_check(
        &booted_sims,
        active_wda_status.as_ref(),
        managed_sim_udid.as_deref(),
    ) {
        checks.push(sim_check);
    }

    let (vphone_ready, vphone_checks) = run_vphone_doctor_checks(explicit_vphone.as_ref());
    if vphone_ready {
        ios_ready = true;
    }
    checks.extend(vphone_checks);

    let (x86sim_ready, x86sim_checks) = run_x86sim_doctor_checks(explicit_x86sim.as_ref());
    if x86sim_ready {
        ios_ready = true;
    }
    checks.extend(x86sim_checks);

    if let Ok(saved_remote) = lusor_ios_native::list_remote_pairings() {
        if !saved_remote.is_empty() {
            let labels: Vec<String> = saved_remote
                .iter()
                .take(3)
                .map(|r| {
                    let name = r.name.as_deref().or(r.model.as_deref()).unwrap_or(&r.udid);
                    match r.cli_host() {
                        Some(h) => format!("{name} (--ios-host {h})"),
                        None => format!("{name} (-d {} --ios-host <ip>)", r.udid),
                    }
                })
                .collect();
            let suffix = if saved_remote.len() > 3 {
                format!(", +{} more", saved_remote.len() - 3)
            } else {
                String::new()
            };
            checks.push(DoctorCheck {
                id: "ios.remote".to_string(),
                status: CheckStatus::Ok,
                detail: format!(
                    "{} saved RemotePairing host(s) configured: {}{suffix}",
                    saved_remote.len(),
                    labels.join("; ")
                ),
                fix: None,
            });
        }
    }

    Ok((ios_ready, checks, usbmux_meta))
}

fn run_x86sim_doctor_checks(explicit_x86sim: Option<&X86simEndpoint>) -> (bool, Vec<DoctorCheck>) {
    let mut checks = Vec::new();
    if let Some(endpoint) = explicit_x86sim {
        return match probe_x86sim_endpoint(endpoint) {
            Ok(sims) => summarize_x86sim_doctor_devices(&sims, Some(endpoint)),
            Err(err) => {
                checks.push(DoctorCheck {
                    id: "ios.x86sim".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!(
                        "x86sim endpoint {} failed: {err}",
                        endpoint.display_target()
                    ),
                    fix: Some(
                        "Verify the optional user-installed x86sim binary or loopback control endpoint is reachable."
                            .to_string(),
                    ),
                });
                (false, checks)
            }
        };
    }

    let mut env_configured = false;
    if let Ok(raw_bin) = std::env::var(X86SIM_BIN_ENV) {
        let trimmed = raw_bin.trim();
        if !trimmed.is_empty() {
            env_configured = true;
            if let Err(err) = validate_x86sim_bin_path(trimmed) {
                checks.push(DoctorCheck {
                    id: "ios.x86sim".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("{X86SIM_BIN_ENV} rejected: {err}"),
                    fix: Some(
                        "Point X86SIM_BIN to an executable x86sim binary or unset it.".to_string(),
                    ),
                });
            }
        }
    }
    if let Ok(raw_url) = std::env::var(X86SIM_URL_ENV) {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            env_configured = true;
            if let Err(err) = validate_x86sim_http_url(trimmed) {
                checks.push(DoctorCheck {
                    id: "ios.x86sim".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("{X86SIM_URL_ENV} rejected: {err}"),
                    fix: Some(
                        "Point X86SIM_URL to a loopback http://127.0.0.1:<port> endpoint."
                            .to_string(),
                    ),
                });
            }
        }
    }
    if let Ok(raw_sock) = std::env::var(X86SIM_SOCK_ENV) {
        let trimmed = raw_sock.trim();
        if !trimmed.is_empty() {
            env_configured = true;
            if let Err(err) = validate_x86sim_socket_path(trimmed) {
                checks.push(DoctorCheck {
                    id: "ios.x86sim".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("{X86SIM_SOCK_ENV} rejected: {err}"),
                    fix: Some(
                        "Point X86SIM_SOCK to a live Unix domain socket or unset it.".to_string(),
                    ),
                });
            }
        }
    }

    let bin_present = resolve_env_or_path_x86sim_bin().is_some();
    if !bin_present && !env_configured {
        return (false, checks);
    }

    let sims = discover_x86sim_devices();
    let (ready, mut discovered_checks) = summarize_x86sim_doctor_devices(&sims, None);
    checks.append(&mut discovered_checks);
    (ready, checks)
}

fn summarize_x86sim_doctor_devices(
    sims: &[crate::x86sim::X86simDeviceInfo],
    explicit_endpoint: Option<&X86simEndpoint>,
) -> (bool, Vec<DoctorCheck>) {
    let running: Vec<_> = sims.iter().filter(|s| s.ready).collect();
    if !running.is_empty() {
        let labels: Vec<String> = running
            .iter()
            .take(3)
            .map(|s| {
                let display = s.name.as_deref().unwrap_or(&s.sim_name);
                let (ff, os) = s.classify();
                if let Some(ver) = s.os_version.as_deref() {
                    format!(
                        "{display} ({} {ver}, {ff}, {})",
                        os.display_label(),
                        s.transport()
                    )
                } else {
                    format!("{display} ([{ff}/{os}], {})", s.transport())
                }
            })
            .collect();
        let suffix = if running.len() > 3 {
            format!(", +{} more", running.len() - 3)
        } else {
            String::new()
        };
        return (
            true,
            vec![DoctorCheck {
                id: "ios.x86sim".to_string(),
                status: CheckStatus::Ok,
                detail: format!(
                    "{} local x86sim simulator(s) ready ({}{})",
                    running.len(),
                    labels.join(", "),
                    suffix
                ),
                fix: None,
            }],
        );
    }

    let target_desc = explicit_endpoint.map_or_else(
        || "x86sim".to_string(),
        |ep| format!("x86sim ({})", ep.display_target()),
    );
    let detail = if sims.is_empty() {
        format!("{target_desc} detected, but no simulators are running")
    } else {
        format!(
            "{target_desc} detected with {} stopped simulator(s), none running",
            sims.len()
        )
    };
    (
        false,
        vec![DoctorCheck {
            id: "ios.x86sim".to_string(),
            status: CheckStatus::Warn,
            detail,
            fix: Some("Run `x86sim start <name>` to boot a Linux Apple simulator.".to_string()),
        }],
    )
}

fn classify_vphone_info(info: &crate::vphone::VphoneDeviceInfo) -> (FormFactor, DeviceOs) {
    classify_apple_device(
        info.model.as_deref(),
        info.device_type.as_deref(),
        None,
        info.name.as_deref().or(info.vm_name.as_deref()),
    )
    .unwrap_or((FormFactor::Phone, DeviceOs::Ios))
}

fn run_vphone_doctor_checks(
    explicit_vphone: Option<&crate::vphone::VphoneEndpoint>,
) -> (bool, Vec<DoctorCheck>) {
    let mut checks = Vec::new();
    if let Some(endpoint) = explicit_vphone {
        return match probe_vphone_endpoint(endpoint, None) {
            Ok(info) => {
                let label = info
                    .name
                    .as_deref()
                    .or(info.vm_name.as_deref())
                    .unwrap_or(&info.id);
                let (ff, os) = classify_vphone_info(&info);
                checks.push(DoctorCheck {
                    id: "ios.vphone".to_string(),
                    status: CheckStatus::Ok,
                    detail: format!(
                        "local vphone ready: {} ({}, [{ff}/{os}], {})",
                        label,
                        info.id,
                        info.transport()
                    ),
                    fix: None,
                });
                (true, checks)
            }
            Err(err) => {
                checks.push(DoctorCheck {
                    id: "ios.vphone".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("vphone endpoint {} failed: {err}", endpoint.display_target()),
                    fix: Some(
                        "Ensure the local vphone-cli 3.x VM is running and its socket or loopback HTTP API is active."
                            .to_string(),
                    ),
                });
                (false, checks)
            }
        };
    }

    if let Ok(raw_env_url) = std::env::var(VPHONE_API_URL_ENV) {
        let trimmed = raw_env_url.trim();
        if !trimmed.is_empty() {
            if let Err(err) = validate_vphone_http_url(trimmed) {
                checks.push(DoctorCheck {
                    id: "ios.vphone".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("{VPHONE_API_URL_ENV} rejected: {err}"),
                    fix: Some(
                        "Point VPHONE_API_URL to a loopback http://127.0.0.1:<port> endpoint."
                            .to_string(),
                    ),
                });
            }
        }
    }
    let vphones = discover_vphone_devices();
    if vphones.is_empty() {
        return (false, checks);
    }

    let labels: Vec<String> = vphones
        .iter()
        .take(3)
        .map(|v| {
            let display = v.name.as_deref().unwrap_or(&v.id);
            let (ff, os) = classify_vphone_info(v);
            if let Some(ver) = v.ios_version.as_deref() {
                format!(
                    "{display} ({} {ver}, {ff}, {})",
                    os.display_label(),
                    v.transport()
                )
            } else {
                format!("{display} ([{ff}/{os}], {})", v.transport())
            }
        })
        .collect();
    let suffix = if vphones.len() > 3 {
        format!(", +{} more", vphones.len() - 3)
    } else {
        String::new()
    };
    checks.push(DoctorCheck {
        id: "ios.vphone".to_string(),
        status: CheckStatus::Ok,
        detail: format!(
            "{} local vphone-cli 3.x device(s) ready ({}{})",
            vphones.len(),
            labels.join(", "),
            suffix
        ),
        fix: None,
    });
    (true, checks)
}

fn run_local_vision_check() -> (serde_json::Value, DoctorCheck) {
    let cache_dir = default_vision_cache_dir();
    match probe_vision_status(&cache_dir) {
        Ok(report) => {
            let active_names: Vec<&str> = report
                .backends
                .iter()
                .filter(|b| b.available)
                .map(|b| b.id.as_str())
                .collect();
            let onnx_status = report.backends.iter().find(|b| b.id == "onnx-runtime");
            let onnx_note = onnx_status.and_then(|b| {
                if !b.available && report.verified_model_count > 0 {
                    Some(format!("; onnx-runtime: {}", b.detail))
                } else {
                    None
                }
            });
            let detail = if report.ocr_ready {
                format!(
                    "local hybrid vision ready (active backends: {}; {}/{} verified models in {}){}",
                    active_names.join(", "),
                    report.verified_model_count,
                    report.total_registry_models,
                    report.cache_dir,
                    onnx_note.as_deref().unwrap_or("")
                )
            } else if let Some(note) = onnx_note {
                format!(
                    "local visual UI-box detector active ({}); OCR not ready ({}/{} verified models in {}){}",
                    active_names.join(", "),
                    report.verified_model_count,
                    report.total_registry_models,
                    report.cache_dir,
                    note
                )
            } else {
                format!(
                    "local visual UI-box detector active ({}); OCR awaiting setup ({}/{} verified models in {})",
                    active_names.join(", "),
                    report.verified_model_count,
                    report.total_registry_models,
                    report.cache_dir
                )
            };
            let fix = if report.ocr_ready {
                None
            } else {
                onnx_status
                    .filter(|b| !b.available && report.verified_model_count > 0)
                    .and_then(|b| b.fix.clone())
                    .or_else(|| {
                        Some("Run `phone setup vision` to install SHA-256 verified Apache-2.0 ONNX OCR models, or install `tesseract` on PATH (macOS uses built-in Apple Vision automatically).".to_string())
                    })
            };
            let check = DoctorCheck {
                id: "vision.local".to_string(),
                status: CheckStatus::Ok,
                detail,
                fix,
            };
            let meta = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
            (meta, check)
        }
        Err(err) => {
            let check = DoctorCheck {
                id: "vision.local".to_string(),
                status: CheckStatus::Warn,
                detail: format!("local vision cache inspection failed: {}", err.message),
                fix: Some("Check permissions/symlinks on ~/.cache/phone-cli/vision or set PHONE_CLI_VISION_DIR.".to_string()),
            };
            (
                json!({
                    "cacheDir": cache_dir.to_string_lossy(),
                    "error": err.message,
                }),
                check,
            )
        }
    }
}

fn run_cloud_checks() -> Result<(bool, Vec<DoctorCheck>), CliError> {
    let api_url = resolve_cloud_api_url()?;
    let Some(api_key) = load_cloud_api_key() else {
        return Ok((
            false,
            vec![DoctorCheck {
                id: "cloud.auth".to_string(),
                status: CheckStatus::Fail,
                detail: "LUSOR_API_KEY is not configured".to_string(),
                fix: Some(format!(
                    "Create an API key at {CLOUD_SIGNUP_URL} and export LUSOR_API_KEY=<key> (or save apiKey in ~/.lusor/config.json)."
                )),
            }],
        ));
    };

    let cfg = CloudConfig { api_url, api_key };
    match fetch_cloud_devices(&cfg) {
        Ok(devices) => {
            let connected = devices.iter().filter(|d| d.state == "connected").count();
            Ok((
                true,
                vec![DoctorCheck {
                    id: "cloud.auth".to_string(),
                    status: CheckStatus::Ok,
                    detail: format!(
                        "authenticated against {} ({} cloud phone(s), {} connected)",
                        cfg.api_url,
                        devices.len(),
                        connected
                    ),
                    fix: None,
                }],
            ))
        }
        Err(err) => Ok((
            false,
            vec![DoctorCheck {
                id: "cloud.auth".to_string(),
                status: CheckStatus::Fail,
                detail: err.message,
                fix: Some(format!("Verify LUSOR_API_KEY at {CLOUD_SIGNUP_URL}")),
            }],
        )),
    }
}

fn build_direct_adb_meta(
    direct_active: bool,
    adb_on_path: bool,
    direct_report: &DirectAdbDoctorReport,
) -> serde_json::Value {
    json!({
        "active": direct_active,
        "adbOnPath": adb_on_path,
        "usbAvailable": direct_report.usb_available,
        "usbDevices": direct_report.usb_devices.len(),
        "usbDetected": direct_report.usb_devices.len(),
        "authorizedDevices": 0,
        "keyPresent": direct_report.key_present,
        "keyStorageOk": direct_report.key_storage_issues.is_empty(),
        "keyStorageIssues": direct_report.key_storage_issues,
        "wirelessPairingSupported": true,
    })
}

fn build_direct_adb_key_permissions_check(
    direct_report: &DirectAdbDoctorReport,
) -> Option<DoctorCheck> {
    if direct_report.key_storage_issues.is_empty() {
        return None;
    }
    let details: Vec<&str> = direct_report
        .key_storage_issues
        .iter()
        .map(|issue| issue.detail.as_str())
        .collect();
    let fix_commands: Vec<&str> = direct_report
        .key_storage_issues
        .iter()
        .filter_map(|issue| issue.fix_command.as_deref())
        .collect();
    let fix_hints: Vec<&str> = direct_report
        .key_storage_issues
        .iter()
        .filter_map(|issue| issue.fix_hint.as_deref())
        .collect();

    let fix = match (fix_commands.is_empty(), fix_hints.is_empty()) {
        (false, true) => format!(
            "Run `{}` before using built-in Direct ADB or Wireless Debugging pairing (`phone android pair`).",
            fix_commands.join(" && ")
        ),
        (true, false) => format!(
            "{} before using built-in Direct ADB or Wireless Debugging pairing (`phone android pair`).",
            fix_hints.join("; ")
        ),
        (false, false) => format!(
            "Run `{}` and {} before using built-in Direct ADB or Wireless Debugging pairing (`phone android pair`).",
            fix_commands.join(" && "),
            fix_hints.join("; ")
        ),
        (true, true) => {
            "Ensure `~/.android` is mode 0700 and `~/.android/adbkey` is mode 0600 (no symlinks) before using built-in Direct ADB or Wireless Debugging pairing (`phone android pair`)."
                .to_string()
        }
    };

    Some(DoctorCheck {
        id: "android.direct_adb_key_permissions".to_string(),
        status: CheckStatus::Warn,
        detail: format!(
            "built-in Direct ADB / Wireless Debugging pairing (`phone android pair`) requires owner-only key storage: {}",
            details.join("; ")
        ),
        fix: Some(fix),
    })
}

fn build_direct_adb_fallback_checks(direct_report: &DirectAdbDoctorReport) -> Vec<DoctorCheck> {
    let mut checks = vec![DoctorCheck {
        id: "android.direct_adb".to_string(),
        status: if direct_report.usb_available {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        detail: if direct_report.usb_available {
            format!(
                "built-in serverless Direct ADB available as fallback ({} USB interface(s) detected; Wireless TLS/SPAKE2 ready)",
                direct_report.usb_devices.len()
            )
        } else {
            "built-in serverless Direct ADB Wireless TLS/SPAKE2 available (USB enumeration unavailable)".to_string()
        },
        fix: None,
    }];
    if let Some(key_check) = build_direct_adb_key_permissions_check(direct_report) {
        checks.push(key_check);
    }
    checks
}

fn build_direct_adb_active_checks(
    adb_on_path: bool,
    direct_report: &DirectAdbDoctorReport,
) -> (bool, Vec<DoctorCheck>) {
    let mut checks = Vec::new();
    if !adb_on_path {
        checks.push(DoctorCheck {
            id: "android.adb".to_string(),
            status: CheckStatus::Warn,
            detail: "adb not found on PATH; built-in serverless Direct ADB is active (zero system daemon required)".to_string(),
            fix: Some("Optional: install Android Platform Tools if you also need Android Emulator or system `adb`, or connect directly over USB / `phone android pair <host:port> <code>`.".to_string()),
        });
    }
    if !direct_report.usb_devices.is_empty() {
        let labels: Vec<String> = direct_report
            .usb_devices
            .iter()
            .take(3)
            .map(|d| {
                d.product
                    .as_deref()
                    .map_or_else(|| d.serial.clone(), |prod| format!("{prod} ({})", d.serial))
            })
            .collect();
        let suffix = if direct_report.usb_devices.len() > 3 {
            format!(", +{} more", direct_report.usb_devices.len() - 3)
        } else {
            String::new()
        };
        checks.push(DoctorCheck {
            id: "android.direct_adb".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "serverless Direct ADB active: {} USB Android interface(s) detected ({}{}); ADB handshake and authorization not yet verified",
                direct_report.usb_devices.len(),
                labels.join(", "),
                suffix
            ),
            fix: Some(
                "Run a command targeting the device (for example `phone snapshot -d <serial>`) to complete the Direct ADB handshake and accept the USB Debugging prompt on the phone if shown."
                    .to_string(),
            ),
        });
        if let Some(key_check) = build_direct_adb_key_permissions_check(direct_report) {
            checks.push(key_check);
        }
        return (false, checks);
    }
    if direct_report.usb_available {
        let key_note = if !direct_report.key_storage_issues.is_empty() {
            "adbkey storage permissions need attention"
        } else if direct_report.key_present {
            "adbkey ready"
        } else {
            "adbkey auto-generates on first connect"
        };
        checks.push(DoctorCheck {
            id: "android.direct_adb".to_string(),
            status: CheckStatus::Ok,
            detail: format!(
                "serverless Direct ADB ready ({key_note}; pure-Rust nusb USB + Wireless TLS 1.3/SPAKE2), 0 USB Android devices connected"
            ),
            fix: Some(
                "Connect an Android phone over USB or pair Wireless Debugging with `phone android pair <host:port> <code>`."
                    .to_string(),
            ),
        });
    } else {
        checks.push(DoctorCheck {
            id: "android.direct_adb".to_string(),
            status: CheckStatus::Warn,
            detail: format!(
                "serverless Direct ADB USB enumeration unavailable ({}); Wireless ADB TLS/SPAKE2 remains available",
                direct_report
                    .usb_error
                    .as_deref()
                    .unwrap_or("unknown USB error")
            ),
            fix: Some(
                "Check USB permissions (/dev/bus/usb udev rules on Linux) or pair over Wi-Fi with `phone android pair <host:port> <code>`."
                    .to_string(),
            ),
        });
    }
    if let Some(key_check) = build_direct_adb_key_permissions_check(direct_report) {
        checks.push(key_check);
    }
    (false, checks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_adb::{probe_adb_key_storage, DirectUsbAdbDevice};

    #[test]
    fn doctor_reports_detected_usb_interface_without_claiming_authorized_or_ready() {
        let report = DirectAdbDoctorReport {
            usb_available: true,
            usb_devices: vec![DirectUsbAdbDevice {
                serial: "PIXEL9USB01".to_string(),
                vendor_id: 0x18d1,
                product_id: 0x4ee7,
                manufacturer: Some("Google".to_string()),
                product: Some("Pixel 9".to_string()),
                bus_id: "1".to_string(),
                device_address: 3,
                interface_number: 1,
                bulk_in: 0x81,
                bulk_out: 0x01,
                max_packet_size: 512,
            }],
            usb_error: None,
            key_present: true,
            key_path: None,
            key_storage_issues: Vec::new(),
        };
        let meta = build_direct_adb_meta(true, false, &report);
        assert_eq!(meta["usbDetected"], 1);
        assert_eq!(meta["authorizedDevices"], 0);
        assert_eq!(meta["keyStorageOk"], true);

        let (ready, checks) = build_direct_adb_active_checks(false, &report);
        assert!(
            !ready,
            "detected USB interface must not be reported as ready before ADB handshake"
        );
        let direct_check = checks
            .iter()
            .find(|c| c.id == "android.direct_adb")
            .expect("android.direct_adb check present");
        assert_eq!(direct_check.status, CheckStatus::Warn);
        assert!(
            direct_check.detail.contains("detected")
                && direct_check.detail.contains("not yet verified"),
            "detail should honestly state unverified detection: {}",
            direct_check.detail
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_warns_on_permissive_android_dir_and_adbkey_in_system_adb_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let android_dir = tmp.path().join(".android");
        std::fs::create_dir(&android_dir).unwrap();
        std::fs::set_permissions(&android_dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let key_path = android_dir.join("adbkey");
        std::fs::write(&key_path, b"dummy").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let report = DirectAdbDoctorReport {
            usb_available: true,
            usb_devices: Vec::new(),
            usb_error: None,
            key_present: true,
            key_path: Some(key_path.clone()),
            key_storage_issues: probe_adb_key_storage(&key_path),
        };

        let meta = build_direct_adb_meta(false, true, &report);
        assert_eq!(meta["keyStorageOk"], false);
        assert_eq!(meta["keyStorageIssues"].as_array().unwrap().len(), 2);

        let checks = build_direct_adb_fallback_checks(&report);
        let perm_check = checks
            .iter()
            .find(|c| c.id == "android.direct_adb_key_permissions")
            .expect("key permissions warning should surface even when system adb is on PATH");
        assert_eq!(perm_check.status, CheckStatus::Warn);
        assert!(perm_check.detail.contains("Direct ADB"));
        assert!(perm_check.detail.contains("phone android pair"));
        assert!(perm_check.detail.contains("0750"));
        assert!(perm_check.detail.contains("0700"));
        assert!(perm_check.detail.contains("0644"));
        assert!(perm_check.detail.contains("0600"));
        let fix = perm_check.fix.as_deref().expect("chmod fix hint present");
        assert!(fix.contains("chmod 700"));
        assert!(fix.contains("chmod 600"));
        assert!(fix.contains("phone android pair"));
    }

    #[cfg(unix)]
    #[test]
    fn doctor_warns_on_permissive_android_dir_in_direct_adb_active_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let android_dir = tmp.path().join(".android");
        std::fs::create_dir(&android_dir).unwrap();
        std::fs::set_permissions(&android_dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let key_path = android_dir.join("adbkey");

        let report_no_usb = DirectAdbDoctorReport {
            usb_available: true,
            usb_devices: Vec::new(),
            usb_error: None,
            key_present: false,
            key_path: Some(key_path.clone()),
            key_storage_issues: probe_adb_key_storage(&key_path),
        };
        let (_, checks) = build_direct_adb_active_checks(false, &report_no_usb);
        let perm_check = checks
            .iter()
            .find(|c| c.id == "android.direct_adb_key_permissions")
            .expect("key permissions warning present when Direct ADB is active");
        assert_eq!(perm_check.status, CheckStatus::Warn);
        assert!(perm_check.detail.contains("0750"));
        assert!(perm_check.detail.contains("0700"));
        assert!(perm_check
            .fix
            .as_deref()
            .is_some_and(|f| f.contains("chmod 700") && f.contains("phone android pair")));

        let report_with_usb = DirectAdbDoctorReport {
            usb_devices: vec![DirectUsbAdbDevice {
                serial: "PIXEL9USB01".to_string(),
                vendor_id: 0x18d1,
                product_id: 0x4ee7,
                manufacturer: Some("Google".to_string()),
                product: Some("Pixel 9".to_string()),
                bus_id: "1".to_string(),
                device_address: 3,
                interface_number: 1,
                bulk_in: 0x81,
                bulk_out: 0x01,
                max_packet_size: 512,
            }],
            ..report_no_usb
        };
        let (_, usb_checks) = build_direct_adb_active_checks(false, &report_with_usb);
        assert!(
            usb_checks
                .iter()
                .any(|c| c.id == "android.direct_adb_key_permissions"),
            "key permissions warning must also surface when USB interfaces are detected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_omits_key_permissions_warning_when_storage_is_clean() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let android_dir = tmp.path().join(".android");
        std::fs::create_dir(&android_dir).unwrap();
        std::fs::set_permissions(&android_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key_path = android_dir.join("adbkey");
        std::fs::write(&key_path, b"dummy").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let report = DirectAdbDoctorReport {
            usb_available: true,
            usb_devices: Vec::new(),
            usb_error: None,
            key_present: true,
            key_path: Some(key_path.clone()),
            key_storage_issues: probe_adb_key_storage(&key_path),
        };
        assert!(report.key_storage_issues.is_empty());
        assert_eq!(
            build_direct_adb_meta(false, true, &report)["keyStorageOk"],
            true
        );
        assert!(build_direct_adb_fallback_checks(&report)
            .iter()
            .all(|c| c.id != "android.direct_adb_key_permissions"));
        let (_, active_checks) = build_direct_adb_active_checks(false, &report);
        assert!(active_checks
            .iter()
            .all(|c| c.id != "android.direct_adb_key_permissions"));
    }
}
