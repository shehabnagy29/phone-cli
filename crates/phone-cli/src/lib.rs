//! Unified zero-LLM-key CLI and MCP server for controlling real iPhones and Android devices.
//!
//! `phone` / `phone-cli` routes 20 flat verbs (`devices`, `doctor`, `snapshot`, `read`, `tap`,
//! `type`, `swipe`, `scroll`, `press`, `open`, `screenshot`, `browser` / `cdp`, `map`, `walk`,
//! `live`, `record`, `watch`, `wda`, `skill`, `mcp`) across local Android (`adb`), built-in
//! zero-Xcode iOS 27+ ([`ios_native::InProcessIosNativeDriver`] or `WebDriverAgent` via `phone wda`
//! / `--wda-url`), local `vphone-cli` 3.x virtual Apple devices ([`vphone::VphoneBackend`]), and
//! optional Lusor Cloud Phones (`--cloud`).

pub mod backend;
pub mod browser_bridge;
pub mod cdp;
pub mod cli;
pub mod cloud;
pub mod device_aliases;
pub mod doctor;
pub mod ios_native;
pub mod live;
pub mod map;
pub mod mcp;
pub mod output;
pub mod record;
pub mod session;
pub mod skill;
pub mod vphone;
pub mod walk;
pub mod watch;
pub mod wda;

#[cfg(test)]
mod tests;

use serde_json::json;

use crate::cli::{
    parse_args, usage_for, CdpAction, Command, DevicesAction, GlobalOptions, MapAction,
    OutputFormat, SkillAction, WdaAction, VERSION,
};
use crate::output::{emit_error, emit_output, CliError, CommandOutput};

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

    if matches!(parsed.command, Command::Mcp) {
        return mcp::run_mcp_stdio(&parsed.global);
    }

    let json_mode = parsed.global.output_format() == OutputFormat::Json;
    match dispatch_command(&parsed.global, &parsed.command) {
        Ok(out) => emit_output(&out, json_mode),
        Err(err) => emit_error(&err, json_mode),
    }
}

fn has_json_hint(args: &[String]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg == "--json" || arg.eq_ignore_ascii_case("--format=json") {
            return true;
        }
        if arg == "--format"
            && args
                .get(i + 1)
                .is_some_and(|v| v.eq_ignore_ascii_case("json"))
        {
            return true;
        }
        i += 1;
    }
    false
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
        | Command::Mcp => false,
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
        Command::Tap(_)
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
        },
        Command::Doctor(target) => doctor::run_doctor(global, *target),
        Command::Snapshot {
            interactive,
            screenshot,
            diff,
        } => {
            if global.cloud {
                if *diff {
                    Err(CliError::bad_request("unsupported", "snapshot --diff is local-only for now; --cloud is not supported"))
                } else {
                    cloud::run_cloud_snapshot(global, *interactive, screenshot.as_ref())
                }
            } else {
                backend::run_local_snapshot(global, *interactive, screenshot.as_ref(), *diff)
            }
        }
        Command::Read {
            interactive,
            screenshot,
        } => {
            if global.cloud {
                cloud::run_cloud_read(global, *interactive, screenshot.as_ref())
            } else {
                backend::run_local_read(global, *interactive, screenshot.as_ref())
            }
        }
        Command::Tap(spec) => {
            if global.cloud {
                cloud::run_cloud_tap(global, spec)
            } else {
                backend::run_local_tap(global, spec)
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
        Command::Skill(action) => skill::run_skill(action),
        Command::Mcp => Err(CliError::bad_request(
            "bad_request",
            "mcp must be invoked from the CLI entry point",
        )),
    }
}
