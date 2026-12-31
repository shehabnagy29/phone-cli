//! Unified zero-LLM-key CLI and MCP server for controlling real iPhones and Android devices.
//!
//! `phone` / `phone-cli` routes 20 flat verbs (`devices`, `doctor`, `snapshot`, `read`, `tap`,
//! `type`, `swipe`, `scroll`, `press`, `open`, `screenshot`, `browser` / `cdp`, `map`, `walk`,
//! `live`, `record`, `watch`, `wda`, `skill`, `mcp`) across local Android (`adb`), built-in
//! zero-Xcode iOS 27+ ([`ios_native::InProcessIosNativeDriver`] or `WebDriverAgent` via `phone wda`
//! / `--wda-url`), local `vphone-cli` 3.x virtual Apple devices ([`vphone::VphoneBackend`]),
//! out-of-process Linux `x86sim` Apple Simulators ([`x86sim::X86simBackend`]), and optional
//! Lusor Cloud Phones (`--cloud`).

pub mod android_dex;
pub mod backend;
pub mod browser_bridge;
pub mod cdp;
pub mod cli;
pub mod cloud;
pub mod daemon;
pub mod device_aliases;
pub mod direct_adb;
pub mod doctor;
pub mod ios_native;
pub mod lease;
pub mod live;
pub mod macos;
pub mod map;
pub mod mcp;
pub mod no_thanks;
pub mod output;
pub mod record;
pub mod session;
pub mod skill;
pub mod usbmux_embedded;
pub mod vision;
pub mod vphone;
pub mod walk;
mod walk_android_labels;
mod walk_terms;
pub mod watch;
pub mod wda;
pub mod x86sim;

#[cfg(test)]
mod humanize_tests;
#[cfg(test)]
mod permission_guard_tests;
#[cfg(test)]
mod tests;

use serde_json::json;

use crate::cli::{
    parse_args, usage_for, AndroidAction, CdpAction, Command, DaemonAction, DevicesAction,
    GlobalOptions, LeaseAction, MapAction, McpAction, OutputFormat, SkillAction,
    TargetPlatform, WdaAction, VERSION,
};
use crate::output::{args_request_json, emit_error, emit_output, CliError, CommandOutput};
use crate::usbmux_embedded::EmbeddedUsbmuxScope;

/// Entry point wired to `std::env::args()`.
#[must_use]
pub fn run_os() -> u8 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_with_args(&args)
}

/// Parses and executes `phone` / `phone-cli` for an explicit argument slice.
#[must_use]
pub fn run_with_args(args: &[String]) -> u8 {
    let json_hint = has_json_hint(args);
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(err) => return emit_error(&err, json_hint),
    };

    if let Command::Mcp(McpAction::Stdio { screenshot_dir }) = &parsed.command {
        let resolved_dir = match mcp::resolve_mcp_screenshot_dir(screenshot_dir.as_deref()) {
            Ok(dir) => dir,
            Err(err) => {
                return emit_error(&err, parsed.global.output_format() == OutputFormat::Json);
            }
        };
        let _usbmux_scope = (!parsed.global.cloud && parsed.global.ios_host.is_none())
            .then(|| EmbeddedUsbmuxScope::maybe_activate(parsed.global.embedded_usbmuxd));
        return mcp::run_mcp_stdio_with_screenshot_dir(&parsed.global, resolved_dir.as_deref());
    }

    let json_mode = parsed.global.output_format() == OutputFormat::Json;
    match dispatch_command(&parsed.global, &parsed.command) {
        Ok(out) => emit_output(&out, json_mode),
        Err(err) => emit_error(&err, json_mode),
    }
}

fn has_json_hint(args: &[String]) -> bool {
    args_request_json(args)
}

/// Returns `true` when `PHONE_CLI_READ_ONLY` is set to `1`/`true`/`yes` (case-insensitive).
#[must_use]
pub fn read_only_enabled() -> bool {
    std::env::var("PHONE_CLI_READ_ONLY").is_ok_and(|v| {
        matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
    })
}

/// Returns `true` for commands that change device, app, or host state.
///
/// Read-only commands (`devices` list, `doctor`, `snapshot`, `read`, `wait`, `assert`,
/// `screenshot`, `logcat`, `map show/route/validate`, `skill show`, `wda status`,
/// `walk --dry-run`, `live --read-only`, browser `tabs`/`ws`) return `false`.
#[must_use]
pub fn command_is_mutating(command: &Command) -> bool {
    match command {
        Command::Help(_)
        | Command::Version
        | Command::Doctor(_)
        | Command::Snapshot { .. }
        | Command::Read { .. }
        | Command::Wait(_)
        | Command::Assert(_)
        | Command::Screenshot { .. }
        | Command::Logcat(_)
        | Command::Watch(_)
        | Command::Mcp(_) => false,
        Command::Devices(action) => !matches!(action, DevicesAction::List),
        Command::Cdp(action) => !matches!(action, CdpAction::Tabs { .. } | CdpAction::Ws { .. }),
        Command::Map(action) => matches!(
            action,
            MapAction::Sanitize { .. } | MapAction::Record { .. }
        ),
        Command::Walk(spec) => !spec.dry_run,
        Command::Live(spec) => !spec.read_only,
        Command::Skill(action) => matches!(action, SkillAction::Install { .. }),
        Command::Wda(action) => !matches!(action, WdaAction::Status(_)),
        Command::Vision(action) => !matches!(action, crate::cli::VisionAction::Status { .. }),
        Command::Android(_)
        | Command::Lease(_)
        | Command::Daemon(_)
        | Command::NoThanks { .. }
        | Command::LongTap(_)
        | Command::Tap(_)
        | Command::Type(_)
        | Command::Swipe(_)
        | Command::Scroll { .. }
        | Command::Press { .. }
        | Command::Open { .. }
        | Command::LongPress(_)
        | Command::Install(_)
        | Command::Uninstall { .. }
        | Command::ClearData { .. }
        | Command::Record(_) => true,
    }
}

/// Executes a parsed [`Command`] with [`GlobalOptions`] and returns its [`CommandOutput`].
///
/// # Errors
///
/// Returns [`CliError`] on validation, driver, auth, or stale-ref failures.
#[allow(clippy::too_many_lines)]
pub fn dispatch_command(
    global: &GlobalOptions,
    command: &Command,
) -> Result<CommandOutput, CliError> {
    if read_only_enabled() && command_is_mutating(command) {
        return Err(CliError::bad_request(
            "read_only",
            "PHONE_CLI_READ_ONLY is set: mutating commands are refused",
        ));
    }
    if !matches!(command, Command::Help(_) | Command::Version) {
        backend::validate_effective_macos_target_conflicts(global)?;
    }

    if let Some(routed) = daemon::maybe_route_via_daemon(global, command)? {
        return Ok(routed);
    }

    let targets_macos = global.platform == Some(TargetPlatform::MacOs)
        || (global.platform.is_none()
            && backend::device_resolves_to_macos(global.device.as_deref()));
    let command_skips_usbmux = match command {
        Command::Lease(
            LeaseAction::Claim { device: None, .. }
            | LeaseAction::Release {
                device: None,
                force: true,
                ..
            },
        ) => global.device.is_some(),
        Command::Help(_)
        | Command::Version
        | Command::Devices(
            DevicesAction::PairRemote { usb: false, .. } | DevicesAction::UnpairRemote { .. },
        )
        | Command::Skill(_)
        | Command::Vision(_)
        | Command::Android(_)
        | Command::Watch(_)
        | Command::Lease(_)
        | Command::Daemon(
            DaemonAction::Start {
                foreground: false, ..
            }
            | DaemonAction::Stop
            | DaemonAction::Status,
        ) => true,
        _ => false,
    };
    let needs_local_usbmux = !global.cloud
        && !targets_macos
        && global.ios_host.is_none()
        && !matches!(backend::resolve_effective_ios_host(global), Ok(Some(_)))
        && !command_skips_usbmux;
    let _usbmux_scope =
        needs_local_usbmux.then(|| EmbeddedUsbmuxScope::maybe_activate(global.embedded_usbmuxd));

    match command {
        Command::Help(verb) => {
            let text = usage_for(verb.as_deref());
            Ok(CommandOutput::ok(
                text,
                json!({ "usage": text, "version": VERSION }),
            ))
        }
        Command::Version => Ok(CommandOutput::ok(
            format!("phone-cli {VERSION}"),
            json!({ "name": "phone-cli", "version": VERSION }),
        )),
        Command::Devices(action) => match action {
            DevicesAction::List => {
                if global.cloud {
                    cloud::run_cloud_devices(global)
                } else {
                    backend::run_local_devices(global)
                }
            }
            DevicesAction::Rename { target, alias } => {
                backend::run_devices_rename(global, target, alias.as_deref())
            }
            DevicesAction::Unname { target } => backend::run_devices_rename(global, target, None),
            DevicesAction::Wifi { target } => backend::run_devices_wifi(global, target.as_deref()),
            DevicesAction::PairRemote {
                host,
                pin,
                pin_env,
                udid,
                usb,
            } => backend::run_devices_pair_remote(
                global,
                host.as_deref(),
                pin.as_deref(),
                pin_env.as_deref(),
                udid.as_deref(),
                *usb,
            ),
            DevicesAction::UnpairRemote { target } => {
                backend::run_devices_unpair_remote(global, target)
            }
        },
        Command::Doctor(target) => doctor::run_doctor(global, *target),
        Command::Snapshot {
            interactive,
            read,
            screenshot,
            som,
            diff,
        } => {
            if global.cloud {
                if *diff {
                    Err(CliError::bad_request("unsupported", "snapshot --diff is local-only for now; --cloud is not supported"))
                } else {
                    cloud::run_cloud_snapshot(
                        global,
                        *interactive,
                        *read,
                        screenshot.as_ref(),
                        som.as_ref(),
                    )
                }
            } else {
                backend::run_local_snapshot(
                    global,
                    *interactive,
                    *read,
                    screenshot.as_ref(),
                    som.as_ref(),
                    *diff,
                )
            }
        }
        Command::Read {
            interactive,
            read,
            screenshot,
            som,
        } => {
            if global.cloud {
                cloud::run_cloud_read(
                    global,
                    *interactive,
                    *read,
                    screenshot.as_ref(),
                    som.as_ref(),
                )
            } else {
                backend::run_local_read(
                    global,
                    *interactive,
                    *read,
                    screenshot.as_ref(),
                    som.as_ref(),
                )
            }
        }
        Command::Tap(spec) => {
            if global.cloud {
                cloud::run_cloud_tap(global, spec)
            } else {
                backend::run_local_tap(global, spec)
            }
        }
        Command::LongTap(spec) => {
            if global.cloud {
                cloud::run_cloud_long_tap(global, spec)
            } else {
                backend::run_local_long_tap(global, spec)
            }
        }
        Command::Type(spec) => {
            if global.cloud {
                cloud::run_cloud_type(global, spec)
            } else {
                backend::run_local_type(global, spec)
            }
        }
        Command::Swipe(spec) => {
            if global.cloud {
                cloud::run_cloud_swipe(global, spec)
            } else {
                backend::run_local_swipe(global, spec)
            }
        }
        Command::SwipeCatch(spec) => {
            if global.cloud {
                cloud::run_cloud_swipe_catch(global, spec)
            } else {
                backend::run_local_swipe_catch(global, spec)
            }
        }
        Command::Scroll { direction, amount } => {
            if global.cloud {
                cloud::run_cloud_scroll(global, *direction, *amount)
            } else {
                backend::run_local_scroll(global, *direction, *amount)
            }
        }
        Command::Press { key } => {
            if global.cloud {
                cloud::run_cloud_press(global, key)
            } else {
                backend::run_local_press(global, key)
            }
        }
        Command::Open { target } => {
            if global.cloud {
                cloud::run_cloud_open(global, target)
            } else {
                backend::run_local_open(global, target)
            }
        }
        Command::Wait(spec) => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "wait is local-only for now; --cloud is not supported"))
            } else {
                backend::run_local_wait(global, spec)
            }
        }
        Command::Assert(spec) => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "assert is local-only for now; --cloud is not supported"))
            } else {
                backend::run_local_assert(global, spec)
            }
        }
        Command::LongPress(spec) => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "long-press is local-only for now; --cloud is not supported"))
            } else {
                backend::run_local_long_press(global, spec)
            }
        }
        Command::Install(spec) => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "install is local-only; --cloud is not supported"))
            } else {
                backend::run_local_install(global, spec)
            }
        }
        Command::Uninstall { package, keep_data } => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "uninstall is local-only; --cloud is not supported"))
            } else {
                backend::run_local_uninstall(global, package, *keep_data)
            }
        }
        Command::ClearData { package } => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "clear-data is local-only; --cloud is not supported"))
            } else {
                backend::run_local_clear_data(global, package)
            }
        }
        Command::Logcat(spec) => {
            if global.cloud {
                Err(CliError::bad_request("unsupported", "logcat is local-only; --cloud is not supported"))
            } else {
                backend::run_local_logcat(global, spec)
            }
        }
        Command::Screenshot { path, base64 } => {
            if global.cloud {
                cloud::run_cloud_screenshot(global, path.as_deref(), *base64)
            } else {
                backend::run_local_screenshot(global, path.as_deref(), *base64)
            }
        }
        Command::Cdp(action) => {
            if global.cloud {
                cloud::run_cloud_cdp(global, action)
            } else {
                cdp::run_local_cdp(global, action)
            }
        }
        Command::Map(action) => map::run_map(global, action),
        Command::Walk(spec) => walk::run_walk(global, spec),
        Command::Live(spec) => live::run_live(global, spec),
        Command::Record(spec) => record::run_record(global, spec),
        Command::Watch(spec) => watch::run_watch(global, spec),
        Command::Wda(action) => wda::run_wda(global, action),
        Command::Vision(action) => vision::run_vision_command(global, action),
        Command::Android(action) => match action {
            AndroidAction::Pair { host_port, code } => {
                backend::run_android_pair(global, host_port, code)
            }
        },
        Command::Skill(action) => skill::run_skill(action),
        Command::Lease(action) => lease::run_lease(global, action),
        Command::Daemon(action) => daemon::run_daemon_command(global, action),
        Command::NoThanks { direct } => no_thanks::run_no_thanks(global, *direct),
        Command::Mcp(action) => match action {
            McpAction::Stdio { .. } => Err(CliError::bad_request(
                "bad_request",
                "stdio mcp must be invoked from the CLI entry point",
            )),
            McpAction::Http {
                bind,
                bearer_token_env,
                screenshot_dir,
            } => mcp::run_mcp_http_with_screenshot_dir(
                global,
                bind,
                bearer_token_env.as_deref(),
                screenshot_dir.as_deref(),
            ),
            McpAction::Add {
                client,
                http_url,
                bearer_token_env,
            } => mcp::run_mcp_add(
                global,
                *client,
                http_url.as_deref(),
                bearer_token_env.as_deref(),
            ),
        },
    }
}
