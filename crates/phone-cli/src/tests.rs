//! Comprehensive unit tests for `phone-cli`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use lusor_drivers::interact::{
    Frame, InteractBackend, InteractElement, InteractEngine, Point, RawScreen, Selector,
    SnapshotScreen, Target,
};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_format::Platform;
use lusor_ios_native::WebTarget;
use serde_json::{json, Value};

use crate::backend::{
    adb_open_url_args, execute_engine_open, execute_engine_press, execute_engine_scroll,
    execute_engine_snapshot, execute_engine_snapshot_with_format, execute_engine_swipe,
    execute_engine_tap, execute_engine_type, is_url_target, map_interact_error, resolve_app_target,
    scroll_points_for_direction, single_quote_sh, snapshot_diff, swipe_points_for_direction,
    wait_satisfied,
};
use crate::browser_bridge::{
    decode_path_segment, encode_path_segment, is_allowed_ws_origin, is_valid_loopback_host,
    sha1_digest, websocket_accept_key, BrowserBridgeConfig, BrowserBridgeServer,
    WebInspectorTransport,
};
use crate::cdp::{cdp_ws_call, fetch_devtools_tabs, probe_devtools_ws_url};
use crate::cli::{
    parse_args, usage_for, BrowserProtocol, CdpAction, Command, DevicesAction, Direction,
    DoctorTarget, GlobalOptions, OutputFormat, SkillAction, SkillAgent, SkillScope,
    InstallSpec, LogcatSpec, LongPressSpec, SnapshotScreenshotSpec, SwipeSpec, TapSpec,
    TypeSpec, WaitSpec,
};
use crate::cloud::{
    build_cloud_browser_ws_url, build_cloud_interact_body, build_cloud_open_action,
    build_cloud_press_action, build_cloud_tap_action, build_cloud_type_actions,
    parse_cloud_snapshot_output, validate_cloud_api_url,
};
use crate::{command_is_mutating, dispatch_command};
use crate::ios_native::{
    extract_webinspector_eval_value, ios_devices_from_entries, ios_doctor_from_report,
    map_ios_press_action, parse_native_snapshot_json, parse_raw_screen_json,
    resolve_ios_app_target, run_with_reusable_attachment, select_web_target,
    web_target_to_tab_json, InProcessIosNativeDriver, IosPressAction, WebInspectorSendError,
};
use crate::mcp::{handle_jsonrpc_line, mcp_tool_definitions, parse_mcp_tool_call};
use crate::output::{
    decode_base64, encode_base64, format_snapshot_compact, format_snapshot_markdown,
    snapshot_to_json, CliError, CommandOutput, EXIT_BAD_REQUEST,
};
use crate::session::{
    default_session_key, load_session_optional, save_session, PersistedSession, SessionLockGuard,
};
use crate::skill::{
    load_skill_markdown_from, resolve_install_path, run_skill, write_skill_bundle,
    BUILTIN_SIBLING_DOCS, BUILTIN_SKILL_MD,
};

pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

fn s(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|v| (*v).to_string()).collect()
}

#[derive(Debug, Default)]
struct MockBackend {
    platform: Option<Platform>,
    reads: usize,
    taps: Vec<Point>,
    typed: Vec<(String, bool)>,
    swipes: Vec<(Point, Point, u32)>,
    keys: Vec<String>,
    opened: Vec<String>,
    screen_elements: Vec<InteractElement>,
    app_name: String,
}

impl MockBackend {
    fn sample_android() -> Self {
        Self {
            platform: Some(Platform::Android),
            app_name: "com.android.settings".to_string(),
            screen_elements: vec![
                InteractElement {
                    r#ref: None,
                    frame: [0, 0, 1080, 120],
                    text: Some("Settings".to_string()),
                    desc: None,
                    id: Some("com.android.settings:id/title".to_string()),
                    class: "android.widget.TextView".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                },
                InteractElement {
                    r#ref: None,
                    frame: [40, 200, 1000, 120],
                    text: Some("Network & internet".to_string()),
                    desc: None,
                    id: Some("com.android.settings:id/network".to_string()),
                    class: "android.widget.Button".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                },
                InteractElement {
                    r#ref: None,
                    frame: [40, 360, 1000, 120],
                    text: Some("Search settings".to_string()),
                    desc: Some("Search".to_string()),
                    id: Some("com.android.settings:id/search_box".to_string()),
                    class: "android.widget.EditText".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                },
            ],
            ..Self::default()
        }
    }
}

impl InteractBackend for MockBackend {
    fn platform(&self) -> Platform {
        self.platform.unwrap_or(Platform::Android)
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        self.reads += 1;
        Ok(RawScreen {
            size: Some(ScreenSize::new(1080, 2400)),
            app: Some(self.app_name.clone()),
            elements: self.screen_elements.clone(),
            formatted: None,
        })
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.taps.push(point);
        Ok(())
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.typed.push((text.to_string(), clear));
        Ok(())
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Ok(())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.swipes.push((start, end, duration_ms));
        Ok(())
    }

    fn key(&mut self, key: Option<&str>, _key_code: Option<u32>) -> Result<(), String> {
        self.keys.push(key.unwrap_or("").to_string());
        Ok(())
    }

    fn back(&mut self) -> Result<(), String> {
        self.keys.push("back".to_string());
        Ok(())
    }

    fn home(&mut self) -> Result<(), String> {
        self.keys.push("home".to_string());
        Ok(())
    }

    fn recent(&mut self) -> Result<(), String> {
        self.keys.push("recent".to_string());
        Ok(())
    }

    fn open_app(&mut self, app: &str, _activity: Option<&str>) -> Result<(), String> {
        self.opened.push(app.to_string());
        Ok(())
    }
}

#[test]
fn parses_global_flags_anywhere_in_argv() {
    let parsed = parse_args(&s(&[
        "--json",
        "tap",
        "e2",
        "--seq",
        "3",
        "-d",
        "emulator-5554",
        "--platform=android",
        "--cloud",
        "--id",
        "my-sess",
    ]))
    .expect("parse");

    assert!(parsed.global.json);
    assert!(parsed.global.cloud);
    assert_eq!(parsed.global.device.as_deref(), Some("emulator-5554"));
    assert_eq!(parsed.global.platform, Some(Platform::Android));
    assert_eq!(parsed.global.session.as_deref(), Some("my-sess"));
    assert_eq!(
        parsed.command,
        Command::Tap(TapSpec {
            target: Target::Ref {
                r#ref: "e2".to_string(),
                seq: Some(3),
            }
        })
    );
}

#[test]
fn parses_snapshot_diff_flag() {
    assert_eq!(
        parse_args(&s(&["snapshot", "--diff"])).expect("diff").command,
        Command::Snapshot { interactive: false, screenshot: None, diff: true }
    );
    assert!(parse_args(&s(&["read", "--diff"])).is_err());
}

#[test]
fn snapshot_diff_reports_added_and_removed() {
    let el = |r: &str, text: &str| InteractElement {
        r#ref: Some(r.to_string()),
        frame: [0, 0, 100, 50],
        text: Some(text.to_string()),
        desc: None,
        id: None,
        class: "android.widget.TextView".to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    };
    let prev = SnapshotScreen { seq: 1, size: None, app: None, elements: vec![el("e0", "All"), el("e1", "Favorites")], formatted: None };
    let cur = SnapshotScreen { seq: 2, size: None, app: None, elements: vec![el("e0", "All"), el("e1", "Music")], formatted: None };
    let (added, removed) = snapshot_diff(Some(&prev), &cur);
    assert_eq!(added, vec!["[e1] Music".to_string()]);
    assert_eq!(removed, vec!["[e1] Favorites".to_string()]);
    let (added, removed) = snapshot_diff(None, &cur);
    assert_eq!(added.len(), 2);
    assert!(removed.is_empty());
    let (added, removed) = snapshot_diff(Some(&cur), &cur);
    assert!(added.is_empty() && removed.is_empty());
}

#[test]
fn parses_long_press_and_app_management_verbs() {
    assert_eq!(
        parse_args(&s(&["long-press", "--text", "Favorites", "--ms", "900"])).expect("lp").command,
        Command::LongPress(LongPressSpec { target: Target::Selector(Selector::text("Favorites")), duration_ms: 900 })
    );
    assert_eq!(
        parse_args(&s(&["long-press", "100", "200"])).expect("lp xy").command,
        Command::LongPress(LongPressSpec { target: Target::Coords(Point { x: 100, y: 200 }), duration_ms: 600 })
    );
    assert!(parse_args(&s(&["long-press", "100", "200", "--ms", "0"])).is_err());
    assert_eq!(
        parse_args(&s(&["install", "app.apk"])).expect("install").command,
        Command::Install(InstallSpec { path: "app.apk".to_string(), replace: true })
    );
    assert_eq!(
        parse_args(&s(&["install", "app.apk", "--no-replace"])).expect("install nr").command,
        Command::Install(InstallSpec { path: "app.apk".to_string(), replace: false })
    );
    assert_eq!(
        parse_args(&s(&["uninstall", "com.example.app", "--keep-data"])).expect("uninstall").command,
        Command::Uninstall { package: "com.example.app".to_string(), keep_data: true }
    );
    assert_eq!(
        parse_args(&s(&["clear-data", "com.example.app"])).expect("clear").command,
        Command::ClearData { package: "com.example.app".to_string() }
    );
    assert_eq!(
        parse_args(&s(&["logcat", "--tail", "50", "--grep", "egypt"])).expect("logcat").command,
        Command::Logcat(LogcatSpec { tail: 50, grep: Some("egypt".to_string()) })
    );
    assert!(parse_args(&s(&["install"])).is_err());
    assert!(parse_args(&s(&["logcat", "--tail", "0"])).is_err());
}

#[test]
fn read_only_guard_classifies_mutating_commands() {
    let cmd = |args: &[&str]| parse_args(&s(args)).expect("parse").command;
    for args in [
        vec!["snapshot"], vec!["read"], vec!["devices"], vec!["doctor"],
        vec!["wait", "--text", "A"], vec!["assert-text", "A"], vec!["logcat"],
        vec!["screenshot"], vec!["skill", "show"], vec!["walk", "--dry-run"],
        vec!["live", "--read-only"],
    ] {
        assert!(!command_is_mutating(&cmd(&args)), "{args:?} should be read-only");
    }
    for args in [
        vec!["tap", "1", "2"], vec!["type", "hi"], vec!["swipe", "up"],
        vec!["press", "home"], vec!["open", "com.example.app"],
        vec!["long-press", "1", "2"], vec!["install", "a.apk"],
        vec!["uninstall", "com.example.app"], vec!["clear-data", "com.example.app"],
        vec!["walk"], vec!["live"], vec!["skill", "install"],
        vec!["devices", "rename", "x", "y"],
    ] {
        assert!(command_is_mutating(&cmd(&args)), "{args:?} should be mutating");
    }
}

#[test]
fn parses_wait_and_assert_verbs() {
    assert_eq!(
        parse_args(&s(&["wait", "--text", "المفضلة", "--timeout", "10"])).expect("wait").command,
        Command::Wait(WaitSpec { selector: Selector::text("المفضلة"), timeout_secs: 10, gone: false, contains: false })
    );
    assert_eq!(
        parse_args(&s(&["wait", "--desc", "Loading", "--gone", "--contains"])).expect("wait gone").command,
        Command::Wait(WaitSpec { selector: Selector::desc("Loading").with_exact(false), timeout_secs: 30, gone: true, contains: true })
    );
    assert_eq!(
        parse_args(&s(&["assert", "--res", "title"])).expect("assert").command,
        Command::Assert(WaitSpec { selector: Selector::res("title"), timeout_secs: 30, gone: false, contains: false })
    );
    assert_eq!(
        parse_args(&s(&["assert-text", "Egypt Radio"])).expect("assert-text").command,
        Command::Assert(WaitSpec { selector: Selector::text("Egypt Radio"), timeout_secs: 30, gone: false, contains: false })
    );
    assert!(parse_args(&s(&["wait"])).is_err());
    assert!(parse_args(&s(&["wait", "--text", "A", "--desc", "B"])).is_err());
    assert!(parse_args(&s(&["wait", "--text", "A", "--timeout", "0"])).is_err());
    assert!(parse_args(&s(&["assert", "--text", "A", "--timeout", "5"])).is_err());
    assert!(parse_args(&s(&["assert-text"])).is_err());
}

#[test]
fn wait_satisfied_predicate() {
    assert!(wait_satisfied(1, false));
    assert!(!wait_satisfied(0, false));
    assert!(wait_satisfied(0, true));
    assert!(!wait_satisfied(2, true));
}

#[test]
#[allow(clippy::too_many_lines)]
fn parses_all_thirteen_verbs_and_aliases() {
    assert_eq!(
        parse_args(&s(&["devices"])).expect("devices").command,
        Command::Devices(DevicesAction::List)
    );
    assert_eq!(
        parse_args(&s(&["doctor", "cloud"]))
            .expect("doctor")
            .command,
        Command::Doctor(DoctorTarget::Cloud)
    );
    assert_eq!(
        parse_args(&s(&["tree", "-i"])).expect("tree").command,
        Command::Snapshot {
            interactive: true,
            screenshot: None,
            diff: false,
        }
    );
    assert_eq!(
        parse_args(&s(&["tap", "120", "340"]))
            .expect("tap xy")
            .command,
        Command::Tap(TapSpec {
            target: Target::Coords(Point { x: 120, y: 340 })
        })
    );
    assert_eq!(
        parse_args(&s(&["tap", "--text", "Allow", "--index", "1"]))
            .expect("tap text")
            .command,
        Command::Tap(TapSpec {
            target: Target::Selector(Selector::text("Allow").with_index(1))
        })
    );
    assert_eq!(
        parse_args(&s(&[
            "type",
            "hello world",
            "--ref",
            "e1",
            "--seq",
            "2",
            "--clear",
            "--submit"
        ]))
        .expect("type")
        .command,
        Command::Type(TypeSpec {
            text: "hello world".to_string(),
            target: Some(Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(2),
            }),
            clear: true,
            submit: true,
        })
    );
    assert_eq!(
        parse_args(&s(&["swipe", "up", "--ms", "450"]))
            .expect("swipe dir")
            .command,
        Command::Swipe(SwipeSpec::Directed {
            direction: Direction::Up,
            duration_ms: 450,
        })
    );
    assert_eq!(
        parse_args(&s(&["swipe", "10", "20", "30", "40"]))
            .expect("swipe coords")
            .command,
        Command::Swipe(SwipeSpec::Coords {
            start: Point { x: 10, y: 20 },
            end: Point { x: 30, y: 40 },
            duration_ms: 300,
        })
    );
    assert_eq!(
        parse_args(&s(&["scroll", "down", "--amount", "0.75"]))
            .expect("scroll")
            .command,
        Command::Scroll {
            direction: Direction::Down,
            amount: 0.75,
        }
    );
    assert_eq!(
        parse_args(&s(&["press", "volume-up"]))
            .expect("press")
            .command,
        Command::Press {
            key: "volume-up".to_string()
        }
    );
    assert_eq!(
        parse_args(&s(&["open", "https://example.com"]))
            .expect("open")
            .command,
        Command::Open {
            target: "https://example.com".to_string()
        }
    );
    assert_eq!(
        parse_args(&s(&["screenshot", "out.png", "--base64"]))
            .expect("screenshot")
            .command,
        Command::Screenshot {
            path: Some("out.png".to_string()),
            base64: true,
        }
    );
    assert_eq!(
        parse_args(&s(&["cdp", "eval", "document.title", "--port", "9222"]))
            .expect("cdp")
            .command,
        Command::Cdp(CdpAction::Eval {
            expression: "document.title".to_string(),
            port: Some(9222),
            tab: None,
        })
    );
    assert_eq!(
        parse_args(&s(&[
            "skill", "install", "--agent", "claude", "--scope", "project"
        ]))
        .expect("skill")
        .command,
        Command::Skill(SkillAction::Install {
            agent: Some(SkillAgent::Claude),
            scope: SkillScope::Project,
            target: None,
        })
    );
    assert_eq!(parse_args(&s(&["mcp"])).expect("mcp").command, Command::Mcp);
}

#[test]
fn rejects_invalid_cli_arguments() {
    assert!(parse_args(&s(&["scrape", "app://settings"])).is_err());
    assert!(parse_args(&s(&["tap", "--text", "A", "--desc", "B"])).is_err());
    assert!(parse_args(&s(&["tap", "not-a-ref"])).is_err());
    assert!(parse_args(&s(&["scroll", "down", "--amount", "0"])).is_err());
    assert!(parse_args(&s(&["scroll", "down", "--amount", "1.5"])).is_err());
    assert!(parse_args(&s(&["press", "unknown-key"])).is_err());
    assert!(parse_args(&s(&["cdp", "unknown"])).is_err());
}

#[test]
fn formats_compact_and_json_snapshots_preserving_refs_under_interactive_filter() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let screen = engine.state().expect("state");

    let compact_all = format_snapshot_compact(&screen, false);
    assert!(compact_all.contains("seq=1 app=com.android.settings screen=1080x2400"));
    assert!(compact_all.contains("[e0] text \"Settings\""));
    assert!(compact_all.contains("[e1] button \"Network & internet\""));
    assert!(compact_all.contains("[e2] input \"Search settings\""));

    let compact_interactive = format_snapshot_compact(&screen, true);
    assert!(!compact_interactive.contains("[e0]"));
    assert!(compact_interactive.contains("[e1] button \"Network & internet\""));
    assert!(compact_interactive.contains("[e2] input \"Search settings\""));

    let json_interactive = snapshot_to_json(&screen, true);
    let elems = json_interactive["elements"].as_array().expect("elements");
    assert_eq!(elems.len(), 2);
    assert_eq!(elems[0]["ref"], "e1");
    assert_eq!(elems[1]["ref"], "e2");
}

#[test]
fn generational_ref_tap_and_stale_ref_recovery_flow() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());

    // 1. Snapshot stamps seq=1, e0..e2
    let snap = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(snap.json["seq"], 1);
    assert_eq!(engine.backend().reads, 1);

    // 2. Tap e1 at box center with zero extra screen reads
    let tap_out = execute_engine_tap(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(1),
            },
        },
    )
    .expect("tap e1");
    assert_eq!(tap_out.text, "ok: tapped e1");
    assert_eq!(engine.backend().reads, 1);
    assert_eq!(engine.backend().taps, vec![Point { x: 540, y: 260 }]);

    // 3. After tap, snapshot is invalidated: tapping e1 again returns stale_ref + fresh seq=2 screen
    let err = execute_engine_tap(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(1),
            },
        },
    )
    .expect_err("expected stale_ref");
    assert_eq!(err.code, "stale_ref");
    let fresh = err.screen.as_ref().expect("fresh screen carried");
    assert_eq!(fresh.seq, 2);
    let err_json = err.to_json_value();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["code"], "stale_ref");
    assert_eq!(err_json["screen"]["seq"], 2);

    // 4. Type into e2 with --clear --submit using the refreshed seq=2
    let type_out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "wifi".to_string(),
            target: Some(Target::Ref {
                r#ref: "e2".to_string(),
                seq: Some(2),
            }),
            clear: true,
            submit: true,
        },
    )
    .expect("type e2");
    assert_eq!(type_out.text, "ok: typed into e2");
    assert_eq!(engine.backend().typed, vec![("wifi".to_string(), true)]);
    assert_eq!(engine.backend().keys, vec!["Enter".to_string()]);
}

#[test]
fn engine_swipe_scroll_press_and_open_dispatch_correctly() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let _ = execute_engine_snapshot(&mut engine, false).expect("snap");

    execute_engine_swipe(
        &mut engine,
        &SwipeSpec::Directed {
            direction: Direction::Up,
            duration_ms: 250,
        },
    )
    .expect("swipe");
    execute_engine_scroll(&mut engine, Direction::Down, 0.5).expect("scroll");
    execute_engine_press(&mut engine, "home").expect("home");
    execute_engine_press(&mut engine, "back").expect("back");
    execute_engine_open(&mut engine, "settings").expect("open");

    assert_eq!(engine.backend().swipes.len(), 2);
    assert_eq!(engine.backend().swipes[0].2, 250);
    assert_eq!(engine.backend().keys, vec!["home", "back"]);
    assert_eq!(engine.backend().opened, vec!["com.android.settings"]);
}

#[test]
fn swipe_and_scroll_geometry_math_is_consistent() {
    let screen = ScreenSize::new(1000, 2000);

    let (su, eu) = swipe_points_for_direction(Direction::Up, screen, 0.6);
    assert_eq!(su.x, 500);
    assert_eq!(eu.x, 500);
    assert!(su.y > eu.y);

    // Scrolling down moves finger upward (start.y > end.y)
    let (down_start, down_end) = scroll_points_for_direction(Direction::Down, screen, 0.5);
    assert_eq!(down_start.x, 500);
    assert_eq!(down_end.x, 500);
    assert_eq!(down_start.y, 1500);
    assert_eq!(down_end.y, 500);

    // Scrolling right moves finger leftward (start.x > end.x)
    let (right_start, right_end) = scroll_points_for_direction(Direction::Right, screen, 0.5);
    assert_eq!(right_start.y, 1000);
    assert_eq!(right_end.y, 1000);
    assert!(right_start.x > right_end.x);
}

#[test]
fn session_persistence_and_locking_work_atomically() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let key = default_session_key(false, Platform::Android, "192.168.1.10:5555");
    assert_eq!(key, "android-192_168_1_10_5555");

    let lock = SessionLockGuard::acquire(tmp.path(), &key).expect("lock");
    let busy = SessionLockGuard::acquire(tmp.path(), &key).expect_err("contention");
    assert_eq!(busy.code, "busy");

    let session = PersistedSession {
        key: key.clone(),
        platform: Platform::Android,
        device: "192.168.1.10:5555".to_string(),
        cloud: false,
        cloud_task_id: None,
        seq: 4,
        snapshot: None,
        screen_size: Some(ScreenSize::new(1080, 2400)),
    };
    save_session(tmp.path(), &session).expect("save");
    let loaded = load_session_optional(tmp.path(), &key)
        .expect("load")
        .expect("present");
    assert_eq!(loaded, session);
    drop(lock);

    // Re-acquiring succeeds after drop
    let _lock2 = SessionLockGuard::acquire(tmp.path(), &key).expect("relock");
}

#[test]
fn mcp_jsonrpc_handles_initialize_list_ping_notifications_and_tool_calls() {
    let defaults = GlobalOptions::default();
    let mock_exec = |_g: &GlobalOptions,
                     cmd: &Command|
     -> Result<CommandOutput, crate::output::CliError> {
        match cmd {
            Command::Devices(DevicesAction::List) => Ok(CommandOutput::ok(
                "no devices found",
                json!({ "devices": [] }),
            )),
            Command::Tap(spec) => Ok(CommandOutput::ok(
                format!("ok: tapped {:?}", spec.target),
                json!({ "action": "tap" }),
            )),
            Command::Scroll { direction, amount } => Ok(CommandOutput::ok(
                format!("ok: scrolled {}", direction.as_str()),
                json!({ "action": "scroll", "direction": direction.as_str(), "amount": amount }),
            )),
            _ => Ok(CommandOutput::ok("ok", json!({}))),
        }
    };

    // initialize
    let init = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("init reply");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "phone-cli");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

    // notifications/initialized produces no response
    assert!(handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        &defaults,
        &mock_exec,
    )
    .is_none());

    // ping
    let ping = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        &defaults,
        &mock_exec,
    )
    .expect("ping reply");
    assert_eq!(ping["result"], json!({}));

    let list = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        &defaults,
        &mock_exec,
    )
    .expect("tools/list reply");
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 15);
    assert_eq!(mcp_tool_definitions().len(), 15);
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    for expected in [
        "phone_devices",
        "phone_doctor",
        "phone_snapshot",
        "phone_read",
        "phone_tap",
        "phone_type",
        "phone_swipe",
        "phone_scroll",
        "phone_press",
        "phone_open",
        "phone_screenshot",
        "phone_browser",
        "phone_map_show",
        "phone_map_route",
        "phone_map_validate",
    ] {
        assert!(names.contains(&expected), "missing MCP tool {expected}");
    }

    // tools/call dispatch
    let call = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"down","amount":0.5}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("tools/call reply");
    assert_eq!(call["result"]["content"][0]["text"], "ok: scrolled down");
    assert_eq!(call["result"]["structuredContent"]["ok"], true);
    assert_eq!(call["result"]["structuredContent"]["direction"], "down");

    // unknown method -> -32601
    let unknown = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":5,"method":"nope/method"}"#,
        &defaults,
        &mock_exec,
    )
    .expect("unknown reply");
    assert_eq!(unknown["error"]["code"], -32601);

    // parse error -> -32700
    let bad_json = handle_jsonrpc_line("{not valid json", &defaults, &mock_exec).expect("err");
    assert_eq!(bad_json["error"]["code"], -32700);
}

#[test]
fn skill_show_and_install_to_temp_dir() {
    let show = run_skill(&SkillAction::Show).expect("show");
    assert!(show.text.contains("phone snapshot"));
    assert!(!show.text.to_ascii_lowercase().contains("usb only"));
    assert!(!BUILTIN_SKILL_MD.contains('—'));
    assert!(BUILTIN_SKILL_MD.contains("phone mcp"));

    let tmp = tempfile::tempdir().expect("tempdir");
    let target = tmp.path().to_string_lossy().into_owned();
    let installed = run_skill(&SkillAction::Install {
        agent: None,
        scope: SkillScope::User,
        target: Some(target),
    })
    .expect("install");

    let expected_path = tmp.path().join("phone").join("SKILL.md");
    assert!(expected_path.is_file());
    let written = std::fs::read_to_string(&expected_path).expect("read");
    assert!(written.contains("phone-cli"));
    assert_eq!(installed.json["path"], expected_path.display().to_string());

    // Verify sibling companion docs copy alongside SKILL.md when present
    let src_dir = tempfile::tempdir().expect("src_dir");
    std::fs::write(src_dir.path().join("onboarding.md"), "# Onboarding\n").expect("write");
    std::fs::write(src_dir.path().join("install.md"), "# Install\n").expect("write");
    std::fs::write(src_dir.path().join("setup-prompt.md"), "# Prompt\n").expect("write");
    let dst_dir = tempfile::tempdir().expect("dst_dir");
    let dst_skill = dst_dir.path().join("phone").join("SKILL.md");
    let files =
        write_skill_bundle(&dst_skill, "# Skill\n", Some(src_dir.path())).expect("write bundle");
    assert_eq!(files.len(), 4);
    assert!(dst_dir.path().join("phone").join("onboarding.md").is_file());
    assert!(dst_dir.path().join("phone").join("install.md").is_file());
    assert!(dst_dir
        .path()
        .join("phone")
        .join("setup-prompt.md")
        .is_file());

    // Check agent path resolution
    let p_pi_proj =
        resolve_install_path(Some(SkillAgent::Pi), SkillScope::Project, None).expect("pi");
    assert!(p_pi_proj.ends_with(".pi/skills/phone/SKILL.md"));
    let p_claude_proj =
        resolve_install_path(Some(SkillAgent::Claude), SkillScope::Project, None).expect("claude");
    assert!(p_claude_proj.ends_with(".claude/skills/phone/SKILL.md"));
}

#[test]
fn cloud_request_payload_serialization_and_output_parsing() {
    let tap_ref = build_cloud_tap_action(&TapSpec {
        target: Target::Ref {
            r#ref: "e3".to_string(),
            seq: Some(2),
        },
    });
    assert_eq!(tap_ref, json!({ "type": "tap", "ref": "e3", "seq": 2 }));

    let tap_text = build_cloud_tap_action(&TapSpec {
        target: Target::Selector(Selector::text("Sign in").with_index(0)),
    });
    assert_eq!(
        tap_text,
        json!({ "type": "tap", "text": "Sign in", "index": 0 })
    );

    let type_fill = build_cloud_type_actions(&TypeSpec {
        text: "hello".to_string(),
        target: Some(Target::Ref {
            r#ref: "e1".to_string(),
            seq: Some(4),
        }),
        clear: true,
        submit: true,
    });
    assert_eq!(
        type_fill,
        json!([
            { "type": "fill", "ref": "e1", "seq": 4, "text": "hello", "clear": true },
            { "type": "key", "key": "Enter" }
        ])
    );

    assert_eq!(
        build_cloud_press_action("home").expect("home"),
        json!({ "type": "home" })
    );
    assert_eq!(
        build_cloud_press_action("enter").expect("enter"),
        json!({ "type": "key", "key": "Enter" })
    );
    assert_eq!(
        build_cloud_open_action("https://lusor.ai"),
        json!({ "type": "openUrl", "url": "https://lusor.ai" })
    );
    assert_eq!(
        build_cloud_open_action("com.android.settings"),
        json!({ "type": "openApp", "app": "com.android.settings" })
    );
    assert!(is_url_target("https://example.com"));
    assert!(!is_url_target("com.apple.Preferences"));

    let initial = build_cloud_interact_body(Some("dev-1"), false, json!({ "type": "state" }));
    assert_eq!(
        initial,
        json!({ "device": "dev-1", "direct": { "type": "state" } })
    );
    let cont = build_cloud_interact_body(Some("dev-1"), true, json!({ "type": "home" }));
    assert_eq!(cont, json!({ "direct": { "type": "home" } }));

    // URL security validation
    assert!(validate_cloud_api_url("https://api.lusor.ai").is_ok());
    assert!(validate_cloud_api_url("http://127.0.0.1:8787").is_ok());
    assert!(validate_cloud_api_url("http://api.example.com").is_err());

    // Cloud snapshot output parsing (including nested stale_ref screen)
    let raw = r#"{"code":"stale_ref","screen":{"seq":5,"app":"com.example","size":{"width":390,"height":844},"elements":[{"ref":"e0","frame":[10,20,100,40],"text":"OK","class":"Button"}]}}"#;
    let parsed = parse_cloud_snapshot_output(raw).expect("screen");
    assert_eq!(parsed.seq, 5);
    assert_eq!(parsed.elements.len(), 1);
    assert_eq!(parsed.elements[0].r#ref.as_deref(), Some("e0"));
}

#[test]
fn base64_and_ios_raw_screen_json_parsing() {
    let data = b"\x89PNG\r\n\x1a\nhello-phone-cli";
    let encoded = encode_base64(data);
    let decoded = decode_base64(&encoded).expect("decode");
    assert_eq!(decoded, data);
    assert!(decode_base64("abc").is_err());

    let val = json!({
        "app": "com.apple.Preferences",
        "screen": { "width": 390, "height": 844 },
        "elements": [
            { "frame": [16, 100, 358, 44], "text": "Wi-Fi", "class": "XCUIElementTypeCell" }
        ]
    });
    let raw = parse_raw_screen_json(&val).expect("parse raw");
    assert_eq!(raw.app.as_deref(), Some("com.apple.Preferences"));
    assert_eq!(raw.size, Some(ScreenSize::new(390, 844)));
    assert_eq!(raw.elements.len(), 1);
}

#[test]
fn cdp_http_and_websocket_eval_against_local_mock() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 1. Mock /json/version + /json/list HTTP server
    let http_listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    let http_port = http_listener.local_addr().expect("addr").port();
    let http_server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = http_listener.accept().expect("accept");
            let mut req_buf = [0u8; 512];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req.contains("/json/list") {
                r#"[{"id":"t1","title":"Example","url":"https://example.com","type":"page","webSocketDebuggerUrl":"ws://localhost:9222/devtools/page/t1"}]"#
            } else {
                r#"{"Browser":"Chrome/131","webSocketDebuggerUrl":"ws://localhost:9222/devtools/browser/abc"}"#
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let ws_url = probe_devtools_ws_url(http_port).expect("ws url");
    assert_eq!(
        ws_url,
        format!("ws://127.0.0.1:{http_port}/devtools/browser/abc")
    );
    let tabs = fetch_devtools_tabs(http_port).expect("tabs");
    assert_eq!(tabs.len(), 1);
    assert_eq!(
        tabs[0].web_socket_debugger_url.as_deref(),
        Some(format!("ws://127.0.0.1:{http_port}/devtools/page/t1").as_str())
    );
    http_server.join().expect("http join");

    // 2. Mock RFC 6455 WebSocket server for cdp_ws_call
    let ws_listener = TcpListener::bind("127.0.0.1:0").expect("bind ws");
    let ws_port = ws_listener.local_addr().expect("addr").port();
    let ws_server = thread::spawn(move || {
        let (mut stream, _) = ws_listener.accept().expect("accept ws");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read header");
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy\r\n\r\n",
            )
            .expect("upgrade");

        // Read masked client frame
        let mut hdr = [0u8; 2];
        reader.read_exact(&mut hdr).expect("hdr");
        let len = usize::from(hdr[1] & 0x7f);
        let mut mask = [0u8; 4];
        reader.read_exact(&mut mask).expect("mask");
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).expect("payload");

        // Send unmasked server text frame
        let resp = br#"{"id":1,"result":{"result":{"type":"number","value":42}}}"#;
        let mut out = vec![0x81, u8::try_from(resp.len()).expect("len")];
        out.extend_from_slice(resp);
        stream.write_all(&out).expect("send frame");
    });

    let eval_res = cdp_ws_call(
        &format!("ws://127.0.0.1:{ws_port}/devtools/page/t1"),
        "Runtime.evaluate",
        &json!({ "expression": "21 * 2" }),
    )
    .expect("cdp eval");
    assert_eq!(eval_res["result"]["value"], 42);
    ws_server.join().expect("ws join");
}

#[test]
fn interactive_filter_ignores_false_android_checked_selected_flags() {
    let layout = InteractElement {
        r#ref: Some("e0".to_string()),
        frame: [0, 0, 1080, 2400],
        text: None,
        desc: None,
        id: Some("android:id/content".to_string()),
        class: "android.widget.FrameLayout".to_string(),
        value: None,
        range: None,
        checked: Some(false),
        selected: Some(false),
        disabled: Some(false),
        focused: None,
    };
    let button = InteractElement {
        r#ref: Some("e1".to_string()),
        frame: [10, 10, 100, 44],
        text: Some("Save".to_string()),
        desc: None,
        id: None,
        class: "android.widget.Button".to_string(),
        value: None,
        range: None,
        checked: Some(false),
        selected: Some(false),
        disabled: Some(false),
        focused: None,
    };
    let selected_text = InteractElement {
        r#ref: Some("e2".to_string()),
        frame: [10, 60, 100, 44],
        text: Some("Tab".to_string()),
        desc: None,
        id: None,
        class: "android.widget.TextView".to_string(),
        value: None,
        range: None,
        checked: Some(false),
        selected: Some(true),
        disabled: Some(false),
        focused: None,
    };
    assert!(!crate::output::is_element_interactive(&layout));
    assert!(crate::output::is_element_interactive(&button));
    assert!(crate::output::is_element_interactive(&selected_text));
}

#[test]
fn webinspector_navigate_expression_json_escapes_url() {
    let expr = crate::ios_native::build_webinspector_navigate_expression(
        "https://example.com/?q=\"a\\b\"&x=1",
    )
    .expect("expr");
    assert_eq!(
        expr,
        r#"window.location.href = "https://example.com/?q=\"a\\b\"&x=1"; "https://example.com/?q=\"a\\b\"&x=1""#
    );
}

#[test]
fn ios_native_session_scope_reuses_driver_and_cleans_up_on_drop() {
    use crate::ios_native::{IosNativeSessionScope, NativeIosDriver};
    use std::rc::Rc;

    {
        let _scope = IosNativeSessionScope::enter();
        let first = NativeIosDriver::discover().expect("first");
        let second = NativeIosDriver::discover().expect("second");
        match (first, second) {
            (NativeIosDriver::SharedInProcess(a), NativeIosDriver::SharedInProcess(b)) => {
                assert!(Rc::ptr_eq(&a, &b));
            }
            other => panic!("expected SharedInProcess pair inside scope, got {other:?}"),
        }
    }

    let after = NativeIosDriver::discover().expect("after drop");
    assert!(matches!(after, NativeIosDriver::InProcess(_)));
}

#[test]
fn ios_app_alias_and_target_resolution_covers_system_apps_bundles_and_urls() {
    let cases = [
        ("settings", "com.apple.Preferences"),
        ("Settings", "com.apple.Preferences"),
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
        ("com.example.custom", "com.example.custom"),
        ("https://lusor.ai/docs", "https://lusor.ai/docs"),
        ("http://127.0.0.1:8080/test", "http://127.0.0.1:8080/test"),
    ];
    for (input, expected) in cases {
        assert_eq!(resolve_ios_app_target(input), expected, "input={input}");
        assert_eq!(
            resolve_app_target(input, Platform::Ios),
            expected,
            "platform=ios input={input}"
        );
    }
}

#[test]
fn ios_press_key_and_button_mapping_covers_hardware_keyboard_and_errors() {
    use lusor_ios_native::Button;

    assert_eq!(
        map_ios_press_action("home").expect("home"),
        IosPressAction::Button(Button::Home)
    );
    assert_eq!(
        map_ios_press_action("volume-up").expect("vol-up"),
        IosPressAction::Button(Button::VolumeUp)
    );
    assert_eq!(
        map_ios_press_action("volume-down").expect("vol-down"),
        IosPressAction::Button(Button::VolumeDown)
    );
    assert_eq!(
        map_ios_press_action("power").expect("power"),
        IosPressAction::Button(Button::Lock)
    );
    assert_eq!(
        map_ios_press_action("lock").expect("lock"),
        IosPressAction::Button(Button::Lock)
    );

    assert_eq!(
        map_ios_press_action("Enter").expect("enter"),
        IosPressAction::Key("enter")
    );
    assert_eq!(
        map_ios_press_action("return").expect("return"),
        IosPressAction::Key("enter")
    );
    assert_eq!(
        map_ios_press_action("backspace").expect("backspace"),
        IosPressAction::Key("backspace")
    );
    assert_eq!(
        map_ios_press_action("tab").expect("tab"),
        IosPressAction::Key("tab")
    );
    assert_eq!(
        map_ios_press_action("escape").expect("escape"),
        IosPressAction::Key("escape")
    );
    assert_eq!(
        map_ios_press_action("arrow-up").expect("up"),
        IosPressAction::Key("up")
    );
    assert_eq!(
        map_ios_press_action("down").expect("down"),
        IosPressAction::Key("down")
    );
    assert_eq!(
        map_ios_press_action("left").expect("left"),
        IosPressAction::Key("left")
    );
    assert_eq!(
        map_ios_press_action("arrow-right").expect("right"),
        IosPressAction::Key("right")
    );

    assert!(map_ios_press_action("back").is_err());
    assert!(map_ios_press_action("recent").is_err());
    assert!(map_ios_press_action("bogus").is_err());

    assert_eq!(
        parse_args(&s(&["press", "arrow-up"]))
            .expect("press arrow-up")
            .command,
        Command::Press {
            key: "up".to_string()
        }
    );
}

#[test]
fn ios_native_device_and_doctor_conversions() {
    use lusor_ios_native::{DeviceConnection, DeviceEntry, DoctorDevice, DoctorReport};

    let entries = vec![
        DeviceEntry {
            udid: "00008110-001a2b3c".to_string(),
            device_id: 1,
            connection: DeviceConnection::Network {
                address: "192.168.1.42".to_string(),
            },
        },
        DeviceEntry {
            udid: "00008110001A2B3C".to_string(),
            device_id: 2,
            connection: DeviceConnection::Usb,
        },
        DeviceEntry {
            udid: "00008120-00998877".to_string(),
            device_id: 3,
            connection: DeviceConnection::Network {
                address: "100.64.0.9".to_string(),
            },
        },
    ];
    let devices = ios_devices_from_entries(&entries);
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].id, "00008110001A2B3C");
    assert_eq!(devices[0].transport.as_deref(), Some("usb"));
    assert_eq!(devices[0].driver, "native");
    assert_eq!(devices[1].id, "00008120-00998877");
    assert_eq!(devices[1].transport.as_deref(), Some("wifi"));

    let ready_report = DoctorReport {
        usbmuxd_reachable: true,
        usbmuxd_error: None,
        devices: vec![DoctorDevice {
            udid: "00008110-001A2B3C".to_string(),
            device_id: 2,
            connection: DeviceConnection::Usb,
            ios_version: Some("27.2".to_string()),
            model: Some("iPhone16,2".to_string()),
            ios_supported: Some(true),
            paired: true,
            device_name: Some("Test iPhone".to_string()),
            developer_mode: Some(true),
            ddi_ready: Some(true),
            webinspector_ready: Some(true),
            issues: Vec::new(),
        }],
        ready: true,
        summary: "ready: 1 device(s) discovered via usbmuxd".to_string(),
    };
    let ok_status = ios_doctor_from_report(&ready_report);
    assert!(ok_status.ok);
    assert_eq!(ok_status.driver, "native");
    assert!(ok_status.detail.contains("Test iPhone"));
    assert!(ok_status.detail.contains("27.2"));
    assert!(ok_status.fix.is_none());
    assert!(!ok_status.detail.contains("phone-ios"));

    let no_mux_report = DoctorReport {
        usbmuxd_reachable: false,
        usbmuxd_error: Some("connection refused".to_string()),
        devices: Vec::new(),
        ready: false,
        summary: "usbmuxd is not reachable: connection refused".to_string(),
    };
    let warn_status = ios_doctor_from_report(&no_mux_report);
    assert!(!warn_status.ok);
    assert!(warn_status.detail.contains("built-in iOS 27+ driver"));
    assert!(!warn_status.detail.contains("phone-ios"));
    assert!(warn_status
        .fix
        .as_deref()
        .is_some_and(|f| f.contains("usbmuxd")));
}

#[test]
fn ios_native_snapshot_and_driver_init() {
    let native_state = json!({
        "a11y_tree": "Application, label: 'Settings', {{0, 0}, {390, 844}}\n  Button, {{16, 100}, {358, 44}}, label: 'Wi-Fi'",
        "phone_state": {
            "currentApp": "Settings",
            "packageName": "",
            "keyboardVisible": false,
            "isEditable": false,
            "focusedElement": null
        },
        "device_context": {
            "screen_bounds": { "width": 390, "height": 844 }
        }
    });
    let screen = parse_native_snapshot_json(
        &native_state,
        Some(ScreenSize::new(390, 844)),
        Some("com.apple.Preferences"),
    )
    .expect("parse native snapshot");
    assert_eq!(screen.size, Some(ScreenSize::new(390, 844)));
    assert_eq!(screen.app.as_deref(), Some("com.apple.Preferences"));
    assert!(!screen.elements.is_empty());
    assert!(screen
        .elements
        .iter()
        .any(|el| el.text.as_deref() == Some("Wi-Fi")));

    let driver = InProcessIosNativeDriver::new().expect("driver init");
    assert!(format!("{driver:?}").contains("InProcessIosNativeDriver"));
}

#[test]
fn ios_native_webinspector_target_and_eval_conversions() {
    use lusor_ios_native::WebTarget;

    let targets = vec![
        WebTarget {
            app_id: "PID:10".to_string(),
            app_bundle_id: "com.apple.WebKit.WebContent".to_string(),
            app_name: "WebView".to_string(),
            page_id: 1,
            title: "Automation".to_string(),
            url: String::new(),
            target_type: "WIRTypeAutomation".to_string(),
        },
        WebTarget {
            app_id: "PID:20".to_string(),
            app_bundle_id: "com.apple.mobilesafari".to_string(),
            app_name: "Safari".to_string(),
            page_id: 5,
            title: "Example Domain".to_string(),
            url: "https://example.com/".to_string(),
            target_type: "WIRTypeWebPage".to_string(),
        },
        WebTarget {
            app_id: "PID:30".to_string(),
            app_bundle_id: "com.example.app".to_string(),
            app_name: "App".to_string(),
            page_id: 9,
            title: "Embedded".to_string(),
            url: "https://embedded.test/".to_string(),
            target_type: "WIRTypeWebPage".to_string(),
        },
    ];
    let default_target = select_web_target(&targets, None).expect("default safari");
    assert_eq!(default_target.target_id(), "PID:20:5");
    assert_eq!(
        select_web_target(&targets, Some("1"))
            .expect("by index")
            .target_id(),
        "PID:30:9"
    );
    assert_eq!(
        select_web_target(&targets, Some("PID:30:9"))
            .expect("by target_id")
            .title,
        "Embedded"
    );
    assert!(select_web_target(&targets, Some("missing")).is_err());

    let tab_json = web_target_to_tab_json(default_target);
    assert_eq!(tab_json["id"], "PID:20:5");
    assert_eq!(tab_json["bundleId"], "com.apple.mobilesafari");
    assert_eq!(tab_json["url"], "https://example.com/");

    assert_eq!(
        extract_webinspector_eval_value(&json!({
            "id": 1,
            "result": { "result": { "type": "string", "value": "Example Domain" }, "wasThrown": false }
        }))
        .expect("eval ok"),
        json!("Example Domain")
    );
    assert!(extract_webinspector_eval_value(&json!({
        "id": 1,
        "result": { "result": { "description": "ReferenceError: x" }, "wasThrown": true }
    }))
    .is_err());
}

#[test]
fn adb_open_url_quotes_shell_metacharacters_and_validates_input() {
    assert_eq!(
        single_quote_sh("https://example.com/; id"),
        "'https://example.com/; id'"
    );
    assert_eq!(
        single_quote_sh("https://example.com/$(id)`id`&|"),
        "'https://example.com/$(id)`id`&|'"
    );
    assert_eq!(
        single_quote_sh("https://example.com/it's'ok"),
        "'https://example.com/it'\\''s'\\''ok'"
    );

    let metachar_urls = [
        ("https://example.com/;id", "'https://example.com/;id'"),
        ("https://example.com/$(id)", "'https://example.com/$(id)'"),
        ("https://example.com/`id`", "'https://example.com/`id`'"),
        ("https://example.com/it's", "'https://example.com/it'\\''s'"),
        (
            "https://example.com/?a=1&b=2|id",
            "'https://example.com/?a=1&b=2|id'",
        ),
    ];
    for (url, expected_quoted) in metachar_urls {
        let args = adb_open_url_args(Some("emulator-5554"), url).expect("valid url");
        assert_eq!(
            args,
            vec![
                "-s",
                "emulator-5554",
                "shell",
                "am",
                "start",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                expected_quoted,
            ]
        );
    }

    let no_serial = adb_open_url_args(None, "https://example.com/a?x=1&y=2").expect("no serial");
    assert_eq!(
        no_serial,
        vec![
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            "'https://example.com/a?x=1&y=2'",
        ]
    );

    for invalid in [
        "",
        "https://example.com/; id",
        "https://example.com/\0bad",
        "https://example.com/\n;id",
        "https://example.com/\r;id",
        "https://example.com/\u{0085}bad",
        "not-a-url",
        "https:",
    ] {
        assert!(
            adb_open_url_args(None, invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
    }
}

#[test]
fn builtin_skill_bundle_embeds_and_installs_all_four_real_docs() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mono_skills = manifest_dir
        .join("..")
        .join("..")
        .join("packages")
        .join("phone-cli")
        .join("skills")
        .join("phone");
    let repo_skills = if mono_skills.is_dir() {
        mono_skills
    } else {
        manifest_dir
            .join("..")
            .join("..")
            .join("skills")
            .join("phone")
    };

    assert_eq!(
        BUILTIN_SKILL_MD,
        std::fs::read_to_string(repo_skills.join("SKILL.md")).expect("read repo SKILL.md")
    );
    assert_eq!(BUILTIN_SIBLING_DOCS.len(), 3);
    for &(name, embedded) in BUILTIN_SIBLING_DOCS {
        assert_eq!(
            embedded,
            std::fs::read_to_string(repo_skills.join(name)).expect("read repo sibling doc"),
            "embedded {name} drifted from repo"
        );
    }

    let dst_builtin = tempfile::tempdir().expect("dst_builtin");
    let dst_skill = dst_builtin.path().join("phone").join("SKILL.md");
    let files = write_skill_bundle(&dst_skill, BUILTIN_SKILL_MD, None).expect("builtin install");
    assert_eq!(files.len(), 4);
    assert_eq!(
        std::fs::read_to_string(&dst_skill).expect("read installed SKILL.md"),
        BUILTIN_SKILL_MD
    );
    for &(name, embedded) in BUILTIN_SIBLING_DOCS {
        let path = dst_builtin.path().join("phone").join(name);
        assert!(path.is_file(), "missing {name}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read installed sibling"),
            embedded
        );
    }

    let partial_src = tempfile::tempdir().expect("partial_src");
    std::fs::write(
        partial_src.path().join("onboarding.md"),
        "# Custom Onboarding\n",
    )
    .expect("write custom onboarding");
    let dst_partial = tempfile::tempdir().expect("dst_partial");
    let partial_skill = dst_partial.path().join("phone").join("SKILL.md");
    let partial_files =
        write_skill_bundle(&partial_skill, "# Custom Skill\n", Some(partial_src.path()))
            .expect("partial install");
    assert_eq!(partial_files.len(), 4);
    assert_eq!(
        std::fs::read_to_string(dst_partial.path().join("phone").join("onboarding.md"))
            .expect("read custom"),
        "# Custom Onboarding\n"
    );
    assert_eq!(
        std::fs::read_to_string(dst_partial.path().join("phone").join("install.md"))
            .expect("read fallback install.md"),
        BUILTIN_SIBLING_DOCS[1].1
    );
    assert_eq!(
        std::fs::read_to_string(dst_partial.path().join("phone").join("setup-prompt.md"))
            .expect("read fallback setup-prompt.md"),
        BUILTIN_SIBLING_DOCS[2].1
    );
}

#[test]
fn load_skill_markdown_prefers_env_dir_over_candidates_and_falls_back_to_builtin() {
    let env_dir = tempfile::tempdir().expect("env_dir");
    let cand_dir = tempfile::tempdir().expect("cand_dir");
    std::fs::write(env_dir.path().join("SKILL.md"), "# From Env\n").expect("write env");
    std::fs::write(cand_dir.path().join("SKILL.md"), "# From Candidate\n").expect("write cand");

    let from_env =
        load_skill_markdown_from(Some(env_dir.path()), &[cand_dir.path().join("SKILL.md")]);
    assert_eq!(from_env.source, "file");
    assert_eq!(from_env.content, "# From Env\n");
    assert_eq!(from_env.source_dir.as_deref(), Some(env_dir.path()));

    let missing_dir = env_dir.path().join("nonexistent");
    let from_cand =
        load_skill_markdown_from(Some(&missing_dir), &[cand_dir.path().join("SKILL.md")]);
    assert_eq!(from_cand.source, "file");
    assert_eq!(from_cand.content, "# From Candidate\n");
    assert_eq!(from_cand.source_dir.as_deref(), Some(cand_dir.path()));

    let from_builtin = load_skill_markdown_from(Some(&missing_dir), &[]);
    assert_eq!(from_builtin.source, "builtin");
    assert_eq!(from_builtin.content, BUILTIN_SKILL_MD);
    assert!(from_builtin.source_dir.is_none());
}

#[test]
fn snapshot_interactive_filter_keeps_clickable_textviews_and_drops_inert_wrappers() {
    use lusor_drivers::interact::SnapshotScreen;
    use lusor_drivers::uiautomator::parse_uiautomator_hierarchy;
    use lusor_format::{format_elements, FormatOptions};

    let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="android:id/content" class="android.widget.FrameLayout" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,0][1080,2400]">
    <node index="0" text="Settings" resource-id="com.android.settings:id/header" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[48,80][1032,160]" />
    <node index="1" text="Wi-Fi" resource-id="com.android.settings:id/title" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[48,200][1032,320]" />
    <node index="2" text="Connected&#10;Tap for details" resource-id="com.android.settings:id/summary" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[48,340][1032,460]" />
    <node index="3" text="" resource-id="com.android.settings:id/more" class="android.widget.ImageView" package="com.android.settings" content-desc="More options" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[960,80][1040,160]" />
    <node index="4" text="Search" resource-id="com.android.settings:id/search" class="android.widget.AutoCompleteTextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[48,500][1032,600]" />
  </node>
</hierarchy>"#;

    let screen_size = ScreenSize::new(1080, 2400);
    let parsed = parse_uiautomator_hierarchy(xml, Some(screen_size));
    let formatted = format_elements(&parsed.nodes, &FormatOptions::default());
    assert!(formatted.elements.starts_with("Text escapes: "));

    let elements: Vec<InteractElement> = parsed
        .nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| {
            let mut el = InteractElement::from_structured_node(node);
            el.r#ref = Some(format!("e{idx}"));
            el
        })
        .collect();

    let snap = SnapshotScreen {
        seq: 1,
        size: parsed.screen,
        app: parsed.package_name,
        elements,
        formatted: Some(formatted.elements),
    };

    let compact = format_snapshot_compact(&snap, true);
    assert!(
        !compact.contains("[e0]"),
        "inert FrameLayout leaked: {compact}"
    );
    assert!(
        !compact.contains("[e1]"),
        "static TextView leaked: {compact}"
    );
    assert!(
        compact.contains("[e2] text \"Wi-Fi\""),
        "clickable TextView dropped: {compact}"
    );
    assert!(
        compact.contains("[e3] text \"Connected\\nTap for details\""),
        "clickable multiline TextView dropped: {compact}"
    );
    assert!(
        compact.contains("[e4] image \"More options\""),
        "clickable ImageView dropped: {compact}"
    );
    assert!(
        compact.contains("[e5] input \"Search\""),
        "AutoCompleteTextView dropped: {compact}"
    );

    let json_val = snapshot_to_json(&snap, true);
    let refs: Vec<&str> = json_val["elements"]
        .as_array()
        .expect("elements array")
        .iter()
        .filter_map(|item| item.get("ref").and_then(Value::as_str))
        .collect();
    assert_eq!(refs, vec!["e2", "e3", "e4", "e5"]);

    let ios_text_view = InteractElement {
        r#ref: Some("e0".to_string()),
        frame: [0, 0, 300, 120],
        text: Some("Notes".to_string()),
        desc: None,
        id: None,
        class: "XCUIElementTypeTextView".to_string(),
        value: None,
        range: None,
        checked: Some(false),
        selected: Some(false),
        disabled: Some(false),
        focused: None,
    };
    let inert_text_view = InteractElement {
        r#ref: Some("e1".to_string()),
        frame: [0, 0, 300, 44],
        text: Some("Header".to_string()),
        desc: None,
        id: None,
        class: "android.widget.TextView".to_string(),
        value: None,
        range: None,
        checked: Some(false),
        selected: Some(false),
        disabled: Some(false),
        focused: None,
    };
    assert!(crate::output::is_element_interactive(&ios_text_view));
    assert!(!crate::output::is_element_interactive(&inert_text_view));
}

#[test]
fn write_skill_bundle_same_source_and_dest_preserves_all_files() {
    let tmp = tempfile::tempdir().expect("tmp");
    let dest_dir = tmp.path().join("skills").join("phone");
    let dst_skill = dest_dir.join("SKILL.md");

    let initial = write_skill_bundle(&dst_skill, BUILTIN_SKILL_MD, None).expect("initial install");
    assert_eq!(initial.len(), 4);

    let custom_onboarding = "# Custom User Onboarding\nKeep this edit intact.\n";
    std::fs::write(dest_dir.join("onboarding.md"), custom_onboarding)
        .expect("write custom onboarding");

    for _ in 0..2 {
        let files = write_skill_bundle(&dst_skill, BUILTIN_SKILL_MD, Some(&dest_dir))
            .expect("reinstall in place");
        assert_eq!(files.len(), 4);
    }

    assert_eq!(
        std::fs::read_to_string(&dst_skill).expect("read SKILL.md"),
        BUILTIN_SKILL_MD
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("onboarding.md")).expect("read onboarding.md"),
        custom_onboarding
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("install.md")).expect("read install.md"),
        BUILTIN_SIBLING_DOCS[1].1
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("setup-prompt.md")).expect("read setup-prompt.md"),
        BUILTIN_SIBLING_DOCS[2].1
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn parses_browser_and_cdp_alias_call_ws_read_and_format_flags() {
    for verb in ["browser", "cdp"] {
        assert_eq!(
            parse_args(&s(&[verb, "tabs", "--port", "9222"]))
                .expect("tabs")
                .command,
            Command::Cdp(CdpAction::Tabs { port: Some(9222) })
        );
        assert_eq!(
            parse_args(&s(&[verb, "ws"])).expect("ws default").command,
            Command::Cdp(CdpAction::Ws {
                port: None,
                tab: None,
                protocol: None,
                cdp_compat: false,
            })
        );
        assert_eq!(
            parse_args(&s(&[
                verb,
                "ws",
                "--port",
                "9333",
                "--tab",
                "PID:20:5",
                "--protocol",
                "cdp"
            ]))
            .expect("ws cdp")
            .command,
            Command::Cdp(CdpAction::Ws {
                port: Some(9333),
                tab: Some("PID:20:5".to_string()),
                protocol: Some(BrowserProtocol::Cdp),
                cdp_compat: true,
            })
        );
        assert_eq!(
            parse_args(&s(&[verb, "ws", "--cdp-compat"]))
                .expect("ws compat")
                .command,
            Command::Cdp(CdpAction::Ws {
                port: None,
                tab: None,
                protocol: None,
                cdp_compat: true,
            })
        );
        assert_eq!(
            parse_args(&s(&[verb, "ws", "--protocol=webkit"]))
                .expect("ws webkit")
                .command,
            Command::Cdp(CdpAction::Ws {
                port: None,
                tab: None,
                protocol: Some(BrowserProtocol::Webkit),
                cdp_compat: false,
            })
        );
        assert_eq!(
            parse_args(&s(&[verb, "call", "DOM.getDocument"]))
                .expect("call default params")
                .command,
            Command::Cdp(CdpAction::Call {
                method: "DOM.getDocument".to_string(),
                params: json!({}),
                port: None,
                tab: None,
            })
        );
        assert_eq!(
            parse_args(&s(&[
                verb,
                "call",
                "Runtime.evaluate",
                r#"{"expression":"1+1","returnByValue":true}"#,
                "--tab",
                "0",
                "--port",
                "9222"
            ]))
            .expect("call with params")
            .command,
            Command::Cdp(CdpAction::Call {
                method: "Runtime.evaluate".to_string(),
                params: json!({ "expression": "1+1", "returnByValue": true }),
                port: Some(9222),
                tab: Some("0".to_string()),
            })
        );
    }

    for bad in [
        vec!["browser", "call"],
        vec!["browser", "call", "DOM.getDocument", "[]"],
        vec!["browser", "call", "DOM.getDocument", "123"],
        vec!["browser", "call", "DOM.getDocument", "not-json"],
        vec!["browser", "ws", "--protocol", "unknown"],
        vec!["browser", "ws", "--protocol", "webkit", "--cdp-compat"],
        vec!["browser", "tabs", "--cdp-compat"],
        vec!["browser", "tabs", "--protocol", "cdp"],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("should reject {bad:?}"));
        assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    }

    let read_default = parse_args(&s(&["read"])).expect("read");
    assert_eq!(
        read_default.command,
        Command::Read {
            interactive: false,
            screenshot: None,
        }
    );
    assert_eq!(
        read_default.global.read_output_format(),
        OutputFormat::Markdown
    );
    assert!(!read_default.global.json);

    let read_compact = parse_args(&s(&["read", "-i", "--format", "compact"])).expect("read -i");
    assert_eq!(
        read_compact.command,
        Command::Read {
            interactive: true,
            screenshot: None,
            diff: false,
        }
    );
    assert_eq!(
        read_compact.global.read_output_format(),
        OutputFormat::Compact
    );

    let snap_md = parse_args(&s(&["snapshot", "--format=md"])).expect("snap md");
    assert_eq!(snap_md.global.output_format(), OutputFormat::Markdown);
    assert!(!snap_md.global.json);

    let snap_json_fmt = parse_args(&s(&["--format", "json", "snapshot"])).expect("format json");
    assert!(snap_json_fmt.global.json);
    assert_eq!(snap_json_fmt.global.output_format(), OutputFormat::Json);

    assert!(parse_args(&s(&["--json", "--format", "json", "devices"])).is_ok());
    for bad in [
        vec!["--json", "--format", "compact", "snapshot"],
        vec!["--json", "--format", "markdown", "read"],
        vec!["--json", "--format=md", "read"],
        vec!["--format", "xml", "snapshot"],
        vec!["--format", "compact", "--format", "markdown", "snapshot"],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("should reject {bad:?}"));
        assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    }
}

#[test]
fn pure_rust_sha1_and_rfc6455_accept_vectors_match_spec() {
    fn to_hex(bytes: [u8; 20]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(40);
        for b in bytes {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    assert_eq!(
        to_hex(sha1_digest(b"")),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    assert_eq!(
        to_hex(sha1_digest(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        to_hex(sha1_digest(
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
        )),
        "a49b2446a02c645bf419f995b67091253a04a259"
    );
    assert_eq!(
        websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    assert_eq!(encode_path_segment("PID:20:5"), "PID%3A20%3A5");
    assert_eq!(
        decode_path_segment("PID%3A20%3A5").expect("decode"),
        "PID:20:5"
    );
    assert_eq!(decode_path_segment("PID:20:5").expect("raw"), "PID:20:5");
    assert!(decode_path_segment("bad%2").is_err());
    assert!(decode_path_segment("bad%ZZ").is_err());
}

#[derive(Debug)]
struct RecordedRpc {
    target_id: String,
    method: String,
    params: Value,
}

struct MockWebInspectorTransport {
    device: String,
    targets: Vec<WebTarget>,
    recorded: Mutex<Vec<RecordedRpc>>,
    fail_enable_methods: bool,
}

impl MockWebInspectorTransport {
    fn sample(fail_enable_methods: bool) -> Self {
        Self {
            device: "00008110-001A2B3C".to_string(),
            targets: vec![
                WebTarget {
                    app_id: "PID:10".to_string(),
                    app_bundle_id: "com.apple.WebKit.WebContent".to_string(),
                    app_name: "Automation".to_string(),
                    page_id: 1,
                    title: "Hidden".to_string(),
                    url: String::new(),
                    target_type: "WIRTypeAutomation".to_string(),
                },
                WebTarget {
                    app_id: "PID:20".to_string(),
                    app_bundle_id: "com.apple.mobilesafari".to_string(),
                    app_name: "Safari".to_string(),
                    page_id: 5,
                    title: "Example Domain".to_string(),
                    url: "https://example.com/".to_string(),
                    target_type: "WIRTypeWebPage".to_string(),
                },
                WebTarget {
                    app_id: "PID:30".to_string(),
                    app_bundle_id: "com.example.app".to_string(),
                    app_name: "Embedded".to_string(),
                    page_id: 9,
                    title: "Second Tab".to_string(),
                    url: "https://second.example/".to_string(),
                    target_type: "WIRTypeWebPage".to_string(),
                },
            ],
            recorded: Mutex::new(Vec::new()),
            fail_enable_methods,
        }
    }

    fn take_recorded(&self) -> Vec<RecordedRpc> {
        std::mem::take(
            &mut *self
                .recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl WebInspectorTransport for MockWebInspectorTransport {
    fn device_id(&self) -> &str {
        &self.device
    }

    fn list_targets(&self) -> Result<Vec<WebTarget>, String> {
        Ok(self.targets.clone())
    }

    fn send_command(
        &self,
        target: &WebTarget,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RecordedRpc {
                target_id: target.target_id(),
                method: method.to_string(),
                params: params.clone(),
            });

        match method {
            "Runtime.evaluate" => {
                let expr = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if expr == "21 * 2" {
                    Ok(json!({
                        "id": 1,
                        "result": { "result": { "type": "number", "value": 42 }, "wasThrown": false }
                    }))
                } else {
                    Ok(json!({
                        "id": 1,
                        "result": { "result": { "type": "string", "value": expr }, "wasThrown": false }
                    }))
                }
            }
            "DOM.getDocument" => Ok(json!({
                "id": 1,
                "result": { "root": { "nodeId": 1, "nodeName": "#document", "childNodeCount": 2 } }
            })),
            "Page.enable" | "Runtime.enable" | "DOM.enable" | "Network.enable"
                if self.fail_enable_methods =>
            {
                Ok(json!({
                    "id": 1,
                    "error": { "code": -32601, "message": "Method not found" }
                }))
            }
            "Custom.echo" => Ok(json!({
                "id": 1,
                "result": { "echo": params, "target": target.target_id() }
            })),
            "Custom.fail" => Ok(json!({
                "id": 1,
                "error": { "code": -32601, "message": "unknown webkit method" }
            })),
            _ => Ok(json!({ "id": 1, "result": {} })),
        }
    }
}

struct TestWsClient {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl TestWsClient {
    fn connect_with_headers(port: u16, path: &str, host: &str, origin: Option<&str>) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect ws");
        let ws_nonce = encode_base64(b"the sample nonce");
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_nonce}\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(orig) = origin {
            req.push_str("Origin: ");
            req.push_str(orig);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).expect("write upgrade");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut status = String::new();
        reader.read_line(&mut status).expect("status");
        assert!(status.contains("101"), "unexpected status: {status}");
        let mut got_accept = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("hdr");
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("sec-websocket-accept") {
                    got_accept = v.trim().to_string();
                }
            }
        }
        assert_eq!(got_accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        Self { stream, reader }
    }

    fn connect(port: u16, path: &str) -> Self {
        Self::connect_with_headers(port, path, &format!("127.0.0.1:{port}"), None)
    }

    fn send_masked_frame(&mut self, fin: bool, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        let first = if fin { 0x80 } else { 0x00 } | (opcode & 0x0f);
        frame.push(first);
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        if payload.len() < 126 {
            #[allow(clippy::cast_possible_truncation)]
            frame.push(0x80 | (payload.len() as u8));
        } else {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(&(u16::try_from(payload.len()).expect("len")).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).expect("write frame");
        self.stream.flush().expect("flush");
    }

    fn read_server_frame(&mut self) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        self.reader.read_exact(&mut hdr).expect("read hdr");
        assert_eq!(hdr[1] & 0x80, 0, "server frames must be unmasked");
        let opcode = hdr[0] & 0x0f;
        let len_code = hdr[1] & 0x7f;
        let len = match len_code {
            0..=125 => usize::from(len_code),
            126 => {
                let mut ext = [0u8; 2];
                self.reader.read_exact(&mut ext).expect("len16");
                usize::from(u16::from_be_bytes(ext))
            }
            _ => {
                let mut ext = [0u8; 8];
                self.reader.read_exact(&mut ext).expect("len64");
                usize::try_from(u64::from_be_bytes(ext)).expect("len")
            }
        };
        let mut payload = vec![0u8; len];
        self.reader.read_exact(&mut payload).expect("payload");
        (opcode, payload)
    }

    fn call_json(&mut self, req: &Value) -> Value {
        let encoded = serde_json::to_vec(req).expect("encode");
        self.send_masked_frame(true, 0x1, &encoded);
        let (opcode, payload) = self.read_server_frame();
        assert_eq!(opcode, 0x1);
        serde_json::from_slice(&payload).expect("parse reply")
    }
}

#[test]
fn browser_bridge_serves_http_discovery_raw_webkit_and_fragmented_ws_frames() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let transport = Arc::new(MockWebInspectorTransport::sample(false));
    let server = BrowserBridgeServer::bind(
        Arc::clone(&transport) as Arc<dyn WebInspectorTransport>,
        BrowserBridgeConfig {
            port: None,
            default_tab: None,
            cdp_compat: false,
        },
    )
    .expect("bind bridge");
    let info = server.info().clone();
    let shutdown = server.shutdown_handle();
    let port = info.port;

    let info_json = info.to_json_value();
    assert_eq!(info_json["ok"], true);
    assert_eq!(info_json["mode"], "local");
    assert_eq!(info_json["platform"], "ios");
    assert_eq!(info_json["protocol"], "webkit");
    assert_eq!(info_json["cdpCompat"], false);
    assert_eq!(info_json["device"], "00008110-001A2B3C");
    assert_eq!(info_json["endpointUrl"], format!("http://127.0.0.1:{port}"));
    assert_eq!(
        info_json["browserWsUrl"],
        format!("ws://127.0.0.1:{port}/devtools/browser")
    );
    assert_eq!(
        info_json["wsUrl"],
        format!("ws://127.0.0.1:{port}/devtools/page/PID%3A20%3A5")
    );
    assert_eq!(info_json["tabs"].as_array().expect("tabs").len(), 2);

    let handle = thread::spawn(move || server.serve());

    let browser_ws = probe_devtools_ws_url(port).expect("probe /json/version");
    assert_eq!(
        browser_ws,
        format!("ws://127.0.0.1:{port}/devtools/browser")
    );

    let tabs = fetch_devtools_tabs(port).expect("fetch /json/list");
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].id, "PID:20:5");
    assert_eq!(
        tabs[0].web_socket_debugger_url.as_deref(),
        Some(format!("ws://127.0.0.1:{port}/devtools/page/PID%3A20%3A5").as_str())
    );

    let http_agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut alias_resp = http_agent
        .get(&format!("http://127.0.0.1:{port}/json"))
        .call()
        .expect("GET /json");
    assert_eq!(alias_resp.status().as_u16(), 200);
    let alias_tabs: Value = alias_resp.body_mut().read_json().expect("json array");
    assert_eq!(alias_tabs.as_array().expect("array").len(), 2);
    let not_found = http_agent
        .get(&format!("http://127.0.0.1:{port}/nope"))
        .call()
        .expect("GET /nope");
    assert_eq!(not_found.status().as_u16(), 404);
    let bad_method = http_agent
        .post(&format!("http://127.0.0.1:{port}/json/version"))
        .send_empty()
        .expect("POST /json/version");
    assert_eq!(bad_method.status().as_u16(), 405);

    let doc = cdp_ws_call(
        &format!("ws://127.0.0.1:{port}/devtools/page/PID%3A20%3A5"),
        "DOM.getDocument",
        &json!({ "depth": 1 }),
    )
    .expect("DOM.getDocument");
    assert_eq!(doc["root"]["nodeName"], "#document");

    let mut ws = TestWsClient::connect(port, "/devtools/page/PID%3A30%3A9");
    let raw_req = br#"{"id":7,"method":"Custom.echo","params":{"k":"v"}}"#;
    let mid = raw_req.len() / 2;
    ws.send_masked_frame(false, 0x1, &raw_req[..mid]);
    ws.send_masked_frame(true, 0x9, b"ping-data");
    let (pong_op, pong_body) = ws.read_server_frame();
    assert_eq!(pong_op, 0xA);
    assert_eq!(pong_body, b"ping-data");
    ws.send_masked_frame(true, 0x0, &raw_req[mid..]);
    let (txt_op, txt_body) = ws.read_server_frame();
    assert_eq!(txt_op, 0x1);
    let reply: Value = serde_json::from_slice(&txt_body).expect("json");
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["result"]["target"], "PID:30:9");
    assert_eq!(reply["result"]["echo"]["k"], "v");

    let err_reply = ws.call_json(&json!({ "id": 8, "method": "Custom.fail", "params": {} }));
    assert_eq!(err_reply["id"], 8);
    assert_eq!(err_reply["error"]["code"], -32601);

    ws.send_masked_frame(true, 0x8, &1000u16.to_be_bytes());
    let (close_op, close_body) = ws.read_server_frame();
    assert_eq!(close_op, 0x8);
    assert_eq!(close_body, 1000u16.to_be_bytes());
    drop(ws);

    shutdown.stop();
    handle.join().expect("join bridge");
}

#[test]
#[allow(clippy::too_many_lines)]
fn browser_bridge_cdp_compat_translates_standard_cdp_methods() {
    let transport = Arc::new(MockWebInspectorTransport::sample(true));
    let server = BrowserBridgeServer::bind(
        Arc::clone(&transport) as Arc<dyn WebInspectorTransport>,
        BrowserBridgeConfig {
            port: None,
            default_tab: None,
            cdp_compat: true,
        },
    )
    .expect("bind cdp-compat bridge");
    let info = server.info().clone();
    let shutdown = server.shutdown_handle();
    let port = info.port;

    let info_json = info.to_json_value();
    assert_eq!(info_json["protocol"], "cdp");
    assert_eq!(info_json["cdpCompat"], true);

    let handle = thread::spawn(move || server.serve());
    let mut ws = TestWsClient::connect(port, "/devtools/browser");

    let ver = ws.call_json(&json!({ "id": 1, "method": "Browser.getVersion" }));
    assert_eq!(ver["result"]["protocolVersion"], "1.3");
    assert_eq!(ver["result"]["product"], "Safari/WebKit (phone-cli)");
    assert_eq!(ver["result"]["userAgent"], "phone-cli");

    let targets_res = ws.call_json(&json!({ "id": 2, "method": "Target.getTargets" }));
    let infos = targets_res["result"]["targetInfos"]
        .as_array()
        .expect("targetInfos");
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0]["targetId"], "PID:20:5");
    assert_eq!(infos[1]["targetId"], "PID:30:9");

    let discover = ws.call_json(&json!({
        "id": 3,
        "method": "Target.setDiscoverTargets",
        "params": { "discover": true }
    }));
    assert_eq!(discover["result"], json!({}));

    let attach = ws.call_json(&json!({
        "id": 4,
        "method": "Target.attachToTarget",
        "params": { "targetId": "PID:30:9", "flatten": true }
    }));
    let session_id = attach["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    for (idx, method) in [
        "Page.enable",
        "Runtime.enable",
        "DOM.enable",
        "Network.enable",
    ]
    .iter()
    .enumerate()
    {
        let res = ws.call_json(&json!({
            "id": 10 + idx,
            "sessionId": session_id,
            "method": method,
        }));
        assert_eq!(res["sessionId"], session_id);
        assert_eq!(res["result"], json!({}));
    }

    let nav = ws.call_json(&json!({
        "id": 20,
        "sessionId": session_id,
        "method": "Page.navigate",
        "params": { "url": "https://lusor.ai/?q=\"test\"" }
    }));
    assert_eq!(nav["sessionId"], session_id);
    assert_eq!(nav["result"]["frameId"], "PID:30:9");

    let reload = ws.call_json(&json!({
        "id": 21,
        "sessionId": session_id,
        "method": "Page.reload",
    }));
    assert_eq!(reload["sessionId"], session_id);
    assert_eq!(reload["result"], json!({}));

    let eval = ws.call_json(&json!({
        "id": 22,
        "sessionId": session_id,
        "method": "Runtime.evaluate",
        "params": { "expression": "21 * 2", "returnByValue": true, "awaitPromise": true }
    }));
    assert_eq!(eval["sessionId"], session_id);
    assert_eq!(eval["result"]["result"]["value"], 42);

    let dom = ws.call_json(&json!({
        "id": 23,
        "sessionId": session_id,
        "method": "DOM.getDocument",
        "params": { "depth": 2 }
    }));
    assert_eq!(dom["sessionId"], session_id);
    assert_eq!(dom["result"]["root"]["nodeName"], "#document");

    let passthrough = ws.call_json(&json!({
        "id": 24,
        "sessionId": session_id,
        "method": "Custom.echo",
        "params": { "hello": "world" }
    }));
    assert_eq!(passthrough["result"]["target"], "PID:30:9");
    assert_eq!(passthrough["result"]["echo"]["hello"], "world");

    let detach = ws.call_json(&json!({
        "id": 25,
        "method": "Target.detachFromTarget",
        "params": { "sessionId": session_id }
    }));
    assert_eq!(detach["result"], json!({}));

    let stale_sess = ws.call_json(&json!({
        "id": 26,
        "sessionId": session_id,
        "method": "Runtime.evaluate",
        "params": { "expression": "1" }
    }));
    assert_eq!(stale_sess["error"]["code"], -32001);

    let calls = transport.take_recorded();
    assert!(calls.iter().any(|c| {
        c.target_id == "PID:30:9"
            && c.method == "Runtime.evaluate"
            && c.params["expression"].as_str().is_some_and(|e| {
                e.contains("window.location.href = \"https://lusor.ai/?q=\\\"test\\\"\"")
            })
    }));
    assert!(calls.iter().any(|c| {
        c.target_id == "PID:30:9"
            && c.method == "Runtime.evaluate"
            && c.params["expression"] == "window.location.reload()"
    }));

    drop(ws);
    shutdown.stop();
    handle.join().expect("join cdp-compat bridge");
}

fn send_raw_http_request(port: u16, raw_request: &str) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
    stream
        .write_all(raw_request.as_bytes())
        .expect("write raw http");
    stream.flush().expect("flush raw http");
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let mut body = String::new();
    let _ = reader.read_to_string(&mut body);
    (status_line, body)
}

#[test]
fn browser_bridge_validates_loopback_host_and_origin_helpers() {
    assert!(is_valid_loopback_host(Some("127.0.0.1:9222"), 9222));
    assert!(is_valid_loopback_host(Some("LOCALHOST:9222"), 9222));
    assert!(is_valid_loopback_host(Some("[::1]:9222"), 9222));
    assert!(!is_valid_loopback_host(None, 9222));
    assert!(!is_valid_loopback_host(Some(""), 9222));
    assert!(!is_valid_loopback_host(Some("localhost"), 9222));
    assert!(!is_valid_loopback_host(Some("[::1]"), 9222));
    assert!(!is_valid_loopback_host(Some("127.0.0.1:9223"), 9222));
    assert!(!is_valid_loopback_host(Some("127.0.0.1:09222"), 9222));
    assert!(!is_valid_loopback_host(Some("evil.example:9222"), 9222));
    assert!(!is_valid_loopback_host(
        Some("localhost.evil.com:9222"),
        9222
    ));
    assert!(!is_valid_loopback_host(
        Some("127.0.0.1:9222, evil.example:9222"),
        9222
    ));

    assert!(is_allowed_ws_origin(None));
    assert!(is_allowed_ws_origin(Some("http://127.0.0.1")));
    assert!(is_allowed_ws_origin(Some("http://127.0.0.1:9222")));
    assert!(is_allowed_ws_origin(Some("https://127.0.0.1:8443")));
    assert!(is_allowed_ws_origin(Some("http://localhost")));
    assert!(is_allowed_ws_origin(Some("HTTP://LOCALHOST:3000")));
    assert!(is_allowed_ws_origin(Some("http://[::1]")));
    assert!(is_allowed_ws_origin(Some("https://[::1]:3000")));

    assert!(!is_allowed_ws_origin(Some("")));
    assert!(!is_allowed_ws_origin(Some("null")));
    assert!(!is_allowed_ws_origin(Some("https://evil.example")));
    assert!(!is_allowed_ws_origin(Some("http://localhost.evil.com")));
    assert!(!is_allowed_ws_origin(Some(
        "http://localhost.evil.com:3000"
    )));
    assert!(!is_allowed_ws_origin(Some("http://127.0.0.1.evil.com")));
    assert!(!is_allowed_ws_origin(Some("http://user@localhost:3000")));
    assert!(!is_allowed_ws_origin(Some("http://localhost@evil.com")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:3000/")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:3000/path")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:3000?a=1")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:3000#frag")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:0")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:99999")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:03000")));
    assert!(!is_allowed_ws_origin(Some("http://localhost:")));
    assert!(!is_allowed_ws_origin(Some("ws://127.0.0.1:9222")));
}

#[test]
fn browser_bridge_rejects_missing_and_non_loopback_host_headers() {
    let transport = Arc::new(MockWebInspectorTransport::sample(true));
    let server = BrowserBridgeServer::bind(
        Arc::clone(&transport) as Arc<dyn WebInspectorTransport>,
        BrowserBridgeConfig {
            port: None,
            default_tab: None,
            cdp_compat: true,
        },
    )
    .expect("bind host security bridge");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());
    let ws_nonce = encode_base64(b"the sample nonce");

    let (status, body) = send_raw_http_request(port, "GET /json/list HTTP/1.1\r\n\r\n");
    assert!(
        status.contains("403"),
        "expected 403 for missing Host on /json/list, got: {status}"
    );
    assert!(body.contains("forbidden_host"), "unexpected body: {body}");

    let (status, body) = send_raw_http_request(
        port,
        &format!("GET /json/list HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
    );
    assert!(
        status.contains("403"),
        "expected 403 for evil Host on /json/list, got: {status}"
    );
    assert!(body.contains("forbidden_host"), "unexpected body: {body}");

    let (status, body) = send_raw_http_request(
        port,
        &format!(
            "GET /devtools/browser HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    );
    assert!(
        status.contains("403"),
        "expected 403 for missing Host on /devtools/browser, got: {status}"
    );
    assert!(body.contains("forbidden_host"), "unexpected body: {body}");

    let (status, body) = send_raw_http_request(
        port,
        &format!(
            "GET /devtools/browser HTTP/1.1\r\nHost: evil.example:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    );
    assert!(
        status.contains("403"),
        "expected 403 for evil Host on /devtools/browser, got: {status}"
    );
    assert!(body.contains("forbidden_host"), "unexpected body: {body}");

    let wrong_port = if port == u16::MAX { port - 1 } else { port + 1 };
    let (status, _) = send_raw_http_request(
        port,
        &format!("GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{wrong_port}\r\n\r\n"),
    );
    assert!(
        status.contains("403"),
        "expected 403 for wrong port Host, got: {status}"
    );

    shutdown.stop();
    handle.join().expect("join host security bridge");
}

#[test]
fn browser_bridge_enforces_loopback_origin_on_ws_upgrade() {
    let transport = Arc::new(MockWebInspectorTransport::sample(true));
    let server = BrowserBridgeServer::bind(
        Arc::clone(&transport) as Arc<dyn WebInspectorTransport>,
        BrowserBridgeConfig {
            port: None,
            default_tab: None,
            cdp_compat: true,
        },
    )
    .expect("bind origin security bridge");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());
    let ws_nonce = encode_base64(b"the sample nonce");

    for bad_origin in [
        "https://evil.example",
        "http://localhost.evil.com",
        "null",
        "http://localhost:3000/extra",
        "http://user@127.0.0.1:3000",
    ] {
        let (status, body) = send_raw_http_request(
            port,
            &format!(
                "GET /devtools/browser HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {bad_origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        );
        assert!(
            status.contains("403"),
            "expected 403 for Origin {bad_origin}, got: {status}"
        );
        assert!(
            body.contains("forbidden_origin"),
            "unexpected body for {bad_origin}: {body}"
        );
    }

    let (status, body) = send_raw_http_request(
        port,
        &format!(
            "GET /devtools/page/PID%3A20%3A5 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ),
    );
    assert!(
        status.contains("403"),
        "expected 403 for cross-origin page WS upgrade, got: {status}"
    );
    assert!(body.contains("forbidden_origin"), "unexpected body: {body}");

    let loopback_origin = format!("http://127.0.0.1:{port}");
    for (host, origin) in [
        (format!("127.0.0.1:{port}"), None),
        (format!("127.0.0.1:{port}"), Some(loopback_origin.as_str())),
        (format!("LOCALHOST:{port}"), Some("http://localhost:3000")),
        (format!("[::1]:{port}"), Some("https://[::1]:3000")),
    ] {
        let mut ws = TestWsClient::connect_with_headers(port, "/devtools/browser", &host, origin);
        let ver = ws.call_json(&json!({ "id": 1, "method": "Browser.getVersion" }));
        assert_eq!(ver["result"]["protocolVersion"], "1.3");
        drop(ws);
    }

    shutdown.stop();
    handle.join().expect("join origin security bridge");
}

#[test]
fn webinspector_reusable_attachment_retries_only_on_pre_send_failure() {
    let mut slot: Option<u32> = Some(1);
    let mut attached_ids = Vec::new();
    let mut detached_ids = Vec::new();
    let mut send_attempts = Vec::new();

    let err = run_with_reusable_attachment(
        &mut slot,
        |_| true,
        || {
            attached_ids.push(2);
            Ok(2)
        },
        |stale| detached_ids.push(stale),
        |handle| {
            send_attempts.push(*handle);
            Err(WebInspectorSendError::PostSend(
                "Runtime.evaluate timed out".to_string(),
            ))
        },
    )
    .expect_err("post-send error must not retry");
    assert_eq!(err, "Runtime.evaluate timed out");
    assert_eq!(send_attempts, vec![1]);
    assert_eq!(detached_ids, vec![1]);
    assert!(attached_ids.is_empty());
    assert_eq!(slot, None);

    let mut slot: Option<u32> = Some(10);
    let mut attached_ids = Vec::new();
    let mut detached_ids = Vec::new();
    let mut send_attempts = Vec::new();

    let ok = run_with_reusable_attachment(
        &mut slot,
        |_| true,
        || {
            attached_ids.push(11);
            Ok(11)
        },
        |stale| detached_ids.push(stale),
        |handle| {
            send_attempts.push(*handle);
            if *handle == 10 {
                Err(WebInspectorSendError::PreSend(
                    "Runtime.evaluate send failed: broken pipe".to_string(),
                ))
            } else {
                Ok(json!({ "id": 1, "result": { "value": 42 } }))
            }
        },
    )
    .expect("pre-send error should retry on fresh attachment");
    assert_eq!(ok["result"]["value"], 42);
    assert_eq!(send_attempts, vec![10, 11]);
    assert_eq!(detached_ids, vec![10]);
    assert_eq!(attached_ids, vec![11]);
    assert_eq!(slot, Some(11));

    let mut slot: Option<u32> = Some(20);
    let mut detached_ids = Vec::new();
    let mut send_attempts = Vec::new();

    let ok = run_with_reusable_attachment(
        &mut slot,
        |_| false,
        || Ok(21),
        |stale| detached_ids.push(stale),
        |handle| {
            send_attempts.push(*handle);
            Ok(json!({ "id": 2, "result": {} }))
        },
    )
    .expect("unhealthy cached attachment should attach fresh");
    assert_eq!(ok["id"], 2);
    assert_eq!(detached_ids, vec![20]);
    assert_eq!(send_attempts, vec![21]);
    assert_eq!(slot, Some(21));

    let mut slot: Option<u32> = None;
    let mut detached_ids = Vec::new();
    let mut send_attempts = Vec::new();

    let err = run_with_reusable_attachment(
        &mut slot,
        |_| true,
        || Ok(30),
        |stale| detached_ids.push(stale),
        |handle| {
            send_attempts.push(*handle);
            Err(WebInspectorSendError::PostSend(
                "Page.navigate: webinspector target closed".to_string(),
            ))
        },
    )
    .expect_err("fresh post-send error");
    assert_eq!(err, "Page.navigate: webinspector target closed");
    assert_eq!(send_attempts, vec![30]);
    assert_eq!(detached_ids, vec![30]);
    assert_eq!(slot, None);
}

#[test]
#[allow(clippy::too_many_lines)]
fn formats_snapshot_markdown_cleanly_with_dedup_badges_and_read_parity() {
    let screen = SnapshotScreen {
        seq: 4,
        size: Some(ScreenSize::new(390, 844)),
        app: Some("com.apple.Preferences".to_string()),
        elements: vec![
            InteractElement {
                r#ref: Some("e0".to_string()),
                frame: [0, 0, 390, 844],
                text: None,
                desc: None,
                id: Some("root_container".to_string()),
                class: "android.widget.FrameLayout".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e1".to_string()),
                frame: [16, 40, 200, 30],
                text: Some("Settings".to_string()),
                desc: Some("Settings".to_string()),
                id: None,
                class: "XCUIElementTypeStaticText".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e2".to_string()),
                frame: [16, 40, 200, 30],
                text: Some("Settings".to_string()),
                desc: None,
                id: None,
                class: "XCUIElementTypeStaticText".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e3".to_string()),
                frame: [16, 100, 358, 44],
                text: Some("Wi-Fi".to_string()),
                desc: Some("wi-fi".to_string()),
                id: None,
                class: "XCUIElementTypeSwitch".to_string(),
                value: Some("HomeNet".to_string()),
                range: None,
                checked: Some(true),
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e4".to_string()),
                frame: [16, 160, 358, 44],
                text: Some("Bluetooth".to_string()),
                desc: Some("Off".to_string()),
                id: None,
                class: "XCUIElementTypeButton".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: Some(true),
                disabled: Some(true),
                focused: None,
            },
        ],
        formatted: None,
    };

    let md = format_snapshot_markdown(&screen, false);
    assert!(md.starts_with("# com.apple.Preferences\n\n> seq: 4 | screen: 390x844"));
    assert!(!md.contains("[e0]"), "empty layout wrapper leaked: {md}");
    assert!(md.contains("- [e1] Settings"));
    assert!(
        !md.contains("(Settings)"),
        "identical text/desc not deduped: {md}"
    );
    assert!(
        !md.contains("[e2]"),
        "adjacent static duplicate leaked: {md}"
    );
    assert!(md.contains("- **[e3]** `switch` Wi-Fi = \"HomeNet\" `[checked]`"));
    assert!(
        !md.contains("(wi-fi)"),
        "case-insensitive text/desc not deduped: {md}"
    );
    assert!(md.contains("- **[e4]** `button` Bluetooth (Off) `[selected]` `[disabled]`"));

    let md_interactive = format_snapshot_markdown(&screen, true);
    assert!(!md_interactive.contains("[e1]"));
    assert!(md_interactive.contains("- **[e3]** `switch` Wi-Fi"));
    assert!(md_interactive.contains("- **[e4]** `button` Bluetooth"));

    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let snap_md =
        execute_engine_snapshot_with_format(&mut engine, false, OutputFormat::Markdown, false)
            .expect("snap md");
    let read_md =
        execute_engine_snapshot_with_format(&mut engine, false, OutputFormat::Markdown, true)
            .expect("read md");
    assert!(snap_md
        .text
        .starts_with("# com.android.settings\n\n> seq: 1 | screen: 1080x2400"));
    assert!(read_md
        .text
        .starts_with("# com.android.settings\n\n> seq: 2 | screen: 1080x2400"));
    assert_eq!(read_md.json["markdown"], read_md.text);
}

#[test]
fn cloud_browser_ws_url_defaults_to_device_origin_and_preserves_custom_override() {
    assert_eq!(
        build_cloud_browser_ws_url(None, "dev-123"),
        "wss://device.lusor.ai/v1/devices/dev-123/browser/cdp"
    );
    assert_eq!(
        build_cloud_browser_ws_url(Some("https://api.lusor.ai"), "dev-123"),
        "wss://device.lusor.ai/v1/devices/dev-123/browser/cdp"
    );
    assert_eq!(
        build_cloud_browser_ws_url(Some("http://127.0.0.1:8787"), "dev-123"),
        "ws://127.0.0.1:8787/v1/devices/dev-123/browser/cdp"
    );
    assert_eq!(
        build_cloud_browser_ws_url(Some("https://staging.example.com/"), "dev-123"),
        "wss://staging.example.com/v1/devices/dev-123/browser/cdp"
    );
}

#[test]
fn write_skill_bundle_blank_companion_falls_back_to_builtin() {
    let src_dir = tempfile::tempdir().expect("src_dir");
    std::fs::write(src_dir.path().join("onboarding.md"), "").expect("write empty onboarding");
    std::fs::write(src_dir.path().join("install.md"), "   \n\t\n").expect("write blank install");
    std::fs::write(src_dir.path().join("setup-prompt.md"), "# Custom Setup\n")
        .expect("write custom setup");

    let dst_root = tempfile::tempdir().expect("dst_root");
    let dest_dir = dst_root.path().join("phone");
    let dst_skill = dest_dir.join("SKILL.md");

    let files = write_skill_bundle(&dst_skill, "# Custom Skill\n", Some(src_dir.path()))
        .expect("install with blank companions");
    assert_eq!(files.len(), 4);
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("onboarding.md")).expect("read onboarding.md"),
        BUILTIN_SIBLING_DOCS[0].1
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("install.md")).expect("read install.md"),
        BUILTIN_SIBLING_DOCS[1].1
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("setup-prompt.md")).expect("read setup-prompt.md"),
        "# Custom Setup\n"
    );

    std::fs::write(dest_dir.join("install.md"), "  \n").expect("blank out install in place");
    write_skill_bundle(&dst_skill, "# Custom Skill\n", Some(&dest_dir))
        .expect("reinstall restores blank companion");
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("install.md")).expect("read restored install.md"),
        BUILTIN_SIBLING_DOCS[1].1
    );
    assert_eq!(
        std::fs::read_to_string(dest_dir.join("setup-prompt.md"))
            .expect("read preserved setup-prompt.md"),
        "# Custom Setup\n"
    );
}

#[test]
fn mcp_supports_phone_browser_phone_read_and_phone_cdp_alias() {
    let defaults = GlobalOptions::default();

    let (read_global, read_cmd) =
        parse_mcp_tool_call("phone_read", &json!({ "interactive": true }), &defaults)
            .expect("phone_read");
    assert_eq!(
        read_cmd,
        Command::Read {
            interactive: true,
            screenshot: None,
            diff: false,
        }
    );
    assert_eq!(read_global.read_output_format(), OutputFormat::Markdown);

    let (_, call_cmd) = parse_mcp_tool_call(
        "phone_browser",
        &json!({
            "action": "call",
            "method": "DOM.getDocument",
            "params": { "depth": 1 },
            "tab": "0",
            "port": 9222
        }),
        &defaults,
    )
    .expect("phone_browser call");
    assert_eq!(
        call_cmd,
        Command::Cdp(CdpAction::Call {
            method: "DOM.getDocument".to_string(),
            params: json!({ "depth": 1 }),
            port: Some(9222),
            tab: Some("0".to_string()),
        })
    );

    let (_, ws_cmd) = parse_mcp_tool_call(
        "phone_browser",
        &json!({ "action": "ws", "protocol": "cdp", "tab": "PID:20:5", "port": 9333 }),
        &defaults,
    )
    .expect("phone_browser ws");
    assert_eq!(
        ws_cmd,
        Command::Cdp(CdpAction::Ws {
            port: Some(9333),
            tab: Some("PID:20:5".to_string()),
            protocol: Some(BrowserProtocol::Cdp),
            cdp_compat: true,
        })
    );

    assert!(parse_mcp_tool_call(
        "phone_browser",
        &json!({ "action": "call", "method": "DOM.getDocument", "params": [1, 2] }),
        &defaults,
    )
    .is_err());

    let mock_exec =
        |_g: &GlobalOptions, cmd: &Command| -> Result<CommandOutput, crate::output::CliError> {
            match cmd {
                Command::Cdp(CdpAction::Eval { expression, .. }) => Ok(CommandOutput::ok(
                    "42",
                    json!({ "action": "eval", "expression": expression, "value": 42 }),
                )),
                Command::Read { interactive, .. } => Ok(CommandOutput::ok(
                    "# App\n\n> seq: 1",
                    json!({ "seq": 1, "interactive": interactive }),
                )),
                _ => Ok(CommandOutput::ok("ok", json!({}))),
            }
        };

    let cdp_alias_reply = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"phone_cdp","arguments":{"action":"eval","expression":"21*2"}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("phone_cdp alias reply");
    assert_eq!(cdp_alias_reply["result"]["content"][0]["text"], "42");
    assert_eq!(cdp_alias_reply["result"]["structuredContent"]["value"], 42);

    let read_reply = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"phone_read","arguments":{"interactive":false}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("phone_read reply");
    assert_eq!(
        read_reply["result"]["content"][0]["text"],
        "# App\n\n> seq: 1"
    );
}

#[test]
fn sha256_and_app_map_key_match_local_js_parity() {
    use crate::map::{app_map_key, sha256_digest};

    let hex = |bytes: [u8; 32]| -> String {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(64);
        for b in bytes {
            let _ = write!(s, "{b:02x}");
        }
        s
    };
    assert_eq!(
        hex(sha256_digest(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(sha256_digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(sha256_digest(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        app_map_key(
            "com.android.settings",
            "Settings",
            "button,input,text|search_action_bar,title"
        ),
        "k74cb110bc2c8550a206dc353328ada36"
    );
    assert_eq!(
        app_map_key(
            "com.apple.Preferences",
            "Settings",
            "cell,search,text|navigation_bar"
        ),
        "k0f6abdb5f04bac72b9dd6d289bac2af9"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn cli_parses_map_and_walk_subcommands_and_rejects_invalid_flags() {
    use crate::cli::{MapAction, MapInput, MapShowFormat, WalkSpec};

    let show_mermaid = parse_args(&s(&["map", "show", "app.json", "--format", "mermaid"]))
        .expect("map show mermaid");
    assert_eq!(
        show_mermaid.command,
        Command::Map(MapAction::Show {
            input: MapInput::Path {
                path: "app.json".to_string(),
                require_json_ext: false,
            },
            format: Some(MapShowFormat::Mermaid),
        })
    );

    assert!(parse_args(&s(&["snapshot", "--format", "mermaid"])).is_err());
    assert!(parse_args(&s(&[
        "map",
        "route",
        "app.json",
        "--to",
        "Wi-Fi",
        "--format=mermaid"
    ]))
    .is_err());
    assert!(parse_args(&s(&[
        "map", "show", "app.json", "--json", "--format", "mermaid"
    ]))
    .is_err());

    let route = parse_args(&s(&[
        "map",
        "route",
        "app.json",
        "--to",
        "Internet",
        "--app",
        "com.android.settings",
        "--from-title",
        "Settings",
        "--max-depth",
        "4",
    ]))
    .expect("map route");
    assert_eq!(
        route.command,
        Command::Map(MapAction::Route {
            input: MapInput::Path {
                path: "app.json".to_string(),
                require_json_ext: false,
            },
            to: "Internet".to_string(),
            app: Some("com.android.settings".to_string()),
            from_title: Some("Settings".to_string()),
            max_depth: Some(4),
        })
    );

    let validate =
        parse_args(&s(&["map", "validate", "app.json", "--strict"])).expect("map validate");
    assert_eq!(
        validate.command,
        Command::Map(MapAction::Validate {
            input: MapInput::Path {
                path: "app.json".to_string(),
                require_json_ext: false,
            },
            strict: true,
        })
    );

    let sanitize = parse_args(&s(&[
        "map",
        "sanitize",
        "raw.json",
        "--out",
        "clean.json",
        "--drop-points",
    ]))
    .expect("map sanitize");
    assert_eq!(
        sanitize.command,
        Command::Map(MapAction::Sanitize {
            in_path: "raw.json".to_string(),
            out_path: Some("clean.json".to_string()),
            in_place: false,
            drop_points: true,
        })
    );
    assert!(parse_args(&s(&[
        "map",
        "sanitize",
        "raw.json",
        "--in-place",
        "--out",
        "clean.json"
    ]))
    .is_err());

    let record = parse_args(&s(&[
        "map",
        "record",
        "--out",
        "rec.json",
        "--steps",
        "5",
        "--interval-ms",
        "250",
        "--sanitize",
    ]))
    .expect("map record");
    assert_eq!(
        record.command,
        Command::Map(MapAction::Record {
            out_path: Some("rec.json".to_string()),
            steps: 5,
            interval_ms: 250,
            sanitize: true,
        })
    );

    let walk = parse_args(&s(&[
        "walk",
        "--app",
        "settings",
        "--max-steps",
        "12",
        "--max-depth",
        "2",
        "--out",
        "out.json",
        "--checkpoint",
        "cp.json",
        "--resume",
        "prev.json",
        "--sanitize",
        "--dry-run",
    ]))
    .expect("walk");
    assert_eq!(
        walk.command,
        Command::Walk(WalkSpec {
            app: Some("settings".to_string()),
            max_steps: 12,
            max_depth: 2,
            out_path: Some("out.json".to_string()),
            checkpoint_path: Some("cp.json".to_string()),
            resume_path: Some("prev.json".to_string()),
            sanitize: true,
            dry_run: true,
        })
    );

    assert!(parse_args(&s(&["map", "route", "app.json"])).is_err());
    assert!(parse_args(&s(&[
        "map",
        "route",
        "app.json",
        "--to",
        "X",
        "--max-depth",
        "9"
    ]))
    .is_err());
    assert!(parse_args(&s(&["map", "record", "--interval-ms", "10"])).is_err());
    assert!(parse_args(&s(&["walk", "--max-steps", "0"])).is_err());
    assert!(parse_args(&s(&["walk", "--max-depth", "9"])).is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn map_route_resolution_matches_local_app_map_ts_semantics() {
    use crate::map::{
        app_map_key, resolve_map_route, AppMap, AppMapAction, AppMapEdge, AppMapRouteQuery,
        AppMapScreen,
    };

    let app = "com.example.shop";
    let k_home = app_map_key(app, "Home", "tabs");
    let k_categories = app_map_key(app, "Categories", "list");
    let k_deals = app_map_key(app, "Deals", "list");
    let k_basket = app_map_key(app, "Cart", "detail");

    let map = AppMap {
        schema_version: 1,
        app: Some(app.to_string()),
        platform: "android".to_string(),
        sanitized: true,
        session_id: None,
        screens: vec![
            AppMapScreen {
                key: k_home.clone(),
                app: app.to_string(),
                title: "Home".to_string(),
                layout: "tabs".to_string(),
                controls: vec!["Categories".to_string(), "Deals".to_string()],
            },
            AppMapScreen {
                key: k_categories.clone(),
                app: app.to_string(),
                title: "Categories".to_string(),
                layout: "list".to_string(),
                controls: vec!["Cart".to_string(), "Back".to_string()],
            },
            AppMapScreen {
                key: k_deals.clone(),
                app: app.to_string(),
                title: "Deals".to_string(),
                layout: "list".to_string(),
                controls: vec!["Cart".to_string()],
            },
            AppMapScreen {
                key: k_basket.clone(),
                app: app.to_string(),
                title: "Cart".to_string(),
                layout: "detail".to_string(),
                controls: vec!["Checkout".to_string()],
            },
        ],
        edges: vec![
            // Back edge should be skipped so Home remains an un-entered root.
            AppMapEdge {
                from: k_categories.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Navigate up".to_string(),
                },
                to: k_home.clone(),
                count: 5,
            },
            // Self-loop should be ignored.
            AppMapEdge {
                from: k_home.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Refresh".to_string(),
                },
                to: k_home.clone(),
                count: 2,
            },
            // Non-route verb and non-named kind should be ignored.
            AppMapEdge {
                from: k_home.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "swipe".to_string(),
                    kind: "label".to_string(),
                    value: "Cart".to_string(),
                },
                to: k_basket.clone(),
                count: 9,
            },
            AppMapEdge {
                from: k_home.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "point".to_string(),
                    value: "Cart".to_string(),
                },
                to: k_basket.clone(),
                count: 9,
            },
            // Lower count path: Home -> Categories -> Cart
            AppMapEdge {
                from: k_home.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Categories".to_string(),
                },
                to: k_categories.clone(),
                count: 1,
            },
            AppMapEdge {
                from: k_categories.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "step".to_string(),
                    kind: "text".to_string(),
                    value: "View-Cart".to_string(),
                },
                to: k_basket.clone(),
                count: 1,
            },
            // Higher count path: Home -> Deals -> View-Cart (wins deterministic tie-break)
            AppMapEdge {
                from: k_home.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "desc".to_string(),
                    value: "Deals".to_string(),
                },
                to: k_deals.clone(),
                count: 4,
            },
            AppMapEdge {
                from: k_deals.clone(),
                app: app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "View_Cart".to_string(),
                },
                to: k_basket.clone(),
                count: 4,
            },
        ],
    };

    // Fullwidth + hyphen/underscore normalized matching + count-desc tie break
    let found = resolve_map_route(
        &map,
        &AppMapRouteQuery {
            target: "\u{FF36}\u{FF49}\u{FF45}\u{FF57}  cart".to_string(),
            app: app.to_string(),
            from_title: None,
            app_names: Vec::new(),
            max_depth: Some(4),
        },
    )
    .expect("route to cart");
    assert_eq!(found, vec!["Deals", "View_Cart"]);

    // Explicit starting screen title picks the direct 1-hop step from Categories
    let from_cat = resolve_map_route(
        &map,
        &AppMapRouteQuery {
            target: "view cart".to_string(),
            app: app.to_string(),
            from_title: Some("categories".to_string()),
            app_names: Vec::new(),
            max_depth: Some(4),
        },
    )
    .expect("route from categories");
    assert_eq!(from_cat, vec!["View-Cart"]);

    // Max depth 1 cannot reach a 2-hop target from Home
    assert!(resolve_map_route(
        &map,
        &AppMapRouteQuery {
            target: "view cart".to_string(),
            app: app.to_string(),
            from_title: Some("Home".to_string()),
            app_names: Vec::new(),
            max_depth: Some(1),
        },
    )
    .is_none());

    // Deserializing legacy @lusor/local payload without schemaVersion/sanitized succeeds
    let legacy_json = json!({
        "session_id": "sess-legacy-123",
        "platform": "ios",
        "screens": [
            { "key": "k1", "app": "com.apple.Preferences", "title": "Settings", "layout": "l", "controls": ["Wi-Fi"] },
            { "key": "k2", "app": "com.apple.Preferences", "title": "Wi-Fi", "layout": "l", "controls": [] }
        ],
        "edges": [
            { "from": "k1", "app": "com.apple.Preferences", "action": { "verb": "tap", "kind": "label", "value": "Wi-Fi" }, "to": "k2", "count": 1 }
        ]
    });
    let legacy: AppMap = serde_json::from_value(legacy_json).expect("parse legacy");
    assert_eq!(legacy.schema_version, 1);
    assert!(!legacy.sanitized);
    assert_eq!(legacy.session_id.as_deref(), Some("sess-legacy-123"));
    assert_eq!(
        resolve_map_route(
            &legacy,
            &AppMapRouteQuery {
                target: "wi fi".to_string(),
                app: "com.apple.Preferences".to_string(),
                from_title: None,
                app_names: Vec::new(),
                max_depth: None,
            }
        ),
        Some(vec!["Wi-Fi".to_string()])
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn map_validate_and_sanitize_scrub_pii_secrets_points_and_remap_keys() {
    use crate::map::{
        app_map_key, format_map_compact, format_map_markdown, format_map_mermaid,
        redact_pii_and_secrets, sanitize_app_map, validate_app_map, AppMap, AppMapAction,
        AppMapEdge, AppMapScreen,
    };

    // Normal UI labels must produce zero false positives
    for benign in [
        "Settings",
        "Network & internet",
        "Android 15.0.1",
        "Release 2026-12-26",
        "Task-1234567890",
        "1080x2400",
        "Feedback",
        "Calls & SMS",
    ] {
        let (clean, count) = redact_pii_and_secrets(benign);
        assert_eq!(clean, benign, "unexpected redaction on {benign}");
        assert_eq!(count, 0, "unexpected count on {benign}");
    }

    // All sensitive classes must be redacted cleanly
    let raw_jwt = [
        "eyJhbGciOiJIUzI1NiJ9",
        "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        "sigValue12345",
    ]
    .join(".");
    let (r_jwt, n_jwt) = redact_pii_and_secrets(&format!("Token {raw_jwt}"));
    assert_eq!(r_jwt, "Token [redacted-secret]");
    assert_eq!(n_jwt, 1);

    for secret in [
        "Bearer abcdef1234567890",
        "sk-test1234567890",
        "ghp_1234567890abcdef",
        "gho_1234567890abcdef",
        "xoxb-1234567890-abcdef",
        "AIzaSyDummyKey1234567890",
        "lusor_live_1234567890",
    ] {
        let (redacted, count) = redact_pii_and_secrets(secret);
        assert_eq!(redacted, "[redacted-secret]", "failed for {secret}");
        assert_eq!(count, 1);
    }

    assert_eq!(
        redact_pii_and_secrets("Signed in as alice.dev+1@example.com").0,
        "Signed in as [redacted-email]"
    );
    assert_eq!(
        redact_pii_and_secrets("Card 4111-1111-1111-1111 ending").0,
        "Card [redacted-number] ending"
    );
    assert_eq!(
        redact_pii_and_secrets("Call +1 (415) 555-0199 or 555-123-4567").0,
        "Call [redacted-phone] or [redacted-phone]"
    );

    let mut dirty = AppMap {
        schema_version: 1,
        app: Some("com.example.mail".to_string()),
        platform: "android".to_string(),
        sanitized: false,
        session_id: Some("sess-private-99".to_string()),
        screens: vec![
            AppMapScreen {
                key: "old_a".to_string(),
                app: "com.example.mail".to_string(),
                title: "Inbox alice@example.com".to_string(),
                layout: "list".to_string(),
                controls: vec![
                    "Compose".to_string(),
                    "Call 555-123-4567".to_string(),
                    "Key sk-test1234567890".to_string(),
                ],
            },
            AppMapScreen {
                key: "old_b".to_string(),
                app: "com.example.mail".to_string(),
                title: "Inbox bob@example.com".to_string(),
                layout: "list".to_string(),
                controls: vec!["Settings".to_string()],
            },
            AppMapScreen {
                key: "old_c".to_string(),
                app: "com.example.mail".to_string(),
                title: "Billing 4111-1111-1111-1111".to_string(),
                layout: "form".to_string(),
                controls: vec!["Plan".to_string()],
            },
        ],
        edges: vec![
            AppMapEdge {
                from: "old_a".to_string(),
                app: "com.example.mail".to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Billing".to_string(),
                },
                to: "old_c".to_string(),
                count: 2,
            },
            AppMapEdge {
                from: "old_b".to_string(),
                app: "com.example.mail".to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Billing".to_string(),
                },
                to: "old_c".to_string(),
                count: 1,
            },
            AppMapEdge {
                from: "old_a".to_string(),
                app: "com.example.mail".to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "point".to_string(),
                    value: String::new(),
                },
                to: "old_c".to_string(),
                count: 1,
            },
        ],
    };

    let report_before = validate_app_map(&dirty, true);
    assert!(!report_before.valid);
    let codes: Vec<&str> = report_before
        .errors
        .iter()
        .map(|e| e.code.as_str())
        .collect();
    assert!(codes.contains(&"session_id_present"));
    assert!(codes.contains(&"not_sanitized"));
    assert!(codes.contains(&"pii_email"));
    assert!(codes.contains(&"pii_phone"));
    assert!(codes.contains(&"pii_secret"));
    assert!(codes.contains(&"pii_number"));
    assert!(codes.contains(&"raw_point_edge"));
    // Never echo raw PII/secrets in validation error messages
    for issue in &report_before.errors {
        assert!(!issue.message.contains("alice@example.com"));
        assert!(!issue.message.contains("sk-test1234567890"));
        assert!(!issue.message.contains("4111-1111-1111-1111"));
    }

    let stats = sanitize_app_map(&mut dirty, true);
    assert!(stats.stripped_session_id);
    assert_eq!(stats.dropped_point_edges, 1);
    assert_eq!(stats.merged_screens, 1);
    assert!(dirty.sanitized);
    assert!(dirty.session_id.is_none());
    // old_a and old_b both redacted to "Inbox [redacted-email]" and merged cleanly!
    assert_eq!(dirty.screens.len(), 2);
    assert_eq!(dirty.edges.len(), 1);
    assert_eq!(dirty.edges[0].count, 3);
    assert_eq!(
        dirty.screens[0].key,
        app_map_key("com.example.mail", "Inbox [redacted-email]", "list")
    );
    assert_eq!(dirty.edges[0].from, dirty.screens[0].key);
    assert_eq!(dirty.edges[0].to, dirty.screens[1].key);
    assert!(dirty.screens[0].controls.contains(&"Settings".to_string()));

    let report_after = validate_app_map(&dirty, true);
    assert!(
        report_after.valid,
        "expected strict pass after sanitize, got: {:?}",
        report_after.errors
    );

    let mermaid = format_map_mermaid(&dirty);
    assert!(mermaid.starts_with("flowchart LR\n"));
    assert!(mermaid.contains("s0[\"Inbox [redacted-email]\"]"));
    assert!(mermaid.contains("s0 -->|\"Billing\"| s1"));

    let md = format_map_markdown(&dirty);
    assert!(md.contains("# com.example.mail"));
    assert!(md.contains("## Screens"));
    assert!(md.contains("## Edges"));

    let compact = format_map_compact(&dirty);
    assert!(compact.contains("sanitized=true"));
    assert!(compact.contains("screens=2 edges=1"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn map_record_live_polling_infers_transitions_and_flushes_atomically() {
    use crate::map::{load_map_from_path, record_live_map, validate_app_map};
    use std::time::Duration;

    struct SequenceBackend {
        frames: Vec<(String, Vec<InteractElement>)>,
        cursor: usize,
    }

    impl InteractBackend for SequenceBackend {
        fn platform(&self) -> Platform {
            Platform::Android
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            let idx = self.cursor.min(self.frames.len() - 1);
            self.cursor += 1;
            let (app, elements) = self.frames[idx].clone();
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some(app),
                elements,
                formatted: None,
            })
        }
        fn tap(&mut self, _p: Point) -> Result<(), String> {
            Ok(())
        }
        fn type_text(&mut self, _t: &str, _c: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_value(&mut self, _f: Frame, _v: &str) -> Result<(), String> {
            Ok(())
        }
        fn swipe(&mut self, _s: Point, _e: Point, _d: u32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _kc: Option<u32>) -> Result<(), String> {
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
        fn open_app(&mut self, _a: &str, _act: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    let make_el = |text: &str, class: &str, id: &str, y: i32| InteractElement {
        r#ref: None,
        frame: [40, y, 900, 100],
        text: Some(text.to_string()),
        desc: None,
        id: Some(id.to_string()),
        class: class.to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    };

    let backend = SequenceBackend {
        cursor: 0,
        frames: vec![
            (
                "com.android.settings".to_string(),
                vec![
                    make_el(
                        "Settings",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        80,
                    ),
                    make_el(
                        "Network & internet",
                        "android.widget.Button",
                        "com.android.settings:id/net",
                        240,
                    ),
                ],
            ),
            (
                "com.android.settings".to_string(),
                vec![
                    make_el(
                        "Network & internet",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        80,
                    ),
                    make_el(
                        "Internet",
                        "android.widget.Button",
                        "com.android.settings:id/inet",
                        240,
                    ),
                ],
            ),
            (
                "com.android.settings".to_string(),
                vec![
                    make_el(
                        "Internet",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        80,
                    ),
                    make_el(
                        "Wi-Fi",
                        "android.widget.Button",
                        "com.android.settings:id/wifi",
                        240,
                    ),
                ],
            ),
        ],
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_file = tmp.path().join("recorded.json");
    let mut engine = InteractEngine::new(backend);
    let recorded = record_live_map(&mut engine, 3, Duration::ZERO, Some(&out_file), true)
        .expect("record live map");
    assert_eq!(recorded.screens.len(), 3);
    assert_eq!(recorded.edges.len(), 2);
    assert_eq!(recorded.edges[0].action.verb, "step");
    assert_eq!(recorded.edges[0].action.kind, "label");
    assert_eq!(recorded.edges[0].action.value, "Network & internet");
    assert_eq!(recorded.edges[1].action.value, "Internet");

    let flushed = load_map_from_path(&out_file, true).expect("load flushed");
    assert!(validate_app_map(&flushed, true).valid);
}

#[test]
#[allow(clippy::too_many_lines)]
fn walk_bfs_denylist_dry_run_and_checkpoint_resume() {
    use crate::map::{load_map_from_path, resolve_map_route, validate_app_map, AppMapRouteQuery};
    use crate::walk::{execute_walk, load_walk_checkpoint, match_denylist_term, WalkRunConfig};
    use std::time::Duration;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ScreenId {
        Home,
        Network,
        Display,
        Wifi,
    }

    struct StatefulWalkBackend {
        current: ScreenId,
        history: Vec<ScreenId>,
        taps_log: Vec<(ScreenId, Point)>,
    }

    impl StatefulWalkBackend {
        fn new() -> Self {
            Self {
                current: ScreenId::Home,
                history: Vec::new(),
                taps_log: Vec::new(),
            }
        }

        fn elements_for(screen: ScreenId) -> Vec<InteractElement> {
            let mk = |text: &str, class: &str, id: &str, y: i32| InteractElement {
                r#ref: None,
                frame: [40, y, 900, 80],
                text: Some(text.to_string()),
                desc: None,
                id: Some(id.to_string()),
                class: class.to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            };
            match screen {
                ScreenId::Home => vec![
                    mk(
                        "Settings",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        60,
                    ),
                    mk(
                        "Network",
                        "android.widget.Button",
                        "com.android.settings:id/net",
                        200,
                    ),
                    mk(
                        "Display",
                        "android.widget.Button",
                        "com.android.settings:id/disp",
                        320,
                    ),
                    mk(
                        "Delete account",
                        "android.widget.Button",
                        "com.android.settings:id/del",
                        440,
                    ),
                    mk(
                        "Sign out",
                        "android.widget.Button",
                        "com.android.settings:id/out",
                        560,
                    ),
                    mk(
                        "Airplane mode",
                        "android.widget.Switch",
                        "com.android.settings:id/air",
                        680,
                    ),
                ],
                ScreenId::Network => vec![
                    mk(
                        "Network",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        60,
                    ),
                    mk(
                        "Navigate up",
                        "android.widget.Button",
                        "com.android.settings:id/up",
                        120,
                    ),
                    mk(
                        "Wi-Fi",
                        "android.widget.Button",
                        "com.android.settings:id/wifi",
                        240,
                    ),
                    mk(
                        "Reset Wi-Fi",
                        "android.widget.Button",
                        "com.android.settings:id/reset",
                        360,
                    ),
                ],
                ScreenId::Display => vec![
                    mk(
                        "Display",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        60,
                    ),
                    mk(
                        "Back",
                        "android.widget.Button",
                        "com.android.settings:id/back",
                        120,
                    ),
                ],
                ScreenId::Wifi => vec![
                    mk(
                        "Wi-Fi",
                        "android.widget.TextView",
                        "com.android.settings:id/title",
                        60,
                    ),
                    mk(
                        "Password",
                        "android.widget.Button",
                        "com.android.settings:id/pw",
                        240,
                    ),
                ],
            }
        }
    }

    impl InteractBackend for StatefulWalkBackend {
        fn platform(&self) -> Platform {
            Platform::Android
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.android.settings".to_string()),
                elements: Self::elements_for(self.current),
                formatted: None,
            })
        }
        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps_log.push((self.current, point));
            let next = match (self.current, point.y) {
                (ScreenId::Home, 200..=280) => Some(ScreenId::Network),
                (ScreenId::Home, 320..=400) => Some(ScreenId::Display),
                (ScreenId::Network, 240..=320) => Some(ScreenId::Wifi),
                _ => None,
            };
            if let Some(n) = next {
                self.history.push(self.current);
                self.current = n;
            }
            Ok(())
        }
        fn type_text(&mut self, _t: &str, _c: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_value(&mut self, _f: Frame, _v: &str) -> Result<(), String> {
            Ok(())
        }
        fn swipe(&mut self, _s: Point, _e: Point, _d: u32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _kc: Option<u32>) -> Result<(), String> {
            Ok(())
        }
        fn back(&mut self) -> Result<(), String> {
            if let Some(prev) = self.history.pop() {
                self.current = prev;
            }
            Ok(())
        }
        fn home(&mut self) -> Result<(), String> {
            self.history.clear();
            self.current = ScreenId::Home;
            Ok(())
        }
        fn recent(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn open_app(&mut self, _a: &str, _act: Option<&str>) -> Result<(), String> {
            self.history.clear();
            self.current = ScreenId::Home;
            Ok(())
        }
    }

    // Denylist checks: destructive/auth/payment/back match; benign words do not
    assert_eq!(match_denylist_term("Delete account"), Some("delete"));
    assert_eq!(match_denylist_term("Factory reset"), Some("reset"));
    assert_eq!(match_denylist_term("Sign out"), Some("sign out"));
    assert_eq!(match_denylist_term("Face ID & Passcode"), Some("passcode"));
    assert_eq!(match_denylist_term("Navigate up"), Some("navigate up"));
    assert_eq!(match_denylist_term("Back"), Some("back"));
    assert_eq!(match_denylist_term("Feedback"), None);
    assert_eq!(match_denylist_term("Display & touch"), None);
    assert_eq!(match_denylist_term("Background apps"), None);

    // Arabic denylist: destructive/auth/payment/communication/back match,
    // including diacritic and spelling variants; benign labels do not.
    assert_eq!(match_denylist_term("حذف الحساب"), Some("حذف"));
    assert_eq!(match_denylist_term("حَذْف"), Some("حذف"));
    assert_eq!(match_denylist_term("إزالة التطبيق"), Some("إزالة"));
    assert_eq!(match_denylist_term("تسجيل الخروج"), Some("تسجيل الخروج"));
    assert_eq!(match_denylist_term("إرسال الرسالة"), Some("إرسال"));
    assert_eq!(match_denylist_term("شراء الآن"), Some("شراء"));
    assert_eq!(match_denylist_term("كلمة المرور"), Some("كلمة المرور"));
    assert_eq!(match_denylist_term("رجوع"), Some("رجوع"));
    assert_eq!(match_denylist_term("الإعدادات"), None);
    assert_eq!(match_denylist_term("المفضلة"), None);
    assert_eq!(match_denylist_term("الشاشة والسطوع"), None);

    let tmp = tempfile::tempdir().expect("tempdir");
    let cp_path = tmp.path().join("walk.checkpoint.json");
    let out_path = tmp.path().join("final-map.json");

    // 1. Dry-run performs zero taps and lists safe vs skipped controls
    let mut engine_dry = InteractEngine::new(StatefulWalkBackend::new());
    let dry_out = execute_walk(
        &mut engine_dry,
        &WalkRunConfig {
            app: Some("settings".to_string()),
            max_steps: 10,
            max_depth: 3,
            out_path: None,
            checkpoint_path: None,
            resume_path: None,
            sanitize: false,
            dry_run: true,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("dry run");
    assert!(engine_dry.backend().taps_log.is_empty());
    let cand_labels: Vec<&str> = dry_out
        .candidates
        .iter()
        .map(|c| c.label.as_str())
        .collect();
    assert_eq!(cand_labels, vec!["Network", "Display"]);
    let skip_labels: Vec<&str> = dry_out.skipped.iter().map(|c| c.label.as_str()).collect();
    assert!(skip_labels.contains(&"Delete account"));
    assert!(skip_labels.contains(&"Sign out"));
    assert!(skip_labels.contains(&"Airplane mode"));

    // 2. First walk pass: stop after 1 step and verify atomic checkpoint
    let mut engine1 = InteractEngine::new(StatefulWalkBackend::new());
    let pass1 = execute_walk(
        &mut engine1,
        &WalkRunConfig {
            app: Some("settings".to_string()),
            max_steps: 1,
            max_depth: 3,
            out_path: None,
            checkpoint_path: Some(cp_path.clone()),
            resume_path: None,
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("pass 1");
    assert_eq!(pass1.steps_this_run, 1);
    assert_eq!(pass1.steps_taken, 1);
    let cp1 = load_walk_checkpoint(&cp_path).expect("load checkpoint");
    assert_eq!(cp1.steps_taken, 1);
    assert_eq!(cp1.visited_actions.len(), 1);
    assert_eq!(cp1.visited_actions[0].label, "network");

    // 3. Resume from checkpoint: must NOT re-tap (Home, "network"), must finish Display + Wi-Fi
    let mut engine2 = InteractEngine::new(StatefulWalkBackend::new());
    let pass2 = execute_walk(
        &mut engine2,
        &WalkRunConfig {
            app: Some("settings".to_string()),
            max_steps: 10,
            max_depth: 3,
            out_path: Some(out_path.clone()),
            checkpoint_path: Some(cp_path.clone()),
            resume_path: Some(cp_path.clone()),
            sanitize: true,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("pass 2");
    // Pass 2 should only tap Display (on Home) and Wi-Fi (on Network) as new exploration steps
    assert_eq!(pass2.steps_this_run, 2);
    assert_eq!(pass2.steps_taken, 3);
    assert_eq!(pass2.map.screens.len(), 4);
    assert_eq!(pass2.map.edges.len(), 3);
    // Denylisted y positions (440, 560, 680 on Home; 360 on Network; 240 on Wifi) must NEVER be tapped
    for &(scr, pt) in &engine2.backend().taps_log {
        if scr == ScreenId::Home {
            assert!(pt.y < 420, "tapped forbidden Home control at y={}", pt.y);
        }
        if scr == ScreenId::Network {
            assert!(pt.y < 340, "tapped forbidden Network control at y={}", pt.y);
        }
        assert_ne!(
            scr,
            ScreenId::Wifi,
            "should never tap denylisted Wifi controls"
        );
    }

    let final_map = load_map_from_path(&out_path, true).expect("load final map");
    assert!(validate_app_map(&final_map, true).valid);
    let route = resolve_map_route(
        &final_map,
        &AppMapRouteQuery {
            target: "Wi-Fi".to_string(),
            app: "com.android.settings".to_string(),
            from_title: None,
            app_names: Vec::new(),
            max_depth: Some(4),
        },
    )
    .expect("route to Wi-Fi");
    assert_eq!(route, vec!["Network", "Wi-Fi"]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_read_only_map_tools_are_inline_only_and_reject_path_with_invalid_params() {
    use crate::map::app_map_key;
    use crate::mcp::mcp_tool_definitions;

    let defaults = GlobalOptions::default();

    // Schema check: path removed and map required on all 3 phone_map_* MCP tools
    let defs = mcp_tool_definitions();
    for (tool_name, expected_req) in [
        ("phone_map_show", vec!["map"]),
        ("phone_map_route", vec!["map", "to"]),
        ("phone_map_validate", vec!["map"]),
    ] {
        let def = defs
            .iter()
            .find(|d| d["name"] == tool_name)
            .unwrap_or_else(|| panic!("missing tool {tool_name}"));
        let schema = &def["inputSchema"];
        assert!(
            schema["properties"].get("path").is_none(),
            "{tool_name} must not expose path in inputSchema"
        );
        assert!(
            schema["properties"].get("map").is_some(),
            "{tool_name} must expose map in inputSchema"
        );
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for req in expected_req {
            assert!(
                required.contains(&req),
                "{tool_name} inputSchema.required missing {req}"
            );
        }
    }

    let k_root = app_map_key(
        "com.android.settings",
        "Settings",
        "button,input,text|search_action_bar,title",
    );
    let k_net = app_map_key(
        "com.android.settings",
        "Network & internet",
        "button,switch,text|title",
    );
    let sample_map = json!({
        "schemaVersion": 1,
        "app": "com.android.settings",
        "platform": "android",
        "sanitized": true,
        "screens": [
            {
                "key": k_root,
                "app": "com.android.settings",
                "title": "Settings",
                "layout": "button,input,text|search_action_bar,title",
                "controls": ["Network & internet"]
            },
            {
                "key": k_net,
                "app": "com.android.settings",
                "title": "Network & internet",
                "layout": "button,switch,text|title",
                "controls": ["Internet"]
            }
        ],
        "edges": [
            {
                "from": k_root,
                "app": "com.android.settings",
                "action": { "verb": "tap", "kind": "label", "value": "Network & internet" },
                "to": k_net,
                "count": 2
            }
        ]
    });

    // Inline show (mermaid)
    let show_req = json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "tools/call",
        "params": {
            "name": "phone_map_show",
            "arguments": { "map": sample_map, "format": "mermaid" }
        }
    });
    let show_resp = handle_jsonrpc_line(&show_req.to_string(), &defaults, &crate::dispatch_command)
        .expect("show resp");
    assert!(show_resp["result"].get("isError").is_none());
    let mermaid_text = show_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(mermaid_text.starts_with("flowchart LR"));

    // Inline route
    let route_req = json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "tools/call",
        "params": {
            "name": "phone_map_route",
            "arguments": { "map": sample_map, "to": "network & internet" }
        }
    });
    let route_resp =
        handle_jsonrpc_line(&route_req.to_string(), &defaults, &crate::dispatch_command)
            .expect("route resp");
    assert_eq!(
        route_resp["result"]["structuredContent"]["steps"],
        json!(["Network & internet"])
    );

    // Inline strict validate
    let val_req = json!({
        "jsonrpc": "2.0",
        "id": 22,
        "method": "tools/call",
        "params": {
            "name": "phone_map_validate",
            "arguments": { "map": sample_map, "strict": true }
        }
    });
    let val_resp = handle_jsonrpc_line(&val_req.to_string(), &defaults, &crate::dispatch_command)
        .expect("val resp");
    assert_eq!(val_resp["result"]["structuredContent"]["valid"], true);

    // Passing `path` to ANY phone_map_* MCP tool fails closed with JSON-RPC -32602 (never reads disk)
    let tmp = tempfile::tempdir().expect("tempdir");
    let json_path = tmp.path().join("ok.json");
    std::fs::write(&json_path, sample_map.to_string()).expect("write json");

    for (idx, (tool_name, args)) in [
        (
            "phone_map_show",
            json!({ "path": json_path.to_string_lossy() }),
        ),
        (
            "phone_map_route",
            json!({ "path": json_path.to_string_lossy(), "to": "Network & internet" }),
        ),
        (
            "phone_map_validate",
            json!({ "path": json_path.to_string_lossy(), "strict": true }),
        ),
        (
            "phone_map_validate",
            json!({ "map": sample_map, "path": "/etc/passwd" }),
        ),
        ("phone_map_show", json!({ "path": Value::Null })),
    ]
    .into_iter()
    .enumerate()
    {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 30 + idx,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args
            }
        });
        let resp = handle_jsonrpc_line(&req.to_string(), &defaults, &crate::dispatch_command)
            .expect("rpc error resp");
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected -32602 for {tool_name}, got: {resp}"
        );
        let msg = resp["error"]["message"].as_str().expect("error message");
        assert!(
            msg.contains("inline 'map' JSON only") && msg.contains("does not read host files"),
            "unexpected -32602 message: {msg}"
        );
        assert!(resp.get("result").is_none());
    }

    // Validation diagnostics over MCP never echo raw secrets or PII
    let leaky_map = json!({
        "schemaVersion": 1,
        "platform": "sk-secretplatform123456",
        "sanitized": true,
        "sk-hiddenkey1234567890": "value",
        "screens": [
            {
                "key": "alice@example.com",
                "app": "com.example.app",
                "title": "Bearer secretTokenValue999999",
                "layout": "list",
                "controls": []
            }
        ],
        "edges": [
            {
                "from": "ghp_secretEdgeFrom12345678",
                "app": "com.example.app",
                "action": { "verb": "tap", "kind": "xoxb-secretkind12345678", "value": "Go" },
                "to": "4111-1111-1111-1111",
                "count": 1
            }
        ]
    });
    let leaky_req = json!({
        "jsonrpc": "2.0",
        "id": 40,
        "method": "tools/call",
        "params": {
            "name": "phone_map_validate",
            "arguments": { "map": leaky_map, "strict": true }
        }
    });
    let leaky_resp =
        handle_jsonrpc_line(&leaky_req.to_string(), &defaults, &crate::dispatch_command)
            .expect("leaky resp");
    let encoded_resp = leaky_resp.to_string();
    for raw_secret in [
        "sk-secretplatform123456",
        "sk-hiddenkey1234567890",
        "alice@example.com",
        "secretTokenValue999999",
        "ghp_secretEdgeFrom12345678",
        "xoxb-secretkind12345678",
        "4111-1111-1111-1111",
    ] {
        assert!(
            !encoded_resp.contains(raw_secret),
            "validation response leaked raw sensitive value {raw_secret}: {encoded_resp}"
        );
    }

    // Serde schema mismatch errors also must not echo raw string values
    let bad_type_req = json!({
        "jsonrpc": "2.0",
        "id": 41,
        "method": "tools/call",
        "params": {
            "name": "phone_map_validate",
            "arguments": {
                "map": { "schemaVersion": "top-secret-raw-token-value", "platform": "android" },
                "strict": true
            }
        }
    });
    let bad_type_resp = handle_jsonrpc_line(
        &bad_type_req.to_string(),
        &defaults,
        &crate::dispatch_command,
    )
    .expect("bad type resp");
    assert!(
        !bad_type_resp
            .to_string()
            .contains("top-secret-raw-token-value"),
        "serde error leaked raw string value: {bad_type_resp}"
    );

    // Direct CLI `phone map validate <path> --strict` still works on regular files
    let cli_parsed = parse_args(&s(&[
        "map",
        "validate",
        json_path.to_str().expect("utf8"),
        "--strict",
    ]))
    .expect("parse cli validate");
    let cli_out =
        crate::dispatch_command(&cli_parsed.global, &cli_parsed.command).expect("cli validate");
    assert_eq!(cli_out.exit_code, crate::output::EXIT_OK);
    assert_eq!(cli_out.json["valid"], true);

    // Mutating map/walk commands are NOT exposed as MCP tools
    assert!(parse_mcp_tool_call("phone_map_sanitize", &json!({}), &defaults).is_err());
    assert!(parse_mcp_tool_call("phone_walk", &json!({}), &defaults).is_err());
}

#[test]
fn starter_app_maps_and_contributor_docs_pass_strict_checks() {
    use crate::map::{
        app_map_key, load_map_from_path, resolve_map_route, validate_app_map_json, AppMapRouteQuery,
    };

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let pkg_dir = manifest_dir
        .join("..")
        .join("..")
        .join("packages")
        .join("phone-cli");
    if !pkg_dir.is_dir() {
        return;
    }

    // Starter sanitized maps pass raw-JSON strict validation (no unknown fields + exact SHA-256 keys)
    for (slug, app, target, expected_steps) in [
        (
            "android-settings",
            "com.android.settings",
            "Internet",
            vec!["Network & internet", "Internet"],
        ),
        (
            "ios-settings",
            "com.apple.Preferences",
            "Software Update",
            vec!["General", "Software Update"],
        ),
    ] {
        let map_path = pkg_dir.join("app_maps").join(slug).join("app-map.json");
        let raw_text = std::fs::read_to_string(&map_path).expect("read starter map");
        let raw_val: Value = serde_json::from_str(&raw_text).expect("parse starter json");
        let report = validate_app_map_json(&raw_val, true);
        assert!(
            report.valid,
            "starter map {slug} failed strict validation: {:?}",
            report.errors
        );
        let map = load_map_from_path(&map_path, true).expect("load starter map");
        for screen in &map.screens {
            assert_eq!(
                screen.key,
                app_map_key(&screen.app, &screen.title, &screen.layout),
                "key mismatch on {slug} screen {}",
                screen.title
            );
        }
        let route = resolve_map_route(
            &map,
            &AppMapRouteQuery {
                target: target.to_string(),
                app: app.to_string(),
                from_title: None,
                app_names: Vec::new(),
                max_depth: Some(4),
            },
        )
        .expect("starter route");
        assert_eq!(route, expected_steps);
    }

    // Single-catalog contributor files exist and obey zero em/en dash and connection rules
    for rel in ["CLA.md", ".clabot", "CONTRIBUTING.md", "app_maps/SCHEMA.md"] {
        let p = pkg_dir.join(rel);
        assert!(p.is_file(), "missing {}", p.display());
        let text = std::fs::read_to_string(&p).expect("read doc");
        assert!(!text.contains('\u{2014}'), "em dash in {rel}");
        assert!(!text.contains('\u{2013}'), "en dash in {rel}");
        assert!(
            !text.to_ascii_lowercase().contains("usb only"),
            "forbidden phrase in {rel}"
        );
    }
    let contributing =
        std::fs::read_to_string(pkg_dir.join("CONTRIBUTING.md")).expect("read contributing");
    assert!(
        !contributing.contains("phone map validate app_maps/<app>/"),
        "CONTRIBUTING.md bash snippet must not contain unquoted <app> redirection"
    );
}

#[test]
fn walk_candidates_resolve_android_clickable_row_containers_and_skip_switch_rows() {
    use crate::map::fingerprint_snapshot;
    use crate::walk::inspect_walk_candidates;
    use lusor_drivers::uiautomator::parse_uiautomator_hierarchy;
    use lusor_format::{format_elements, FormatOptions};
    use std::collections::HashSet;

    let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="com.android.settings:id/recycler_view" class="androidx.recyclerview.widget.RecyclerView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="true" focused="false" scrollable="true" long-clickable="false" password="false" selected="false" bounds="[0,700][1080,2300]">
    <node index="0" text="" resource-id="" class="android.widget.LinearLayout" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,700][1080,900]">
      <node index="0" text="Network &amp; internet" resource-id="android:id/title" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[180,740][600,810]" />
      <node index="1" text="Mobile, Wi-Fi, hotspot" resource-id="android:id/summary" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[180,820][600,870]" />
    </node>
    <node index="1" text="" resource-id="" class="android.widget.LinearLayout" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[0,900][1080,1100]">
      <node index="0" text="Airplane mode" resource-id="android:id/title" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[180,940][600,1010]" />
      <node index="1" text="" resource-id="android:id/switch_widget" class="android.widget.Switch" package="com.android.settings" content-desc="" checkable="true" checked="false" clickable="true" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[900,940][1020,1040]" />
    </node>
  </node>
</hierarchy>"#;

    let parsed = parse_uiautomator_hierarchy(xml, Some(ScreenSize::new(1080, 2400)));
    let formatted = format_elements(&parsed.nodes, &FormatOptions::default());
    let elements: Vec<InteractElement> = parsed
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut el = InteractElement::from_structured_node(n);
            el.r#ref = Some(format!("e{i}"));
            el
        })
        .collect();
    let snap = SnapshotScreen {
        seq: 1,
        size: Some(ScreenSize::new(1080, 2400)),
        app: Some("com.android.settings".to_string()),
        elements,
        formatted: Some(formatted.elements),
    };

    let fp = fingerprint_snapshot(&snap);
    assert!(fp.controls.contains(&"Network & internet".to_string()));

    let visited = HashSet::new();
    let (candidates, skipped) = inspect_walk_candidates(&snap, &fp.key, &visited);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].label, "Network & internet");
    assert_eq!(candidates[0].r#ref, "e1");
    assert!(skipped
        .iter()
        .any(|s| s.label == "Airplane mode" && s.reason == "contains:switch"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn walk_replay_aborts_on_wrong_screen_wrong_app_denylist_or_switch_control() {
    use crate::map::{app_map_key, write_json_atomic, AppMapAction, AppMapEdge, AppMapScreen};
    use crate::walk::{
        execute_walk, VisitedAction, WalkCheckpoint, WalkRouteStep, WalkRunConfig,
        WALK_CHECKPOINT_VERSION,
    };
    use std::collections::BTreeMap;
    use std::time::Duration;

    struct StaticReplayBackend {
        app: String,
        elements: Vec<InteractElement>,
        taps: Vec<Point>,
    }

    impl InteractBackend for StaticReplayBackend {
        fn platform(&self) -> Platform {
            Platform::Android
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some(self.app.clone()),
                elements: self.elements.clone(),
                formatted: None,
            })
        }
        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.push(point);
            Ok(())
        }
        fn type_text(&mut self, _t: &str, _c: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_value(&mut self, _f: Frame, _v: &str) -> Result<(), String> {
            Ok(())
        }
        fn swipe(&mut self, _s: Point, _e: Point, _d: u32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _kc: Option<u32>) -> Result<(), String> {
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
        fn open_app(&mut self, _a: &str, _act: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    let mk = |text: &str, class: &str, id: &str, y: i32| InteractElement {
        r#ref: None,
        frame: [40, y, 900, 80],
        text: Some(text.to_string()),
        desc: None,
        id: Some(id.to_string()),
        class: class.to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    };

    let root_app = "com.android.settings";
    let k_root = app_map_key(root_app, "Settings", "button,text|net,title");
    let k_net = app_map_key(root_app, "Network", "button,text|title,wifi");
    let tmp = tempfile::tempdir().expect("tempdir");

    // Case 1: Wrong app/screen on replay (screen has matching "Network" button, but wrong app/title)
    let cp_wrong_screen = tmp.path().join("cp_wrong_screen.json");
    let mut depths = BTreeMap::new();
    depths.insert(k_root.clone(), 0);
    depths.insert(k_net.clone(), 1);
    let mut routes = BTreeMap::new();
    routes.insert(
        k_net.clone(),
        vec![WalkRouteStep {
            from_key: k_root.clone(),
            from_app: root_app.to_string(),
            from_title: "Settings".to_string(),
            label: "Network".to_string(),
        }],
    );
    write_json_atomic(
        &cp_wrong_screen,
        &WalkCheckpoint {
            version: WALK_CHECKPOINT_VERSION,
            platform: "android".to_string(),
            app: Some(root_app.to_string()),
            root_screen_key: Some(k_root.clone()),
            screens: vec![
                AppMapScreen {
                    key: k_root.clone(),
                    app: root_app.to_string(),
                    title: "Settings".to_string(),
                    layout: "button,text|net,title".to_string(),
                    controls: vec!["Network".to_string()],
                },
                AppMapScreen {
                    key: k_net.clone(),
                    app: root_app.to_string(),
                    title: "Network".to_string(),
                    layout: "button,text|title,wifi".to_string(),
                    controls: vec!["Wi-Fi".to_string()],
                },
            ],
            edges: vec![AppMapEdge {
                from: k_root.clone(),
                app: root_app.to_string(),
                action: AppMapAction {
                    verb: "tap".to_string(),
                    kind: "label".to_string(),
                    value: "Network".to_string(),
                },
                to: k_net.clone(),
                count: 1,
            }],
            visited_actions: vec![VisitedAction {
                screen_key: k_root.clone(),
                label: "network".to_string(),
            }],
            screen_depths: depths.clone(),
            routes_from_root: routes,
            steps_taken: 1,
        },
    )
    .expect("write wrong-screen checkpoint");

    // Wrong app (`com.other.bank`) showing a button with the exact same "Network" label;
    // mark that button already visited on the wrong-app screen so execute_walk must attempt
    // replay toward k_net, and verify replay aborts with zero taps.
    let k_bank = app_map_key(
        "com.other.bank",
        "Confirm Transfer",
        "button,text|net,title",
    );
    let mut bank_depths = depths.clone();
    bank_depths.insert(k_bank.clone(), 3);
    let cp_wrong_app = tmp.path().join("cp_wrong_app.json");
    write_json_atomic(
        &cp_wrong_app,
        &WalkCheckpoint {
            version: WALK_CHECKPOINT_VERSION,
            platform: "android".to_string(),
            app: Some(root_app.to_string()),
            root_screen_key: Some(k_root.clone()),
            screens: vec![
                AppMapScreen {
                    key: k_root.clone(),
                    app: root_app.to_string(),
                    title: "Settings".to_string(),
                    layout: "button,text|net,title".to_string(),
                    controls: vec!["Network".to_string()],
                },
                AppMapScreen {
                    key: k_net.clone(),
                    app: root_app.to_string(),
                    title: "Network".to_string(),
                    layout: "button,text|title,wifi".to_string(),
                    controls: vec!["Wi-Fi".to_string()],
                },
            ],
            edges: vec![],
            visited_actions: vec![VisitedAction {
                screen_key: k_bank,
                label: "network".to_string(),
            }],
            screen_depths: bank_depths,
            routes_from_root: {
                let mut r = BTreeMap::new();
                r.insert(
                    k_net.clone(),
                    vec![WalkRouteStep {
                        from_key: k_root.clone(),
                        from_app: root_app.to_string(),
                        from_title: "Settings".to_string(),
                        label: "Network".to_string(),
                    }],
                );
                r
            },
            steps_taken: 1,
        },
    )
    .expect("write wrong-app checkpoint");

    let wrong_app_backend = StaticReplayBackend {
        app: "com.other.bank".to_string(),
        elements: vec![
            mk(
                "Confirm Transfer",
                "android.widget.TextView",
                "com.other.bank:id/title",
                60,
            ),
            mk(
                "Network",
                "android.widget.Button",
                "com.other.bank:id/net",
                200,
            ),
        ],
        taps: Vec::new(),
    };
    let mut engine = InteractEngine::new(wrong_app_backend);
    let out_wrong_app = execute_walk(
        &mut engine,
        &WalkRunConfig {
            app: Some(root_app.to_string()),
            max_steps: 2,
            max_depth: 3,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(cp_wrong_app),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("walk on wrong app");
    assert_eq!(out_wrong_app.steps_this_run, 0);
    assert!(
        engine.backend().taps.is_empty(),
        "replay must never tap when device is in a different app"
    );

    // Wrong screen within the same app ("Billing" instead of "Settings") with a Switch/denylisted controls
    let wrong_screen_no_cands = StaticReplayBackend {
        app: root_app.to_string(),
        elements: vec![
            mk(
                "Billing",
                "android.widget.TextView",
                "com.android.settings:id/title",
                60,
            ),
            mk(
                "Delete account",
                "android.widget.Button",
                "com.android.settings:id/del",
                200,
            ),
            mk(
                "Network",
                "android.widget.Switch",
                "com.android.settings:id/net",
                320,
            ),
        ],
        taps: Vec::new(),
    };
    let mut engine_wrong_screen = InteractEngine::new(wrong_screen_no_cands);
    let out_ws = execute_walk(
        &mut engine_wrong_screen,
        &WalkRunConfig {
            app: Some(root_app.to_string()),
            max_steps: 2,
            max_depth: 3,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(cp_wrong_screen.clone()),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("walk wrong screen");
    assert_eq!(out_ws.steps_this_run, 0);
    assert!(
        engine_wrong_screen.backend().taps.is_empty(),
        "replay must never tap on wrong screen or switch"
    );

    // Case 2: Expected screen identity matches (same app + title "Settings"),
    // but the live control with matching label is now a Switch (mutating) -> abort with 0 taps
    let switch_replay_backend = StaticReplayBackend {
        app: root_app.to_string(),
        elements: vec![
            mk(
                "Settings",
                "android.widget.TextView",
                "com.android.settings:id/title",
                60,
            ),
            mk(
                "Network",
                "android.widget.Switch",
                "com.android.settings:id/net",
                200,
            ),
        ],
        taps: Vec::new(),
    };
    let mut engine_switch = InteractEngine::new(switch_replay_backend);
    let out_sw = execute_walk(
        &mut engine_switch,
        &WalkRunConfig {
            app: Some(root_app.to_string()),
            max_steps: 2,
            max_depth: 3,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(cp_wrong_screen),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("walk switch replay");
    assert_eq!(out_sw.steps_this_run, 0);
    assert!(
        engine_switch.backend().taps.is_empty(),
        "replay must abort when matching live control is a Switch"
    );

    // Case 3: Tampered checkpoint route step targets a denylisted label ("Delete account") -> 0 taps
    let cp_tampered = tmp.path().join("cp_tampered.json");
    let mut tampered_routes = BTreeMap::new();
    tampered_routes.insert(
        k_net.clone(),
        vec![WalkRouteStep {
            from_key: k_root.clone(),
            from_app: root_app.to_string(),
            from_title: "Settings".to_string(),
            label: "Delete account".to_string(),
        }],
    );
    write_json_atomic(
        &cp_tampered,
        &WalkCheckpoint {
            version: WALK_CHECKPOINT_VERSION,
            platform: "android".to_string(),
            app: Some(root_app.to_string()),
            root_screen_key: Some(k_root.clone()),
            screens: vec![
                AppMapScreen {
                    key: k_root.clone(),
                    app: root_app.to_string(),
                    title: "Settings".to_string(),
                    layout: "button,text|del,title".to_string(),
                    controls: vec![],
                },
                AppMapScreen {
                    key: k_net,
                    app: root_app.to_string(),
                    title: "Network".to_string(),
                    layout: "button,text|title".to_string(),
                    controls: vec![],
                },
            ],
            edges: vec![],
            visited_actions: vec![],
            screen_depths: depths,
            routes_from_root: tampered_routes,
            steps_taken: 1,
        },
    )
    .expect("write tampered checkpoint");

    let denylist_replay_backend = StaticReplayBackend {
        app: root_app.to_string(),
        elements: vec![
            mk(
                "Settings",
                "android.widget.TextView",
                "com.android.settings:id/title",
                60,
            ),
            mk(
                "Delete account",
                "android.widget.Button",
                "com.android.settings:id/del",
                200,
            ),
        ],
        taps: Vec::new(),
    };
    let mut engine_deny = InteractEngine::new(denylist_replay_backend);
    let out_deny = execute_walk(
        &mut engine_deny,
        &WalkRunConfig {
            app: Some(root_app.to_string()),
            max_steps: 2,
            max_depth: 3,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(cp_tampered),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect("walk tampered denylist");
    assert_eq!(out_deny.steps_this_run, 0);
    assert!(
        engine_deny.backend().taps.is_empty(),
        "replay must never tap denylisted control from tampered checkpoint"
    );
}

#[test]
fn write_json_atomic_enforces_owner_only_0600_and_refuses_symlinks() {
    use crate::map::write_json_atomic;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path().join("private-map.json");
    write_json_atomic(&dest, &json!({ "ok": true })).expect("atomic write new");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&dest)
            .expect("stat new")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "new atomic file must be 0o600, got {mode:o}");

        // Overwriting an existing private 0o600 file preserves 0o600 (never widens)
        write_json_atomic(&dest, &json!({ "ok": 2 })).expect("atomic overwrite private");
        let mode_after = std::fs::metadata(&dest)
            .expect("stat overwrite")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_after, 0o600,
            "replaced atomic file must stay 0o600, got {mode_after:o}"
        );

        // Overwriting a wider 0o644 file tightens replacement to 0o600
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
        write_json_atomic(&dest, &json!({ "ok": 3 })).expect("atomic tighten");
        let mode_tight = std::fs::metadata(&dest)
            .expect("stat tight")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode_tight, 0o600);

        // Symlink destination is refused without touching target
        let target = tmp.path().join("real-target.json");
        std::fs::write(&target, "{\"untouched\":true}\n").expect("write target");
        let link = tmp.path().join("symlink-dest.json");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        let err = write_json_atomic(&link, &json!({ "evil": true }))
            .expect_err("symlink destination must fail");
        assert_eq!(err.code, "unsafe_path");
        assert_eq!(
            std::fs::read_to_string(&target).expect("read target"),
            "{\"untouched\":true}\n"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn walk_resume_rejects_unsupported_version_and_platform_mismatch_before_device_actions() {
    use crate::walk::{execute_walk, load_walk_checkpoint, WalkRunConfig};
    use std::time::Duration;

    struct CountingBackend {
        platform: Platform,
        device_calls: usize,
    }

    impl InteractBackend for CountingBackend {
        fn platform(&self) -> Platform {
            self.platform
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            self.device_calls += 1;
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.android.settings".to_string()),
                elements: Vec::new(),
                formatted: None,
            })
        }
        fn tap(&mut self, _p: Point) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn type_text(&mut self, _t: &str, _c: bool) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn set_value(&mut self, _f: Frame, _v: &str) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn swipe(&mut self, _s: Point, _e: Point, _d: u32) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _kc: Option<u32>) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn back(&mut self) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn home(&mut self) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn recent(&mut self) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
        fn open_app(&mut self, _a: &str, _act: Option<&str>) -> Result<(), String> {
            self.device_calls += 1;
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");

    // Unsupported version (2) rejected before any device call
    let bad_ver = tmp.path().join("cp_v2.json");
    std::fs::write(&bad_ver, r#"{"version":2,"platform":"android"}"#).expect("write v2");
    assert_eq!(
        load_walk_checkpoint(&bad_ver)
            .expect_err("v2 must fail")
            .code,
        "unsupported_checkpoint_version"
    );
    let mut engine_v2 = InteractEngine::new(CountingBackend {
        platform: Platform::Android,
        device_calls: 0,
    });
    let err_v2 = execute_walk(
        &mut engine_v2,
        &WalkRunConfig {
            app: Some("settings".to_string()),
            max_steps: 5,
            max_depth: 2,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(bad_ver),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect_err("execute_walk must reject v2 checkpoint");
    assert_eq!(err_v2.code, "unsupported_checkpoint_version");
    assert_eq!(engine_v2.backend().device_calls, 0);

    // Missing version (defaults to 0) rejected
    let missing_ver = tmp.path().join("cp_missing_ver.json");
    std::fs::write(&missing_ver, r#"{"platform":"android"}"#).expect("write missing ver");
    assert_eq!(
        load_walk_checkpoint(&missing_ver)
            .expect_err("missing version must fail")
            .code,
        "unsupported_checkpoint_version"
    );

    // Platform mismatch (iOS checkpoint resumed on Android device) rejected before any device call
    let ios_cp = tmp.path().join("cp_ios.json");
    std::fs::write(&ios_cp, r#"{"version":1,"platform":"ios"}"#).expect("write ios cp");
    let mut engine_plat = InteractEngine::new(CountingBackend {
        platform: Platform::Android,
        device_calls: 0,
    });
    let err_plat = execute_walk(
        &mut engine_plat,
        &WalkRunConfig {
            app: Some("settings".to_string()),
            max_steps: 5,
            max_depth: 2,
            out_path: None,
            checkpoint_path: None,
            resume_path: Some(ios_cp),
            sanitize: false,
            dry_run: false,
            settle_delay: Duration::ZERO,
        },
    )
    .expect_err("execute_walk must reject platform mismatch");
    assert_eq!(err_plat.code, "checkpoint_platform_mismatch");
    assert_eq!(engine_plat.backend().device_calls, 0);
}

#[test]
fn map_strict_validation_rejects_unknown_fields_and_non_canonical_keys() {
    use crate::map::{app_map_key, validate_app_map_json};

    let k1 = app_map_key("com.example.app", "Home", "button,text");
    let k2 = app_map_key("com.example.app", "Detail", "text");

    let with_unknowns = json!({
        "schemaVersion": 1,
        "app": "com.example.app",
        "platform": "android",
        "sanitized": true,
        "extraTop": "hidden",
        "screens": [
            {
                "key": k1,
                "app": "com.example.app",
                "title": "Home",
                "layout": "button,text",
                "controls": ["Open"],
                "extraScreen": 123
            },
            {
                "key": k2,
                "app": "com.example.app",
                "title": "Detail",
                "layout": "text",
                "controls": []
            }
        ],
        "edges": [
            {
                "from": k1,
                "app": "com.example.app",
                "action": {
                    "verb": "tap",
                    "kind": "label",
                    "value": "Open",
                    "extraAction": true
                },
                "to": k2,
                "count": 1,
                "extraEdge": "meta"
            }
        ]
    });

    // Non-strict allows extra metadata fields for legacy compatibility
    let non_strict = validate_app_map_json(&with_unknowns, false);
    assert!(
        non_strict.valid,
        "non-strict should tolerate extra fields: {:?}",
        non_strict.errors
    );

    // Strict rejects unknown fields at all 4 nesting levels
    let strict = validate_app_map_json(&with_unknowns, true);
    assert!(!strict.valid);
    let paths: Vec<&str> = strict.errors.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"$.extraTop"), "paths={paths:?}");
    assert!(paths.contains(&"screens[0].extraScreen"), "paths={paths:?}");
    assert!(paths.contains(&"edges[0].extraEdge"), "paths={paths:?}");
    assert!(
        paths.contains(&"edges[0].action.extraAction"),
        "paths={paths:?}"
    );
    assert!(strict.errors.iter().all(|e| e.code == "unknown_field"));

    // Strict rejects stale / non-canonical screen key
    let stale_key = json!({
        "schemaVersion": 1,
        "app": "com.example.app",
        "platform": "android",
        "sanitized": true,
        "screens": [
            {
                "key": "k00000000000000000000000000000000",
                "app": "com.example.app",
                "title": "Home",
                "layout": "button,text",
                "controls": []
            }
        ],
        "edges": []
    });
    let stale_report = validate_app_map_json(&stale_key, true);
    assert!(!stale_report.valid);
    assert!(stale_report
        .errors
        .iter()
        .any(|e| e.code == "non_canonical_screen_key" && e.path == "screens[0].key"));
}

#[test]
fn walk_rejects_overlapping_out_checkpoint_and_resume_paths() {
    use crate::walk::{execute_walk, WalkRunConfig};
    use std::time::Duration;

    let tmp = tempfile::tempdir().expect("tempdir");
    let sub = tmp.path().join("sub");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    let map_file = tmp.path().join("walk.json");
    let dotted = sub.join("..").join("walk.json");

    // CLI parser rejects --out == --checkpoint and --out == --resume (including relative/parent forms)
    for bad in [
        vec!["walk", "--out", "walk.json", "--checkpoint", "./walk.json"],
        vec!["walk", "--out", "walk.json", "--resume", "./walk.json"],
        vec![
            "walk",
            "--out",
            map_file.to_str().expect("utf8"),
            "--checkpoint",
            dotted.to_str().expect("utf8"),
        ],
        vec![
            "walk",
            "--out",
            map_file.to_str().expect("utf8"),
            "--resume",
            dotted.to_str().expect("utf8"),
        ],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("should reject {bad:?}"));
        assert_eq!(err.code, "overlapping_paths");
    }

    // Sharing --checkpoint and --resume while using a distinct --out is allowed
    assert!(parse_args(&s(&[
        "walk",
        "--checkpoint",
        "cp.json",
        "--resume",
        "./cp.json",
        "--out",
        "final.json",
    ]))
    .is_ok());

    // Direct execute_walk also rejects overlapping paths (including via symlinked parent dir)
    #[cfg(unix)]
    {
        let link_dir = tmp.path().join("link_dir");
        std::os::unix::fs::symlink(&sub, &link_dir).expect("symlink dir");
        let out_via_real = sub.join("state.json");
        let cp_via_link = link_dir.join("state.json");
        let mut engine = InteractEngine::new(MockBackend::sample_android());
        let err = execute_walk(
            &mut engine,
            &WalkRunConfig {
                app: None,
                max_steps: 1,
                max_depth: 1,
                out_path: Some(out_via_real),
                checkpoint_path: Some(cp_via_link),
                resume_path: None,
                sanitize: false,
                dry_run: false,
                settle_delay: Duration::ZERO,
            },
        )
        .expect_err("overlapping symlinked parent paths must fail");
        assert_eq!(err.code, "overlapping_paths");
    }
}

#[cfg(unix)]
#[test]
fn walk_rejects_symlink_parent_dotdot_overlap() {
    use crate::walk::validate_walk_output_paths;

    let tmp = tempfile::tempdir().expect("tempdir");
    let real_dir = tmp.path().join("real");
    let real_sub = real_dir.join("sub");
    std::fs::create_dir_all(&real_sub).expect("mkdir real/sub");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real_sub, &link).expect("symlink link -> real/sub");

    let out_real = real_dir.join("new.json");
    let via_link_dotdot = link.join("..").join("new.json");

    // Both --checkpoint and --resume through `link/../new.json` resolve to `real/new.json`
    let cp_err = validate_walk_output_paths(Some(&out_real), Some(&via_link_dotdot), None)
        .expect_err("checkpoint link/../new.json must collide with real/new.json");
    assert_eq!(cp_err.code, "overlapping_paths");

    let res_err = validate_walk_output_paths(Some(&out_real), None, Some(&via_link_dotdot))
        .expect_err("resume link/../new.json must collide with real/new.json");
    assert_eq!(res_err.code, "overlapping_paths");

    for flag in ["--checkpoint", "--resume"] {
        let cli_err = parse_args(&s(&[
            "walk",
            flag,
            via_link_dotdot.to_str().expect("utf8"),
            "--out",
            out_real.to_str().expect("utf8"),
        ]))
        .expect_err("CLI must reject symlink/.. overlap");
        assert_eq!(cli_err.code, "overlapping_paths");
    }

    // Non-overlapping paths are accepted (tmp/new.json != real/new.json, real/other.json != real/new.json)
    let root_new = tmp.path().join("new.json");
    let real_other = real_dir.join("other.json");
    assert!(validate_walk_output_paths(Some(&root_new), Some(&via_link_dotdot), None).is_ok());
    assert!(validate_walk_output_paths(Some(&real_other), Some(&via_link_dotdot), None).is_ok());
    assert!(validate_walk_output_paths(Some(&real_other), None, Some(&via_link_dotdot)).is_ok());
}

struct MockLiveDevice {
    device_id: String,
    driver_name: String,
    engine: InteractEngine<MockLiveBackend>,
    frame_png: Vec<u8>,
    last_screen_size: Option<ScreenSize>,
    actions_log: Arc<Mutex<Vec<String>>>,
}

struct MockLiveBackend {
    platform: Platform,
    screen_size: ScreenSize,
    app_name: String,
    elements: Vec<InteractElement>,
    actions_log: Arc<Mutex<Vec<String>>>,
}

impl InteractBackend for MockLiveBackend {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        Ok(RawScreen {
            size: Some(self.screen_size),
            app: Some(self.app_name.clone()),
            elements: self.elements.clone(),
            formatted: None,
        })
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push(format!("tap:{},{}", point.x, point.y));
        Ok(())
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push(format!("type:{text}:clear={clear}"));
        Ok(())
    }

    fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
        Err("set_value unsupported in mock".to_string())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.actions_log.lock().expect("log lock").push(format!(
            "swipe:{},{}->{},{}:{duration_ms}",
            start.x, start.y, end.x, end.y
        ));
        Ok(())
    }

    fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
        self.actions_log.lock().expect("log lock").push(format!(
            "key:{:?}:{:?}",
            key.unwrap_or(""),
            key_code
        ));
        Ok(())
    }

    fn back(&mut self) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push("back".to_string());
        Ok(())
    }

    fn home(&mut self) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push("home".to_string());
        Ok(())
    }

    fn recent(&mut self) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push("recent".to_string());
        Ok(())
    }

    fn open_app(&mut self, app: &str, _activity: Option<&str>) -> Result<(), String> {
        self.actions_log
            .lock()
            .expect("log lock")
            .push(format!("open:{app}"));
        Ok(())
    }
}

impl MockLiveDevice {
    fn sample_android(log: Arc<Mutex<Vec<String>>>) -> Self {
        let sample = MockBackend::sample_android();
        let backend = MockLiveBackend {
            platform: Platform::Android,
            screen_size: ScreenSize::new(1080, 2400),
            app_name: sample.app_name,
            elements: sample.screen_elements,
            actions_log: Arc::clone(&log),
        };
        Self {
            device_id: "emulator-5554".to_string(),
            driver_name: "adb".to_string(),
            engine: InteractEngine::new(backend),
            frame_png: vec![
                0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            ],
            last_screen_size: Some(ScreenSize::new(1080, 2400)),
            actions_log: log,
        }
    }

    fn sample_ios_retina(log: Arc<Mutex<Vec<String>>>) -> Self {
        let backend = MockLiveBackend {
            platform: Platform::Ios,
            screen_size: ScreenSize::new(390, 844),
            app_name: "com.apple.Preferences".to_string(),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [16, 120, 358, 44],
                text: Some("Wi-Fi".to_string()),
                desc: None,
                id: Some("WIFI".to_string()),
                class: "XCUIElementTypeCell".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            }],
            actions_log: Arc::clone(&log),
        };
        Self {
            device_id: "00008110-001A2B3C".to_string(),
            driver_name: "native".to_string(),
            engine: InteractEngine::new(backend),
            frame_png: vec![
                0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0xDE, 0xAD, 0xBE, 0xEF,
            ],
            last_screen_size: Some(ScreenSize::new(390, 844)),
            actions_log: log,
        }
    }
}

impl crate::live::LiveDevice for MockLiveDevice {
    fn platform(&self) -> Platform {
        self.engine.platform()
    }

    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn driver_name(&self) -> &str {
        &self.driver_name
    }

    fn screen_size(&self) -> Option<ScreenSize> {
        self.last_screen_size
    }

    fn capture_frame(&mut self) -> Result<Vec<u8>, CliError> {
        Ok(self.frame_png.clone())
    }

    fn snapshot(&mut self) -> Result<SnapshotScreen, CliError> {
        let snap = self.engine.state().map_err(map_interact_error)?;
        if snap.size.is_some() {
            self.last_screen_size = snap.size;
        }
        let _ = &self.actions_log;
        Ok(snap)
    }

    fn perform_action(
        &mut self,
        action: &crate::live::LiveAction,
    ) -> Result<crate::live::LiveActionOutcome, CliError> {
        crate::live::execute_live_action_on_engine(&mut self.engine, action)
    }
}

fn send_raw_http(port: u16, raw_request: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback live");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("set timeout");
    stream
        .write_all(raw_request.as_bytes())
        .expect("write raw request");
    stream.flush().expect("flush");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response must include header/body separator");
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let body = response[split + 4..].to_vec();
    (status, head, body)
}

#[test]
fn live_cli_parsing_interval_validation_and_cloud_rejection() {
    let default_live = parse_args(&s(&["live"])).expect("parse default live");
    assert_eq!(
        default_live.command,
        Command::Live(crate::cli::LiveSpec {
            port: None,
            interval_ms: 500,
            read_only: false,
            open: false,
        })
    );

    let custom_live = parse_args(&s(&[
        "live",
        "--port",
        "0",
        "--interval-ms",
        "100",
        "--read-only",
        "--open",
    ]))
    .expect("parse custom live");
    assert_eq!(
        custom_live.command,
        Command::Live(crate::cli::LiveSpec {
            port: Some(0),
            interval_ms: 100,
            read_only: true,
            open: true,
        })
    );

    let eq_live =
        parse_args(&s(&["live", "--port=4123", "--interval-ms=10000"])).expect("parse equals live");
    assert_eq!(
        eq_live.command,
        Command::Live(crate::cli::LiveSpec {
            port: Some(4123),
            interval_ms: 10_000,
            read_only: false,
            open: false,
        })
    );

    for bad in [
        vec!["live", "--interval-ms", "0"],
        vec!["live", "--interval-ms", "99"],
        vec!["live", "--interval-ms", "10001"],
        vec!["live", "--interval-ms", "abc"],
        vec!["live", "--interval-ms", "500", "--interval-ms", "600"],
        vec!["live", "--port", "70000"],
        vec!["live", "--port", "abc"],
        vec!["live", "--port", "8080", "--port", "8081"],
        vec!["live", "extra-arg"],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("should reject {bad:?}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "bad_request");
    }

    let unknown = parse_args(&s(&["live", "--unknown"])).expect_err("unknown live flag");
    assert_eq!(unknown.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(unknown.code, "unsupported_option");

    let cloud_parsed = parse_args(&s(&["live", "--cloud"])).expect("parse live --cloud");
    let cloud_err = dispatch_command(&cloud_parsed.global, &cloud_parsed.command)
        .expect_err("live --cloud must fail");
    assert_eq!(cloud_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(cloud_err.code, "unsupported_mode");
    assert!(cloud_err.message.contains("Cloud Live View"));

    assert!(usage_for(None).contains("live [options]"));
    assert!(usage_for(Some("live")).contains("--read-only"));
}

#[test]
fn live_token_constant_time_shell_quoting_and_open_validation() {
    use crate::live::{
        constant_time_eq, generate_csrf_token, shell_quote_arg, validate_live_open_target,
    };

    let t1 = generate_csrf_token().expect("token 1");
    let t2 = generate_csrf_token().expect("token 2");
    assert_eq!(t1.len(), 64);
    assert!(t1
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    assert_ne!(t1, t2);

    assert!(constant_time_eq(t1.as_bytes(), t1.as_bytes()));
    assert!(!constant_time_eq(t1.as_bytes(), t2.as_bytes()));
    assert!(!constant_time_eq(b"abc", b"abcd"));

    assert_eq!(shell_quote_arg("settings"), "settings");
    assert_eq!(
        shell_quote_arg("com.android.settings"),
        "com.android.settings"
    );
    assert_eq!(
        shell_quote_arg("https://example.com"),
        "https://example.com"
    );
    assert_eq!(shell_quote_arg("hello world"), "'hello world'");
    assert_eq!(shell_quote_arg("it's ok"), "'it'\\''s ok'");
    assert_eq!(
        shell_quote_arg("https://example.com/q?a=1&b=2"),
        "'https://example.com/q?a=1&b=2'"
    );
    assert_eq!(shell_quote_arg(""), "''");

    assert_eq!(
        validate_live_open_target("settings", Platform::Android).expect("android alias"),
        "com.android.settings"
    );
    assert_eq!(
        validate_live_open_target("com.example.app", Platform::Android).expect("android pkg"),
        "com.example.app"
    );
    assert_eq!(
        validate_live_open_target("https://example.com", Platform::Android).expect("android url"),
        "https://example.com"
    );
    assert_eq!(
        validate_live_open_target("settings", Platform::Ios).expect("ios alias"),
        "com.apple.Preferences"
    );
    assert_eq!(
        validate_live_open_target("com.example.my-app", Platform::Ios).expect("ios bundle"),
        "com.example.my-app"
    );
    assert!(validate_live_open_target("tel:12345", Platform::Ios).is_err());
    assert!(validate_live_open_target("rm -rf /", Platform::Android).is_err());
    assert!(validate_live_open_target("javascript:alert(1)", Platform::Android).is_err());
    assert!(validate_live_open_target("bad\nvalue", Platform::Ios).is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn live_server_end_to_end_endpoints_actions_stale_ref_and_ios_logical_dims() {
    use crate::live::{LiveServer, LiveServerConfig};

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::clone(&log)),
        LiveServerConfig {
            port: None,
            interval_ms: 250,
            read_only: false,
        },
    )
    .expect("bind live server");
    let info = server.info().clone();
    let shutdown = server.shutdown_handle();
    let port = info.port;
    let token = info.token.clone();

    let ready_json = info.to_json_value();
    assert_eq!(ready_json["ok"], true);
    assert_eq!(ready_json["mode"], "local");
    assert_eq!(ready_json["platform"], "android");
    assert_eq!(ready_json["device"], "emulator-5554");
    assert_eq!(ready_json["driver"], "adb");
    assert_eq!(ready_json["port"], port);
    assert_eq!(ready_json["url"], format!("http://127.0.0.1:{port}/"));
    assert_eq!(ready_json["readOnly"], false);
    assert_eq!(ready_json["intervalMs"], 250);
    assert_eq!(ready_json["token"], token);

    let handle = thread::spawn(move || server.serve());

    // 1. GET / serves self-contained HTML with strict CSP and embedded token only
    let (status, head, html_bytes) = send_raw_http(
        port,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status, 200);
    let head_lower = head.to_ascii_lowercase();
    assert!(head_lower.contains("content-type: text/html; charset=utf-8"));
    assert!(head_lower.contains("cache-control: no-store"));
    assert!(head_lower.contains("x-frame-options: deny"));
    assert!(head_lower.contains("x-content-type-options: nosniff"));
    assert!(head_lower.contains("referrer-policy: no-referrer"));
    assert!(head_lower.contains("content-security-policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src blob: data:; connect-src 'self'; frame-ancestors 'none'"));
    let html = String::from_utf8(html_bytes).expect("utf8 html");
    assert!(html.contains(&format!(
        "<meta name=\"phone-live-token\" content=\"{token}\">"
    )));
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(!html.contains('\u{2014}'));

    // 2. GET /info with token + allowed Origin + Sec-Fetch-Site
    let (status, _, body) = send_raw_http(
        port,
        &format!(
            "GET /info HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(status, 200);
    let info_resp: Value = serde_json::from_slice(&body).expect("info json");
    assert_eq!(info_resp["ok"], true);
    assert_eq!(info_resp["platform"], "android");
    assert_eq!(info_resp["device"], "emulator-5554");
    assert_eq!(info_resp["driver"], "adb");
    assert_eq!(info_resp["readOnly"], false);
    assert_eq!(info_resp["intervalMs"], 250);
    assert_eq!(info_resp["screenWidth"], 1080);
    assert_eq!(info_resp["screenHeight"], 2400);

    // 3. GET /frame.png returns raw PNG bytes
    let (status, head, png_bytes) = send_raw_http(
        port,
        &format!(
            "GET /frame.png HTTP/1.1\r\n\
             Host: localhost:{port}\r\n\
             Origin: http://localhost:{port}\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(status, 200);
    assert!(head
        .to_ascii_lowercase()
        .contains("content-type: image/png"));
    assert!(head
        .to_ascii_lowercase()
        .contains("cache-control: no-store"));
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    // 4. GET /snapshot.json stamps seq=1 and e0..e2 with interactive counts
    let (status, _, body) = send_raw_http(
        port,
        &format!(
            "GET /snapshot.json HTTP/1.1\r\n\
             Host: [::1]:{port}\r\n\
             Origin: http://[::1]:{port}\r\n\
             Sec-Fetch-Site: none\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(status, 200);
    let snap: Value = serde_json::from_slice(&body).expect("snapshot json");
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["seq"], 1);
    assert_eq!(snap["app"], "com.android.settings");
    assert_eq!(snap["screenWidth"], 1080);
    assert_eq!(snap["screenHeight"], 2400);
    assert_eq!(snap["totalCount"], 3);
    assert_eq!(snap["interactiveCount"], 2);
    assert_eq!(snap["elements"][1]["ref"], "e1");
    assert_eq!(snap["elements"][1]["interactive"], true);

    let post_action = |payload: &Value| -> (u16, Value) {
        let encoded = serde_json::to_string(payload).expect("encode action");
        let req = format!(
            "POST /action HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {encoded}",
            encoded.len()
        );
        let (st, _, raw) = send_raw_http(port, &req);
        (st, serde_json::from_slice(&raw).expect("action json"))
    };

    // 5. Authenticated actions: tap ref, tap coords, type, swipe, scroll, press, open
    let (st, val) = post_action(&json!({ "action": "tap", "ref": "e1", "seq": 1 }));
    assert_eq!(st, 200);
    assert_eq!(val["ok"], true);
    assert_eq!(val["action"], "tap");
    assert_eq!(val["command"], "phone tap e1 --seq 1");

    // Stale ref after tap invalidated snapshot -> 409 carrying fresh screen
    let (st, stale) = post_action(&json!({ "action": "tap", "ref": "e1", "seq": 1 }));
    assert_eq!(st, 409);
    assert_eq!(stale["ok"], false);
    assert_eq!(stale["code"], "stale_ref");
    assert_eq!(stale["screen"]["ok"], true);
    assert_eq!(stale["screen"]["seq"], 2);
    assert_eq!(stale["screen"]["screenWidth"], 1080);

    let (st, val) = post_action(&json!({ "action": "tap", "x": 250, "y": 600 }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone tap 250 600");

    let (st, val) =
        post_action(&json!({ "action": "type", "text": "hello 'world'", "submit": true }));
    assert_eq!(st, 200);
    assert_eq!(
        val["command"],
        "phone type 'hello '\\''world'\\''' --submit"
    );

    // Refresh snapshot -> seq=3, then targeted type with ref + seq + clear
    let (st, _, body) = send_raw_http(
        port,
        &format!(
            "GET /snapshot.json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let fresh_snap: Value = serde_json::from_slice(&body).expect("fresh snap");
    let fresh_seq = fresh_snap["seq"].as_u64().expect("seq");
    let (st, val) = post_action(&json!({
        "action": "type",
        "text": "alice",
        "ref": "e2",
        "seq": fresh_seq,
        "clear": true,
    }));
    assert_eq!(st, 200);
    assert_eq!(
        val["command"],
        format!("phone type alice --ref e2 --seq {fresh_seq} --clear")
    );

    let (st, val) = post_action(&json!({ "action": "type", "text": "-dash" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone type -- -dash");

    let (st, val) = post_action(&json!({ "action": "swipe", "direction": "up" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone swipe up");

    let (st, val) = post_action(&json!({
        "action": "swipe",
        "x1": 100,
        "y1": 800,
        "x2": 100,
        "y2": 200,
        "durationMs": 250
    }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone swipe 100 800 100 200 --ms 250");

    let (st, val) = post_action(&json!({ "action": "scroll", "direction": "down", "amount": 0.5 }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone scroll down --amount 0.5");

    let (st, val) = post_action(&json!({ "action": "press", "key": "back" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone press back");

    let (st, val) = post_action(&json!({ "action": "press", "key": "home" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone press home");

    let (st, val) = post_action(&json!({ "action": "open", "target": "settings" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone open settings");

    let (st, val) =
        post_action(&json!({ "action": "open", "target": "https://example.com/p?a=1&b=2" }));
    assert_eq!(st, 200);
    assert_eq!(val["command"], "phone open 'https://example.com/p?a=1&b=2'");

    // Invalid action payloads -> 400
    for bad_payload in [
        json!({ "action": "unknown" }),
        json!({ "action": "tap", "x": -1, "y": 5 }),
        json!({ "action": "tap", "ref": "e1", "x": 10, "y": 20 }),
        json!({ "action": "tap", "ref": "badref" }),
        json!({ "action": "type", "text": "" }),
        json!({ "action": "swipe", "direction": "diagonal" }),
        json!({ "action": "scroll", "direction": "down", "amount": 2.0 }),
        json!({ "action": "press", "key": "nonexistent-key" }),
        json!({ "action": "open", "target": "rm -rf /" }),
        json!({ "action": "tap", "x": 1, "y": 2, "extraField": true }),
    ] {
        let (st, err) = post_action(&bad_payload);
        assert_eq!(st, 400, "payload should fail with 400: {bad_payload}");
        assert_eq!(err["ok"], false);
    }

    let recorded = log.lock().expect("log").clone();
    assert!(recorded.contains(&"tap:540,260".to_string()));
    assert!(recorded.contains(&"tap:250,600".to_string()));
    assert!(recorded.contains(&"back".to_string()));
    assert!(recorded.contains(&"home".to_string()));
    assert!(recorded.contains(&"open:com.android.settings".to_string()));

    shutdown.stop();
    handle.join().expect("join live server");

    // Verify Retina iOS logical point dimensions (390x844) on /snapshot.json and /info
    let ios_log = Arc::new(Mutex::new(Vec::new()));
    let ios_server = LiveServer::bind(
        MockLiveDevice::sample_ios_retina(ios_log),
        LiveServerConfig::default(),
    )
    .expect("bind ios live server");
    let ios_port = ios_server.info().port;
    let ios_tok = ios_server.info().token.clone();
    let ios_stop = ios_server.shutdown_handle();
    let ios_handle = thread::spawn(move || ios_server.serve());

    let (st, _, body) = send_raw_http(
        ios_port,
        &format!(
            "GET /snapshot.json HTTP/1.1\r\nHost: 127.0.0.1:{ios_port}\r\nX-Phone-Live-Token: {ios_tok}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let ios_snap: Value = serde_json::from_slice(&body).expect("ios snap");
    assert_eq!(ios_snap["screenWidth"], 390);
    assert_eq!(ios_snap["screenHeight"], 844);
    assert_eq!(ios_snap["elements"][0]["frame"], json!([16, 120, 358, 44]));

    ios_stop.stop();
    ios_handle.join().expect("join ios live server");
}

#[test]
#[allow(clippy::too_many_lines)]
fn live_server_security_guards_framing_bounds_and_read_only() {
    use crate::live::{LiveServer, LiveServerConfig};

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::clone(&log)),
        LiveServerConfig {
            port: None,
            interval_ms: 500,
            read_only: true,
        },
    )
    .expect("bind read-only live server");
    let port = server.info().port;
    let token = server.info().token.clone();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    // 1. Spoofed Host rejected on EVERY endpoint with 403 forbidden_host
    for req in [
        format!("GET / HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n"),
        format!(
            "GET /info HTTP/1.1\r\nHost: 127.0.0.1:1\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
        format!(
            "GET /frame.png HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: evil.example:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    ] {
        let (st, _, raw) = send_raw_http(port, &req);
        assert_eq!(st, 403);
        let v: Value = serde_json::from_slice(&raw).expect("json");
        assert_eq!(v["code"], "forbidden_host");
    }

    // 2. Missing or wrong X-Phone-Live-Token -> 403 forbidden_token on all protected endpoints
    let mut wrong_token = token.clone();
    let replacement = if wrong_token.starts_with('a') {
        'b'
    } else {
        'a'
    };
    wrong_token.replace_range(0..1, &replacement.to_string());
    for (method, path) in [
        ("GET", "/info"),
        ("GET", "/frame.png"),
        ("GET", "/snapshot.json"),
        ("POST", "/action"),
    ] {
        let (st, _, raw) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "missing token must fail on {method} {path}");
        let v: Value = serde_json::from_slice(&raw).expect("json");
        assert_eq!(v["code"], "forbidden_token");

        let (st, _, raw) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {wrong_token}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "wrong token must fail on {method} {path}");
        let v: Value = serde_json::from_slice(&raw).expect("json");
        assert_eq!(v["code"], "forbidden_token");
    }

    // 3. Spoofed Origin or disallowed Sec-Fetch-Site -> 403 forbidden_origin even with valid token
    for (hdr_name, hdr_val) in [
        ("Origin", "http://evil.example".to_string()),
        ("Origin", "http://127.0.0.1:9".to_string()),
        ("Origin", format!("https://127.0.0.1:{port}")),
        ("Sec-Fetch-Site", "cross-site".to_string()),
        ("Sec-Fetch-Site", "same-site".to_string()),
    ] {
        let (st, _, raw) = send_raw_http(
            port,
            &format!(
                "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{hdr_name}: {hdr_val}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "{hdr_name}: {hdr_val} must be rejected");
        let v: Value = serde_json::from_slice(&raw).expect("json");
        assert_eq!(v["code"], "forbidden_origin");
    }

    // 4. --read-only rejects authenticated POST /action with 403 read_only before touching device
    let body = r#"{"action":"press","key":"home"}"#;
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /action HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            body.len()
        ),
    );
    assert_eq!(st, 403);
    let v: Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(v["code"], "read_only");
    assert!(log.lock().expect("log").is_empty());

    // Read-only GET endpoints still succeed with valid token
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let info_val: Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(info_val["readOnly"], true);

    // 5. Framing & parser bounds: invalid/oversized Content-Length, chunked TE, header limits
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nContent-Length: notanumber\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 400);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).expect("json")["code"],
        "invalid_content_length"
    );

    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 413);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).expect("json")["code"],
        "payload_too_large"
    );

    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
        ),
    );
    assert_eq!(st, 411);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).expect("json")["code"],
        "unsupported_transfer_encoding"
    );

    // Too many headers (> 128) -> 431
    let mut many_headers = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    for i in 0..130 {
        let _ = std::fmt::Write::write_fmt(&mut many_headers, format_args!("X-H-{i}: v\r\n"));
    }
    many_headers.push_str("\r\n");
    let (st, _, _) = send_raw_http(port, &many_headers);
    assert_eq!(st, 431);

    // Oversized header section (> 64 KiB) -> 431
    let huge_val = "x".repeat(70 * 1024);
    let huge_req =
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Huge: {huge_val}\r\n\r\n");
    let (st, _, _) = send_raw_http(port, &huge_req);
    assert_eq!(st, 431);

    // 404 & 405
    let (st, _, _) = send_raw_http(
        port,
        &format!("GET /unknown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(st, 404);
    let (st, _, _) = send_raw_http(
        port,
        &format!("POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(st, 405);
    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "GET /action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 405);

    shutdown.stop();
    handle.join().expect("join read-only live server");
}

#[test]
fn live_server_enforces_max_active_connections_and_recovers() {
    use crate::live::{LiveServer, LiveServerConfig, MAX_ACTIVE_CONNECTIONS};

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(log),
        LiveServerConfig::default(),
    )
    .expect("bind live server");
    let port = server.info().port;
    let token = server.info().token.clone();
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    // Hold MAX_ACTIVE_CONNECTIONS open without finishing headers so every worker slot is busy.
    let mut held: Vec<TcpStream> = Vec::with_capacity(MAX_ACTIVE_CONNECTIONS);
    for _ in 0..MAX_ACTIVE_CONNECTIONS {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect slot");
        s.write_all(b"GET / ").expect("partial write");
        held.push(s);
    }

    // Wait briefly for the accept loop to spawn workers for all held sockets.
    let mut got_503 = false;
    for _ in 0..20 {
        let (st, _, raw) = send_raw_http(
            port,
            &format!(
                "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        );
        if st == 503 {
            let v: Value = serde_json::from_slice(&raw).expect("503 json");
            assert_eq!(v["code"], "server_busy");
            got_503 = true;
            break;
        }
        thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(got_503, "expected 503 server_busy when worker slots full");

    // Closing held sockets frees slots and normal requests succeed again.
    drop(held);
    let mut recovered = false;
    for _ in 0..20 {
        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "GET /info HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        );
        if st == 200 {
            recovered = true;
            break;
        }
        thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(recovered, "server should recover once held sockets close");

    shutdown.stop();
    handle.join().expect("join live server");
}

// ---------------------------------------------------------------------------
// phone record tests
// ---------------------------------------------------------------------------

struct MockRecordFrame {
    screen: SnapshotScreen,
    png: Vec<u8>,
}

struct MockRecordDevice {
    platform: Platform,
    device_id: String,
    driver_name: String,
    frames: Vec<MockRecordFrame>,
    index: usize,
    snapshot_calls: usize,
    fail_on_step: Option<usize>,
}

impl MockRecordDevice {
    fn new(
        platform: Platform,
        device_id: &str,
        driver_name: &str,
        frames: Vec<MockRecordFrame>,
    ) -> Self {
        Self {
            platform,
            device_id: device_id.to_string(),
            driver_name: driver_name.to_string(),
            frames,
            index: 0,
            snapshot_calls: 0,
            fail_on_step: None,
        }
    }
}

impl crate::record::RecordDevice for MockRecordDevice {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn driver_name(&self) -> &str {
        &self.driver_name
    }

    fn snapshot(&mut self) -> Result<SnapshotScreen, CliError> {
        self.snapshot_calls += 1;
        if self.fail_on_step == Some(self.snapshot_calls) {
            return Err(CliError::runtime(
                "driver_error",
                "simulated snapshot failure",
            ));
        }
        let idx = self.index.min(self.frames.len().saturating_sub(1));
        let mut snap = self.frames[idx].screen.clone();
        snap.seq = u64::try_from(self.snapshot_calls).unwrap_or(1);
        Ok(snap)
    }

    fn capture_frame(&mut self) -> Result<Vec<u8>, CliError> {
        let idx = self.index.min(self.frames.len().saturating_sub(1));
        let bytes = self.frames[idx].png.clone();
        if self.index + 1 < self.frames.len() {
            self.index += 1;
        }
        Ok(bytes)
    }
}

fn sample_png_bytes(tag: u8) -> Vec<u8> {
    vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', tag, 0x01, 0x02, 0x03,
    ]
}

fn make_record_screen(
    app: &str,
    title: &str,
    width: u32,
    height: u32,
    extra: Vec<InteractElement>,
) -> SnapshotScreen {
    let mut elements = vec![InteractElement {
        r#ref: Some("e0".to_string()),
        frame: [0, 0, i32::try_from(width).unwrap_or(1080), 120],
        text: Some(title.to_string()),
        desc: None,
        id: Some("com.example:id/title".to_string()),
        class: "android.widget.TextView".to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    }];
    elements.extend(extra);
    SnapshotScreen {
        seq: 1,
        app: Some(app.to_string()),
        size: Some(ScreenSize::new(width, height)),
        elements,
        formatted: None,
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_cli_parsing_defaults_bounds_and_cloud_rejection() {
    use crate::cli::RecordSpec;

    assert!(usage_for(None).contains("record [options]"));
    let help = usage_for(Some("record"));
    for flag in [
        "--out",
        "--max-steps",
        "--interval-ms",
        "--duration-s",
        "--video",
        "--audio",
        "--audio-device",
        "--sanitize",
        "--script",
    ] {
        assert!(help.contains(flag), "missing {flag} in record help");
    }

    let defaults = parse_args(&s(&["record"])).expect("record defaults");
    assert_eq!(
        defaults.command,
        Command::Record(RecordSpec {
            out_dir: None,
            max_steps: 30,
            interval_ms: 1000,
            duration_s: None,
            video: false,
            audio: false,
            audio_device: None,
            sanitize: false,
            script: false,
        })
    );

    let full = parse_args(&s(&[
        "record",
        "--out=./my-rec",
        "--max-steps",
        "12",
        "--interval-ms=250",
        "--duration-s",
        "45",
        "--video",
        "--audio-device",
        ":0",
        "--audio",
        "--sanitize",
        "--script",
        "--json",
    ]))
    .expect("record full");
    assert!(full.global.json);
    assert_eq!(
        full.command,
        Command::Record(RecordSpec {
            out_dir: Some("./my-rec".to_string()),
            max_steps: 12,
            interval_ms: 250,
            duration_s: Some(45),
            video: true,
            audio: true,
            audio_device: Some(":0".to_string()),
            sanitize: true,
            script: true,
        })
    );

    // Boundary values accepted
    assert!(parse_args(&s(&[
        "record",
        "--max-steps",
        "1",
        "--interval-ms",
        "200",
        "--duration-s",
        "1"
    ]))
    .is_ok());
    assert!(parse_args(&s(&[
        "record",
        "--max-steps",
        "500",
        "--interval-ms",
        "10000",
        "--duration-s",
        "600"
    ]))
    .is_ok());

    // Invalid bounds, duplicates, injection, and missing coupling rejected with exit 2
    for bad in [
        vec!["record", "--max-steps", "0"],
        vec!["record", "--max-steps", "501"],
        vec!["record", "--max-steps", "abc"],
        vec!["record", "--max-steps", "2", "--max-steps", "3"],
        vec!["record", "--interval-ms", "199"],
        vec!["record", "--interval-ms", "10001"],
        vec!["record", "--interval-ms", "fast"],
        vec!["record", "--interval-ms", "500", "--interval-ms", "600"],
        vec!["record", "--duration-s", "0"],
        vec!["record", "--duration-s", "601"],
        vec!["record", "--duration-s", "ten"],
        vec!["record", "--duration-s", "5", "--duration-s", "6"],
        vec!["record", "--audio-device", "default"],
        vec!["record", "--audio", "--audio-device", "-f"],
        vec!["record", "--audio", "--audio-device", " --filter"],
        vec!["record", "--audio", "--audio-device", "bad\ndev"],
        vec!["record", "--audio", "--audio-device", "bad\0dev"],
        vec!["record", "--audio", "--audio-device", "   "],
        vec!["record", "--out", ""],
        vec!["record", "--out", "   "],
        vec!["record", "--out", "bad\ndir"],
        vec!["record", "--out", "bad\0dir"],
        vec!["record", "--out", "a", "--out", "b"],
        vec!["record", "--unknown-flag"],
        vec!["record", "positional"],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("expected error for {bad:?}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST, "bad={bad:?}");
    }

    // --cloud rejected cleanly with exit-2 unsupported_mode pointing to Lusor Cloud replays
    let parsed = parse_args(&s(&["record", "--cloud"])).expect("parse cloud record");
    let err = dispatch_command(&parsed.global, &parsed.command).expect_err("cloud rejected");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsupported_mode");
    assert!(
        err.message.to_ascii_lowercase().contains("cloud replays"),
        "unexpected message: {}",
        err.message
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_mock_device_writes_steps_pngs_hashes_change_detection_and_unix_modes() {
    use crate::map::{app_map_key, sha256_digest};
    use crate::record::{
        execute_record, format_record_output, RecordRunConfig, RecordingManifest, ToolResolution,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("session-rec");

    let btn_wifi = InteractElement {
        r#ref: Some("e1".to_string()),
        frame: [40, 200, 1000, 120],
        text: Some("Network & internet".to_string()),
        desc: None,
        id: Some("com.android.settings:id/network".to_string()),
        class: "android.widget.Button".to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    };
    let btn_shop = InteractElement {
        r#ref: Some("e1".to_string()),
        frame: [40, 220, 1000, 120],
        text: Some("Cart".to_string()),
        desc: Some("Open cart".to_string()),
        id: Some("com.example.shop:id/cart".to_string()),
        class: "android.widget.Button".to_string(),
        value: None,
        range: None,
        checked: None,
        selected: None,
        disabled: None,
        focused: None,
    };

    let png_a = sample_png_bytes(1);
    let png_b = sample_png_bytes(2);
    let png_c = sample_png_bytes(3);
    let screen_settings = make_record_screen(
        "com.android.settings",
        "Settings",
        1080,
        2400,
        vec![btn_wifi],
    );
    let screen_shop =
        make_record_screen("com.example.shop", "Shop Home", 1080, 2400, vec![btn_shop]);

    let mut device = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![
            MockRecordFrame {
                screen: screen_settings.clone(),
                png: png_a.clone(),
            },
            MockRecordFrame {
                screen: screen_settings.clone(),
                png: png_a.clone(),
            },
            MockRecordFrame {
                screen: screen_settings,
                png: png_b.clone(),
            },
            MockRecordFrame {
                screen: screen_shop,
                png: png_c.clone(),
            },
        ],
    );

    let cfg = RecordRunConfig {
        out_dir: out_dir.clone(),
        max_steps: 4,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: false,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };

    let outcome = execute_record(&mut device, &cfg).expect("execute record");
    assert_eq!(outcome.manifest.schema_version, 1);
    assert_eq!(outcome.manifest.platform, "android");
    assert_eq!(outcome.manifest.device, "emulator-5554");
    assert_eq!(outcome.manifest.driver, "adb");
    assert_eq!(outcome.manifest.steps_recorded, 4);
    assert_eq!(outcome.manifest.changed_steps, 3);
    assert_eq!(outcome.manifest.unique_screens, 2);
    assert!(!outcome.manifest.sanitized);

    // Step change tracking: step 1 changed, step 2 identical, step 3 frame hash changed, step 4 screen changed
    let steps = &outcome.manifest.steps;
    assert!(steps[0].changed);
    assert!(!steps[1].changed);
    assert!(steps[2].changed);
    assert!(steps[3].changed);
    assert_eq!(steps[0].seq, 1);
    assert_eq!(steps[3].seq, 4);
    assert_eq!(steps[0].screen_width, Some(1080));
    assert_eq!(steps[0].screen_height, Some(2400));
    assert!(steps[0].screen_key.starts_with('k'));
    assert_eq!(steps[0].screen_key.len(), 33);
    assert_eq!(
        steps[0].screen_key,
        app_map_key(&steps[0].app, &steps[0].title, &steps[0].layout)
    );
    assert_eq!(steps[0].controls.len(), 1);
    assert_eq!(steps[0].controls[0].r#ref, "e1");
    assert_eq!(
        steps[0].controls[0].label.as_deref(),
        Some("Network & internet")
    );

    // Verify steps.json on disk contains ONLY relative paths (zero host path leakage)
    let raw_manifest = std::fs::read_to_string(&outcome.manifest_path).expect("read steps.json");
    assert!(
        !raw_manifest.contains(&tmp.path().display().to_string()),
        "steps.json must not leak host paths: {raw_manifest}"
    );
    let parsed: RecordingManifest = serde_json::from_str(&raw_manifest).expect("parse steps.json");
    assert_eq!(parsed.steps.len(), 4);
    for (idx, (step, expected_png)) in parsed
        .steps
        .iter()
        .zip([&png_a, &png_a, &png_b, &png_c])
        .enumerate()
    {
        let expected_rel = format!("frames/step-{:04}.png", idx + 1);
        assert_eq!(step.frame_path, expected_rel);
        let on_disk = std::fs::read(out_dir.join(&expected_rel)).expect("read png");
        assert_eq!(&on_disk, expected_png);
        let digest = sha256_digest(expected_png);
        let expected_hex = digest.iter().fold(String::with_capacity(64), |mut acc, b| {
            let _ = std::fmt::Write::write_fmt(&mut acc, format_args!("{b:02x}"));
            acc
        });
        assert_eq!(step.frame_sha256, expected_hex);
        assert_eq!(step.frame_sha256.len(), 64);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::symlink_metadata(&out_dir)
                .expect("out meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(out_dir.join("frames"))
                .expect("frames meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&outcome.manifest_path)
                .expect("manifest meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(out_dir.join("frames/step-0001.png"))
                .expect("png meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Verify Compact, Markdown, and JSON formatting
    let compact = format_record_output(&outcome, OutputFormat::Compact);
    assert!(compact
        .text
        .contains("ok: recorded 4 steps (3 changed, 2 unique screens)"));
    assert!(compact.text.contains("manifest:"));
    let md = format_record_output(&outcome, OutputFormat::Markdown);
    assert!(md.text.contains("# Phone Recording"));
    assert!(md.text.contains("steps: 4"));
    let json_env = compact.to_json_envelope();
    assert_eq!(json_env["ok"], true);
    assert_eq!(json_env["stepsRecorded"], 4);
    assert_eq!(json_env["changedSteps"], 3);
    assert_eq!(json_env["uniqueScreens"], 2);
    assert_eq!(json_env["sanitized"], false);
    assert!(json_env["outDir"].is_string());
    assert!(json_env["manifestPath"].is_string());
    assert!(json_env["videoPath"].is_null());
    assert!(json_env["audioPath"].is_null());
    assert!(json_env["scriptPath"].is_null());

    // Non-PNG frame data fails cleanly
    let mut bad_png_dev = MockRecordDevice::new(
        Platform::Ios,
        "00008110-001A2B3C",
        "native",
        vec![MockRecordFrame {
            screen: make_record_screen("com.apple.Preferences", "Settings", 390, 844, vec![]),
            png: b"not-a-png".to_vec(),
        }],
    );
    let bad_cfg = RecordRunConfig {
        out_dir: tmp.path().join("bad-png"),
        max_steps: 1,
        ..cfg
    };
    let err = execute_record(&mut bad_png_dev, &bad_cfg).expect_err("non-png error");
    assert_eq!(err.code, "screenshot_error");

    // duration_s stops early before max_steps when next tick would hit or pass duration_s
    let mut dur_dev = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
            png: sample_png_bytes(5),
        }],
    );
    let dur_outcome = execute_record(
        &mut dur_dev,
        &RecordRunConfig {
            out_dir: tmp.path().join("dur-stop"),
            max_steps: 10,
            interval_ms: 1000,
            sleep_interval: None,
            duration_s: Some(1),
            video: false,
            audio: false,
            audio_device: None,
            sanitize: false,
            script: false,
            ffmpeg_tool: ToolResolution::Unavailable,
            adb_tool: ToolResolution::Unavailable,
        },
    )
    .expect("duration early stop");
    assert_eq!(dur_outcome.manifest.steps_recorded, 1);
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn record_refuses_symlinks_on_out_ancestors_frames_and_output_files() {
    use std::os::unix::fs::symlink;

    use crate::record::{execute_record, RecordRunConfig, ToolResolution};

    let tmp = tempfile::tempdir().expect("tempdir");
    let real_target = tmp.path().join("real-target");
    std::fs::create_dir(&real_target).expect("mkdir");
    let secret_file = tmp.path().join("secret.txt");
    std::fs::write(&secret_file, "do-not-clobber").expect("write secret");

    let make_dev = || {
        MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(9),
            }],
        )
    };
    let base_cfg = |out: std::path::PathBuf| RecordRunConfig {
        out_dir: out,
        max_steps: 1,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: true,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };

    // 1. --out itself is a symlink (bare and trailing slash)
    let sym_out = tmp.path().join("sym-out");
    symlink(&real_target, &sym_out).expect("symlink out");
    let err = execute_record(&mut make_dev(), &base_cfg(sym_out.clone())).expect_err("sym out");
    assert_eq!(err.code, "unsafe_path");
    let sym_out_slash = std::path::PathBuf::from(format!("{}/", sym_out.display()));
    let err = execute_record(&mut make_dev(), &base_cfg(sym_out_slash)).expect_err("sym out slash");
    assert_eq!(err.code, "unsafe_path");

    // 2. Existing ancestor of --out is a symlink
    let err = execute_record(&mut make_dev(), &base_cfg(sym_out.join("nested")))
        .expect_err("sym ancestor");
    assert_eq!(err.code, "unsafe_path");

    // 3. --out is an existing regular file
    let err =
        execute_record(&mut make_dev(), &base_cfg(secret_file.clone())).expect_err("file out");
    assert_eq!(err.code, "unsafe_path");

    let set_0700 = |p: &std::path::Path| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    };

    // 4. <out>/frames is a symlink
    let dir_sym_frames = tmp.path().join("dir-sym-frames");
    std::fs::create_dir(&dir_sym_frames).expect("mkdir");
    set_0700(&dir_sym_frames);
    symlink(&real_target, dir_sym_frames.join("frames")).expect("symlink frames");
    let err = execute_record(&mut make_dev(), &base_cfg(dir_sym_frames)).expect_err("sym frames");
    assert_eq!(err.code, "unsafe_path");

    // 5. <out>/steps.json is a symlink
    let dir_sym_steps = tmp.path().join("dir-sym-steps");
    std::fs::create_dir(&dir_sym_steps).expect("mkdir");
    set_0700(&dir_sym_steps);
    symlink(&secret_file, dir_sym_steps.join("steps.json")).expect("symlink steps");
    let err = execute_record(&mut make_dev(), &base_cfg(dir_sym_steps)).expect_err("sym steps");
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(
        std::fs::read_to_string(&secret_file).expect("read secret"),
        "do-not-clobber"
    );

    // 6. <out>/replay.sh is a symlink
    let dir_sym_script = tmp.path().join("dir-sym-script");
    std::fs::create_dir(&dir_sym_script).expect("mkdir");
    set_0700(&dir_sym_script);
    symlink(&secret_file, dir_sym_script.join("replay.sh")).expect("symlink replay");
    let err = execute_record(&mut make_dev(), &base_cfg(dir_sym_script)).expect_err("sym replay");
    assert_eq!(err.code, "unsafe_path");

    // 7. <out>/frames/step-0001.png is a symlink
    let dir_sym_png = tmp.path().join("dir-sym-png");
    std::fs::create_dir_all(dir_sym_png.join("frames")).expect("mkdir frames");
    set_0700(&dir_sym_png);
    set_0700(&dir_sym_png.join("frames"));
    symlink(&secret_file, dir_sym_png.join("frames/step-0001.png")).expect("symlink png");
    let err = execute_record(&mut make_dev(), &base_cfg(dir_sym_png)).expect_err("sym png");
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(
        std::fs::read_to_string(&secret_file).expect("read secret"),
        "do-not-clobber"
    );

    // 8. <out>/recording.mp4 and <out>/audio.wav symlinks refused upfront
    let fake_bin = tmp.path().join("fake-ffmpeg-sym.sh");
    std::fs::write(&fake_bin, "#!/usr/bin/env sh\nexit 0\n").expect("write fake bin");
    set_0700(&fake_bin);
    let dir_sym_mp4 = tmp.path().join("dir-sym-mp4");
    std::fs::create_dir(&dir_sym_mp4).expect("mkdir");
    set_0700(&dir_sym_mp4);
    symlink(&secret_file, dir_sym_mp4.join("recording.mp4")).expect("symlink mp4");
    let mut mp4_cfg = base_cfg(dir_sym_mp4);
    mp4_cfg.video = true;
    mp4_cfg.ffmpeg_tool = ToolResolution::Explicit(fake_bin.clone());
    let err = execute_record(&mut make_dev(), &mp4_cfg).expect_err("sym mp4");
    assert_eq!(err.code, "unsafe_path");

    let dir_sym_wav = tmp.path().join("dir-sym-wav");
    std::fs::create_dir(&dir_sym_wav).expect("mkdir");
    set_0700(&dir_sym_wav);
    symlink(&secret_file, dir_sym_wav.join("audio.wav")).expect("symlink wav");
    let mut wav_cfg = base_cfg(dir_sym_wav);
    wav_cfg.audio = true;
    wav_cfg.ffmpeg_tool = ToolResolution::Explicit(fake_bin);
    let err = execute_record(&mut make_dev(), &wav_cfg).expect_err("sym wav");
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(
        std::fs::read_to_string(&secret_file).expect("read secret"),
        "do-not-clobber"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_sanitize_scrubs_pii_secrets_ssns_and_password_fields_before_writing() {
    use crate::map::app_map_key;
    use crate::record::{execute_record, RecordRunConfig, ToolResolution};

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("sanitized-rec");
    let jwt_sample = [
        "eyJhbGciOiJIUzI1NiJ9",
        "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        "sigValue12345",
    ]
    .join(".");

    let screen = make_record_screen(
        "com.example.alice@example.com",
        "Account alice@example.com SSN 123-45-6789",
        390,
        844,
        vec![
            InteractElement {
                r#ref: Some("e1".to_string()),
                frame: [16, 140, 358, 44],
                text: Some(format!(
                    "Call +1 (415) 555-0199 or 555-123-4567 token {jwt_sample}"
                )),
                desc: Some("Bearer abcdef1234567890 key lusor_live_1234567890".to_string()),
                id: Some("com.example:id/card_4111-1111-1111-1111".to_string()),
                class: "android.widget.Button".to_string(),
                value: Some("password=InlineSecretVal".to_string()),
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e2".to_string()),
                frame: [16, 200, 358, 44],
                text: Some("MyIosPass99!".to_string()),
                desc: Some("Password".to_string()),
                id: Some("login.password".to_string()),
                class: "XCUIElementTypeSecureTextField".to_string(),
                value: Some("MyIosPass99!".to_string()),
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e3".to_string()),
                frame: [16, 260, 358, 44],
                text: Some("HunterTwo99!".to_string()),
                desc: Some("Enter password".to_string()),
                id: Some("com.example:id/password_input".to_string()),
                class: "android.widget.EditText".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
            InteractElement {
                r#ref: Some("e4".to_string()),
                frame: [16, 320, 358, 44],
                text: Some("Reset password".to_string()),
                desc: None,
                id: Some("com.example:id/reset_btn".to_string()),
                class: "android.widget.Button".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            },
        ],
    );

    let mut device = MockRecordDevice::new(
        Platform::Ios,
        "alice@example.com-sk-test1234567890",
        "native",
        vec![MockRecordFrame {
            screen,
            png: sample_png_bytes(4),
        }],
    );

    let cfg = RecordRunConfig {
        out_dir: out_dir.clone(),
        max_steps: 1,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: true,
        script: true,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };

    let outcome = execute_record(&mut device, &cfg).expect("sanitized record");
    assert!(outcome.manifest.sanitized);

    let raw_steps = std::fs::read_to_string(&outcome.manifest_path).expect("read steps.json");
    let raw_script = std::fs::read_to_string(out_dir.join("replay.sh")).expect("read replay.sh");

    for forbidden in [
        "alice@example.com",
        "sk-test1234567890",
        "123-45-6789",
        "(415) 555-0199",
        "555-123-4567",
        &jwt_sample,
        "abcdef1234567890",
        "lusor_live_1234567890",
        "4111-1111-1111-1111",
        "InlineSecretVal",
        "MyIosPass99!",
        "HunterTwo99!",
    ] {
        assert!(
            !raw_steps.contains(forbidden),
            "steps.json leaked sensitive token {forbidden}"
        );
        assert!(
            !raw_script.contains(forbidden),
            "replay.sh leaked sensitive token {forbidden}"
        );
    }

    assert!(outcome.manifest.device.contains("[redacted-email]"));
    assert!(outcome.manifest.device.contains("[redacted-secret]"));
    let step = &outcome.manifest.steps[0];
    assert!(step.app.contains("[redacted-email]"));
    assert!(step.title.contains("[redacted-email]"));
    assert!(step.title.contains("[redacted-ssn]"));
    assert_eq!(
        step.screen_key,
        app_map_key(&step.app, &step.title, &step.layout)
    );

    // Password fields redacted while benign button label remains readable
    let ios_pw = step
        .controls
        .iter()
        .find(|c| c.r#ref == "e2")
        .expect("e2 control");
    assert_eq!(ios_pw.text.as_deref(), Some("[redacted-password]"));
    assert_eq!(ios_pw.value.as_deref(), Some("[redacted-password]"));
    assert_eq!(ios_pw.label.as_deref(), Some("[redacted-password]"));

    let android_pw = step
        .controls
        .iter()
        .find(|c| c.r#ref == "e3")
        .expect("e3 control");
    assert_eq!(android_pw.text.as_deref(), Some("[redacted-password]"));
    assert_eq!(android_pw.label.as_deref(), Some("[redacted-password]"));

    let reset_btn = step
        .controls
        .iter()
        .find(|c| c.r#ref == "e4")
        .expect("e4 control");
    assert_eq!(reset_btn.text.as_deref(), Some("Reset password"));
}

#[test]
fn record_script_emits_valid_shell_quoted_replay_script_and_blocks_comment_injection() {
    use crate::record::{execute_record, RecordRunConfig, ToolResolution};

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("script-rec");

    let mut device = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![
            MockRecordFrame {
                screen: make_record_screen(
                    "com.android.settings",
                    "Settings\nrm -rf / # injected",
                    1080,
                    2400,
                    vec![],
                ),
                png: sample_png_bytes(1),
            },
            MockRecordFrame {
                screen: make_record_screen(
                    "com.example.it's a \"test\" $(id)",
                    "O'Brien's Profile `whoami` ; id",
                    1080,
                    2400,
                    vec![],
                ),
                png: sample_png_bytes(2),
            },
        ],
    );

    let cfg = RecordRunConfig {
        out_dir: out_dir.clone(),
        max_steps: 2,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: true,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };

    let outcome = execute_record(&mut device, &cfg).expect("record with script");
    let script_path = outcome.script_path.as_ref().expect("script path");
    assert_eq!(outcome.manifest.script_path.as_deref(), Some("replay.sh"));

    let content = std::fs::read_to_string(script_path).expect("read replay.sh");
    assert!(content.starts_with("#!/usr/bin/env sh\nset -eu\n"));
    assert!(content.contains("phone open com.android.settings\n"));
    assert!(content.contains("phone open 'com.example.it'\\''s a \"test\" $(id)'\n"));
    assert!(content.contains("phone snapshot\n"));
    // Embedded newline in title must never create a standalone command line
    assert!(
        !content
            .lines()
            .any(|line| line.trim_start().starts_with("rm ")),
        "comment injection leaked executable line:\n{content}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::symlink_metadata(script_path)
                .expect("script meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let check = std::process::Command::new("sh")
            .args(["-n", &script_path.display().to_string()])
            .output()
            .expect("run sh -n");
        assert!(
            check.status.success(),
            "sh -n failed: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_media_missing_dependency_argv_builders_and_fake_ffmpeg_adb_pipelines() {
    use crate::record::{
        build_audio_ffmpeg_args, build_video_stitch_ffmpeg_args, execute_record, format_video_fps,
        AudioPlatform, RecordRunConfig, ToolResolution,
    };

    // 1. Framerate formatting and argv builders
    assert_eq!(format_video_fps(1000), "1");
    assert_eq!(format_video_fps(500), "2");
    assert_eq!(format_video_fps(200), "5");
    assert_eq!(format_video_fps(2000), "0.5");
    assert_eq!(format_video_fps(10_000), "0.1");

    let stitch_args = build_video_stitch_ffmpeg_args(
        std::path::Path::new("-leading/frames"),
        500,
        5,
        Some(std::path::Path::new("-leading/audio.wav")),
        std::path::Path::new("-leading/out.mp4"),
    );
    assert!(stitch_args.contains(&"./-leading/frames/step-%04d.png".to_string()));
    assert!(stitch_args.contains(&"./-leading/audio.wav".to_string()));
    assert!(stitch_args.contains(&"./-leading/out.mp4".to_string()));
    assert!(stitch_args.windows(2).any(|w| w == ["-frames:v", "5"]));
    assert!(stitch_args.contains(&"-shortest".to_string()));

    let mac_audio = build_audio_ffmpeg_args(
        AudioPlatform::Macos,
        Some(":1"),
        30,
        std::path::Path::new("out/audio.wav"),
    );
    assert!(mac_audio.windows(2).any(|w| w == ["-f", "avfoundation"]));
    assert!(mac_audio.windows(2).any(|w| w == ["-i", ":1"]));
    let linux_audio = build_audio_ffmpeg_args(
        AudioPlatform::Linux,
        None,
        30,
        std::path::Path::new("out/audio.wav"),
    );
    assert!(linux_audio.windows(2).any(|w| w == ["-f", "pulse"]));
    assert!(linux_audio.windows(2).any(|w| w == ["-i", "default"]));
    let win_audio = build_audio_ffmpeg_args(
        AudioPlatform::Windows,
        Some("Mic 1"),
        30,
        std::path::Path::new("out/audio.wav"),
    );
    assert!(win_audio.windows(2).any(|w| w == ["-f", "dshow"]));
    assert!(win_audio.windows(2).any(|w| w == ["-i", "audio=Mic 1"]));

    // 2. Missing ffmpeg fails UPFRONT with exit-1 missing_dependency before touching device
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut ios_dev = MockRecordDevice::new(
        Platform::Ios,
        "00008110-001A2B3C",
        "native",
        vec![MockRecordFrame {
            screen: make_record_screen("com.apple.Preferences", "Settings", 390, 844, vec![]),
            png: sample_png_bytes(1),
        }],
    );
    let err = execute_record(
        &mut ios_dev,
        &RecordRunConfig {
            out_dir: tmp.path().join("no-ffmpeg-ios"),
            max_steps: 1,
            interval_ms: 1000,
            sleep_interval: Some(std::time::Duration::ZERO),
            duration_s: None,
            video: true,
            audio: false,
            audio_device: None,
            sanitize: false,
            script: false,
            ffmpeg_tool: ToolResolution::Unavailable,
            adb_tool: ToolResolution::Unavailable,
        },
    )
    .expect_err("missing ffmpeg on ios video");
    assert_eq!(err.exit_code, crate::output::EXIT_RUNTIME);
    assert_eq!(err.code, "missing_dependency");
    assert!(err.hint.as_deref().is_some_and(|h| h.contains("ffmpeg")));
    assert_eq!(ios_dev.snapshot_calls, 0);

    let mut android_dev = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
            png: sample_png_bytes(1),
        }],
    );
    let err = execute_record(
        &mut android_dev,
        &RecordRunConfig {
            out_dir: tmp.path().join("no-ffmpeg-audio"),
            max_steps: 1,
            interval_ms: 1000,
            sleep_interval: Some(std::time::Duration::ZERO),
            duration_s: None,
            video: false,
            audio: true,
            audio_device: None,
            sanitize: false,
            script: false,
            ffmpeg_tool: ToolResolution::Unavailable,
            adb_tool: ToolResolution::Unavailable,
        },
    )
    .expect_err("missing ffmpeg for audio");
    assert_eq!(err.exit_code, crate::output::EXIT_RUNTIME);
    assert_eq!(err.code, "missing_dependency");
    assert_eq!(android_dev.snapshot_calls, 0);

    // 3. Deterministic fake ffmpeg (--video --audio) + fake adb screenrecord fallback + remote cleanup
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Fake ffmpeg writes non-empty WAV or MP4 to its last argument and logs argv
        let ffmpeg_log = tmp.path().join("ffmpeg.log");
        let fake_ffmpeg = tmp.path().join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/usr/bin/env sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nlast=\"\"\nfor a in \"$@\"; do last=\"$a\"; done\nprintf 'FAKE_MEDIA_HEADER_0123456789012345678901234567890123456789' > \"$last\"\n",
                ffmpeg_log.display()
            ),
        )
        .expect("write fake ffmpeg");
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o700))
            .expect("chmod fake ffmpeg");

        let media_out = tmp.path().join("media-rec");
        let mut dev_media = MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(7),
            }],
        );
        let outcome = execute_record(
            &mut dev_media,
            &RecordRunConfig {
                out_dir: media_out.clone(),
                max_steps: 1,
                interval_ms: 1000,
                sleep_interval: Some(std::time::Duration::ZERO),
                duration_s: Some(2),
                video: true,
                audio: true,
                audio_device: Some("default".to_string()),
                sanitize: false,
                script: false,
                ffmpeg_tool: ToolResolution::Explicit(fake_ffmpeg),
                adb_tool: ToolResolution::Unavailable,
            },
        )
        .expect("fake ffmpeg video+audio");
        assert_eq!(
            outcome.manifest.video_path.as_deref(),
            Some("recording.mp4")
        );
        assert_eq!(outcome.manifest.audio_path.as_deref(), Some("audio.wav"));
        assert!(media_out.join("recording.mp4").is_file());
        assert!(media_out.join("audio.wav").is_file());
        assert_eq!(
            std::fs::symlink_metadata(media_out.join("recording.mp4"))
                .expect("mp4 meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::symlink_metadata(media_out.join("audio.wav"))
                .expect("wav meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let ffmpeg_logged = std::fs::read_to_string(&ffmpeg_log).expect("read ffmpeg log");
        assert!(
            ffmpeg_logged.contains("-frames:v 1"),
            "missing -frames:v cap in ffmpeg args: {ffmpeg_logged}"
        );

        // Fake adb verifies screenrecord, pull, and guaranteed remote rm -f cleanup (success + error)
        let adb_log = tmp.path().join("adb.log");
        let fake_adb = tmp.path().join("fake-adb.sh");
        std::fs::write(
            &fake_adb,
            format!(
                "#!/usr/bin/env sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$3\" = \"pull\" ]; then\n  printf 'FAKE_ADB_MP4_DATA' > \"$5\"\nfi\n",
                adb_log.display()
            ),
        )
        .expect("write fake adb");
        std::fs::set_permissions(&fake_adb, std::fs::Permissions::from_mode(0o700))
            .expect("chmod fake adb");

        let adb_out = tmp.path().join("adb-rec");
        let mut dev_adb = MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(8),
            }],
        );
        let adb_outcome = execute_record(
            &mut dev_adb,
            &RecordRunConfig {
                out_dir: adb_out.clone(),
                max_steps: 1,
                interval_ms: 1000,
                sleep_interval: Some(std::time::Duration::ZERO),
                duration_s: Some(2),
                video: true,
                audio: false,
                audio_device: None,
                sanitize: false,
                script: false,
                ffmpeg_tool: ToolResolution::Unavailable,
                adb_tool: ToolResolution::Explicit(fake_adb.clone()),
            },
        )
        .expect("adb screenrecord fallback");
        assert_eq!(
            adb_outcome.manifest.video_path.as_deref(),
            Some("recording.mp4")
        );
        assert!(adb_out.join("recording.mp4").is_file());
        let logged = std::fs::read_to_string(&adb_log).expect("read adb log");
        assert!(logged.contains("shell screenrecord --time-limit 2 /data/local/tmp/phone-cli-rec-"));
        assert!(logged.contains("pull /data/local/tmp/phone-cli-rec-"));
        assert!(logged.contains("shell rm -f /data/local/tmp/phone-cli-rec-"));

        // Verify remote temp cleanup also executes when snapshot fails mid-recording
        std::fs::write(&adb_log, "").expect("clear adb log");
        let mut dev_fail = MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(8),
            }],
        );
        dev_fail.fail_on_step = Some(1);
        let _ = execute_record(
            &mut dev_fail,
            &RecordRunConfig {
                out_dir: tmp.path().join("adb-rec-fail"),
                max_steps: 1,
                interval_ms: 1000,
                sleep_interval: Some(std::time::Duration::ZERO),
                duration_s: Some(2),
                video: true,
                audio: false,
                audio_device: None,
                sanitize: false,
                script: false,
                ffmpeg_tool: ToolResolution::Unavailable,
                adb_tool: ToolResolution::Explicit(fake_adb),
            },
        )
        .expect_err("simulated snapshot error");
        let fail_log = std::fs::read_to_string(&adb_log).expect("read fail adb log");
        assert!(
            fail_log.contains("shell rm -f /data/local/tmp/phone-cli-rec-"),
            "missing cleanup rm -f on error path: {fail_log}"
        );
    }
}

#[test]
fn record_rejects_reused_output_directory_with_prior_artifacts_without_modifying_files() {
    use crate::record::{execute_record, RecordRunConfig, ToolResolution};

    let tmp = tempfile::tempdir().expect("tempdir");
    let make_dev = || {
        MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(1),
            }],
        )
    };
    let make_cfg = |out: std::path::PathBuf| RecordRunConfig {
        out_dir: out,
        max_steps: 1,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: false,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };
    let mk_private_dir = |p: &std::path::Path| {
        std::fs::create_dir_all(p).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
    };

    // 1. Existing steps.json is refused with output_exists and left untouched (no frames/ created)
    let dir_steps = tmp.path().join("prior-steps");
    mk_private_dir(&dir_steps);
    let prior_steps_path = dir_steps.join("steps.json");
    std::fs::write(&prior_steps_path, r#"{"prior":true}"#).expect("write prior steps");
    let mut dev1 = make_dev();
    let err = execute_record(&mut dev1, &make_cfg(dir_steps.clone())).expect_err("prior steps");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(err.code, "output_exists");
    assert_eq!(dev1.snapshot_calls, 0);
    assert!(!dir_steps.join("frames").exists());
    assert_eq!(
        std::fs::read_to_string(&prior_steps_path).expect("read prior steps"),
        r#"{"prior":true}"#
    );

    // 2. Existing frames/step-0001.png is refused with output_exists and left untouched
    let dir_frames = tmp.path().join("prior-frames");
    mk_private_dir(&dir_frames);
    let prior_frames_dir = dir_frames.join("frames");
    mk_private_dir(&prior_frames_dir);
    let prior_frame_path = prior_frames_dir.join("step-0001.png");
    std::fs::write(&prior_frame_path, b"PRIOR_PNG_DATA").expect("write prior frame");
    let mut dev2 = make_dev();
    let err = execute_record(&mut dev2, &make_cfg(dir_frames.clone())).expect_err("prior frame");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(err.code, "output_exists");
    assert_eq!(dev2.snapshot_calls, 0);
    assert!(!dir_frames.join("steps.json").exists());
    assert_eq!(
        std::fs::read(&prior_frame_path).expect("read prior frame"),
        b"PRIOR_PNG_DATA"
    );

    // 3. Prior recording.mp4, audio.wav, and replay.sh are also refused
    for artifact in ["recording.mp4", "audio.wav", "replay.sh"] {
        let dir_art = tmp.path().join(format!("prior-{artifact}"));
        mk_private_dir(&dir_art);
        let art_path = dir_art.join(artifact);
        std::fs::write(&art_path, b"PRIOR_ARTIFACT").expect("write prior artifact");
        let mut dev = make_dev();
        let err = execute_record(&mut dev, &make_cfg(dir_art)).expect_err(artifact);
        assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
        assert_eq!(err.code, "output_exists");
        assert_eq!(dev.snapshot_calls, 0);
        assert_eq!(
            std::fs::read(&art_path).expect("read prior artifact"),
            b"PRIOR_ARTIFACT"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_sanitize_redacts_quoted_password_values_and_json_keys() {
    use crate::record::{execute_record, sanitize_record_text, RecordRunConfig, ToolResolution};

    assert_eq!(
        sanitize_record_text(r#"password="QuotedSecret1""#),
        r#"password="[redacted-password]""#
    );
    assert_eq!(
        sanitize_record_text("password: 'SingleQuoted2'"),
        "password: '[redacted-password]'"
    );
    assert_eq!(
        sanitize_record_text(r#"passcode="escaped \"quote\" secret""#),
        r#"passcode="[redacted-password]""#
    );
    assert_eq!(
        sanitize_record_text(r#"{"password": "JsonSecret3"}"#),
        r#"{"password": "[redacted-password]"}"#
    );
    assert_eq!(
        sanitize_record_text(r#"{"passcode": "998877"}"#),
        r#"{"passcode": "[redacted-password]"}"#
    );
    assert_eq!(
        sanitize_record_text("'password':'SingleJson4'"),
        "'password':'[redacted-password]'"
    );
    assert_eq!(
        sanitize_record_text(r#""password" : "SpacedSep5""#),
        r#""password" : "[redacted-password]""#
    );
    assert_eq!(
        sanitize_record_text(r#"password="Unterminated6"#),
        r#"password="[redacted-password]"#
    );
    assert_eq!(
        sanitize_record_text(r#"password="[redacted-password]""#),
        r#"password="[redacted-password]""#
    );
    assert_eq!(
        sanitize_record_text(r#"{"password": "[redacted-secret]"}"#),
        r#"{"password": "[redacted-secret]"}"#
    );
    assert_eq!(
        sanitize_record_text(r#"password="[redacted-email] LeakedTail7""#),
        r#"password="[redacted-password]""#
    );
    assert_eq!(sanitize_record_text(r#"password="""#), r#"password="""#);
    assert_eq!(sanitize_record_text("Reset password"), "Reset password");

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("sanitized-quoted");
    let screen = make_record_screen(
        "com.example.login",
        r#"{"password": "JsonSecret3"}"#,
        390,
        844,
        vec![InteractElement {
            r#ref: Some("e1".to_string()),
            frame: [16, 140, 358, 44],
            text: Some(r#"password="QuotedSecret1" password: 'SingleQuoted2'"#.to_string()),
            desc: Some(r#"passcode="escaped \"quote\" secret""#.to_string()),
            id: Some("com.example:id/info".to_string()),
            class: "android.widget.Button".to_string(),
            value: Some(r#"{"passcode": "998877"}"#.to_string()),
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
        }],
    );
    let mut device = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen,
            png: sample_png_bytes(1),
        }],
    );
    let outcome = execute_record(
        &mut device,
        &RecordRunConfig {
            out_dir: out_dir.clone(),
            max_steps: 1,
            interval_ms: 1000,
            sleep_interval: Some(std::time::Duration::ZERO),
            duration_s: None,
            video: false,
            audio: false,
            audio_device: None,
            sanitize: true,
            script: true,
            ffmpeg_tool: ToolResolution::Unavailable,
            adb_tool: ToolResolution::Unavailable,
        },
    )
    .expect("sanitized quoted record");

    let raw_steps = std::fs::read_to_string(&outcome.manifest_path).expect("read steps.json");
    let raw_script = std::fs::read_to_string(out_dir.join("replay.sh")).expect("read replay.sh");
    for forbidden in [
        "QuotedSecret1",
        "SingleQuoted2",
        "escaped \\\"quote\\\" secret",
        "quote",
        "JsonSecret3",
        "998877",
    ] {
        assert!(
            !raw_steps.contains(forbidden),
            "steps.json leaked quoted password token {forbidden}: {raw_steps}"
        );
        assert!(
            !raw_script.contains(forbidden),
            "replay.sh leaked quoted password token {forbidden}: {raw_script}"
        );
    }
}

#[cfg(unix)]
#[test]
fn record_refuses_group_or_world_accessible_existing_directories() {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::record::{execute_record, RecordRunConfig, ToolResolution};

    let tmp = tempfile::tempdir().expect("tempdir");
    let make_dev = || {
        MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.android.settings", "Settings", 1080, 2400, vec![]),
                png: sample_png_bytes(1),
            }],
        )
    };
    let make_cfg = |out: std::path::PathBuf| RecordRunConfig {
        out_dir: out,
        max_steps: 1,
        interval_ms: 1000,
        sleep_interval: Some(std::time::Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: false,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };

    // 1. Existing empty 0755 --out directory is rejected with exit-2 unsafe_path
    let open_out = tmp.path().join("open-0755");
    std::fs::create_dir(&open_out).expect("mkdir");
    std::fs::set_permissions(&open_out, std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755");
    let mut dev_open = make_dev();
    let err = execute_record(&mut dev_open, &make_cfg(open_out.clone())).expect_err("0755 out");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(dev_open.snapshot_calls, 0);
    assert!(!open_out.join("frames").exists());

    // 2. Existing 0700 --out with existing empty 0755 frames/ is rejected with unsafe_path
    let open_frames_out = tmp.path().join("open-frames");
    std::fs::create_dir_all(open_frames_out.join("frames")).expect("mkdir frames");
    std::fs::set_permissions(&open_frames_out, std::fs::Permissions::from_mode(0o700))
        .expect("chmod 0700 out");
    std::fs::set_permissions(
        open_frames_out.join("frames"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("chmod 0755 frames");
    let mut dev_open_frames = make_dev();
    let err = execute_record(&mut dev_open_frames, &make_cfg(open_frames_out.clone()))
        .expect_err("0755 frames");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(dev_open_frames.snapshot_calls, 0);
    assert!(!open_frames_out.join("steps.json").exists());

    // 3. Existing empty 0700 --out directory succeeds
    let private_out = tmp.path().join("private-0700");
    std::fs::create_dir(&private_out).expect("mkdir");
    std::fs::set_permissions(&private_out, std::fs::Permissions::from_mode(0o700))
        .expect("chmod 0700");
    let mut dev_ok = make_dev();
    let outcome = execute_record(&mut dev_ok, &make_cfg(private_out.clone()))
        .expect("existing empty 0700 dir succeeds");
    assert_eq!(outcome.manifest.steps_recorded, 1);
    assert!(private_out.join("steps.json").is_file());
    assert!(private_out.join("frames/step-0001.png").is_file());
}

#[cfg(unix)]
#[test]
fn record_adb_cleanup_bounds_stalled_process_timeout() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    use crate::record::cleanup_remote_recording_file;

    let tmp = tempfile::tempdir().expect("tempdir");
    let stalled_adb = tmp.path().join("stalled-adb.sh");
    std::fs::write(&stalled_adb, "#!/usr/bin/env sh\nexec sleep 30\n").expect("write stalled adb");
    std::fs::set_permissions(&stalled_adb, std::fs::Permissions::from_mode(0o700))
        .expect("chmod stalled adb");

    let start = Instant::now();
    let ok = cleanup_remote_recording_file(
        &stalled_adb,
        "emulator-5554",
        "/data/local/tmp/phone-cli-rec-test.mp4",
        Duration::from_millis(200),
    );
    let elapsed = start.elapsed();
    assert!(!ok, "stalled adb cleanup must report failure on timeout");
    assert!(
        elapsed < Duration::from_secs(2),
        "stalled adb cleanup exceeded timeout bound: {elapsed:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_sanitize_redacts_multiline_json_quoted_passwords() {
    use crate::record::{execute_record, sanitize_record_text, RecordRunConfig, ToolResolution};

    assert_eq!(
        sanitize_record_text("\"password\"\n:\n\"MultiSecret1\""),
        "\"password\"\n:\n\"[redacted-password]\""
    );
    assert_eq!(
        sanitize_record_text("\"password\":\r\n  \"MultiSecret2\""),
        "\"password\":\r\n  \"[redacted-password]\""
    );
    assert_eq!(
        sanitize_record_text("'passcode'\n  : 'MultiSecret3'"),
        "'passcode'\n  : '[redacted-password]'"
    );
    assert_eq!(
        sanitize_record_text("{\n  \"password\"\n  :\n  \"MySecret\"\n}"),
        "{\n  \"password\"\n  :\n  \"[redacted-password]\"\n}"
    );
    assert_eq!(
        sanitize_record_text("{\"passwd\":\n  998877\n}"),
        "{\"passwd\":\n  [redacted-password]\n}"
    );
    assert_eq!(
        sanitize_record_text("{\"password\"\n  :\n  \"[redacted-secret]\"\n}"),
        "{\"password\"\n  :\n  \"[redacted-secret]\"\n}"
    );
    assert_eq!(
        sanitize_record_text("Reset password\n: keep-this-line"),
        "Reset password\n: keep-this-line"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("sanitized-multiline");
    let screen = make_record_screen(
        "com.example.login",
        "{\n  \"password\"\n  :\n  \"MultiSecret1\"\n}",
        390,
        844,
        vec![InteractElement {
            r#ref: Some("e1".to_string()),
            frame: [16, 140, 358, 44],
            text: Some("\"password\":\r\n  \"MultiSecret2\"".to_string()),
            desc: Some("'passcode'\n  : 'MultiSecret3'".to_string()),
            id: Some("com.example:id/multiline".to_string()),
            class: "android.widget.Button".to_string(),
            value: Some("{\"passwd\":\n  998877\n}".to_string()),
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
        }],
    );
    let mut device = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen,
            png: sample_png_bytes(1),
        }],
    );
    let outcome = execute_record(
        &mut device,
        &RecordRunConfig {
            out_dir: out_dir.clone(),
            max_steps: 1,
            interval_ms: 1000,
            sleep_interval: Some(std::time::Duration::ZERO),
            duration_s: None,
            video: false,
            audio: false,
            audio_device: None,
            sanitize: true,
            script: true,
            ffmpeg_tool: ToolResolution::Unavailable,
            adb_tool: ToolResolution::Unavailable,
        },
    )
    .expect("sanitized multiline record");

    let raw_steps = std::fs::read_to_string(&outcome.manifest_path).expect("read steps.json");
    let raw_script = std::fs::read_to_string(out_dir.join("replay.sh")).expect("read replay.sh");
    for forbidden in ["MultiSecret1", "MultiSecret2", "MultiSecret3", "998877"] {
        assert!(
            !raw_steps.contains(forbidden),
            "steps.json leaked multiline password token {forbidden}: {raw_steps}"
        );
        assert!(
            !raw_script.contains(forbidden),
            "replay.sh leaked multiline password token {forbidden}: {raw_script}"
        );
    }
    assert!(
        raw_steps.contains("[redacted-password]"),
        "steps.json should contain redacted placeholder: {raw_steps}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn record_dir_lock_rejects_preclaimed_lock_and_concurrent_recorders() {
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::time::Duration;

    use crate::record::{execute_record, RecordDevice, RecordRunConfig, ToolResolution};

    struct CoordinatedRecordDevice {
        inner: MockRecordDevice,
        lock_path: std::path::PathBuf,
        loser_done: Arc<(Mutex<bool>, Condvar)>,
    }

    impl RecordDevice for CoordinatedRecordDevice {
        fn platform(&self) -> Platform {
            self.inner.platform()
        }

        fn device_id(&self) -> &str {
            self.inner.device_id()
        }

        fn driver_name(&self) -> &str {
            self.inner.driver_name()
        }

        fn snapshot(&mut self) -> Result<SnapshotScreen, CliError> {
            assert!(
                self.lock_path.is_file(),
                "lock file must exist while recording is active"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::symlink_metadata(&self.lock_path)
                    .expect("lock metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "lock file must be 0600");
            }
            let (mutex, cvar) = &*self.loser_done;
            let guard = mutex.lock().expect("lock mutex");
            let _ = cvar
                .wait_timeout_while(guard, Duration::from_secs(2), |done| !*done)
                .expect("wait loser");
            self.inner.snapshot()
        }

        fn capture_frame(&mut self) -> Result<Vec<u8>, CliError> {
            self.inner.capture_frame()
        }
    }

    let make_cfg = |out: std::path::PathBuf| RecordRunConfig {
        out_dir: out,
        max_steps: 1,
        interval_ms: 1000,
        sleep_interval: Some(Duration::ZERO),
        duration_s: None,
        video: false,
        audio: false,
        audio_device: None,
        sanitize: false,
        script: false,
        ffmpeg_tool: ToolResolution::Unavailable,
        adb_tool: ToolResolution::Unavailable,
    };
    let mk_private_dir = |p: &std::path::Path| {
        std::fs::create_dir_all(p).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
    };

    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Pre-claimed .phone-record.lock fails closed with output_busy without modifying anything.
    let preclaimed_dir = tmp.path().join("preclaimed");
    mk_private_dir(&preclaimed_dir);
    let preclaimed_lock = preclaimed_dir.join(".phone-record.lock");
    std::fs::write(&preclaimed_lock, "pid=99999\n").expect("write preclaimed lock");
    let mut dev_pre = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen: make_record_screen("com.example.pre", "Pre", 1080, 2400, vec![]),
            png: sample_png_bytes(1),
        }],
    );
    let err =
        execute_record(&mut dev_pre, &make_cfg(preclaimed_dir.clone())).expect_err("preclaimed");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(err.code, "output_busy");
    assert_eq!(dev_pre.snapshot_calls, 0);
    assert!(!preclaimed_dir.join("frames").exists());
    assert!(!preclaimed_dir.join("steps.json").exists());
    assert_eq!(
        std::fs::read_to_string(&preclaimed_lock).expect("read preclaimed lock"),
        "pid=99999\n"
    );

    // 2. Dangling symlink at .phone-record.lock is atomically rejected without following it.
    #[cfg(unix)]
    {
        let symlink_dir = tmp.path().join("dangling-lock");
        mk_private_dir(&symlink_dir);
        let dangling_target = tmp.path().join("never-created-target");
        let symlink_lock = symlink_dir.join(".phone-record.lock");
        std::os::unix::fs::symlink(&dangling_target, &symlink_lock).expect("symlink lock");
        let mut dev_sym = MockRecordDevice::new(
            Platform::Android,
            "emulator-5554",
            "adb",
            vec![MockRecordFrame {
                screen: make_record_screen("com.example.sym", "Sym", 1080, 2400, vec![]),
                png: sample_png_bytes(2),
            }],
        );
        let err =
            execute_record(&mut dev_sym, &make_cfg(symlink_dir.clone())).expect_err("symlink lock");
        assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);
        assert_eq!(err.code, "output_busy");
        assert_eq!(dev_sym.snapshot_calls, 0);
        assert!(!dangling_target.exists());
        assert!(std::fs::symlink_metadata(&symlink_lock)
            .expect("symlink metadata")
            .file_type()
            .is_symlink());
    }

    // 3. Mid-capture failure still cleans up .phone-record.lock on Drop.
    let fail_dir = tmp.path().join("fail-cleanup");
    mk_private_dir(&fail_dir);
    let mut dev_fail = MockRecordDevice::new(
        Platform::Android,
        "emulator-5554",
        "adb",
        vec![MockRecordFrame {
            screen: make_record_screen("com.example.fail", "Fail", 1080, 2400, vec![]),
            png: sample_png_bytes(3),
        }],
    );
    dev_fail.fail_on_step = Some(1);
    let fail_err =
        execute_record(&mut dev_fail, &make_cfg(fail_dir.clone())).expect_err("snapshot error");
    assert_eq!(fail_err.code, "driver_error");
    assert!(
        !fail_dir.join(".phone-record.lock").exists(),
        ".phone-record.lock must be removed on capture error"
    );

    // 4. Two concurrent threads racing on the same existing empty 0700 --out + empty 0700 frames/.
    let race_dir = tmp.path().join("concurrent-race");
    mk_private_dir(&race_dir);
    mk_private_dir(&race_dir.join("frames"));
    let lock_path = race_dir.join(".phone-record.lock");

    let start_barrier = Arc::new(Barrier::new(2));
    let loser_done = Arc::new((Mutex::new(false), Condvar::new()));

    let png_a = sample_png_bytes(11);
    let png_b = sample_png_bytes(22);

    let spawn_recorder = |app: &'static str, png: Vec<u8>| {
        let dir = race_dir.clone();
        let lock_file = lock_path.clone();
        let barrier = Arc::clone(&start_barrier);
        let done_signal = Arc::clone(&loser_done);
        let cfg = make_cfg(dir);
        std::thread::spawn(move || {
            let mut dev = CoordinatedRecordDevice {
                inner: MockRecordDevice::new(
                    Platform::Android,
                    "emulator-5554",
                    "adb",
                    vec![MockRecordFrame {
                        screen: make_record_screen(app, app, 1080, 2400, vec![]),
                        png,
                    }],
                ),
                lock_path: lock_file,
                loser_done: Arc::clone(&done_signal),
            };
            barrier.wait();
            let res = execute_record(&mut dev, &cfg);
            if res.is_err() {
                let (mutex, cvar) = &*done_signal;
                let mut done = mutex.lock().expect("signal mutex");
                *done = true;
                cvar.notify_all();
            }
            (app, dev.inner.snapshot_calls, res)
        })
    };

    let h1 = spawn_recorder("com.example.thread1", png_a.clone());
    let h2 = spawn_recorder("com.example.thread2", png_b.clone());
    let results = [h1.join().expect("join t1"), h2.join().expect("join t2")];

    let mut winner: Option<(&str, crate::record::RecordOutcome)> = None;
    let mut loser: Option<(&str, usize, CliError)> = None;
    for (app, calls, res) in results {
        match res {
            Ok(outcome) => {
                assert!(winner.is_none(), "expected at most one winning recorder");
                assert_eq!(calls, 1);
                winner = Some((app, outcome));
            }
            Err(err) => {
                assert!(loser.is_none(), "expected at most one losing recorder");
                loser = Some((app, calls, err));
            }
        }
    }

    let (win_app, outcome) = winner.expect("exactly one recorder must succeed");
    let (_lose_app, lose_calls, lose_err) = loser.expect("exactly one recorder must fail");
    assert_eq!(lose_err.exit_code, crate::output::EXIT_BAD_REQUEST);
    assert_eq!(lose_err.code, "output_busy");
    assert_eq!(lose_calls, 0);
    assert_eq!(outcome.manifest.steps_recorded, 1);
    assert_eq!(outcome.manifest.steps[0].app, win_app);

    let expected_png = if win_app == "com.example.thread1" {
        png_a
    } else {
        png_b
    };
    assert_eq!(
        std::fs::read(race_dir.join("frames/step-0001.png")).expect("read winner frame"),
        expected_png
    );
    let frame_count = std::fs::read_dir(race_dir.join("frames"))
        .expect("read frames dir")
        .count();
    assert_eq!(frame_count, 1);
    assert!(
        !lock_path.exists(),
        ".phone-record.lock must be cleaned up after exit"
    );
}

// ---------------------------------------------------------------------------
// `phone watch` tests
// ---------------------------------------------------------------------------

fn watch_sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = crate::map::sha256_digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn write_test_recording_dir(
    dir: &std::path::Path,
    steps_spec: &[(&str, &str, u8)],
    audio_bytes: Option<&[u8]>,
) -> crate::record::RecordingManifest {
    use crate::record::{RecordedStep, RecordingManifest, RECORDING_SCHEMA_VERSION};

    let frames_dir = dir.join("frames");
    std::fs::create_dir_all(&frames_dir).expect("create frames dir");

    let mut steps = Vec::with_capacity(steps_spec.len());
    let mut unique_screens = std::collections::HashSet::new();
    let mut changed_steps = 0usize;
    let mut prev_key: Option<String> = None;
    let mut prev_sha: Option<String> = None;

    for (idx, (title, key, tag)) in steps_spec.iter().enumerate() {
        let step_num = idx + 1;
        let png = sample_png_bytes(*tag);
        let sha = watch_sha256_hex(&png);
        let rel = format!("frames/step-{step_num:04}.png");
        std::fs::write(dir.join(&rel), &png).expect("write test png");

        let changed =
            step_num == 1 || prev_key.as_deref() != Some(*key) || prev_sha.as_deref() != Some(&sha);
        if changed {
            changed_steps += 1;
        }
        unique_screens.insert((*key).to_string());
        prev_key = Some((*key).to_string());
        prev_sha = Some(sha.clone());

        steps.push(RecordedStep {
            step: step_num,
            timestamp_ms: 1_700_000_000_000 + (idx as u64) * 1000,
            elapsed_ms: (idx as u64) * 1000,
            seq: step_num as u64,
            app: "com.example.settings".to_string(),
            title: (*title).to_string(),
            screen_key: (*key).to_string(),
            layout: "button,text".to_string(),
            screen_width: Some(1080),
            screen_height: Some(2400),
            frame_path: rel,
            frame_sha256: sha,
            changed,
            controls: Vec::new(),
        });
    }

    let audio_path = audio_bytes.map(|bytes| {
        std::fs::write(dir.join("audio.wav"), bytes).expect("write audio.wav");
        "audio.wav".to_string()
    });

    let manifest = RecordingManifest {
        schema_version: RECORDING_SCHEMA_VERSION,
        platform: "android".to_string(),
        device: "emulator-5554".to_string(),
        driver: "adb".to_string(),
        started_at_ms: 1_700_000_000_000,
        duration_ms: (steps_spec.len().saturating_sub(1) as u64) * 1000,
        interval_ms: 1000,
        sanitized: false,
        steps_recorded: steps.len(),
        changed_steps,
        unique_screens: unique_screens.len(),
        video_path: None,
        audio_path,
        script_path: None,
        steps,
    };

    let encoded = serde_json::to_string_pretty(&manifest).expect("encode manifest");
    std::fs::write(dir.join("steps.json"), encoded).expect("write steps.json");
    manifest
}

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .expect("chmod script 0700");
}

fn base_watch_config(input: std::path::PathBuf) -> crate::watch::WatchRunConfig {
    use crate::cli::{WatchOcrMode, WatchTranscribeMode};
    use crate::record::ToolResolution;
    use crate::watch::{
        WatchRunConfig, DEFAULT_WATCH_FPS, DEFAULT_WATCH_LOOP_THRESHOLD, DEFAULT_WATCH_MAX_FRAMES,
    };

    WatchRunConfig {
        input,
        ocr: WatchOcrMode::None,
        transcribe: WatchTranscribeMode::None,
        byok_url: None,
        byok_model: None,
        byok_api_key: None,
        max_frames: DEFAULT_WATCH_MAX_FRAMES,
        fps: DEFAULT_WATCH_FPS,
        loop_threshold: DEFAULT_WATCH_LOOP_THRESHOLD,
        out_path: None,
        ffmpeg_tool: ToolResolution::Unavailable,
        tesseract_tool: ToolResolution::Unavailable,
        whisper_cli_tool: ToolResolution::Unavailable,
        whisper_tool: ToolResolution::Unavailable,
        whisper_model_path: None,
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn watch_cli_parsing_defaults_bounds_and_cloud_rejection() {
    use crate::cli::{WatchOcrMode, WatchSpec, WatchTranscribeMode};

    assert!(usage_for(None).contains("watch <dir-or-video> [options]"));
    let help = usage_for(Some("watch"));
    for flag in [
        "--ocr",
        "--transcribe",
        "--byok-url",
        "--byok-model",
        "--max-frames",
        "--fps",
        "--loop-threshold",
        "--out",
        "--format",
        "--json",
    ] {
        assert!(help.contains(flag), "watch help missing {flag}: {help}");
    }

    // CLI-only: watch must NOT be exposed as an MCP tool.
    assert!(
        !mcp_tool_definitions()
            .iter()
            .any(|def| def.get("name").and_then(Value::as_str) == Some("phone_watch")),
        "phone watch must stay CLI-only and not be exposed as an MCP tool"
    );

    let parsed = parse_args(&s(&["watch", "./recording-dir"])).expect("default watch args");
    assert_eq!(
        parsed.command,
        Command::Watch(WatchSpec {
            input: "./recording-dir".to_string(),
            ocr: WatchOcrMode::Auto,
            transcribe: WatchTranscribeMode::Auto,
            byok_url: None,
            byok_model: None,
            max_frames: 60,
            fps: 1.0,
            loop_threshold: 3,
            out_path: None,
        })
    );

    let parsed_byok = parse_args(&s(&[
        "watch",
        "demo.mp4",
        "--ocr",
        "byok",
        "--transcribe=whisper",
        "--byok-url",
        "https://api.example.com/v1/chat/completions",
        "--byok-model=vision-fast",
        "--max-frames",
        "120",
        "--fps=2.5",
        "--loop-threshold",
        "4",
        "--out",
        "report.md",
        "--format",
        "markdown",
    ]))
    .expect("explicit watch args");
    assert_eq!(parsed_byok.global.output_format(), OutputFormat::Markdown);
    assert_eq!(
        parsed_byok.command,
        Command::Watch(WatchSpec {
            input: "demo.mp4".to_string(),
            ocr: WatchOcrMode::Byok,
            transcribe: WatchTranscribeMode::Whisper,
            byok_url: Some("https://api.example.com/v1/chat/completions".to_string()),
            byok_model: Some("vision-fast".to_string()),
            max_frames: 120,
            fps: 2.5,
            loop_threshold: 4,
            out_path: Some("report.md".to_string()),
        })
    );

    // Invalid invocations must all fail with exit-2 bad_request / unsupported_option.
    let invalid_cases: &[&[&str]] = &[
        &["watch"],
        &["watch", "a.mp4", "b.mp4"],
        &["watch", "   "],
        &["watch", "bad\0path"],
        &["watch", "bad\npath"],
        &["watch", "demo.mp4", "--ocr", "invalid"],
        &["watch", "demo.mp4", "--ocr", "auto", "--ocr", "none"],
        &["watch", "demo.mp4", "--transcribe", "invalid"],
        &[
            "watch",
            "demo.mp4",
            "--transcribe",
            "auto",
            "--transcribe",
            "none",
        ],
        &["watch", "demo.mp4", "--max-frames", "0"],
        &["watch", "demo.mp4", "--max-frames", "501"],
        &["watch", "demo.mp4", "--max-frames", "abc"],
        &["watch", "demo.mp4", "--fps", "0"],
        &["watch", "demo.mp4", "--fps", "0.05"],
        &["watch", "demo.mp4", "--fps", "10.1"],
        &["watch", "demo.mp4", "--fps", "NaN"],
        &["watch", "demo.mp4", "--fps", "inf"],
        &["watch", "demo.mp4", "--loop-threshold", "1"],
        &["watch", "demo.mp4", "--loop-threshold", "21"],
        &[
            "watch",
            "demo.mp4",
            "--byok-url",
            "https://api.example.com/v1",
        ],
        &["watch", "demo.mp4", "--byok-model", "vision-model"],
        &["watch", "demo.mp4", "--ocr", "byok"],
        &[
            "watch",
            "demo.mp4",
            "--ocr",
            "byok",
            "--byok-url",
            "https://api.example.com/v1",
        ],
        &[
            "watch",
            "demo.mp4",
            "--ocr",
            "byok",
            "--byok-url",
            "http://example.com/v1",
            "--byok-model",
            "vision-model",
        ],
        &[
            "watch",
            "demo.mp4",
            "--ocr",
            "byok",
            "--byok-url",
            "https://user:pass@api.example.com/v1",
            "--byok-model",
            "vision-model",
        ],
        &["watch", "demo.mp4", "--out", "bad\nreport.json"],
        &["watch", "demo.mp4", "--unknown-flag"],
    ];
    for case in invalid_cases {
        let err = parse_args(&s(case)).expect_err(&format!("expected error for {case:?}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST, "case={case:?} err={err:?}");
    }

    let missing_model_err = parse_args(&s(&[
        "watch",
        "demo.mp4",
        "--ocr",
        "byok",
        "--byok-url",
        "https://api.example.com/v1",
    ]))
    .expect_err("--ocr byok without --byok-model must fail");
    assert_eq!(missing_model_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(missing_model_err.code, "bad_request");
    assert!(
        missing_model_err
            .message
            .contains("--ocr byok requires --byok-model <name>"),
        "unexpected error message: {}",
        missing_model_err.message
    );

    // --cloud rejected cleanly with exit-2 unsupported_mode.
    let cloud_parsed =
        parse_args(&s(&["--cloud", "watch", "./recording-dir"])).expect("parse --cloud watch");
    let err = dispatch_command(&cloud_parsed.global, &cloud_parsed.command)
        .expect_err("--cloud watch must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsupported_mode");
}

#[test]
fn watch_byok_url_validation_and_endpoint_resolution() {
    use crate::watch::{resolve_byok_endpoint, validate_byok_url};

    for ok_url in [
        "https://api.example.com/v1/chat/completions",
        "https://api.example.com/v1",
        "https://api.example.com",
        "http://127.0.0.1:8080/v1/chat/completions",
        "http://localhost:11434/v1",
        "http://[::1]:8080/v1/chat/completions",
    ] {
        assert!(
            validate_byok_url(ok_url).is_ok(),
            "expected valid BYOK URL: {ok_url}"
        );
    }

    assert_eq!(
        resolve_byok_endpoint("https://api.example.com").expect("origin endpoint"),
        "https://api.example.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_byok_endpoint("https://api.example.com/v1").expect("v1 endpoint"),
        "https://api.example.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_byok_endpoint("http://127.0.0.1:9000/custom/ocr").expect("custom endpoint"),
        "http://127.0.0.1:9000/custom/ocr"
    );

    let secret_token = "super-secret-cred-9876";
    let bad_urls = [
        "http://api.example.com/v1/chat/completions".to_string(),
        "http://192.168.1.50:8080/v1".to_string(),
        "http://0.0.0.0:8080/v1".to_string(),
        format!("https://alice:{secret_token}@api.example.com/v1"),
        format!("https://{secret_token}@api.example.com/v1"),
        "https://@api.example.com/v1".to_string(),
        "https://api.example.com/v1\r\nX-Inject: 1".to_string(),
        "https://api.example.com/v1\0".to_string(),
        "ftp://api.example.com/v1".to_string(),
        "file:///etc/passwd".to_string(),
    ];
    for bad in &bad_urls {
        let err = validate_byok_url(bad).expect_err(&format!("must reject {bad}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "bad_request");
        assert!(
            !err.message.contains(secret_token),
            "BYOK URL error leaked credential: {}",
            err.message
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn watch_recording_confinement_rejects_traversal_absolute_nul_and_symlinks() {
    use crate::watch::execute_watch;

    let tmp = tempfile::tempdir().expect("tempdir");
    let outside_png = tmp.path().join("outside.png");
    std::fs::write(&outside_png, sample_png_bytes(99)).expect("write outside png");
    let outside_wav = tmp.path().join("outside.wav");
    std::fs::write(&outside_wav, vec![0u8; 64]).expect("write outside wav");

    // 1. Relative traversal `../outside.png`
    let rec_trav = tmp.path().join("rec-trav");
    let mut manifest = write_test_recording_dir(&rec_trav, &[("Home", "k111", 1)], None);
    manifest.steps[0].frame_path = "../outside.png".to_string();
    std::fs::write(
        rec_trav.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode"),
    )
    .expect("rewrite steps.json");
    let err = execute_watch(&base_watch_config(rec_trav), OutputFormat::Compact, false)
        .expect_err("traversal must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");

    // 2. Absolute framePath
    let rec_abs = tmp.path().join("rec-abs");
    let mut manifest = write_test_recording_dir(&rec_abs, &[("Home", "k111", 1)], None);
    manifest.steps[0].frame_path = outside_png.display().to_string();
    std::fs::write(
        rec_abs.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode"),
    )
    .expect("rewrite steps.json");
    let err = execute_watch(&base_watch_config(rec_abs), OutputFormat::Compact, false)
        .expect_err("absolute framePath must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");

    // 3. NUL character in framePath
    let rec_nul = tmp.path().join("rec-nul");
    let mut manifest = write_test_recording_dir(&rec_nul, &[("Home", "k111", 1)], None);
    manifest.steps[0].frame_path = "frames/step-\x00001.png".to_string();
    std::fs::write(
        rec_nul.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode"),
    )
    .expect("rewrite steps.json");
    let err = execute_watch(&base_watch_config(rec_nul), OutputFormat::Compact, false)
        .expect_err("NUL framePath must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");

    // 4. Audio traversal `../outside.wav`
    let rec_audio_trav = tmp.path().join("rec-audio-trav");
    let mut manifest = write_test_recording_dir(&rec_audio_trav, &[("Home", "k111", 1)], None);
    manifest.audio_path = Some("../outside.wav".to_string());
    std::fs::write(
        rec_audio_trav.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode"),
    )
    .expect("rewrite steps.json");
    let err = execute_watch(
        &base_watch_config(rec_audio_trav),
        OutputFormat::Compact,
        false,
    )
    .expect_err("audio traversal must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");

    // 5. Symlink frame escaping recording root + symlink frames/ dir + symlink audioPath
    #[cfg(unix)]
    {
        let rec_sym_frame = tmp.path().join("rec-sym-frame");
        let _ = write_test_recording_dir(&rec_sym_frame, &[("Home", "k111", 1)], None);
        let frame1 = rec_sym_frame.join("frames/step-0001.png");
        std::fs::remove_file(&frame1).expect("remove real frame");
        std::os::unix::fs::symlink(&outside_png, &frame1).expect("symlink frame");
        let err = execute_watch(
            &base_watch_config(rec_sym_frame),
            OutputFormat::Compact,
            false,
        )
        .expect_err("symlink frame must fail");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsafe_path");

        let rec_sym_dir = tmp.path().join("rec-sym-dir");
        let outside_frames = tmp.path().join("outside-frames");
        std::fs::create_dir_all(&outside_frames).expect("mkdir outside-frames");
        std::fs::write(outside_frames.join("step-0001.png"), sample_png_bytes(1))
            .expect("write outside frame");
        let _ = write_test_recording_dir(&rec_sym_dir, &[("Home", "k111", 1)], None);
        std::fs::remove_dir_all(rec_sym_dir.join("frames")).expect("remove real frames dir");
        std::os::unix::fs::symlink(&outside_frames, rec_sym_dir.join("frames"))
            .expect("symlink frames dir");
        let err = execute_watch(
            &base_watch_config(rec_sym_dir),
            OutputFormat::Compact,
            false,
        )
        .expect_err("symlink frames dir must fail");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsafe_path");

        let rec_sym_audio = tmp.path().join("rec-sym-audio");
        let _ = write_test_recording_dir(&rec_sym_audio, &[("Home", "k111", 1)], Some(&[0u8; 64]));
        std::fs::remove_file(rec_sym_audio.join("audio.wav")).expect("rm audio");
        std::os::unix::fs::symlink(&outside_wav, rec_sym_audio.join("audio.wav"))
            .expect("symlink audio");
        let err = execute_watch(
            &base_watch_config(rec_sym_audio),
            OutputFormat::Compact,
            false,
        )
        .expect_err("symlink audioPath must fail");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsafe_path");
    }

    // 6. Checksum mismatch rejected cleanly
    let rec_bad_sha = tmp.path().join("rec-bad-sha");
    let _ = write_test_recording_dir(&rec_bad_sha, &[("Home", "k111", 1)], None);
    std::fs::write(
        rec_bad_sha.join("frames/step-0001.png"),
        sample_png_bytes(2),
    )
    .expect("tamper frame");
    let err = execute_watch(
        &base_watch_config(rec_bad_sha),
        OutputFormat::Compact,
        false,
    )
    .expect_err("checksum mismatch must fail");
    assert_eq!(err.code, "checksum_mismatch");
}

#[test]
#[allow(clippy::too_many_lines)]
fn watch_out_refuses_input_clobber_and_writes_atomic_0600() {
    use crate::watch::{execute_watch, WatchReport};

    let tmp = tempfile::tempdir().expect("tempdir");
    let rec = tmp.path().join("rec");
    let _ = write_test_recording_dir(&rec, &[("Home", "k111", 1), ("Settings", "k222", 2)], None);
    let original_steps = std::fs::read_to_string(rec.join("steps.json")).expect("read steps.json");

    let clobber_targets = [
        rec.join("steps.json"),
        rec.join("frames").join("report.json"),
        rec.join("frames").join("..").join("steps.json"),
        rec.join("recording.mp4"),
        rec.join("audio.wav"),
        rec.join("replay.sh"),
    ];
    for target in clobber_targets {
        let mut cfg = base_watch_config(rec.clone());
        cfg.out_path = Some(target.clone());
        let err = execute_watch(&cfg, OutputFormat::Json, true)
            .expect_err(&format!("must refuse --out {}", target.display()));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsafe_path");
    }
    assert_eq!(
        std::fs::read_to_string(rec.join("steps.json")).expect("steps.json intact"),
        original_steps
    );

    #[cfg(unix)]
    {
        let real_target = tmp.path().join("real-file.json");
        std::fs::write(&real_target, "preserve-me").expect("write real target");
        let sym_out = tmp.path().join("sym-report.json");
        std::os::unix::fs::symlink(&real_target, &sym_out).expect("symlink out");
        let mut cfg = base_watch_config(rec.clone());
        cfg.out_path = Some(sym_out);
        let err =
            execute_watch(&cfg, OutputFormat::Json, true).expect_err("must refuse symlink --out");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsafe_path");
        assert_eq!(
            std::fs::read_to_string(&real_target).expect("preserve target"),
            "preserve-me"
        );
    }

    // Valid --out writes atomically with 0600 permissions and parses back as WatchReport v1.
    // Also exercise passing `steps.json` directly as Mode A input.
    let out_json = tmp.path().join("watch-report.json");
    let mut cfg = base_watch_config(rec.join("steps.json"));
    cfg.out_path = Some(out_json.clone());
    let outcome = execute_watch(&cfg, OutputFormat::Compact, false).expect("valid watch --out");
    assert_eq!(outcome.out_path.as_deref(), Some(out_json.as_path()));
    assert!(out_json.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::symlink_metadata(&out_json)
            .expect("out metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "--out report must be 0600");
    }

    let raw = std::fs::read_to_string(&out_json).expect("read out_json");
    let parsed: WatchReport = serde_json::from_str(&raw).expect("parse WatchReport");
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.total_frames, 2);
    assert_eq!(parsed.unique_frames, 2);
    assert_eq!(parsed.scene_changes, 1);
}

#[test]
fn watch_detects_stalls_2_step_3_step_and_4_step_cycles_without_spurious_matches() {
    use crate::watch::{detect_loops, LoopKind, LoopStateItem};

    let make_items = |seq: &[&str]| -> Vec<LoopStateItem> {
        seq.iter()
            .enumerate()
            .map(|(idx, tag)| LoopStateItem {
                step: idx + 1,
                signature: (*tag).to_string(),
                state_id: (*tag).to_string(),
                title: Some((*tag).to_string()),
            })
            .collect()
    };

    // 1. Pure stall: 6 identical states must be reported ONCE as a stall, never as a 2/3-cycle.
    let stall_loops = detect_loops(&make_items(&["A", "A", "A", "A", "A", "A"]), 3);
    assert_eq!(stall_loops.len(), 1);
    assert_eq!(stall_loops[0].kind, LoopKind::Stall);
    assert_eq!(stall_loops[0].period, 1);
    assert_eq!(stall_loops[0].start_step, 1);
    assert_eq!(stall_loops[0].end_step, 6);
    assert_eq!(stall_loops[0].repetitions, 6);
    assert_eq!(stall_loops[0].states, vec!["A"]);

    // 2. 2-step cycle A -> B -> A -> B -> A -> B
    let cyc2 = detect_loops(&make_items(&["X", "A", "B", "A", "B", "A", "B", "Y"]), 3);
    assert_eq!(cyc2.len(), 1);
    assert_eq!(cyc2[0].kind, LoopKind::Cycle);
    assert_eq!(cyc2[0].period, 2);
    assert_eq!(cyc2[0].start_step, 2);
    assert_eq!(cyc2[0].end_step, 7);
    assert_eq!(cyc2[0].repetitions, 3);
    assert_eq!(cyc2[0].states, vec!["A", "B"]);

    // 3. 3-step cycle A -> B -> C repeated 3 times
    let cyc3 = detect_loops(
        &make_items(&["A", "B", "C", "A", "B", "C", "A", "B", "C"]),
        3,
    );
    assert_eq!(cyc3.len(), 1);
    assert_eq!(cyc3[0].kind, LoopKind::Cycle);
    assert_eq!(cyc3[0].period, 3);
    assert_eq!(cyc3[0].start_step, 1);
    assert_eq!(cyc3[0].end_step, 9);
    assert_eq!(cyc3[0].repetitions, 3);
    assert_eq!(cyc3[0].states, vec!["A", "B", "C"]);

    // 4. 4-step cycle A -> B -> C -> D repeated 3 times
    let cyc4 = detect_loops(
        &make_items(&["A", "B", "C", "D", "A", "B", "C", "D", "A", "B", "C", "D"]),
        3,
    );
    assert_eq!(cyc4.len(), 1);
    assert_eq!(cyc4[0].kind, LoopKind::Cycle);
    assert_eq!(cyc4[0].period, 4);
    assert_eq!(cyc4[0].repetitions, 3);

    // 5. Combined stall + 2-step cycle in one sequence
    let combo = detect_loops(
        &make_items(&["S", "S", "S", "P", "Q", "P", "Q", "P", "Q"]),
        3,
    );
    assert_eq!(combo.len(), 2);
    assert_eq!(combo[0].kind, LoopKind::Stall);
    assert_eq!(combo[0].start_step, 1);
    assert_eq!(combo[0].end_step, 3);
    assert_eq!(combo[1].kind, LoopKind::Cycle);
    assert_eq!(combo[1].period, 2);
    assert_eq!(combo[1].start_step, 4);
    assert_eq!(combo[1].end_step, 9);

    // 6. Below threshold emits zero loops
    assert!(detect_loops(&make_items(&["A", "B", "A", "B"]), 3).is_empty());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn watch_deduped_fake_tesseract_and_whisper_adapters() {
    use crate::cli::{WatchOcrMode, WatchTranscribeMode};
    use crate::record::ToolResolution;
    use crate::watch::{execute_watch, format_watch_output, LoopKind};

    let tmp = tempfile::tempdir().expect("tempdir");
    let rec = tmp.path().join("rec");
    // 6 frames: [1, 1, 1, 2, 1, 2] -> only 2 unique PNGs, stall on steps 1-3!
    let fake_wav = vec![b'R'; 128];
    let _ = write_test_recording_dir(
        &rec,
        &[
            ("Settings", "k_set", 1),
            ("Settings", "k_set", 1),
            ("Settings", "k_set", 1),
            ("Wi-Fi", "k_wifi", 2),
            ("Settings", "k_set", 1),
            ("Wi-Fi", "k_wifi", 2),
        ],
        Some(&fake_wav),
    );

    let tess_calls = tmp.path().join("tess-calls.log");
    let fake_tess = tmp.path().join("fake-tesseract");
    write_executable_script(
        &fake_tess,
        &format!(
            "#!/usr/bin/env sh\nset -eu\necho \"$*\" >> '{}'\nbase=$(basename \"$1\")\ncase \"$base\" in\n  step-0001.png) echo 'Settings Menu' ;;\n  *) echo 'Wi-Fi Networks' ;;\nesac\n",
            tess_calls.display()
        ),
    );

    let whisper_model_file = tmp.path().join("local-whisper-model.bin");
    std::fs::write(&whisper_model_file, b"fake-whisper-model").expect("write whisper model");

    let fake_whisper = tmp.path().join("fake-whisper");
    write_executable_script(
        &fake_whisper,
        "#!/usr/bin/env sh\nset -eu\naudio=\"$1\"\nshift\nout_dir=''\nmodel_arg=''\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = '--output_dir' ]; then\n    out_dir=\"$2\"\n    shift 2\n  elif [ \"$1\" = '--model' ]; then\n    model_arg=\"$2\"\n    shift 2\n  else\n    shift\n  fi\ndone\ntest -n \"$model_arg\"\ntest -f \"$model_arg\"\nstem=$(basename \"$audio\" .wav)\nprintf 'Opening Wi-Fi settings\\n' > \"$out_dir/$stem.txt\"\n",
    );

    let mut cfg = base_watch_config(rec.clone());
    cfg.ocr = WatchOcrMode::Tesseract;
    cfg.transcribe = WatchTranscribeMode::Whisper;
    cfg.tesseract_tool = ToolResolution::Explicit(fake_tess);
    cfg.whisper_tool = ToolResolution::Explicit(fake_whisper.clone());
    cfg.whisper_model_path = Some(whisper_model_file.clone());

    let outcome = execute_watch(&cfg, OutputFormat::Markdown, true).expect("watch with fake tools");
    let r = &outcome.report;
    assert_eq!(r.total_frames, 6);
    assert_eq!(r.unique_frames, 2);
    assert_eq!(r.scene_changes, 3);
    assert_eq!(r.ocr_provider, "tesseract");
    assert_eq!(r.transcribe_provider, "whisper");
    assert_eq!(r.transcript.as_deref(), Some("Opening Wi-Fi settings"));
    assert_eq!(r.loops.len(), 1);
    assert_eq!(r.loops[0].kind, LoopKind::Stall);
    assert_eq!(r.loops[0].start_step, 1);
    assert_eq!(r.loops[0].end_step, 3);

    // Deduplication: 6 frames with only 2 unique PNG SHA-256 digests -> tesseract invoked twice.
    let call_lines: Vec<String> = std::fs::read_to_string(&tess_calls)
        .expect("read tess log")
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        call_lines.len(),
        2,
        "tesseract should be deduplicated by frameSha256: {call_lines:?}"
    );
    assert!(call_lines[0].contains("stdout --psm 6"));
    assert_eq!(r.timeline[0].ocr_text.as_deref(), Some("Settings Menu"));
    assert_eq!(r.timeline[1].ocr_text.as_deref(), Some("Settings Menu"));
    assert_eq!(r.timeline[3].ocr_text.as_deref(), Some("Wi-Fi Networks"));
    assert_eq!(r.timeline[5].ocr_text.as_deref(), Some("Wi-Fi Networks"));

    // Verify markdown and json outputs contain expected schema fields.
    let md_out = format_watch_output(&outcome, OutputFormat::Markdown);
    assert!(md_out.text.contains("# Phone Watch Report"));
    assert!(md_out.text.contains("Opening Wi-Fi settings"));
    let env = md_out.to_json_envelope();
    assert_eq!(env["ok"], json!(true));
    assert_eq!(env["schemaVersion"], json!(1));
    assert_eq!(env["ocrProvider"], json!("tesseract"));
    assert_eq!(env["transcribeProvider"], json!("whisper"));
    assert_eq!(env["transcript"], json!("Opening Wi-Fi settings"));

    let mut cfg_py_auto_nomodel = base_watch_config(rec.clone());
    cfg_py_auto_nomodel.transcribe = WatchTranscribeMode::Auto;
    cfg_py_auto_nomodel.whisper_tool = ToolResolution::Explicit(fake_whisper.clone());
    let py_auto_out = execute_watch(&cfg_py_auto_nomodel, OutputFormat::Compact, false)
        .expect("auto mode skips unset python whisper model");
    assert_eq!(py_auto_out.report.transcribe_provider, "none");
    assert!(py_auto_out.report.transcript.is_none());
    assert!(py_auto_out
        .report
        .notes
        .iter()
        .any(|n| n.contains("PHONE_CLI_WHISPER_MODEL")));

    let mut cfg_py_forced_nomodel = base_watch_config(rec.clone());
    cfg_py_forced_nomodel.transcribe = WatchTranscribeMode::Whisper;
    cfg_py_forced_nomodel.whisper_tool = ToolResolution::Explicit(fake_whisper.clone());
    let py_err = execute_watch(&cfg_py_forced_nomodel, OutputFormat::Compact, false)
        .expect_err("forced python whisper with unset model must fail");
    assert_eq!(py_err.code, "missing_dependency");
    assert!(py_err
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("PHONE_CLI_WHISPER_MODEL=/path/to/local-model")));

    // Test whisper-cli without model: auto mode skips with note; forced whisper fails with hint.
    let fake_wcli = tmp.path().join("fake-whisper-cli");
    write_executable_script(
        &fake_wcli,
        "#!/usr/bin/env sh\nset -eu\nprintf 'CLI transcript line\\n'\n",
    );
    let mut cfg_auto_nomodel = base_watch_config(rec.clone());
    cfg_auto_nomodel.transcribe = WatchTranscribeMode::Auto;
    cfg_auto_nomodel.whisper_cli_tool = ToolResolution::Explicit(fake_wcli.clone());
    let auto_out = execute_watch(&cfg_auto_nomodel, OutputFormat::Compact, false)
        .expect("auto mode skips unset whisper-cli model");
    assert_eq!(auto_out.report.transcribe_provider, "none");
    assert!(auto_out.report.transcript.is_none());
    assert!(auto_out
        .report
        .notes
        .iter()
        .any(|n| n.contains("PHONE_CLI_WHISPER_MODEL")));

    let mut cfg_forced_nomodel = base_watch_config(rec.clone());
    cfg_forced_nomodel.transcribe = WatchTranscribeMode::Whisper;
    cfg_forced_nomodel.whisper_cli_tool = ToolResolution::Explicit(fake_wcli.clone());
    let err = execute_watch(&cfg_forced_nomodel, OutputFormat::Compact, false)
        .expect_err("forced whisper with unset model must fail");
    assert_eq!(err.code, "missing_dependency");
    assert!(err
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("PHONE_CLI_WHISPER_MODEL")));

    // Forced whisper-cli with valid regular model file succeeds; symlink model rejected.
    let model_file = tmp.path().join("ggml-tiny.bin");
    std::fs::write(&model_file, b"fake-model").expect("write model");
    let mut cfg_wcli_ok = base_watch_config(rec.clone());
    cfg_wcli_ok.transcribe = WatchTranscribeMode::Whisper;
    cfg_wcli_ok.whisper_cli_tool = ToolResolution::Explicit(fake_wcli.clone());
    cfg_wcli_ok.whisper_model_path = Some(model_file.clone());
    let wcli_out =
        execute_watch(&cfg_wcli_ok, OutputFormat::Compact, false).expect("whisper-cli succeeds");
    assert_eq!(wcli_out.report.transcribe_provider, "whisper-cli");
    assert_eq!(
        wcli_out.report.transcript.as_deref(),
        Some("CLI transcript line")
    );

    let sym_model = tmp.path().join("sym-model.bin");
    std::os::unix::fs::symlink(&model_file, &sym_model).expect("symlink model");
    let mut cfg_wcli_sym = base_watch_config(rec.clone());
    cfg_wcli_sym.transcribe = WatchTranscribeMode::Whisper;
    cfg_wcli_sym.whisper_cli_tool = ToolResolution::Explicit(fake_wcli);
    cfg_wcli_sym.whisper_model_path = Some(sym_model.clone());
    let sym_err = execute_watch(&cfg_wcli_sym, OutputFormat::Compact, false)
        .expect_err("symlink whisper model must be rejected");
    assert_eq!(sym_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(sym_err.code, "unsafe_path");

    let mut cfg_py_sym = base_watch_config(rec);
    cfg_py_sym.transcribe = WatchTranscribeMode::Whisper;
    cfg_py_sym.whisper_tool = ToolResolution::Explicit(fake_whisper);
    cfg_py_sym.whisper_model_path = Some(sym_model);
    let py_sym_err = execute_watch(&cfg_py_sym, OutputFormat::Compact, false)
        .expect_err("symlink python whisper model must be rejected");
    assert_eq!(py_sym_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(py_sym_err.code, "unsafe_path");
}

fn read_loopback_http_request(stream: &mut TcpStream) -> (String, Vec<String>, Vec<u8>) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let read_n = reader.read_line(&mut line).unwrap_or(0);
        if read_n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let trimmed = line.trim().to_string();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
        headers.push(trimmed);
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body);
    }
    (request_line, headers, body)
}

#[test]
#[allow(clippy::too_many_lines)]
fn watch_byok_loopback_vision_server_dedups_checks_auth_and_never_leaks_key() {
    use crate::cli::WatchOcrMode;
    use crate::watch::execute_watch;

    type RecordedByokRequests = Arc<Mutex<Vec<(Vec<String>, Value)>>>;

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::tempdir().expect("tempdir");
    let rec = tmp.path().join("rec");
    // 3 frames, 2 unique PNGs (tags 10, 10, 20) -> BYOK server must receive exactly 2 POSTs.
    let _ = write_test_recording_dir(
        &rec,
        &[
            ("Screen A", "k_a", 10),
            ("Screen A", "k_a", 10),
            ("Screen B", "k_b", 20),
        ],
        None,
    );

    let test_bearer_val = ["loopback", "placeholder", "value"].join("-");

    // 1. Success path with deduplication + Authorization header + base64 PNG payload verification.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let seen_requests: RecordedByokRequests = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_requests);
    let server = thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept byok req");
            let (_req_line, headers, body) = read_loopback_http_request(&mut stream);
            let parsed: Value = serde_json::from_slice(&body).expect("parse byok json");
            seen_clone.lock().expect("lock").push((headers, parsed));
            let resp_body = json!({
                "choices": [{
                    "message": {
                        "content": format!("BYOK Frame {}", idx + 1)
                    }
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(response.as_bytes()).expect("write resp");
        }
    });

    let mut cfg = base_watch_config(rec.clone());
    cfg.ocr = WatchOcrMode::Byok;
    cfg.byok_url = Some(format!("http://{addr}/v1"));
    cfg.byok_model = Some("test-vision-model".to_string());
    cfg.byok_api_key = Some(test_bearer_val.clone());

    // Debug output must never leak the API key.
    let dbg_str = format!("{cfg:?}");
    assert!(
        !dbg_str.contains(&test_bearer_val),
        "WatchRunConfig Debug leaked API key: {dbg_str}"
    );

    let outcome = execute_watch(&cfg, OutputFormat::Json, true).expect("byok watch succeeds");
    server.join().expect("server thread");

    let reqs = seen_requests.lock().expect("lock reqs");
    assert_eq!(reqs.len(), 2, "identical frames must be deduplicated");
    for (headers, payload) in reqs.iter() {
        assert!(
            headers.iter().any(
                |h| h.eq_ignore_ascii_case(&format!("authorization: bearer {test_bearer_val}"))
            ),
            "missing Bearer auth header: {headers:?}"
        );
        assert_eq!(payload["model"], json!("test-vision-model"));
        let img_url = payload["messages"][0]["content"][1]["image_url"]["url"]
            .as_str()
            .expect("image_url string");
        assert!(img_url.starts_with("data:image/png;base64,"));
    }

    assert_eq!(outcome.report.ocr_provider, "byok");
    assert_eq!(
        outcome.report.timeline[0].ocr_text.as_deref(),
        Some("BYOK Frame 1")
    );
    assert_eq!(
        outcome.report.timeline[1].ocr_text.as_deref(),
        Some("BYOK Frame 1")
    );
    assert_eq!(
        outcome.report.timeline[2].ocr_text.as_deref(),
        Some("BYOK Frame 2")
    );

    // 2. Error path: upstream HTTP 500 echoing secret key must scrub key from CliError.
    let err_listener = TcpListener::bind("127.0.0.1:0").expect("bind err server");
    let err_addr = err_listener.local_addr().expect("err addr");
    let err_secret = test_bearer_val.clone();
    let err_server = thread::spawn(move || {
        let (mut stream, _) = err_listener.accept().expect("accept err req");
        let _ = read_loopback_http_request(&mut stream);
        let body = json!({
            "error": {
                "message": format!("bad token {err_secret} rejected upstream")
            }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .expect("write err resp");
    });

    let mut err_cfg = base_watch_config(rec.clone());
    err_cfg.ocr = WatchOcrMode::Byok;
    err_cfg.byok_url = Some(format!("http://{err_addr}/v1/chat/completions"));
    err_cfg.byok_model = Some("vision-model".to_string());
    err_cfg.byok_api_key = Some(test_bearer_val.clone());
    let err = execute_watch(&err_cfg, OutputFormat::Compact, false)
        .expect_err("HTTP 500 must return ocr_error");
    err_server.join().expect("err server join");
    assert_eq!(err.code, "ocr_error");
    assert!(
        !err.message.contains(&test_bearer_val),
        "BYOK HTTP error leaked API key: {}",
        err.message
    );
    assert!(err.message.contains("[redacted]"));

    // 3. Missing --byok-model rejected cleanly with exit-2 bad_request.
    let mut nomodel_cfg = base_watch_config(rec.clone());
    nomodel_cfg.ocr = WatchOcrMode::Byok;
    nomodel_cfg.byok_url = Some("https://api.example.com/v1".to_string());
    nomodel_cfg.byok_model = None;
    nomodel_cfg.byok_api_key = Some(test_bearer_val);
    let nomodel_err = execute_watch(&nomodel_cfg, OutputFormat::Compact, false)
        .expect_err("missing BYOK model must fail");
    assert_eq!(nomodel_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(nomodel_err.code, "bad_request");
    assert!(nomodel_err
        .message
        .contains("--ocr byok requires --byok-model <name>"));

    // 4. Missing API key rejected cleanly with exit-2 bad_request.
    let mut nokey_cfg = base_watch_config(rec);
    nokey_cfg.ocr = WatchOcrMode::Byok;
    nokey_cfg.byok_url = Some("https://api.example.com/v1".to_string());
    nokey_cfg.byok_model = Some("vision-model".to_string());
    nokey_cfg.byok_api_key = None;
    let nokey_err = execute_watch(&nokey_cfg, OutputFormat::Compact, false)
        .expect_err("missing BYOK key must fail");
    assert_eq!(nokey_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(nokey_err.code, "bad_request");
}

#[test]
fn watch_out_protects_unsampled_manifest_frames_and_optional_artifacts() {
    use crate::watch::execute_watch;

    let tmp = tempfile::tempdir().expect("tempdir");
    let rec = tmp.path().join("rec-unsampled");
    let mut manifest = write_test_recording_dir(
        &rec,
        &[("One", "k1", 1), ("Two", "k2", 2), ("Three", "k3", 3)],
        None,
    );

    let extra_dir = rec.join("extra");
    std::fs::create_dir_all(&extra_dir).expect("create extra dir");
    let step3_bytes = sample_png_bytes(33);
    let step3_path = extra_dir.join("step-0003.png");
    std::fs::write(&step3_path, &step3_bytes).expect("write step 3 frame");
    manifest.steps[2].frame_path = "extra/step-0003.png".to_string();
    manifest.steps[2].frame_sha256 = watch_sha256_hex(&step3_bytes);

    let media_dir = rec.join("media");
    std::fs::create_dir_all(&media_dir).expect("create media dir");
    let video_path = media_dir.join("clip.mp4");
    std::fs::write(&video_path, b"video-bytes").expect("write custom video");
    manifest.video_path = Some("media/clip.mp4".to_string());

    let scripts_dir = rec.join("scripts");
    std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");
    let script_path = scripts_dir.join("run.sh");
    std::fs::write(&script_path, b"#!/bin/sh\n").expect("write custom script");
    manifest.script_path = Some("scripts/run.sh".to_string());

    std::fs::write(
        rec.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode manifest"),
    )
    .expect("rewrite steps.json");

    let mut cfg = base_watch_config(rec.clone());
    cfg.max_frames = 1;
    cfg.out_path = Some(step3_path.clone());
    let err = execute_watch(&cfg, OutputFormat::Json, true)
        .expect_err("unsampled framePath outside frames/ must be protected");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsafe_path");
    assert_eq!(
        std::fs::read(&step3_path).expect("read untouched step 3"),
        step3_bytes
    );

    for (target, expected) in [
        (&video_path, b"video-bytes".as_slice()),
        (&script_path, b"#!/bin/sh\n".as_slice()),
    ] {
        let mut artifact_cfg = base_watch_config(rec.clone());
        artifact_cfg.max_frames = 1;
        artifact_cfg.out_path = Some(target.clone());
        let artifact_err = execute_watch(&artifact_cfg, OutputFormat::Json, true)
            .expect_err("manifest optional artifact must be protected");
        assert_eq!(artifact_err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(artifact_err.code, "unsafe_path");
        assert_eq!(
            std::fs::read(target).expect("read untouched artifact"),
            expected
        );
    }

    manifest.video_path = Some(String::new());
    manifest.script_path = None;
    std::fs::write(
        rec.join("steps.json"),
        serde_json::to_string_pretty(&manifest).expect("encode manifest"),
    )
    .expect("rewrite steps.json");
    let safe_out = tmp.path().join("safe-report.json");
    let mut ok_cfg = base_watch_config(rec);
    ok_cfg.max_frames = 1;
    ok_cfg.out_path = Some(safe_out.clone());
    let outcome = execute_watch(&ok_cfg, OutputFormat::Json, true)
        .expect("empty optional paths should not fail watch");
    assert_eq!(outcome.report.total_frames, 1);
    assert!(safe_out.is_file());
}

#[test]
fn watch_byok_error_redacts_api_key_crossing_200_char_boundary() {
    use crate::cli::WatchOcrMode;
    use crate::watch::{execute_watch, extract_safe_http_error};

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let key = ["prefixpart", "middlepart", "suffixpart", "987654"].join("-");
    let raw_body = format!("{} {}", "x".repeat(190), key);
    assert!(raw_body.chars().count() > 200);

    let safe = extract_safe_http_error(&raw_body, &key);
    for piece in [&key[..], "prefixpart", "middlepart", "suffixpart", "987654"] {
        assert!(
            !safe.contains(piece),
            "boundary key fragment `{piece}` leaked in extract_safe_http_error: {safe}"
        );
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let rec = tmp.path().join("rec-boundary");
    let _ = write_test_recording_dir(&rec, &[("Home", "k1", 5)], None);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind boundary server");
    let addr = listener.local_addr().expect("local addr");
    let body_for_server = raw_body;
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept req");
        let _ = read_loopback_http_request(&mut stream);
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_for_server.len(),
            body_for_server
        );
        stream.write_all(response.as_bytes()).expect("write resp");
    });

    let mut cfg = base_watch_config(rec);
    cfg.ocr = WatchOcrMode::Byok;
    cfg.byok_url = Some(format!("http://{addr}/v1/chat/completions"));
    cfg.byok_model = Some("vision-model".to_string());
    cfg.byok_api_key = Some(key.clone());

    let err = execute_watch(&cfg, OutputFormat::Compact, false)
        .expect_err("HTTP 500 raw body must return ocr_error");
    server.join().expect("join boundary server");
    assert_eq!(err.code, "ocr_error");
    for piece in [&key[..], "prefixpart", "middlepart", "suffixpart", "987654"] {
        assert!(
            !err.message.contains(piece),
            "boundary key fragment `{piece}` leaked in CliError: {}",
            err.message
        );
    }
}

#[cfg(unix)]
#[test]
fn watch_run_command_bounded_times_out_when_grandchild_holds_pipe_open() {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use crate::watch::run_command_bounded;

    let started = Instant::now();
    let args = vec!["-c".to_string(), "(sleep 5) & exit 0".to_string()];
    let err = run_command_bounded(
        Path::new("/bin/sh"),
        &args,
        None,
        Duration::from_millis(250),
        4096,
        4096,
    )
    .expect_err("grandchild holding stdout open must trigger pipe deadline timeout");
    let elapsed = started.elapsed();

    assert_eq!(err.code, "timeout");
    assert!(
        elapsed < Duration::from_secs(2),
        "run_command_bounded hung waiting on grandchild pipe for {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn watch_ffmpeg_uses_local_protocol_whitelist_and_audio_fs_cap() {
    use crate::cli::{WatchOcrMode, WatchTranscribeMode};
    use crate::record::ToolResolution;
    use crate::watch::execute_watch;

    let tmp = tempfile::tempdir().expect("tempdir");
    let mp4_path = tmp.path().join("input.mp4");
    std::fs::write(&mp4_path, b"fake-video-input").expect("write stub mp4");

    let sample_png = tmp.path().join("seed.png");
    std::fs::write(&sample_png, sample_png_bytes(7)).expect("write seed png");

    let args_log = tmp.path().join("ffmpeg-args.log");
    let fake_ffmpeg = tmp.path().join("fake-ffmpeg");
    write_executable_script(
        &fake_ffmpeg,
        &format!(
            "#!/usr/bin/env sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\nlast=''\nfor arg in \"$@\"; do\n  last=\"$arg\"\ndone\ncase \"$last\" in\n  *frame-%04d.png)\n    out_dir=$(dirname \"$last\")\n    cp '{}' \"$out_dir/frame-0001.png\"\n    ;;\n  *audio.wav)\n    dd if=/dev/zero bs=64 count=1 2>/dev/null > \"$last\"\n    ;;\nesac\n",
            args_log.display(),
            sample_png.display()
        ),
    );

    let mut cfg = base_watch_config(mp4_path);
    cfg.ocr = WatchOcrMode::None;
    cfg.transcribe = WatchTranscribeMode::Auto;
    cfg.max_frames = 2;
    cfg.ffmpeg_tool = ToolResolution::Explicit(fake_ffmpeg);

    let outcome = execute_watch(&cfg, OutputFormat::Json, true).expect("fake ffmpeg watch");
    assert_eq!(outcome.report.total_frames, 1);

    let calls: Vec<String> = std::fs::read_to_string(&args_log)
        .expect("read ffmpeg args log")
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        calls.len(),
        2,
        "expected frame + audio ffmpeg calls: {calls:?}"
    );
    for call in &calls {
        let wl_pos = call
            .find("-protocol_whitelist file,pipe")
            .unwrap_or_else(|| panic!("missing -protocol_whitelist file,pipe in: {call}"));
        let input_pos = call
            .find(" -i ")
            .unwrap_or_else(|| panic!("missing -i in: {call}"));
        assert!(
            wl_pos < input_pos,
            "-protocol_whitelist must precede -i in: {call}"
        );
    }

    let audio_call = &calls[1];
    let fs_flag = format!("-fs {}", 256u64 * 1024 * 1024);
    let fs_pos = audio_call
        .find(&fs_flag)
        .unwrap_or_else(|| panic!("missing {fs_flag} in audio ffmpeg call: {audio_call}"));
    let out_pos = audio_call
        .find("audio.wav")
        .unwrap_or_else(|| panic!("missing audio.wav output in: {audio_call}"));
    assert!(
        fs_pos < out_pos,
        "-fs must precede output path: {audio_call}"
    );
}

#[test]
fn watch_standalone_mp4_extraction_with_real_ffmpeg_and_missing_dep_check() {
    use std::path::Path;
    use std::process::Command;

    use crate::cli::{WatchOcrMode, WatchTranscribeMode};
    use crate::record::ToolResolution;
    use crate::watch::{execute_watch, LoopKind, WatchSourceKind};

    let tmp = tempfile::tempdir().expect("tempdir");
    let mp4_path = tmp.path().join("sample.mp4");

    // 1. Missing ffmpeg on standalone video fails upfront with exit-1 missing_dependency + hint.
    std::fs::write(&mp4_path, b"not-yet-real-mp4").expect("write stub mp4");
    let mut missing_cfg = base_watch_config(mp4_path.clone());
    missing_cfg.ffmpeg_tool = ToolResolution::Unavailable;
    let miss_err = execute_watch(&missing_cfg, OutputFormat::Compact, false)
        .expect_err("missing ffmpeg must fail");
    assert_eq!(miss_err.code, "missing_dependency");
    assert!(miss_err
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("ffmpeg")));

    // 2. --out clobbering the input video file itself is rejected with exit-2 unsafe_path.
    let mut clobber_cfg = base_watch_config(mp4_path.clone());
    clobber_cfg.out_path = Some(mp4_path.clone());
    let clobber_err = execute_watch(&clobber_cfg, OutputFormat::Compact, false)
        .expect_err("must refuse overwriting input video");
    assert_eq!(clobber_err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(clobber_err.code, "unsafe_path");

    // 3. Generate a real 2-second silent MP4 via /usr/bin/ffmpeg and verify end-to-end watch.
    let ffmpeg_bin = Path::new("/usr/bin/ffmpeg");
    if !ffmpeg_bin.is_file() {
        return;
    }
    let gen = Command::new(ffmpeg_bin)
        .args([
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:d=2:r=2",
            "-pix_fmt",
            "yuv420p",
            mp4_path.to_str().expect("utf8 mp4 path"),
        ])
        .output()
        .expect("run ffmpeg to synthesize mp4");
    assert!(
        gen.status.success(),
        "ffmpeg mp4 synthesis failed: {}",
        String::from_utf8_lossy(&gen.stderr)
    );

    let mut cfg = base_watch_config(mp4_path);
    cfg.ocr = WatchOcrMode::None;
    cfg.transcribe = WatchTranscribeMode::Auto;
    cfg.fps = 2.0;
    cfg.max_frames = 4;
    cfg.loop_threshold = 2;
    cfg.ffmpeg_tool = ToolResolution::Explicit(ffmpeg_bin.to_path_buf());

    let outcome = execute_watch(&cfg, OutputFormat::Json, true).expect("real ffmpeg watch");
    let r = &outcome.report;
    assert_eq!(r.schema_version, 1);
    assert_eq!(r.source_kind, WatchSourceKind::Video);
    assert!(r.platform.is_none());
    assert_eq!(r.total_frames, 4);
    assert_eq!(r.unique_frames, 1);
    assert_eq!(r.scene_changes, 0);
    assert_eq!(r.ocr_provider, "none");
    assert_eq!(r.transcribe_provider, "none");
    assert!(r.transcript.is_none());
    assert_eq!(r.loops.len(), 1);
    assert_eq!(r.loops[0].kind, LoopKind::Stall);
    assert_eq!(r.loops[0].repetitions, 4);
    assert_eq!(r.timeline.len(), 4);
    assert!(r.timeline.iter().all(|e| e.frame_sha256.len() == 64));
}

#[test]
#[allow(clippy::too_many_lines)]
fn wda_cli_parsing_help_bounds_cloud_rejection_and_cli_only_mcp() {
    use crate::cli::{
        WdaAction, WdaServeSpec, WdaSetupSpec, WdaStartSpec, WdaStatusSpec, WdaStopSpec,
    };

    assert!(usage_for(None).contains("wda <setup|start|stop|status>"));
    assert!(!usage_for(None).contains("__serve"));
    let help = usage_for(Some("wda"));
    for token in [
        "wda setup",
        "wda start",
        "wda stop",
        "wda status",
        "--port",
        "--simulator",
        "--team",
        "--bundle-prefix",
        "--wda-source",
        "--rebuild",
        "--foreground",
        "--timeout-s",
    ] {
        assert!(help.contains(token), "wda help missing {token}: {help}");
    }
    assert!(!help.contains("__serve"));

    // CLI-only: wda must NOT be exposed in MCP tools.
    assert!(
        !mcp_tool_definitions().iter().any(|def| {
            def.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.contains("wda"))
        }),
        "phone wda must stay CLI-only and not be exposed in MCP"
    );

    assert_eq!(
        parse_args(&s(&["wda", "setup"]))
            .expect("wda setup")
            .command,
        Command::Wda(WdaAction::Setup(WdaSetupSpec {
            simulator: false,
            team: None,
            bundle_prefix: "ai.lusor.wda".to_string(),
            wda_source: None,
            rebuild: false,
            timeout_s: 120,
        }))
    );

    assert_eq!(
        parse_args(&s(&[
            "wda",
            "start",
            "--port",
            "8200",
            "--simulator",
            "--team=AB12CD34EF",
            "--bundle-prefix=com.example.wda",
            "--wda-source",
            "/tmp/wda",
            "--rebuild",
            "--foreground",
            "--timeout-s=90",
        ]))
        .expect("wda start")
        .command,
        Command::Wda(WdaAction::Start(WdaStartSpec {
            port: 8200,
            simulator: true,
            team: Some("AB12CD34EF".to_string()),
            bundle_prefix: "com.example.wda".to_string(),
            wda_source: Some("/tmp/wda".to_string()),
            rebuild: true,
            foreground: true,
            timeout_s: 90,
        }))
    );

    assert_eq!(
        parse_args(&s(&["wda", "stop", "--port=8105", "--timeout-s", "30"]))
            .expect("wda stop")
            .command,
        Command::Wda(WdaAction::Stop(WdaStopSpec {
            port: 8105,
            timeout_s: 30,
        }))
    );

    assert_eq!(
        parse_args(&s(&["wda", "status"]))
            .expect("wda status")
            .command,
        Command::Wda(WdaAction::Status(WdaStatusSpec { port: 8100 }))
    );

    assert_eq!(
        parse_args(&s(&[
            "wda",
            "__serve",
            "--device",
            "00008110-001A2B3C",
            "--port",
            "8102",
            "--wda-source",
            "/tmp/src",
            "--derived-data",
            "/tmp/dd",
            "--instance-id",
            "wda-123-abc",
        ]))
        .expect("wda __serve")
        .command,
        Command::Wda(WdaAction::Serve(WdaServeSpec {
            port: 8102,
            remote_port: 8100,
            simulator: false,
            team: None,
            bundle_prefix: "ai.lusor.wda".to_string(),
            wda_source: "/tmp/src".to_string(),
            derived_data: "/tmp/dd".to_string(),
            instance_id: "wda-123-abc".to_string(),
            log_path: None,
            timeout_s: 120,
        }))
    );

    for bad in [
        &["wda"][..],
        &["wda", "bogus"][..],
        &["wda", "start", "--port", "0"][..],
        &["wda", "start", "--port", "70000"][..],
        &["wda", "start", "--port", "8100", "--port", "8101"][..],
        &["wda", "start", "--timeout-s", "4"][..],
        &["wda", "start", "--timeout-s", "601"][..],
        &["wda", "setup", "--team", "BAD-TEAM"][..],
        &["wda", "setup", "--team", "$(whoami)"][..],
        &[
            "wda",
            "setup",
            "--team",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ][..],
        &["wda", "setup", "--bundle-prefix", "single"][..],
        &["wda", "setup", "--bundle-prefix", ".ai.lusor"][..],
        &["wda", "setup", "--bundle-prefix", "ai..lusor"][..],
        &["wda", "setup", "--bundle-prefix", "ai.-bad.wda"][..],
        &["wda", "setup", "--bundle-prefix", "ai.$(evil).wda"][..],
        &["wda", "setup", "--foreground"][..],
        &["wda", "setup", "--port", "8100"][..],
        &["wda", "start", "--instance-id", "abc"][..],
        &["wda", "stop", "--simulator"][..],
        &["wda", "status", "--timeout-s", "10"][..],
    ] {
        let err = parse_args(&s(bad)).expect_err(&format!("expected failure for {bad:?}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert!(!err.message.contains("__serve"));
    }

    // --cloud is rejected with exit-2 unsupported_mode on every wda subcommand.
    for sub in ["setup", "start", "stop", "status"] {
        let parsed = parse_args(&s(&["--cloud", "wda", sub])).expect("parse cloud wda");
        let err =
            dispatch_command(&parsed.global, &parsed.command).expect_err("wda --cloud must fail");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
        assert_eq!(err.code, "unsupported_mode");
    }

    // --platform android is rejected with exit-2 unsupported_platform.
    let android_wda =
        parse_args(&s(&["--platform", "android", "wda", "status"])).expect("parse android wda");
    let err = dispatch_command(&android_wda.global, &android_wda.command)
        .expect_err("wda --platform android must fail");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert_eq!(err.code, "unsupported_platform");

    #[cfg(not(target_os = "macos"))]
    {
        let local_wda = parse_args(&s(&["wda", "status"])).expect("parse local wda");
        let err = dispatch_command(&local_wda.global, &local_wda.command)
            .expect_err("wda on non-macOS must fail");
        assert_eq!(err.code, "unsupported_platform");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn wda_signing_team_parsing_json_xml_keychain_der_and_selection() {
    use crate::wda::{
        choose_signing_team, parse_xcode_teams_json, parse_xcode_teams_xml, subject_ou_from_der,
        teams_from_certificates, valid_development_hashes, SigningTeam, TeamResolution,
    };

    let xcode_json = json!({
        "IDEProvisioningTeamByIdentifier": {
            "AB12CD34EF": {
                "teamID": "AB12CD34EF",
                "teamName": "Personal Team",
                "teamType": "Personal Team",
                "isFreeProvisioningTeam": 1
            },
            "BAD-ID": {
                "teamID": "BAD-ID",
                "teamName": "Ignored"
            }
        },
        "IDEProvisioningTeams": {
            "user@example.com": [
                {
                    "teamID": "AB12CD34EF",
                    "isFreeProvisioningTeam": true
                },
                {
                    "teamID": "ZY98XW76VU",
                    "teamName": "Acme Corp",
                    "isFreeProvisioningTeam": "0"
                }
            ]
        }
    });
    let teams = parse_xcode_teams_json(&xcode_json);
    assert_eq!(teams.len(), 2);
    assert_eq!(teams[0].id, "AB12CD34EF");
    assert_eq!(teams[0].free, Some(true));
    assert_eq!(teams[0].name.as_deref(), Some("Personal Team"));
    assert_eq!(teams[1].id, "ZY98XW76VU");
    assert_eq!(teams[1].free, Some(false));
    assert_eq!(teams[1].name.as_deref(), Some("Acme Corp"));

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>SomeDate</key><date>2026-12-26T00:00:00Z</date>
  <key>SomeData</key><data>AAAA</data>
  <key>IDEProvisioningTeamByIdentifier</key>
  <dict>
    <key>TEAM123456</key>
    <dict>
      <key>teamID</key><string>TEAM123456</string>
      <key>teamName</key><string>Dev &amp; Co</string>
      <key>teamType</key><string>Personal Team</string>
      <key>isFreeProvisioningTeam</key><true/>
    </dict>
  </dict>
</dict></plist>"#;
    let xml_teams = parse_xcode_teams_xml(xml);
    assert_eq!(xml_teams.len(), 1);
    assert_eq!(xml_teams[0].id, "TEAM123456");
    assert_eq!(xml_teams[0].name.as_deref(), Some("Dev & Co"));
    assert_eq!(xml_teams[0].free, Some(true));

    let identity_out = "\
  1) 0123456789ABCDEF0123456789ABCDEF01234567 \"Apple Development: Jane Doe (XYZ9999999)\"
  2) FEDCBA9876543210FEDCBA9876543210FEDCBA98 \"Developer ID Application: Acme (ZY98XW76VU)\"
     2 valid identities found
";
    let hashes = valid_development_hashes(identity_out);
    assert_eq!(
        hashes,
        vec!["0123456789ABCDEF0123456789ABCDEF01234567".to_string()]
    );

    // DER fragment: OID 2.5.4.11 (06 03 55 04 0B) + UTF8String (0C) len 10 (0A) + "KC98765432"
    let mut der = vec![0x30, 0x15, 0x06, 0x03, 0x55, 0x04, 0x0B, 0x0C, 0x0A];
    der.extend_from_slice(b"KC98765432");
    assert_eq!(subject_ou_from_der(&der).as_deref(), Some("KC98765432"));
    let mut der_hex = String::with_capacity(der.len() * 2);
    for b in &der {
        use std::fmt::Write as _;
        let _ = write!(der_hex, "{b:02X}");
    }

    let cert_out = format!(
        "SHA-1 hash: 0123456789abcdef0123456789abcdef01234567\n    \"subj\"<blob>=0x{der_hex}  \"...\"\n\
         SHA-1 hash: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n    \"subj\"<blob>=0x{der_hex}  \"...\"\n"
    );
    assert_eq!(
        teams_from_certificates(&cert_out, &hashes),
        vec!["KC98765432".to_string()]
    );

    assert_eq!(choose_signing_team(None, &[], &[]), TeamResolution::None);
    assert_eq!(
        choose_signing_team(Some("EXPLICIT01"), &teams, &[]),
        TeamResolution::One(SigningTeam {
            id: "EXPLICIT01".to_string(),
            name: None,
            kind: None,
            free: None,
        })
    );
    assert_eq!(
        choose_signing_team(None, &[], &["KC98765432".to_string()]),
        TeamResolution::One(SigningTeam {
            id: "KC98765432".to_string(),
            name: None,
            kind: None,
            free: None,
        })
    );
    assert!(matches!(
        choose_signing_team(None, &teams, &["KC98765432".to_string()]),
        TeamResolution::Ambiguous(list) if list.len() == 3
    ));
}

#[test]
#[allow(clippy::too_many_lines)]
fn wda_preflight_xcodebuild_plans_and_source_resolution() {
    use crate::wda::{
        build_for_testing_plan, classify_xcode_developer_dir, derive_wda_bundle_ids,
        find_enclosing_wda_source, is_stale_provisioning_profile_error, needs_cargo_for_wda_source,
        resolve_wda_source_candidate, test_without_building_plan, verify_xcodebuild_version_output,
    };

    let clt_err = classify_xcode_developer_dir("/Library/Developer/CommandLineTools")
        .expect_err("CLT path must fail");
    assert_eq!(clt_err.code, "xcode_clt_only");
    assert!(clt_err.message.contains("xcode-select"));

    let empty_err = classify_xcode_developer_dir("   ").expect_err("empty path must fail");
    assert_eq!(empty_err.code, "xcode_missing");

    assert_eq!(
        classify_xcode_developer_dir("/Applications/Xcode.app/Contents/Developer")
            .expect("full Xcode path"),
        std::path::PathBuf::from("/Applications/Xcode.app/Contents/Developer")
    );

    assert_eq!(
        verify_xcodebuild_version_output("Xcode 16.2\nBuild version 16C5032a\n", "", true)
            .expect("valid xcodebuild"),
        "Xcode 16.2"
    );
    assert_eq!(
        verify_xcodebuild_version_output(
            "",
            "xcode-select: error: tool 'xcodebuild' requires Xcode, but active developer directory '/Library/Developer/CommandLineTools' is a command line tools instance",
            false,
        )
        .expect_err("clt xcodebuild")
        .code,
        "xcode_clt_only"
    );
    let lic_err =
        verify_xcodebuild_version_output("", "You have not agreed to the Xcode license", false)
            .expect_err("license error");
    assert!(lic_err.message.contains("license"));

    let ids = derive_wda_bundle_ids("ai.lusor.wda", "AB12CD34EF");
    assert_eq!(ids.test_bundle_id, "ai.lusor.wda.AB12CD34EF.UITests");
    assert_eq!(
        ids.runner_bundle_id,
        "ai.lusor.wda.AB12CD34EF.UITests.xctrunner"
    );
    assert_eq!(
        ids.broadcast_bundle_id,
        "ai.lusor.wda.AB12CD34EF.UITests.xctrunner.broadcast"
    );

    let src = std::path::Path::new("/tmp/wda-src");
    let dd = std::path::Path::new("/tmp/wda-dd");

    let dev_build = build_for_testing_plan(
        src,
        dd,
        false,
        Some("00008110-001A2B3C"),
        Some("AB12CD34EF"),
        "ai.lusor.wda",
        "arm64",
    );
    assert!(dev_build.args.contains(&"build-for-testing".to_string()));
    assert!(dev_build.args.contains(&"id=00008110-001A2B3C".to_string()));
    assert!(dev_build
        .args
        .contains(&"-allowProvisioningUpdates".to_string()));
    assert!(dev_build
        .args
        .contains(&"-allowProvisioningDeviceRegistration".to_string()));
    assert!(dev_build
        .args
        .contains(&"DEVELOPMENT_TEAM=AB12CD34EF".to_string()));
    assert!(dev_build.args.contains(
        &"PHONE_WDA_ID_WebDriverAgentRunner=ai.lusor.wda.AB12CD34EF.UITests".to_string()
    ));
    assert!(dev_build.args.contains(
        &"PHONE_WDA_ID_WebDriverAgentBroadcast=ai.lusor.wda.AB12CD34EF.UITests.xctrunner.broadcast"
            .to_string()
    ));

    let dev_launch = test_without_building_plan(
        src,
        dd,
        false,
        "00008110-001A2B3C",
        8100,
        Some("AB12CD34EF"),
        "ai.lusor.wda",
        "arm64",
    );
    assert!(dev_launch
        .args
        .contains(&"test-without-building".to_string()));
    assert!(dev_launch
        .envs
        .contains(&("TEST_RUNNER_USE_PORT".to_string(), "8100".to_string())));
    assert!(dev_launch
        .envs
        .contains(&("TEST_RUNNER_USE_IP".to_string(), "127.0.0.1".to_string())));
    assert!(dev_launch.envs.contains(&(
        "TEST_RUNNER_WDA_PRODUCT_BUNDLE_IDENTIFIER".to_string(),
        "ai.lusor.wda.AB12CD34EF.UITests.xctrunner".to_string(),
    )));

    let sim_build = build_for_testing_plan(src, dd, true, None, None, "ai.lusor.wda", "arm64");
    assert!(sim_build.args.contains(&"iphonesimulator".to_string()));
    assert!(sim_build
        .args
        .contains(&"CODE_SIGNING_ALLOWED=NO".to_string()));
    assert!(!sim_build
        .args
        .iter()
        .any(|a| a.starts_with("DEVELOPMENT_TEAM=")));

    let sim_launch = test_without_building_plan(
        src,
        dd,
        true,
        "SIM-UDID-1234",
        8123,
        None,
        "ai.lusor.wda",
        "arm64",
    );
    assert!(sim_launch
        .args
        .contains(&"platform=iOS Simulator,id=SIM-UDID-1234".to_string()));
    assert!(sim_launch
        .args
        .contains(&"CODE_SIGNING_ALLOWED=NO".to_string()));
    assert!(sim_launch
        .envs
        .contains(&("TEST_RUNNER_USE_PORT".to_string(), "8123".to_string())));
    assert!(sim_launch
        .envs
        .contains(&("USE_IP".to_string(), "127.0.0.1".to_string())));

    assert!(is_stale_provisioning_profile_error(
        "error: Provisioning profile \"iOS Team\" doesn't include signing certificate"
    ));
    assert!(!is_stale_provisioning_profile_error("error: linker failed"));

    // Source resolution and cargo preflight detection.
    let tmp = tempfile::tempdir().expect("tempdir");
    let wda_dir = tmp.path().join("apps").join("ios-wda");
    std::fs::create_dir_all(wda_dir.join("WebDriverAgent.xcodeproj")).expect("mkdir xcodeproj");
    assert_eq!(
        resolve_wda_source_candidate(tmp.path()),
        Some(wda_dir.clone())
    );
    let nested = tmp.path().join("crates").join("phone-cli");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    assert_eq!(find_enclosing_wda_source(&nested), Some(wda_dir.clone()));

    // Without prebuilt archive, cargo is required for both device and simulator.
    assert!(needs_cargo_for_wda_source(&wda_dir, false));
    assert!(needs_cargo_for_wda_source(&wda_dir, true));

    // With prebuilt device archive and no crate manifest, device build needs no cargo.
    let prebuilt_dev = wda_dir
        .join("Lusor")
        .join("Vendor")
        .join("ios-runner")
        .join("device");
    std::fs::create_dir_all(&prebuilt_dev).expect("mkdir prebuilt");
    std::fs::write(prebuilt_dev.join("liblusor_ios_runner.a"), b"stub").expect("write archive");
    assert!(!needs_cargo_for_wda_source(&wda_dir, false));
    assert!(needs_cargo_for_wda_source(&wda_dir, true));
}

#[test]
fn wda_state_persistence_symlink_refusal_and_pid_verification() {
    use crate::wda::{
        is_verified_supervisor_command, is_verified_xcodebuild_command, load_wda_state,
        remove_wda_state, save_wda_state, wda_state_path, ManagedWdaState,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let wda_dir = tmp.path().join("wda");
    let state = ManagedWdaState {
        instance_id: "wda-999-1-abcd".to_string(),
        supervisor_pid: 4242,
        supervisor_started_at: Some("Sat Dec 26 18:00:00 2026".to_string()),
        xcodebuild_pid: Some(4343),
        xcodebuild_started_at: Some("Sat Dec 26 18:00:01 2026".to_string()),
        runner_instance_id: Some("runner-uuid-1".to_string()),
        mode: "device".to_string(),
        udid: "00008110-001A2B3C".to_string(),
        port: 8100,
        remote_port: 8100,
        wda_url: "http://127.0.0.1:8100".to_string(),
        team: Some("AB12CD34EF".to_string()),
        bundle_id: Some("ai.lusor.wda.AB12CD34EF.UITests.xctrunner".to_string()),
        derived_data: "/tmp/dd/device-AB12CD34EF".to_string(),
        log_path: Some("/tmp/logs/wda-8100.log".to_string()),
        started_at_unix_ms: 1_700_000_000_000,
    };

    save_wda_state(&wda_dir, &state).expect("save wda state");
    let loaded = load_wda_state(&wda_dir, 8100)
        .expect("load wda state")
        .expect("state should exist");
    assert_eq!(loaded, state);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = std::fs::metadata(&wda_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(wda_state_path(&wda_dir, 8100))
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let target = tmp.path().join("outside.json");
        std::fs::write(&target, b"{}").expect("write outside");
        symlink(&target, wda_state_path(&wda_dir, 8199)).expect("symlink state");
        let err = load_wda_state(&wda_dir, 8199).expect_err("must refuse symlinked state");
        assert_eq!(err.code, "unsafe_path");
    }

    // Wrong instance ID does not delete another supervisor's state.
    remove_wda_state(&wda_dir, 8100, Some("wda-other-instance")).expect("mismatch no-op");
    assert!(load_wda_state(&wda_dir, 8100).expect("reload").is_some());

    // Matching instance ID removes it cleanly.
    remove_wda_state(&wda_dir, 8100, Some("wda-999-1-abcd")).expect("remove matching");
    assert!(load_wda_state(&wda_dir, 8100).expect("reload").is_none());

    // Verified PID command checks prevent killing unrelated recycled PIDs.
    assert!(is_verified_supervisor_command(
        "/usr/local/bin/phone wda __serve --port 8100 --instance-id wda-999-1-abcd",
        &state
    ));
    assert!(is_verified_supervisor_command(
        "phone wda start --foreground --port 8100",
        &state
    ));
    assert!(!is_verified_supervisor_command(
        "/usr/bin/python3 server.py",
        &state
    ));
    assert!(!is_verified_supervisor_command(
        "/usr/local/bin/phone wda __serve --port 8100 --instance-id wda-different",
        &state
    ));
    let port_810_state = ManagedWdaState {
        port: 810,
        ..state.clone()
    };
    assert!(!is_verified_supervisor_command(
        "phone wda start --foreground --port 8100",
        &port_810_state
    ));

    assert!(is_verified_xcodebuild_command(
        "xcodebuild test-without-building -derivedDataPath /tmp/dd/device-AB12CD34EF",
        &state
    ));
    assert!(!is_verified_xcodebuild_command(
        "xcodebuild test-without-building -derivedDataPath /tmp/other",
        &state
    ));
}

#[test]
#[allow(clippy::too_many_lines)]
fn wda_simulators_doctor_hints_and_devices_merge() {
    use crate::backend::{merge_simulator_devices, UnifiedDevice};
    use crate::doctor::{build_simulator_doctor_check, CheckStatus};
    use crate::ios_native::ios_doctor_from_report_for_os;
    use crate::wda::{parse_booted_simulators, SimulatorDevice};
    use lusor_drivers::wda::WdaStatus;
    use lusor_ios_native::{DeviceConnection, DoctorDevice, DoctorReport};

    let simctl_json = br#"{
      "devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-18-2": [
          { "udid": "SIM-2", "name": "iPhone 16 Pro", "state": "Booted", "isAvailable": true },
          { "udid": "SIM-OFF", "name": "iPhone 15", "state": "Shutdown", "isAvailable": true }
        ],
        "com.apple.CoreSimulator.SimRuntime.iOS-26-0": [
          { "udid": "SIM-1", "name": "iPhone 16", "state": "Booted", "isAvailable": true },
          { "udid": "SIM-UNAVAIL", "name": "Old Sim", "state": "Booted", "isAvailable": false }
        ]
      }
    }"#;
    let sims = parse_booted_simulators(simctl_json).expect("parse simctl");
    assert_eq!(sims.len(), 2);
    assert_eq!(sims[0].name, "iPhone 16");
    assert_eq!(sims[0].runtime, "iOS 26.0");
    assert_eq!(sims[1].name, "iPhone 16 Pro");
    assert_eq!(sims[1].runtime, "iOS 18.2");

    // Pre-iOS 27 device gets actionable `phone wda start` hint on macOS.
    let pre27_report = DoctorReport {
        usbmuxd_reachable: true,
        usbmuxd_error: None,
        devices: vec![DoctorDevice {
            udid: "00008110-001A2B3C".to_string(),
            device_id: 1,
            connection: DeviceConnection::Usb,
            ios_version: Some("26.6.2".to_string()),
            model: Some("iPhone17,1".to_string()),
            ios_supported: Some(false),
            paired: true,
            device_name: Some("Test iPhone".to_string()),
            developer_mode: Some(true),
            ddi_ready: None,
            webinspector_ready: None,
            issues: vec![
                "iOS 26.6.2 detected; iOS 27 or later is required for zero-Xcode native control"
                    .to_string(),
            ],
        }],
        ready: false,
        summary: "usbmuxd reachable with 1 device(s), but setup action is needed".to_string(),
    };
    let mac_doc = ios_doctor_from_report_for_os(&pre27_report, true);
    assert!(!mac_doc.ok);
    assert!(mac_doc
        .fix
        .as_deref()
        .is_some_and(|f| f.contains("phone wda start")));

    let linux_doc = ios_doctor_from_report_for_os(&pre27_report, false);
    assert!(linux_doc
        .fix
        .as_deref()
        .is_some_and(|f| f.contains("--wda-url")));

    // Simulator doctor check: None when empty, Warn with hint when idle, Ok when WDA serves it.
    assert!(build_simulator_doctor_check(&[], None, None).is_none());
    let warn_check = build_simulator_doctor_check(&sims, None, None).expect("warn simulator check");
    assert_eq!(warn_check.id, "ios.simulator");
    assert_eq!(warn_check.status, CheckStatus::Warn);
    assert!(warn_check
        .fix
        .as_deref()
        .is_some_and(|f| f.contains("phone wda start --simulator")));

    let wda_ready = WdaStatus {
        ready: true,
        session_id: None,
        model: Some("iPhone Simulator".to_string()),
        ios_version: Some("18.2".to_string()),
        udid: Some("SIM-2".to_string()),
        runner_instance_id: None,
        screen_bounds: None,
        raw: json!({}),
    };
    let ok_check =
        build_simulator_doctor_check(&sims, Some(&wda_ready), None).expect("ok simulator check");
    assert_eq!(ok_check.status, CheckStatus::Ok);
    assert!(ok_check.fix.is_none());

    // Devices merge enriches existing live WDA simulator without duplicating, and adds idle ones.
    let mut devices = vec![UnifiedDevice {
        id: "SIM-2".to_string(),
        platform: "ios",
        form_factor: None,
        device_os: None,
        state: "device".to_string(),
        transport: Some("wda".to_string()),
        name: None,
        alias: None,
        model: None,
        ios_version: None,
        driver: "wda".to_string(),
        ready: true,
        recovery_hint: None,
    }];
    merge_simulator_devices(&mut devices, &sims);
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].id, "SIM-2");
    assert_eq!(devices[0].transport.as_deref(), Some("simulator"));
    assert_eq!(devices[0].model.as_deref(), Some("iPhone 16 Pro"));
    assert_eq!(devices[0].name.as_deref(), Some("iPhone 16 Pro"));
    assert_eq!(devices[0].state, "device");
    assert!(devices[0].ready);

    assert_eq!(devices[1].id, "SIM-1");
    assert_eq!(devices[1].state, "booted");
    assert!(!devices[1].ready);
    assert_eq!(devices[1].transport.as_deref(), Some("simulator"));
    assert!(devices[1]
        .recovery_hint
        .as_deref()
        .is_some_and(|h| h.contains("phone wda start --simulator")));

    let _unused: SimulatorDevice = sims[0].clone();
}

#[test]
fn wda_port_lock_serializes_same_port_and_refuses_symlinks() {
    use crate::wda::{wda_port_lock_path, WdaPortLock};
    use std::sync::{Arc, Barrier};

    let tmp = tempfile::tempdir().expect("tempdir");
    let wda_dir = tmp.path().join("wda");

    // First lock on port 8100 succeeds; second on same port fails fast with port_busy.
    let lock_8100 = WdaPortLock::acquire(&wda_dir, 8100).expect("acquire lock 8100");
    assert_eq!(lock_8100.path(), wda_port_lock_path(&wda_dir, 8100));

    let err = WdaPortLock::acquire(&wda_dir, 8100).expect_err("duplicate port lock must fail");
    assert_eq!(err.code, "port_busy");

    // A different port is unaffected and acquires cleanly.
    let lock_8101 = WdaPortLock::acquire(&wda_dir, 8101).expect("acquire lock 8101");
    drop(lock_8101);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = std::fs::metadata(&wda_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let lock_mode = std::fs::metadata(lock_8100.path())
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);

        let outside = tmp.path().join("outside.lock");
        std::fs::write(&outside, b"outside").expect("write outside");
        symlink(&outside, wda_port_lock_path(&wda_dir, 8199)).expect("symlink lock");
        let sym_err =
            WdaPortLock::acquire(&wda_dir, 8199).expect_err("symlinked port lock must fail");
        assert_eq!(sym_err.code, "unsafe_path");
    }

    // Releasing lock 8100 keeps the lockfile on disk and allows a subsequent acquire.
    // On Linux, a concurrent test's fork() can briefly retain an O_CLOEXEC descriptor until execve(),
    // so poll briefly when reacquiring right after drop.
    let acquire_after_drop = |port: u16| -> WdaPortLock {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            match WdaPortLock::acquire(&wda_dir, port) {
                Ok(guard) => return guard,
                Err(err) if err.code == "port_busy" && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) => panic!("reacquire port {port} after drop failed: {err:?}"),
            }
        }
    };
    drop(lock_8100);
    assert!(wda_port_lock_path(&wda_dir, 8100).exists());
    let reacquired = acquire_after_drop(8100);
    drop(reacquired);

    // Pre-existing empty or truncated lockfiles are acquirable cleanly without stale-unlink races.
    let empty_lock_path = wda_port_lock_path(&wda_dir, 8123);
    std::fs::write(&empty_lock_path, b"").expect("write empty lockfile");
    let acquired_empty = WdaPortLock::acquire(&wda_dir, 8123).expect("acquire over empty lockfile");
    drop(acquired_empty);
    std::fs::write(&empty_lock_path, b"{\"pid\":").expect("write truncated lockfile");
    let acquired_truncated = acquire_after_drop(8123);
    drop(acquired_truncated);

    // Concurrent racers on the same port produce exactly one winner and all others port_busy.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let dir = wda_dir.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            match WdaPortLock::acquire(&dir, 8122) {
                Ok(guard) => {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    drop(guard);
                    Ok(())
                }
                Err(e) => Err(e.code.clone()),
            }
        }));
    }
    let mut winners = 0usize;
    let mut busy = 0usize;
    for h in handles {
        match h.join().expect("thread join") {
            Ok(()) => winners += 1,
            Err(code) => {
                assert_eq!(code, "port_busy");
                busy += 1;
            }
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(busy, 3);
}

#[test]
#[allow(clippy::too_many_lines)]
fn devices_subcommands_and_snapshot_screenshot_cli_parsing() {
    assert_eq!(
        parse_args(&s(&["devices", "rename", "00008110-001A", "work"]))
            .expect("devices rename")
            .command,
        Command::Devices(DevicesAction::Rename {
            target: "00008110-001A".to_string(),
            alias: Some("work".to_string()),
        })
    );
    assert_eq!(
        parse_args(&s(&["devices", "name", "emulator-5554", "pixel"]))
            .expect("devices name alias")
            .command,
        Command::Devices(DevicesAction::Rename {
            target: "emulator-5554".to_string(),
            alias: Some("pixel".to_string()),
        })
    );
    assert_eq!(
        parse_args(&s(&["devices", "rename", "work", "--clear"]))
            .expect("devices rename --clear")
            .command,
        Command::Devices(DevicesAction::Rename {
            target: "work".to_string(),
            alias: None,
        })
    );
    assert_eq!(
        parse_args(&s(&["devices", "rename", "--clear", "work"]))
            .expect("devices rename --clear before target")
            .command,
        Command::Devices(DevicesAction::Rename {
            target: "work".to_string(),
            alias: None,
        })
    );
    assert_eq!(
        parse_args(&s(&["devices", "unname", "work"]))
            .expect("devices unname")
            .command,
        Command::Devices(DevicesAction::Unname {
            target: "work".to_string(),
        })
    );
    assert_eq!(
        parse_args(&s(&["devices", "wifi"]))
            .expect("devices wifi")
            .command,
        Command::Devices(DevicesAction::Wifi { target: None })
    );
    assert_eq!(
        parse_args(&s(&["devices", "enable-wifi", "work"]))
            .expect("devices enable-wifi")
            .command,
        Command::Devices(DevicesAction::Wifi {
            target: Some("work".to_string()),
        })
    );

    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot"]))
            .expect("snapshot --screenshot")
            .command,
        Command::Snapshot {
            interactive: false,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: false,
            }),
            diff: false,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot", "out.png", "-i"]))
            .expect("snapshot --screenshot out.png -i")
            .command,
        Command::Snapshot {
            interactive: true,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("out.png".to_string()),
                base64: false,
            }),
            diff: false,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot", "-i", "--base64"]))
            .expect("snapshot --screenshot -i --base64")
            .command,
        Command::Snapshot {
            interactive: true,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: true,
            }),
            diff: false,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot=shot.png", "--base64"]))
            .expect("snapshot --screenshot=shot.png --base64")
            .command,
        Command::Snapshot {
            interactive: false,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("shot.png".to_string()),
                base64: true,
            }),
            diff: false,
        }
    );
    assert_eq!(
        parse_args(&s(&["read", "-i", "--screenshot", "./read.png"]))
            .expect("read --screenshot")
            .command,
        Command::Read {
            interactive: true,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("./read.png".to_string()),
                base64: false,
            }),
        }
    );
    let snap_global = parse_args(&s(&["snapshot", "--screenshot", "-d", "work", "--json"]))
        .expect("snapshot --screenshot followed by global flags");
    assert_eq!(snap_global.global.device.as_deref(), Some("work"));
    assert!(snap_global.global.json);
    assert_eq!(
        snap_global.command,
        Command::Snapshot {
            interactive: false,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: false,
            }),
            diff: false,
        }
    );

    for bad in [
        vec!["devices", "unknown-sub"],
        vec!["devices", "rename"],
        vec!["devices", "rename", "onlyone"],
        vec!["devices", "rename", "a", "b", "--clear"],
        vec!["devices", "unname"],
        vec!["devices", "wifi", "a", "b"],
        vec!["snapshot", "--base64"],
        vec!["read", "--base64"],
        vec!["snapshot", "--screenshot", "--screenshot"],
        vec!["snapshot", "--screenshot="],
        vec!["snapshot", "--screenshot", "   "],
    ] {
        let err = parse_args(&s(&bad)).expect_err(&format!("should reject {bad:?}"));
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn wda_responder_identity_port_ownership_and_backend_discovery_rejection() {
    use crate::backend::resolve_discovered_wda_endpoint;
    use crate::wda::{
        extract_simulator_udid_from_command, extract_simulator_udid_from_env_line,
        status_indicates_simulator, verify_port_listeners, verify_wda_status_matches_target,
        ManagedWdaState, PortListener,
    };
    use lusor_drivers::wda::WdaStatus;

    let sim_state = ManagedWdaState {
        instance_id: "wda-sim-1".to_string(),
        supervisor_pid: 5001,
        supervisor_started_at: Some("Sat Dec 26 18:10:00 2026".to_string()),
        xcodebuild_pid: Some(5002),
        xcodebuild_started_at: Some("Sat Dec 26 18:10:01 2026".to_string()),
        runner_instance_id: Some("runner-sim-a".to_string()),
        mode: "simulator".to_string(),
        udid: "SIM-AAAA-1111".to_string(),
        port: 8100,
        remote_port: 8100,
        wda_url: "http://127.0.0.1:8100".to_string(),
        team: None,
        bundle_id: Some("ai.lusor.driver.UITests.xctrunner".to_string()),
        derived_data: "/tmp/wda/derived/simulator".to_string(),
        log_path: None,
        started_at_unix_ms: 1_700_000_000_000,
    };

    let primary_sim_status = WdaStatus {
        ready: true,
        session_id: Some("sess-a".to_string()),
        model: Some("iPhone Simulator".to_string()),
        ios_version: Some("26.5".to_string()),
        udid: Some("SIM-AAAA-1111".to_string()),
        runner_instance_id: Some("runner-sim-a".to_string()),
        screen_bounds: None,
        raw: json!({
            "value": {
                "ready": true,
                "ios": {
                    "simulatorVersion": "26.5",
                    "runnerInstanceId": "runner-sim-a"
                }
            }
        }),
    };
    assert_eq!(status_indicates_simulator(&primary_sim_status), Some(true));
    verify_wda_status_matches_target(
        &primary_sim_status,
        "SIM-AAAA-1111",
        true,
        Some("runner-sim-a"),
        None,
    )
    .expect("matching simulator status");

    // Responder reporting another simulator UDID must be rejected in readiness check.
    let foreign_sim_status = WdaStatus {
        udid: Some("SIM-BBBB-2222".to_string()),
        ..primary_sim_status.clone()
    };
    let udid_err =
        verify_wda_status_matches_target(&foreign_sim_status, "SIM-AAAA-1111", true, None, None)
            .expect_err("UDID mismatch must fail");
    assert!(udid_err.contains("SIM-BBBB-2222"));

    // Responder reporting a different runnerInstanceId must be rejected.
    let other_runner = WdaStatus {
        runner_instance_id: Some("runner-sim-b".to_string()),
        ..primary_sim_status.clone()
    };
    let runner_err = verify_wda_status_matches_target(
        &other_runner,
        "SIM-AAAA-1111",
        true,
        Some("runner-sim-a"),
        None,
    )
    .expect_err("runnerInstanceId mismatch must fail");
    assert!(runner_err.contains("runner-sim-b"));

    // Physical device responder must be rejected when simulator was expected, and vice versa.
    let device_status = WdaStatus {
        ready: true,
        session_id: None,
        model: Some("iphone".to_string()),
        ios_version: Some("26.6.2".to_string()),
        udid: None,
        runner_instance_id: Some("runner-dev-1".to_string()),
        screen_bounds: None,
        raw: json!({
            "value": {
                "ready": true,
                "ios": { "runnerInstanceId": "runner-dev-1" },
                "build": { "productBundleIdentifier": "ai.lusor.wda.TEAM1.UITests.xctrunner" }
            }
        }),
    };
    assert_eq!(status_indicates_simulator(&device_status), Some(false));
    verify_wda_status_matches_target(&device_status, "SIM-AAAA-1111", true, None, None)
        .expect_err("device responder must be rejected for simulator target");
    verify_wda_status_matches_target(&primary_sim_status, "00008120-DEV", false, None, None)
        .expect_err("simulator responder must be rejected for device target");
    verify_wda_status_matches_target(
        &device_status,
        "00008120-DEV",
        false,
        Some("runner-dev-1"),
        Some("ai.lusor.wda.OTHER.UITests.xctrunner"),
    )
    .expect_err("device bundle mismatch must fail");

    // Backend discovery: matching verified managed endpoint uses verified identity.
    let ep_ok = resolve_discovered_wda_endpoint(
        "http://127.0.0.1:8100",
        primary_sim_status.clone(),
        Some(&sim_state),
        true,
        true,
    )
    .expect("verified managed endpoint");
    assert!(ep_ok.managed);
    assert_eq!(ep_ok.id, "SIM-AAAA-1111");
    assert_eq!(ep_ok.managed_mode.as_deref(), Some("simulator"));

    // Backend discovery: when responder UDID disagrees with stale state UDID, never prefer
    // stale state UDID. On default URL it falls back to unmanaged live UDID; on non-default port
    // it is rejected completely.
    let ep_default_mismatch = resolve_discovered_wda_endpoint(
        "http://127.0.0.1:8100",
        foreign_sim_status.clone(),
        Some(&sim_state),
        true,
        true,
    )
    .expect("default URL unmanaged fallback");
    assert!(!ep_default_mismatch.managed);
    assert_eq!(ep_default_mismatch.id, "SIM-BBBB-2222");
    assert!(ep_default_mismatch.managed_mode.is_none());

    let ep_custom_mismatch = resolve_discovered_wda_endpoint(
        "http://127.0.0.1:18100",
        foreign_sim_status,
        Some(&sim_state),
        true,
        false,
    );
    assert!(ep_custom_mismatch.is_none());

    // Backend discovery: failed ownership verification also rejects managed binding.
    let ep_unowned = resolve_discovered_wda_endpoint(
        "http://127.0.0.1:18100",
        primary_sim_status,
        Some(&sim_state),
        false,
        false,
    );
    assert!(ep_unowned.is_none());

    // Simulator UDID extraction from CoreSimulator path and ps eww env line.
    assert_eq!(
        extract_simulator_udid_from_command(
            "/Users/dev/Library/Developer/CoreSimulator/Devices/SIM-AAAA-1111/data/Containers/Bundle/Application/1234/WebDriverAgentRunner-Runner.app/WebDriverAgentRunner-Runner"
        )
        .as_deref(),
        Some("SIM-AAAA-1111")
    );
    assert_eq!(
        extract_simulator_udid_from_env_line(
            "WebDriverAgentRunner-Runner PATH=/usr/bin SIMULATOR_UDID=SIM-AAAA-1111 USE_PORT=8100"
        )
        .as_deref(),
        Some("SIM-AAAA-1111")
    );

    // Port ownership checks for simulator and physical device launches.
    verify_port_listeners(&sim_state, &[]).expect_err("empty listeners must fail");
    verify_port_listeners(
        &sim_state,
        &[PortListener {
            pid: 9901,
            command: "/Users/dev/Library/Developer/CoreSimulator/Devices/SIM-AAAA-1111/data/WebDriverAgentRunner-Runner".to_string(),
            simulator_udid: Some("SIM-AAAA-1111".to_string()),
        }],
    )
    .expect("matching simulator listener");
    let wrong_sim = verify_port_listeners(
        &sim_state,
        &[PortListener {
            pid: 9902,
            command: "/Users/dev/Library/Developer/CoreSimulator/Devices/SIM-BBBB-2222/data/WebDriverAgentRunner-Runner".to_string(),
            simulator_udid: Some("SIM-BBBB-2222".to_string()),
        }],
    )
    .expect_err("other simulator owning port must fail");
    assert!(wrong_sim.contains("SIM-BBBB-2222"));
    verify_port_listeners(
        &sim_state,
        &[PortListener {
            pid: 9903,
            command: "/usr/bin/python3 -m http.server 8100".to_string(),
            simulator_udid: None,
        }],
    )
    .expect_err("unrelated listener must fail");

    let dev_state = ManagedWdaState {
        mode: "device".to_string(),
        udid: "00008120-DEV".to_string(),
        ..sim_state
    };
    verify_port_listeners(
        &dev_state,
        &[PortListener {
            pid: 5001,
            command: "phone wda __serve --port 8100 --instance-id wda-sim-1".to_string(),
            simulator_udid: None,
        }],
    )
    .expect("supervisor owning device forward port");
    verify_port_listeners(
        &dev_state,
        &[PortListener {
            pid: 7777,
            command: "phone wda __serve --port 8100 --instance-id wda-other".to_string(),
            simulator_udid: None,
        }],
    )
    .expect_err("different PID owning device port must fail");
}

#[test]
fn wda_setup_command_timeout_kills_stalled_child_and_returns_timeout() {
    use crate::wda::{run_command_output_with_timeout, TimedCommandError};
    use std::process::Command;
    use std::time::{Duration, Instant};

    // Fast command succeeds with captured output.
    let mut ok_cmd = Command::new("sh");
    ok_cmd.args(["-c", "printf 'built-ok'"]);
    let out = run_command_output_with_timeout(&mut ok_cmd, Some(Duration::from_secs(5)))
        .expect("fast command should succeed");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "built-ok");

    // Stalled command (with a child sleep holding stdout open) times out promptly and is killed.
    let started = Instant::now();
    let mut slow_cmd = Command::new("sh");
    slow_cmd.args(["-c", "echo compiling; sleep 30"]);
    let err = run_command_output_with_timeout(&mut slow_cmd, Some(Duration::from_millis(200)))
        .expect_err("stalled command must time out");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "timed-out child must be killed promptly, took {:?}",
        started.elapsed()
    );
    match err {
        TimedCommandError::TimedOut {
            timeout, stdout, ..
        } => {
            assert_eq!(timeout, Duration::from_millis(200));
            assert!(String::from_utf8_lossy(&stdout).contains("compiling"));
        }
        other => panic!("expected TimedOut, got {other:?}"),
    }
}

#[test]
fn wda_pid_start_time_identity_blocks_stale_state_pid_reuse() {
    use crate::wda::{
        is_verified_supervisor_identity, is_verified_xcodebuild_identity,
        parse_ps_lstart_and_command, ManagedWdaState,
    };

    let parsed = parse_ps_lstart_and_command(
        "Sat Dec  6 18:00:00 2026 /usr/local/bin/phone wda start --foreground --port 8100",
    )
    .expect("parse ps output");
    assert_eq!(
        parsed.started_at.as_deref(),
        Some("Sat Dec 6 18:00:00 2026")
    );
    assert_eq!(
        parsed.command,
        "/usr/local/bin/phone wda start --foreground --port 8100"
    );

    let state = ManagedWdaState {
        instance_id: "wda-999-1-abcd".to_string(),
        supervisor_pid: 4242,
        supervisor_started_at: Some("Sat Dec  6 18:00:00 2026".to_string()),
        xcodebuild_pid: Some(4343),
        xcodebuild_started_at: Some("Sat Dec  6 18:00:01 2026".to_string()),
        runner_instance_id: None,
        mode: "device".to_string(),
        udid: "00008110-001A2B3C".to_string(),
        port: 8100,
        remote_port: 8100,
        wda_url: "http://127.0.0.1:8100".to_string(),
        team: Some("AB12CD34EF".to_string()),
        bundle_id: Some("ai.lusor.wda.AB12CD34EF.UITests.xctrunner".to_string()),
        derived_data: "/tmp/dd/device-AB12CD34EF".to_string(),
        log_path: None,
        started_at_unix_ms: 1_700_000_000_000,
    };

    // Matching argv + matching start time (even with normalized spacing) passes.
    assert!(is_verified_supervisor_identity(
        "phone wda start --foreground --port 8100",
        Some("Sat Dec 6 18:00:00 2026"),
        &state
    ));
    assert!(is_verified_xcodebuild_identity(
        "xcodebuild test-without-building -destination id=00008110-001A2B3C",
        Some("Sat Dec 6 18:00:01 2026"),
        &state
    ));

    // Reused PID with identical foreground/xcodebuild argv but newer start time MUST fail.
    assert!(!is_verified_supervisor_identity(
        "phone wda start --foreground --port 8100",
        Some("Sat Dec 6 19:30:00 2026"),
        &state
    ));
    assert!(!is_verified_xcodebuild_identity(
        "xcodebuild test-without-building -destination id=00008110-001A2B3C",
        Some("Sat Dec 6 19:30:01 2026"),
        &state
    ));

    // Missing live start time or missing recorded start time on foreground/xcodebuild fails closed.
    assert!(!is_verified_supervisor_identity(
        "phone wda start --foreground --port 8100",
        None,
        &state
    ));
    assert!(!is_verified_xcodebuild_identity(
        "xcodebuild test-without-building -destination id=00008110-001A2B3C",
        None,
        &state
    ));
    let no_start_state = ManagedWdaState {
        supervisor_started_at: None,
        xcodebuild_started_at: None,
        ..state.clone()
    };
    assert!(!is_verified_supervisor_identity(
        "phone wda start --foreground --port 8100",
        Some("Sat Dec 6 18:00:00 2026"),
        &no_start_state
    ));
    assert!(!is_verified_xcodebuild_identity(
        "xcodebuild test-without-building -destination id=00008110-001A2B3C",
        Some("Sat Dec 6 18:00:01 2026"),
        &no_start_state
    ));
    // Background __serve with matching instance-id + matching start time passes; mismatched fails.
    assert!(is_verified_supervisor_identity(
        "/usr/local/bin/phone wda __serve --port 8100 --instance-id wda-999-1-abcd",
        Some("Sat Dec 6 18:00:00 2026"),
        &state
    ));
    assert!(!is_verified_supervisor_identity(
        "/usr/local/bin/phone wda __serve --port 8100 --instance-id wda-999-1-abcd",
        Some("Sat Dec 6 19:30:00 2026"),
        &state
    ));
}

#[test]
fn wda_derived_data_rejects_symlink_before_cache_hit() {
    use crate::wda::{
        check_derived_data_cache, validate_managed_derived_data_dir, WdaBuildStamp, WDA_SCHEME_NAME,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let derived_root = tmp.path().join("derived");
    std::fs::create_dir_all(&derived_root).expect("mkdir derived root");

    let stamp = WdaBuildStamp {
        mode: "simulator".to_string(),
        source_path: "/tmp/src".to_string(),
        source_stamp: "git:abc".to_string(),
        team: None,
        bundle_prefix: None,
        runner_bundle_id: "ai.lusor.driver.UITests.xctrunner".to_string(),
    };
    let stamp_json = serde_json::to_string_pretty(&stamp).expect("encode stamp");

    // Populate a valid real DerivedData directory outside derived_root and one inside it.
    let populate = |dir: &std::path::Path| {
        let products = dir.join("Build").join("Products");
        let app = products
            .join("Debug-iphonesimulator")
            .join(format!("{WDA_SCHEME_NAME}-Runner.app"));
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::write(products.join("WebDriverAgentRunner.xctestrun"), b"plist")
            .expect("write xctestrun");
        std::fs::write(dir.join(".phone-cli-wda-build.json"), &stamp_json).expect("write stamp");
    };

    let real_dd = derived_root.join("simulator");
    populate(&real_dd);
    assert!(
        check_derived_data_cache(&derived_root, &real_dd, &stamp)
            .expect("valid real cache must succeed"),
        "real non-symlink DerivedData should hit cache"
    );

    // Path outside managed derived root is rejected.
    let outside_dd = tmp.path().join("outside-dd");
    populate(&outside_dd);
    let outside_err = validate_managed_derived_data_dir(&derived_root, &outside_dd)
        .expect_err("derivedData outside root must fail");
    assert_eq!(outside_err.code, "unsafe_path");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // Symlinked DerivedData pointing to a valid build must be rejected BEFORE cache hit.
        let sym_dd = derived_root.join("simulator-link");
        symlink(&outside_dd, &sym_dd).expect("symlink derivedData");
        let sym_err = check_derived_data_cache(&derived_root, &sym_dd, &stamp)
            .expect_err("symlinked DerivedData must be rejected before cache hit");
        assert_eq!(sym_err.code, "unsafe_path");

        // Symlinked build stamp inside a real DerivedData must also be rejected before cache hit.
        let bad_stamp_dd = derived_root.join("simulator-bad-stamp");
        let products = bad_stamp_dd.join("Build").join("Products");
        let app = products
            .join("Debug-iphonesimulator")
            .join(format!("{WDA_SCHEME_NAME}-Runner.app"));
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::write(products.join("WebDriverAgentRunner.xctestrun"), b"plist")
            .expect("write xctestrun");
        symlink(
            outside_dd.join(".phone-cli-wda-build.json"),
            bad_stamp_dd.join(".phone-cli-wda-build.json"),
        )
        .expect("symlink stamp");
        let stamp_err = check_derived_data_cache(&derived_root, &bad_stamp_dd, &stamp)
            .expect_err("symlinked build stamp must be rejected before cache hit");
        assert_eq!(stamp_err.code, "unsafe_path");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn device_aliases_validation_normalization_persistence_and_symlinks() {
    use crate::device_aliases::{
        canonical_device_key, load_device_registry, save_device_registry, validate_device_alias,
        DeviceRegistry,
    };

    // Validation bounds & control characters.
    assert_eq!(validate_device_alias("  My Phone  ").unwrap(), "My Phone");
    assert!(validate_device_alias(&"a".repeat(64)).is_ok());
    assert!(validate_device_alias(&"a".repeat(65)).is_err());
    assert!(validate_device_alias("   ").is_err());
    assert!(validate_device_alias("bad\nname").is_err());
    assert!(validate_device_alias("bad\0name").is_err());
    assert!(validate_device_alias("bad\tname").is_err());

    // Physical iOS UDIDs normalize (strip hyphens, uppercase); Android & cloud IDs stay exact.
    assert_eq!(
        canonical_device_key("00008110-001a2b3c4d5e001e"),
        "00008110001A2B3C4D5E001E"
    );
    assert_eq!(
        canonical_device_key("00008110001A2B3C4D5E001E"),
        "00008110001A2B3C4D5E001E"
    );
    assert_eq!(canonical_device_key("emulator-5554"), "emulator-5554");
    assert_eq!(canonical_device_key("R5CW123456A"), "R5CW123456A");
    assert_eq!(canonical_device_key("dev_cloud-9AbC"), "dev_cloud-9AbC");

    let mut reg = DeviceRegistry::default();
    reg.set_alias("00008110-001A2B3C4D5E001E", "work")
        .expect("set iOS alias");
    assert_eq!(reg.alias_for("00008110001a2b3c4d5e001e"), Some("work"));
    assert_eq!(reg.alias_for("00008110-001A2B3C4D5E001E"), Some("work"));

    // Duplicate case-insensitive alias on another device is rejected.
    let dup = reg
        .set_alias("emulator-5554", "WORK")
        .expect_err("duplicate alias must fail");
    assert_eq!(dup.code, "duplicate_alias");
    assert_eq!(dup.exit_code, EXIT_BAD_REQUEST);

    // Updating same device's alias casing succeeds.
    reg.set_alias("00008110001a2b3c4d5e001e", "Work")
        .expect("updating same device alias");
    assert_eq!(reg.alias_for("00008110-001A2B3C4D5E001E"), Some("Work"));
    assert_eq!(reg.devices.len(), 1);

    // Wi-Fi enabled flag survives clearing alias.
    assert!(reg.mark_wifi_enabled("00008110-001A2B3C4D5E001E"));
    assert!(!reg.mark_wifi_enabled("00008110001a2b3c4d5e001e"));
    assert!(reg.is_wifi_enabled("00008110001a2b3c4d5e001e"));
    let cleared = reg.clear_alias("work").expect("clear by alias");
    assert_eq!(cleared.alias.as_deref(), Some("Work"));
    assert!(reg.alias_for("00008110-001A2B3C4D5E001E").is_none());
    assert!(reg.is_wifi_enabled("00008110-001A2B3C4D5E001E"));

    // Clearing alias on an entry without wifi_enabled removes the record cleanly.
    reg.set_alias("emulator-5554", "pixel")
        .expect("set android alias");
    assert!(reg.clear_alias("emulator-5554").is_some());
    assert!(reg.entry_for("emulator-5554").is_none());

    // Atomic save/load with 0700 dir and 0600 file permissions.
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_dir = tmp.path().join("state");
    let store_file = store_dir.join("devices.json");
    reg.set_alias("00008110-001A2B3C4D5E001E", "primary")
        .expect("re-set alias");
    save_device_registry(&store_file, &reg).expect("save registry");

    let loaded = load_device_registry(&store_file).expect("load registry");
    assert_eq!(loaded, reg);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = std::fs::metadata(&store_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&store_file)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let outside = tmp.path().join("outside.json");
        std::fs::write(&outside, "{}\n").expect("write outside");
        let link_file = store_dir.join("link-devices.json");
        symlink(&outside, &link_file).expect("symlink file");
        assert_eq!(
            load_device_registry(&link_file).unwrap_err().code,
            "unsafe_path"
        );
        assert_eq!(
            save_device_registry(&link_file, &reg).unwrap_err().code,
            "unsafe_path"
        );

        let link_dir = tmp.path().join("link-dir");
        symlink(&store_dir, &link_dir).expect("symlink dir");
        let under_link = link_dir.join("devices.json");
        assert_eq!(
            load_device_registry(&under_link).unwrap_err().code,
            "unsafe_path"
        );
        assert_eq!(
            save_device_registry(&under_link, &reg).unwrap_err().code,
            "unsafe_path"
        );
    }
}

#[test]
fn device_query_resolution_priority_and_ambiguity() {
    use crate::device_aliases::{
        resolve_device_query, DeviceLookup, DeviceRegistry, ResolvableDevice,
    };

    let mut reg = DeviceRegistry::default();
    reg.set_alias("00008110-001A2B3C4D5E001E", "work")
        .expect("alias work");
    reg.set_alias("dev_offline_1", "offline-cloud")
        .expect("alias offline");

    let live = vec![
        ResolvableDevice {
            id: "00008110-001A2B3C4D5E001E".to_string(),
            name: Some("Alex's iPhone".to_string()),
            model: Some("iPhone17,1".to_string()),
            is_ios: true,
        },
        ResolvableDevice {
            id: "00008120-0099887766554433".to_string(),
            name: Some("iPhone".to_string()),
            model: Some("iPhone16,2".to_string()),
            is_ios: true,
        },
        ResolvableDevice {
            id: "00008120-0011223344556677".to_string(),
            name: Some("iPhone".to_string()),
            model: Some("iPhone15,4".to_string()),
            is_ios: true,
        },
        ResolvableDevice {
            id: "emulator-5554".to_string(),
            name: Some("Pixel 9".to_string()),
            model: Some("sdk_gphone64_x86_64".to_string()),
            is_ios: false,
        },
    ];

    // Priority 1: exact ID / same_udid.
    assert_eq!(
        resolve_device_query("00008110001a2b3c4d5e001e", &live, &reg).unwrap(),
        DeviceLookup::MatchedLive("00008110-001A2B3C4D5E001E".to_string())
    );
    // Priority 2: case-insensitive custom alias.
    assert_eq!(
        resolve_device_query("WORK", &live, &reg).unwrap(),
        DeviceLookup::MatchedLive("00008110-001A2B3C4D5E001E".to_string())
    );
    assert_eq!(
        resolve_device_query("offline-cloud", &live, &reg).unwrap(),
        DeviceLookup::MatchedStoredAlias {
            alias: "offline-cloud".to_string(),
            id: "dev_offline_1".to_string(),
        }
    );
    // Priority 3: case-insensitive unique real display name.
    assert_eq!(
        resolve_device_query("alex's iphone", &live, &reg).unwrap(),
        DeviceLookup::MatchedLive("00008110-001A2B3C4D5E001E".to_string())
    );
    assert_eq!(
        resolve_device_query("pixel 9", &live, &reg).unwrap(),
        DeviceLookup::MatchedLive("emulator-5554".to_string())
    );
    // Ambiguous display name returns exit-2 ambiguous_device listing both IDs.
    let amb = resolve_device_query("iphone", &live, &reg).unwrap_err();
    assert_eq!(amb.code, "ambiguous_device");
    assert_eq!(amb.exit_code, EXIT_BAD_REQUEST);
    assert!(amb.message.contains("00008120-0099887766554433"));
    assert!(amb.message.contains("00008120-0011223344556677"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn ios_summary_enrichment_compact_formatting_and_smart_default_selection() {
    use crate::backend::{
        attach_device_aliases, format_devices_compact, select_default_local_device, UnifiedDevice,
    };
    use crate::device_aliases::DeviceRegistry;
    use crate::ios_native::ios_device_from_summary_for_os;
    use lusor_ios_native::{DeviceConnection, DeviceSummary};

    let ios27 = DeviceSummary {
        udid: "00008110-001A2B3C4D5E001E".to_string(),
        device_id: 1,
        connection: DeviceConnection::Usb,
        name: Some("Alex's iPhone".to_string()),
        model: Some("iPhone17,1".to_string()),
        ios_version: Some("27.2.1".to_string()),
        ios_supported: Some(true),
        paired: true,
        developer_mode: Some(true),
    };
    let ios26 = DeviceSummary {
        udid: "00008120-0099887766554433".to_string(),
        device_id: 2,
        connection: DeviceConnection::Usb,
        name: Some("Lab iPhone".to_string()),
        model: Some("iPhone16,2".to_string()),
        ios_version: Some("26.6.2".to_string()),
        ios_supported: Some(false),
        paired: true,
        developer_mode: Some(true),
    };

    let dev27 = UnifiedDevice::from_ios(ios_device_from_summary_for_os(&ios27, true));
    let dev26 = UnifiedDevice::from_ios(ios_device_from_summary_for_os(&ios26, true));
    assert!(dev27.ready);
    assert_eq!(dev27.state, "ready");
    assert_eq!(dev27.name.as_deref(), Some("Alex's iPhone"));
    assert_eq!(dev27.ios_version.as_deref(), Some("27.2.1"));

    assert!(!dev26.ready);
    assert_eq!(dev26.state, "ios 26.6.2 (run phone wda start)");
    assert_eq!(dev26.name.as_deref(), Some("Lab iPhone"));
    assert!(dev26
        .recovery_hint
        .as_deref()
        .is_some_and(|h| h.contains("phone wda start")));

    let mut reg = DeviceRegistry::default();
    reg.set_alias("00008110-001A2B3C4D5E001E", "main")
        .expect("alias main");
    let mut mixed = vec![dev26.clone(), dev27.clone()];
    attach_device_aliases(&mut mixed, &reg);

    let compact = format_devices_compact(&mixed);
    assert!(compact.contains("main [Alex's iPhone] (iOS 27.2.1)"));
    assert!(compact.contains("Lab iPhone (iOS 26.6.2)"));
    assert!(compact.contains("ios 26.6.2 (run phone wda start)"));
    assert!(!compact.contains("  -  "));

    // Smart default selection: 1 ready + 1 pre-iOS 27 -> auto-selects sole ready device.
    let picked = select_default_local_device(&mixed).expect("sole ready device auto-selected");
    assert_eq!(picked.id, "00008110-001A2B3C4D5E001E");

    // 2 ready devices -> device_required with friendly names/aliases and IDs.
    let mut ready_android = UnifiedDevice {
        id: "emulator-5554".to_string(),
        platform: "android",
        form_factor: None,
        device_os: None,
        state: "device".to_string(),
        transport: Some("emulator".to_string()),
        name: Some("Pixel 9".to_string()),
        alias: Some("test-pixel".to_string()),
        model: Some("Pixel 9".to_string()),
        ios_version: None,
        driver: "adb".to_string(),
        ready: true,
        recovery_hint: None,
    };
    let two_ready = vec![mixed[1].clone(), ready_android.clone()];
    let req_err = select_default_local_device(&two_ready).unwrap_err();
    assert_eq!(req_err.code, "device_required");
    assert_eq!(req_err.exit_code, EXIT_BAD_REQUEST);
    assert!(req_err.message.contains("main [Alex's iPhone]"));
    assert!(req_err.message.contains("test-pixel [Pixel 9]"));

    // 0 ready devices + 1 pre-iOS 27 -> actionable error naming device & `phone wda start`.
    let only_pre27 = vec![dev26.clone()];
    let unavail = select_default_local_device(&only_pre27).unwrap_err();
    assert_eq!(unavail.code, "device_unavailable");
    assert!(unavail.message.contains("Lab iPhone"));
    assert!(unavail
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("phone wda start")));

    // 0 ready devices + unauthorized Android + pre-iOS 27 -> names both and includes hints.
    ready_android.ready = false;
    ready_android.state = "unauthorized".to_string();
    ready_android.recovery_hint = Some("Accept USB debugging prompt.".to_string());
    let none_ready = vec![dev26, ready_android];
    let multi_unavail = select_default_local_device(&none_ready).unwrap_err();
    assert_eq!(multi_unavail.code, "device_unavailable");
    assert!(multi_unavail.message.contains("Lab iPhone"));
    assert!(multi_unavail.message.contains("test-pixel [Pixel 9]"));
    assert!(multi_unavail
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("phone wda start") && h.contains("USB debugging")));
}

#[test]
#[allow(clippy::too_many_lines)]
fn snapshot_screenshot_attachment_png_dimensions_and_mcp_image_content() {
    use crate::backend::{attach_snapshot_screenshot, format_snapshot_output, png_dimensions};

    // Valid minimal 320x640 PNG header + IHDR chunk.
    let mut fake_png = Vec::new();
    fake_png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    fake_png.extend_from_slice(&13u32.to_be_bytes());
    fake_png.extend_from_slice(b"IHDR");
    fake_png.extend_from_slice(&320u32.to_be_bytes());
    fake_png.extend_from_slice(&640u32.to_be_bytes());
    fake_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);

    assert_eq!(png_dimensions(&fake_png), Some((320, 640)));
    assert_eq!(png_dimensions(b"not-a-png"), None);

    let screen = SnapshotScreen {
        seq: 4,
        size: Some(ScreenSize::new(320, 640)),
        app: Some("com.android.settings".to_string()),
        elements: vec![InteractElement {
            r#ref: Some("e0".to_string()),
            frame: [10, 20, 100, 40],
            text: Some("Wi-Fi".to_string()),
            desc: None,
            id: None,
            class: "android.widget.Button".to_string(),
            value: None,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
        }],
        formatted: None,
    };

    // Explicit path writes PNG to disk and omits base64 when base64=false.
    let tmp = tempfile::tempdir().expect("tempdir");
    let shot_path = tmp.path().join("screen.png");
    let shot_path_str = shot_path.to_string_lossy().into_owned();
    let mut out_file = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
    attach_snapshot_screenshot(
        &mut out_file,
        screen.seq,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: Some(shot_path_str.clone()),
            base64: false,
        },
    )
    .expect("attach file screenshot");
    assert_eq!(std::fs::read(&shot_path).expect("read png"), fake_png);
    assert!(out_file.text.contains(&format!(
        "screenshot: {shot_path_str} ({} bytes)",
        fake_png.len()
    )));
    assert_eq!(out_file.json["screenshot"]["path"], shot_path_str);
    assert_eq!(out_file.json["screenshot"]["mimeType"], "image/png");
    assert_eq!(out_file.json["screenshot"]["bytes"], fake_png.len());
    assert_eq!(out_file.json["screenshot"]["width"], 320);
    assert_eq!(out_file.json["screenshot"]["height"], 640);
    assert!(out_file.json["screenshot"].get("base64").is_none());

    // base64=true with path=None writes no file and embeds base64.
    let mut out_b64 = format_snapshot_output(&screen, false, OutputFormat::Markdown, true);
    attach_snapshot_screenshot(
        &mut out_b64,
        screen.seq,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: None,
            base64: true,
        },
    )
    .expect("attach base64 screenshot");
    let expected_b64 = encode_base64(&fake_png);
    assert!(out_b64
        .text
        .contains(&format!("screenshot: {} bytes (base64)", fake_png.len())));
    assert!(out_b64
        .text
        .contains(&format!("screenshot_base64: {expected_b64}")));
    assert!(out_b64.json["screenshot"].get("path").is_none());
    assert_eq!(out_b64.json["screenshot"]["base64"], expected_b64);
    assert_eq!(out_b64.json["screenshot"]["width"], 320);
    assert_eq!(out_b64.json["screenshot"]["height"], 640);

    // Symlink target refusal.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = tmp.path().join("real.png");
        std::fs::write(&real, b"old").expect("write real");
        let link = tmp.path().join("link.png");
        symlink(&real, &link).expect("symlink png");
        let mut out_sym = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
        let err = attach_snapshot_screenshot(
            &mut out_sym,
            screen.seq,
            &fake_png,
            &SnapshotScreenshotSpec {
                path: Some(link.to_string_lossy().into_owned()),
                base64: false,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "unsafe_path");
    }

    // MCP tool schema exposes `screenshot` boolean on phone_snapshot and phone_read.
    let defs = mcp_tool_definitions();
    for tool_name in ["phone_snapshot", "phone_read"] {
        let def = defs
            .iter()
            .find(|d| d.get("name").and_then(Value::as_str) == Some(tool_name))
            .expect("tool def present");
        assert_eq!(
            def["inputSchema"]["properties"]["screenshot"]["type"],
            "boolean"
        );
    }

    // MCP parse + tools/call emits BOTH text and image content items when screenshot=true,
    // and only text when screenshot is omitted or false.
    let defaults = GlobalOptions::default();
    let (_, parsed_shot) = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "interactive": true, "screenshot": true }),
        &defaults,
    )
    .expect("parse phone_snapshot with screenshot");
    assert_eq!(
        parsed_shot,
        Command::Snapshot {
            interactive: true,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: true,
            }),
            diff: false,
        }
    );

    let fake_png_clone = fake_png.clone();
    let screen_clone = screen.clone();
    let mock_exec = |_g: &GlobalOptions,
                     cmd: &Command|
     -> Result<CommandOutput, crate::output::CliError> {
        match cmd {
            Command::Snapshot {
                interactive,
                screenshot,
                diff: _,
            } => {
                let mut out = format_snapshot_output(
                    &screen_clone,
                    *interactive,
                    OutputFormat::Compact,
                    false,
                );
                if let Some(spec) = screenshot {
                    attach_snapshot_screenshot(&mut out, screen_clone.seq, &fake_png_clone, spec)?;
                }
                Ok(out)
            }
            Command::Read {
                interactive,
                screenshot,
            } => {
                let mut out = format_snapshot_output(
                    &screen_clone,
                    *interactive,
                    OutputFormat::Markdown,
                    true,
                );
                if let Some(spec) = screenshot {
                    attach_snapshot_screenshot(&mut out, screen_clone.seq, &fake_png_clone, spec)?;
                }
                Ok(out)
            }
            _ => Ok(CommandOutput::ok("ok", json!({}))),
        }
    };

    let with_img = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"phone_snapshot","arguments":{"screenshot":true}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("mcp snapshot with screenshot reply");
    let content = with_img["result"]["content"]
        .as_array()
        .expect("content array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(content[1]["data"], expected_b64);

    let read_with_img = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"phone_read","arguments":{"screenshot":true}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("mcp read with screenshot reply");
    let read_content = read_with_img["result"]["content"]
        .as_array()
        .expect("read content array");
    assert_eq!(read_content.len(), 2);
    assert_eq!(read_content[0]["type"], "text");
    assert_eq!(read_content[1]["type"], "image");
    assert_eq!(read_content[1]["data"], expected_b64);

    let without_img = handle_jsonrpc_line(
        r#"{"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"phone_snapshot","arguments":{}}}"#,
        &defaults,
        &mock_exec,
    )
    .expect("mcp snapshot without screenshot reply");
    let plain_content = without_img["result"]["content"]
        .as_array()
        .expect("plain content array");
    assert_eq!(plain_content.len(), 1);
    assert_eq!(plain_content[0]["type"], "text");
}

#[cfg(unix)]
#[test]
fn snapshot_screenshot_refuses_symlink_dir_and_target() {
    use std::fs;
    use std::os::unix::fs::symlink;

    use crate::backend::attach_snapshot_screenshot;

    let tmp = std::env::temp_dir().join(format!("phone-cli-snap-symlink-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let real_dir = tmp.join("real");
    fs::create_dir_all(&real_dir).expect("create real dir");
    let link_dir = tmp.join("link-dir");
    symlink(&real_dir, &link_dir).expect("create dir symlink");

    let target_file = tmp.join("real.png");
    fs::write(&target_file, b"keep").expect("write real file");
    let link_file = tmp.join("link.png");
    symlink(&target_file, &link_file).expect("create file symlink");

    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    fake_png.extend_from_slice(&13u32.to_be_bytes());
    fake_png.extend_from_slice(b"IHDR");
    fake_png.extend_from_slice(&100u32.to_be_bytes());
    fake_png.extend_from_slice(&200u32.to_be_bytes());
    fake_png.extend_from_slice(&[8, 6, 0, 0, 0]);

    let mut out1 = CommandOutput::ok("seq=1", json!({ "seq": 1 }));
    let dir_err = attach_snapshot_screenshot(
        &mut out1,
        1,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: Some(link_dir.join("out.png").to_string_lossy().into_owned()),
            base64: false,
        },
    )
    .unwrap_err();
    assert_eq!(dir_err.code, "unsafe_path");

    let mut out2 = CommandOutput::ok("seq=1", json!({ "seq": 1 }));
    let file_err = attach_snapshot_screenshot(
        &mut out2,
        1,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: Some(link_file.to_string_lossy().into_owned()),
            base64: false,
        },
    )
    .unwrap_err();
    assert_eq!(file_err.code, "unsafe_path");
    assert_eq!(fs::read(&target_file).expect("read kept"), b"keep");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn snapshot_screenshot_auto_named_no_clobber_and_symlink_refusal() {
    use crate::backend::attach_snapshot_screenshot_in_dir;

    let tmp = tempfile::tempdir().expect("tempdir");
    let first_path = tmp.path().join("snapshot-seq-1.png");
    let original = b"existing-screenshot-bytes";
    std::fs::write(&first_path, original).expect("seed existing snapshot");

    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    fake_png.extend_from_slice(&13u32.to_be_bytes());
    fake_png.extend_from_slice(b"IHDR");
    fake_png.extend_from_slice(&120u32.to_be_bytes());
    fake_png.extend_from_slice(&240u32.to_be_bytes());
    fake_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);

    let mut out1 = CommandOutput::ok("seq=1", json!({ "seq": 1 }));
    attach_snapshot_screenshot_in_dir(
        &mut out1,
        1,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: None,
            base64: false,
        },
        tmp.path(),
    )
    .expect("auto-named screenshot should pick suffix -1");

    assert_eq!(std::fs::read(&first_path).expect("read original"), original);
    let second_path = tmp.path().join("snapshot-seq-1-1.png");
    assert_eq!(
        std::fs::read(&second_path).expect("read suffixed"),
        fake_png
    );
    let expected_path_str = second_path.to_string_lossy().into_owned();
    assert_eq!(out1.json["screenshot"]["path"], expected_path_str);
    assert!(out1.text.contains(&expected_path_str));

    let mut out2 = CommandOutput::ok("seq=1", json!({ "seq": 1 }));
    attach_snapshot_screenshot_in_dir(
        &mut out2,
        1,
        &fake_png,
        &SnapshotScreenshotSpec {
            path: None,
            base64: false,
        },
        tmp.path(),
    )
    .expect("second auto-named screenshot should pick suffix -2");
    let third_path = tmp.path().join("snapshot-seq-1-2.png");
    assert_eq!(
        std::fs::read(&third_path).expect("read second suffix"),
        fake_png
    );
    assert_eq!(
        std::fs::read(&first_path).expect("original still intact"),
        original
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = tmp.path().join("real-target.png");
        std::fs::write(&real, b"keep-symlink-target").expect("write real target");
        let link = tmp.path().join("snapshot-seq-2.png");
        symlink(&real, &link).expect("symlink auto candidate");

        let mut out_sym = CommandOutput::ok("seq=2", json!({ "seq": 2 }));
        let err = attach_snapshot_screenshot_in_dir(
            &mut out_sym,
            2,
            &fake_png,
            &SnapshotScreenshotSpec {
                path: None,
                base64: false,
            },
            tmp.path(),
        )
        .unwrap_err();
        assert_eq!(err.code, "unsafe_path");
        assert_eq!(
            std::fs::read(&real).expect("read real target"),
            b"keep-symlink-target"
        );
    }
}

#[test]
fn snapshot_screenshot_base64_emitted_in_compact_and_markdown_text() {
    use crate::backend::{attach_snapshot_screenshot, format_snapshot_output};

    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    fake_png.extend_from_slice(&13u32.to_be_bytes());
    fake_png.extend_from_slice(b"IHDR");
    fake_png.extend_from_slice(&64u32.to_be_bytes());
    fake_png.extend_from_slice(&64u32.to_be_bytes());
    fake_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let expected_b64 = encode_base64(&fake_png);

    let screen = SnapshotScreen {
        seq: 7,
        size: Some(ScreenSize::new(64, 64)),
        app: Some("com.example.app".to_string()),
        elements: vec![],
        formatted: None,
    };

    for (fmt, is_md) in [
        (OutputFormat::Compact, false),
        (OutputFormat::Markdown, true),
    ] {
        let mut out = format_snapshot_output(&screen, false, fmt, is_md);
        attach_snapshot_screenshot(
            &mut out,
            screen.seq,
            &fake_png,
            &SnapshotScreenshotSpec {
                path: None,
                base64: true,
            },
        )
        .expect("attach base64 screenshot");
        assert!(
            out.text
                .contains(&format!("screenshot_base64: {expected_b64}")),
            "expected base64 payload in text output for {fmt:?}"
        );
        assert_eq!(out.json["screenshot"]["base64"], expected_b64);
    }
}

#[test]
fn device_registry_lock_serializes_concurrent_updates() {
    use std::sync::Barrier;

    use crate::device_aliases::{load_device_registry, update_device_registry};

    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = tmp.path().join("devices.json");
    let barrier = Barrier::new(3);

    std::thread::scope(|scope| {
        let p1 = store_path.as_path();
        let b1 = &barrier;
        scope.spawn(move || {
            b1.wait();
            update_device_registry(p1, |reg| {
                reg.set_alias("00008130-0011223344556677", "Test Phone")?;
                Ok(((), true))
            })
            .expect("rename update");
        });

        let p2 = store_path.as_path();
        let b2 = &barrier;
        scope.spawn(move || {
            b2.wait();
            update_device_registry(p2, |reg| {
                let changed = reg.mark_wifi_enabled("00008130-0011223344556677");
                Ok(((), changed))
            })
            .expect("wifi update");
        });

        let p3 = store_path.as_path();
        let b3 = &barrier;
        scope.spawn(move || {
            b3.wait();
            update_device_registry(p3, |reg| {
                reg.set_alias("emulator-5554", "Pixel Lab")?;
                Ok(((), true))
            })
            .expect("second rename update");
        });
    });

    let final_reg = load_device_registry(&store_path).expect("load final registry");
    let ios_entry = final_reg
        .devices
        .values()
        .find(|e| e.alias.as_deref() == Some("Test Phone"))
        .expect("iOS alias preserved");
    assert!(ios_entry.wifi_enabled, "wifi_enabled flag preserved");
    assert!(
        final_reg
            .devices
            .values()
            .any(|e| e.alias.as_deref() == Some("Pixel Lab")),
        "second device alias preserved"
    );

    let lock_path = tmp.path().join("devices.json.lock");
    assert!(lock_path.exists(), "lockfile retained on disk after drop");

    // Pre-existing empty/truncated lockfile is acquirable cleanly.
    std::fs::write(&lock_path, b"").expect("write empty registry lockfile");
    let held = crate::device_aliases::DeviceRegistryLock::acquire(&store_path)
        .expect("acquire over empty lockfile");

    // Contention while held fails with busy after bounded timeout.
    let busy_err = crate::device_aliases::DeviceRegistryLock::acquire_with_timeout(
        &store_path,
        std::time::Duration::from_millis(40),
    )
    .expect_err("contended registry lock must fail with busy");
    assert_eq!(busy_err.code, "busy");

    // Clean re-acquire after drop succeeds and retains the lockfile.
    drop(held);
    assert!(lock_path.exists(), "lockfile not unlinked on drop");
    let reacquired =
        crate::device_aliases::DeviceRegistryLock::acquire(&store_path).expect("reacquire lock");
    drop(reacquired);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let lock_mode = std::fs::metadata(&lock_path)
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600);

        let sym_dir = tmp.path().join("sym-registry");
        std::fs::create_dir_all(&sym_dir).expect("create sym dir");
        let sym_store = sym_dir.join("devices.json");
        let sym_lock = sym_dir.join("devices.json.lock");
        let decoy = tmp.path().join("decoy");
        std::fs::write(&decoy, b"keep").expect("write decoy");
        symlink(&decoy, &sym_lock).expect("symlink lock");
        let err = update_device_registry(&sym_store, |_| Ok(((), false))).unwrap_err();
        assert_eq!(err.code, "unsafe_path");
    }
}

#[test]
fn vphone_cli_and_mcp_parsing_and_url_validation() {
    use crate::vphone::{is_valid_machine_name, validate_vphone_http_url};

    assert!(is_valid_machine_name("ios27"));
    assert!(is_valid_machine_name("tv-4k_lab"));
    assert!(!is_valid_machine_name(""));
    assert!(!is_valid_machine_name("."));
    assert!(!is_valid_machine_name(".."));
    assert!(!is_valid_machine_name(".hidden"));
    assert!(!is_valid_machine_name("a/b"));
    assert!(!is_valid_machine_name("a\\b"));
    assert!(!is_valid_machine_name("bad\nname"));

    assert_eq!(
        validate_vphone_http_url("http://127.0.0.1:8080/").expect("loopback ip"),
        "http://127.0.0.1:8080"
    );
    assert_eq!(
        validate_vphone_http_url("http://localhost:8080/v1/rpc").expect("localhost rpc suffix"),
        "http://localhost:8080"
    );
    assert_eq!(
        validate_vphone_http_url("http://[::1]:9090").expect("ipv6 loopback"),
        "http://[::1]:9090"
    );
    for bad in [
        "",
        "http://192.168.1.50:8080",
        "http://evil.example:8080",
        "https://127.0.0.1:8080",
        "http://user:pass@127.0.0.1:8080",
        "http://127.0.0.1:8080?x=1",
        "http://127.0.0.1:8080#frag",
    ] {
        assert!(
            validate_vphone_http_url(bad).is_err(),
            "non-loopback or invalid vphone URL must be rejected: {bad}"
        );
    }

    let parsed = parse_args(&s(&[
        "--vphone-url",
        "http://127.0.0.1:8080",
        "devices",
        "--json",
    ]))
    .expect("parse --vphone-url");
    assert_eq!(
        parsed.global.vphone_url.as_deref(),
        Some("http://127.0.0.1:8080")
    );

    let parsed_sock = parse_args(&s(&["--vphone-sock=/tmp/vphone.sock", "snapshot"]))
        .expect("parse --vphone-sock=");
    assert_eq!(
        parsed_sock.global.vphone_sock.as_deref(),
        Some("/tmp/vphone.sock")
    );

    // Mutually exclusive flag combinations fail cleanly with exit-2 bad_request.
    let conflict1 = parse_args(&s(&[
        "--vphone-sock",
        "/tmp/a.sock",
        "--vphone-url",
        "http://127.0.0.1:8080",
        "devices",
    ]))
    .expect_err("cannot combine --vphone-sock and --vphone-url");
    assert_eq!(conflict1.exit_code, crate::output::EXIT_BAD_REQUEST);

    let conflict2 = parse_args(&s(&[
        "--wda-url",
        "http://127.0.0.1:8100",
        "--vphone-url",
        "http://127.0.0.1:8080",
        "devices",
    ]))
    .expect_err("cannot combine --wda-url and --vphone-url");
    assert_eq!(conflict2.exit_code, crate::output::EXIT_BAD_REQUEST);

    // Non-loopback --vphone-url rejected during dispatch.
    let bad_global = parse_args(&s(&["--vphone-url", "http://evil.example:8080", "devices"]))
        .expect("parsed bad url");
    let err = crate::dispatch_command(&bad_global.global, &bad_global.command)
        .expect_err("dispatch must reject non-loopback vphone url");
    assert_eq!(err.exit_code, crate::output::EXIT_BAD_REQUEST);

    // MCP parses vphoneSock and vphoneUrl and rejects conflicting combinations.
    let (mcp_global, _) = crate::mcp::parse_mcp_tool_call(
        "phone_devices",
        &json!({ "vphoneUrl": "http://127.0.0.1:8080" }),
        &GlobalOptions::default(),
    )
    .expect("mcp vphoneUrl");
    assert_eq!(
        mcp_global.vphone_url.as_deref(),
        Some("http://127.0.0.1:8080")
    );
    let mcp_conflict = crate::mcp::parse_mcp_tool_call(
        "phone_devices",
        &json!({
            "vphoneSock": "/tmp/a.sock",
            "vphoneUrl": "http://127.0.0.1:8080"
        }),
        &GlobalOptions::default(),
    )
    .expect_err("mcp conflict");
    assert_eq!(mcp_conflict.exit_code, crate::output::EXIT_BAD_REQUEST);
}

#[cfg(unix)]
fn minimal_valid_png_bytes() -> Vec<u8> {
    vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ]
}

#[cfg(unix)]
struct MockVphoneUnixServer {
    sock_path: std::path::PathBuf,
    recorded: Arc<Mutex<Vec<Value>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl MockVphoneUnixServer {
    #[allow(clippy::too_many_lines)]
    fn start(
        sock_path: std::path::PathBuf,
        udid: Option<&'static str>,
        springboard_refusal: bool,
        screenshot_fallback: bool,
        omit_device_info: bool,
    ) -> Self {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent).expect("create sock parent");
        }
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock vphone.sock");
        listener
            .set_nonblocking(true)
            .expect("nonblocking unix listener");

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let tiny_png_b64 = crate::output::encode_base64(&minimal_valid_png_bytes());

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let Ok(cloned) = stream.try_clone() else {
                            continue;
                        };
                        let mut reader = BufReader::new(cloned);
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        recorded_bg.lock().expect("lock log").push(req.clone());

                        let resp = match req.get("t").and_then(Value::as_str) {
                            Some("ping") => json!({ "ok": true, "pong": true }),
                            Some("screenshot") => {
                                if let Some(path) = req.get("path").and_then(Value::as_str) {
                                    let _ = std::fs::write(path, minimal_valid_png_bytes());
                                    json!({ "ok": true, "path": path })
                                } else {
                                    json!({ "ok": false, "error": "missing path" })
                                }
                            }
                            Some("rpc") => {
                                let method =
                                    req.get("method").and_then(Value::as_str).unwrap_or("");
                                match method {
                                    "device.info" => {
                                        if omit_device_info {
                                            json!({ "ok": false, "error": "device.info unsupported" })
                                        } else {
                                            let mut info = serde_json::Map::new();
                                            info.insert(
                                                "name".to_string(),
                                                json!("Lab Virtual iPhone"),
                                            );
                                            info.insert("model".to_string(), json!("iPhone17,1"));
                                            info.insert("device_type".to_string(), json!("iPhone"));
                                            info.insert("os_version".to_string(), json!("27.2"));
                                            if let Some(u) = udid {
                                                info.insert("udid".to_string(), json!(u));
                                            }
                                            json!({ "ok": true, "result": Value::Object(info) })
                                        }
                                    }
                                    "udid.get" => json!({
                                        "ok": true,
                                        "result": { "udid": udid.unwrap_or("00008110-FALLBACK0001") }
                                    }),
                                    "device.screen" => json!({
                                        "ok": true,
                                        "result": { "width": 393, "height": 852, "scale": 3 }
                                    }),
                                    "apps.foreground" => json!({
                                        "ok": true,
                                        "result": { "bundle_id": "com.apple.Preferences" }
                                    }),
                                    "ui.tree" => {
                                        if springboard_refusal {
                                            json!({
                                                "ok": false,
                                                "error": "frontmost app could not be verified on SpringBoard"
                                            })
                                        } else {
                                            json!({
                                                "ok": true,
                                                "result": {
                                                    "elements": [
                                                        {
                                                            "role": "button",
                                                            "traits": ["button"],
                                                            "frame": { "x": 16, "y": 100, "width": 360, "height": 44 },
                                                            "identifier": "wifi-row",
                                                            "label": "Wi-Fi",
                                                            "value": "Off",
                                                            "enabled": true,
                                                            "visible": true,
                                                            "clickable": true
                                                        },
                                                        {
                                                            "role": "text_field",
                                                            "traits": [],
                                                            "frame": { "x": 16, "y": 160, "width": 360, "height": 40 },
                                                            "identifier": "search-input",
                                                            "label": "Search",
                                                            "value": "",
                                                            "enabled": true,
                                                            "visible": true,
                                                            "clickable": true
                                                        },
                                                        {
                                                            "role": "static_text",
                                                            "traits": [],
                                                            "frame": { "x": 16, "y": 220, "width": 100, "height": 20 },
                                                            "label": "Hidden",
                                                            "enabled": true,
                                                            "visible": false,
                                                            "clickable": false
                                                        }
                                                    ]
                                                }
                                            })
                                        }
                                    }
                                    "screen.screenshot" => {
                                        if screenshot_fallback {
                                            json!({ "ok": false, "error": "rpc screenshot disabled" })
                                        } else {
                                            json!({ "ok": true, "result": { "png": tiny_png_b64 } })
                                        }
                                    }
                                    "input.tap" | "input.long_press" | "input.swipe"
                                    | "input.type" | "input.button" | "input.key" | "input.hid"
                                    | "apps.open_url" | "apps.launch" | "apps.terminate" => {
                                        json!({ "ok": true, "result": {} })
                                    }
                                    other => json!({
                                        "ok": false,
                                        "error": format!("unknown rpc method: {other}")
                                    }),
                                }
                            }
                            _ => json!({ "ok": false, "error": "invalid request type" }),
                        };

                        let encoded = serde_json::to_string(&resp).expect("encode mock resp");
                        let _ = stream.write_all(encoded.as_bytes());
                        let _ = stream.write_all(b"\n");
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            sock_path,
            recorded,
            stop,
            handle: Some(handle),
        }
    }

    fn recorded_requests(&self) -> Vec<Value> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

#[cfg(unix)]
impl Drop for MockVphoneUnixServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vphone_unix_socket_discovery_actions_screenshot_and_springboard_refusal() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use crate::backend::{
        execute_engine_open, execute_engine_press, execute_engine_snapshot, execute_engine_swipe,
        execute_engine_tap, execute_engine_type, UnifiedDevice,
    };
    use crate::vphone::{discover_vphone_devices_in_dirs, VphoneBackend, VphoneEndpoint};
    use lusor_drivers::interact::{InteractEngine, Point, Target};

    let tmp = tempfile::tempdir().expect("tempdir");
    let machines_dir = tmp.path().join("machines");
    std::fs::create_dir_all(&machines_dir).expect("create machines dir");

    // 1. Live VM socket inside machines/ios27/vphone.sock
    let live_sock = machines_dir.join("ios27").join("vphone.sock");
    let server = MockVphoneUnixServer::start(
        live_sock.clone(),
        Some("00008110-0011223344556677"),
        false,
        false,
        false,
    );

    // 2. Symlinked VM socket inside machines/linked-vm/vphone.sock -> external real socket
    let external_sock = tmp.path().join("launchpad-real.sock");
    let fallback_server = MockVphoneUnixServer::start(
        external_sock.clone(),
        Some("00008110-0099887766554433"),
        false,
        true,
        true,
    );
    let linked_dir = machines_dir.join("linked-vm");
    std::fs::create_dir_all(&linked_dir).expect("create linked dir");
    symlink(&external_sock, linked_dir.join("vphone.sock")).expect("symlink vphone.sock");

    // 3. Stale/dead socket (bound then listener dropped while socket file remains)
    let stale_sock = machines_dir.join("stale-vm").join("vphone.sock");
    std::fs::create_dir_all(stale_sock.parent().expect("stale parent")).expect("stale dir");
    {
        let _dead_listener = UnixListener::bind(&stale_sock).expect("bind stale sock");
    }

    // 4. Invalid/hidden machine name and regular file (both must be skipped cleanly)
    let hidden_sock = machines_dir.join(".hidden").join("vphone.sock");
    let _hidden_srv = MockVphoneUnixServer::start(hidden_sock, None, false, false, false);
    let file_dir = machines_dir.join("not-a-sock");
    std::fs::create_dir_all(&file_dir).expect("not-a-sock dir");
    std::fs::write(file_dir.join("vphone.sock"), b"plain file").expect("write decoy");

    // Discover from machines_dir: live + symlinked discovered, stale/hidden/regular skipped.
    let discovered = discover_vphone_devices_in_dirs(std::slice::from_ref(&machines_dir));
    assert_eq!(
        discovered.len(),
        2,
        "expected 2 live vphone guests: {discovered:?}"
    );

    let ios27 = discovered
        .iter()
        .find(|d| d.vm_name.as_deref() == Some("ios27"))
        .expect("ios27 discovered");
    assert_eq!(ios27.id, "vphone:ios27");
    assert_eq!(ios27.udid.as_deref(), Some("00008110-0011223344556677"));
    assert_eq!(ios27.name.as_deref(), Some("Lab Virtual iPhone"));
    assert_eq!(ios27.model.as_deref(), Some("iPhone17,1"));
    assert_eq!(ios27.ios_version.as_deref(), Some("27.2"));
    assert!(ios27.matches_query("ios27"));
    assert!(ios27.matches_query("vphone:ios27"));
    assert!(ios27.matches_query("00008110-0011223344556677"));
    assert!(ios27.matches_query("000081100011223344556677"));

    let unified = UnifiedDevice::from_vphone(ios27.clone());
    assert_eq!(unified.driver, "vphone");
    assert_eq!(unified.transport.as_deref(), Some("vphone"));
    assert!(unified.ready);

    // Symlinked VM fell back to udid.get when device.info failed.
    let linked = discovered
        .iter()
        .find(|d| d.vm_name.as_deref() == Some("linked-vm"))
        .expect("linked-vm discovered");
    assert_eq!(linked.udid.as_deref(), Some("00008110-0099887766554433"));

    // Drive full InteractEngine lifecycle over the live Unix socket.
    let mut engine = InteractEngine::new(VphoneBackend::new(
        ios27.id.clone(),
        VphoneEndpoint::UnixSocket(live_sock.clone()),
    ));
    let snap = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(snap.json["seq"], 1);
    assert_eq!(snap.json["app"], "com.apple.Preferences");
    let elements = snap.json["elements"].as_array().expect("elements");
    assert_eq!(
        elements.len(),
        2,
        "invisible element should be filtered out"
    );
    assert_eq!(elements[0]["ref"], "e0");
    assert_eq!(elements[0]["text"], "Wi-Fi");
    assert_eq!(elements[1]["ref"], "e1");
    assert_eq!(elements[1]["text"], "Search");

    // Tap e0 with --seq 1 hits box center (16 + 180 = 196, 100 + 22 = 122).
    let tap_out = execute_engine_tap(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        },
    )
    .expect("tap e0");
    assert_eq!(tap_out.json["x"], 196);
    assert_eq!(tap_out.json["y"], 122);

    // Reusing stale --seq 1 after tap triggers stale_ref carrying fresh screen seq=2.
    let stale_err = execute_engine_tap(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        },
    )
    .expect_err("stale seq must fail");
    assert_eq!(stale_err.code, "stale_ref");
    assert!(stale_err.screen.is_some());

    // Long press, fill (tap + clear + type + submit), direct type, press, swipe, open URL/app, terminate.
    engine
        .backend_mut()
        .long_press(Point { x: 100, y: 200 }, 1.2)
        .expect("long_press");
    let _ = execute_engine_snapshot(&mut engine, false).expect("fresh snapshot for fill");
    let fill_seq = engine.seq();
    execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "hello vphone".to_string(),
            target: Some(Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(fill_seq),
            }),
            clear: true,
            submit: true,
        },
    )
    .expect("fill e1");
    execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "direct text".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect("direct type");
    execute_engine_press(&mut engine, "home").expect("press home");
    execute_engine_press(&mut engine, "volume-up").expect("press volume-up");
    execute_engine_press(&mut engine, "escape").expect("press escape");
    execute_engine_press(&mut engine, "dpad_center").expect("press dpad_center");
    execute_engine_press(&mut engine, "menu").expect("press menu");
    execute_engine_press(&mut engine, "play_pause").expect("press play_pause");
    execute_engine_press(&mut engine, "stem_1").expect("press stem_1");
    execute_engine_swipe(
        &mut engine,
        &SwipeSpec::Coords {
            start: Point { x: 200, y: 700 },
            end: Point { x: 200, y: 200 },
            duration_ms: 400,
        },
    )
    .expect("swipe");
    execute_engine_open(&mut engine, "https://example.com").expect("open url");
    execute_engine_open(&mut engine, "settings").expect("open app alias");
    engine
        .backend_mut()
        .terminate_app("com.apple.Preferences")
        .expect("terminate app");

    // Screenshot via RPC base64 PNG.
    let png = engine
        .backend_mut()
        .screenshot()
        .expect("rpc png screenshot");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

    // Verify all expected RPC methods landed on the mock socket server.
    let log = server.recorded_requests();
    let methods: Vec<&str> = log
        .iter()
        .filter_map(|r| r.get("method").and_then(Value::as_str))
        .collect();
    for expected in [
        "device.info",
        "device.screen",
        "apps.foreground",
        "ui.tree",
        "input.tap",
        "input.long_press",
        "input.type",
        "input.button",
        "input.key",
        "input.hid",
        "input.swipe",
        "apps.open_url",
        "apps.launch",
        "apps.terminate",
        "screen.screenshot",
    ] {
        assert!(
            methods.contains(&expected),
            "expected RPC method {expected} in recorded calls: {methods:?}"
        );
    }

    // Verify screenshot fallback path ({"t":"screenshot","path":<temp>}) when screen.screenshot fails.
    let mut fb_backend = VphoneBackend::new(
        linked.id.clone(),
        VphoneEndpoint::UnixSocket(external_sock.clone()),
    );
    let fb_png = fb_backend
        .screenshot()
        .expect("unix socket temp-png fallback screenshot");
    assert_eq!(&fb_png[..8], b"\x89PNG\r\n\x1a\n");
    let fb_log = fallback_server.recorded_requests();
    let fb_shot_req = fb_log
        .iter()
        .find(|r| r.get("t").and_then(Value::as_str) == Some("screenshot"))
        .expect("fallback screenshot request recorded");
    let temp_shot_path = fb_shot_req["path"].as_str().expect("temp shot path");
    assert!(
        !std::path::Path::new(temp_shot_path).exists(),
        "temporary screenshot file must be cleaned up after reading"
    );

    // Verify SpringBoard / Home Screen refusal returns empty elements with valid screen bounds.
    let sb_sock = tmp.path().join("springboard.sock");
    let _sb_srv = MockVphoneUnixServer::start(sb_sock.clone(), None, true, false, false);
    let mut sb_engine = InteractEngine::new(VphoneBackend::new(
        "vphone:sb",
        VphoneEndpoint::UnixSocket(sb_sock),
    ));
    let sb_snap = execute_engine_snapshot(&mut sb_engine, false)
        .expect("SpringBoard refusal must not crash snapshot");
    assert_eq!(sb_snap.json["elements"].as_array().expect("arr").len(), 0);
    assert_eq!(sb_snap.json["screen"]["width"], 393);
    assert_eq!(sb_snap.json["screen"]["height"], 852);

    // End-to-end CLI dispatch via --vphone-sock for devices, doctor ios, snapshot, and screenshot.
    let sock_str = live_sock.to_string_lossy().into_owned();
    let parsed_dev =
        parse_args(&s(&["--vphone-sock", &sock_str, "devices", "--json"])).expect("parse devices");
    let dev_out =
        crate::dispatch_command(&parsed_dev.global, &parsed_dev.command).expect("dispatch devices");
    assert_eq!(dev_out.json["devices"][0]["driver"], "vphone");
    assert_eq!(dev_out.json["devices"][0]["transport"], "vphone");

    let parsed_doc =
        parse_args(&s(&["--vphone-sock", &sock_str, "doctor", "ios", "--json"])).expect("doctor");
    let doc_out = crate::dispatch_command(&parsed_doc.global, &parsed_doc.command)
        .expect("dispatch doctor ios");
    assert_eq!(doc_out.json["ok"], true);
    assert_eq!(doc_out.json["ready"]["ios"], true);
}

#[test]
#[allow(clippy::too_many_lines)]
fn vphone_loopback_http_rpc_with_bearer_auth() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::vphone::{probe_vphone_endpoint, VphoneBackend, VphoneEndpoint};
    use lusor_drivers::interact::{InteractEngine, Target};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vphone http");
    let port = listener.local_addr().expect("addr").port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let saw_auth = Arc::new(Mutex::new(Vec::<String>::new()));
    let saw_auth_bg = Arc::clone(&saw_auth);
    listener.set_nonblocking(true).expect("nonblocking");

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let (_, headers, body_bytes) = read_loopback_http_request(&mut stream);
                    let mut auth_header = String::new();
                    for line in &headers {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("authorization") {
                                auth_header = v.trim().to_string();
                            }
                        }
                    }
                    saw_auth_bg
                        .lock()
                        .expect("auth lock")
                        .push(auth_header.clone());

                    let req_json: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    let method = req_json.get("method").and_then(Value::as_str).unwrap_or("");
                    let (status, resp_body) = if auth_header == "Bearer secret-loopback-token" {
                        match method {
                            "device.info" => (
                                "200 OK",
                                json!({
                                    "ok": true,
                                    "result": {
                                        "name": "HTTP Virtual iPad",
                                        "udid": "00008110-HTTP00000001",
                                        "model": "iPad16,3",
                                        "os_version": "27.1"
                                    }
                                }),
                            ),
                            "device.screen" => (
                                "200 OK",
                                json!({ "ok": true, "result": { "width": 820, "height": 1180 } }),
                            ),
                            "apps.foreground" => (
                                "200 OK",
                                json!({ "ok": true, "result": { "bundle_id": "com.apple.mobilesafari" } }),
                            ),
                            "ui.tree" => (
                                "200 OK",
                                json!({
                                    "ok": true,
                                    "result": {
                                        "elements": [
                                            {
                                                "role": "button",
                                                "frame": { "x": 10, "y": 20, "width": 100, "height": 40 },
                                                "label": "Go",
                                                "enabled": true,
                                                "visible": true,
                                                "clickable": true
                                            }
                                        ]
                                    }
                                }),
                            ),
                            "input.tap" => ("200 OK", json!({ "ok": true, "result": {} })),
                            _ => (
                                "400 Bad Request",
                                json!({ "ok": false, "error": "bad method" }),
                            ),
                        }
                    } else {
                        (
                            "401 Unauthorized",
                            json!({ "ok": false, "error": "unauthorized" }),
                        )
                    };
                    let encoded = serde_json::to_string(&resp_body).expect("encode");
                    let http = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{encoded}",
                        encoded.len()
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let endpoint = VphoneEndpoint::Http {
        base_url: format!("http://127.0.0.1:{port}"),
        token: Some("secret-loopback-token".to_string()),
    };
    let info = probe_vphone_endpoint(&endpoint, None).expect("probe http vphone");
    assert_eq!(info.transport(), "vphone-http");
    assert_eq!(info.name.as_deref(), Some("HTTP Virtual iPad"));
    assert_eq!(info.udid.as_deref(), Some("00008110-HTTP00000001"));

    let mut engine = InteractEngine::new(VphoneBackend::new(info.id, endpoint));
    let screen = engine.state().expect("http state");
    assert_eq!(screen.seq, 1);
    assert_eq!(screen.elements.len(), 1);
    assert_eq!(screen.elements[0].r#ref.as_deref(), Some("e0"));
    engine
        .tap(&Target::Ref {
            r#ref: "e0".to_string(),
            seq: Some(1),
        })
        .expect("http tap");

    let auths = saw_auth.lock().expect("auths");
    assert!(auths.iter().all(|h| h == "Bearer secret-loopback-token"));
    drop(auths);

    stop.store(true, Ordering::Release);
    handle.join().expect("join http mock");
}

#[test]
fn live_and_browser_bridge_reject_unexpected_origin_on_root_and_discovery_endpoints() {
    use crate::live::{LiveServer, LiveServerConfig};

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::clone(&log)),
        LiveServerConfig {
            port: None,
            interval_ms: 500,
            read_only: false,
        },
    )
    .expect("bind live server");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    // GET / must reject cross-origin, wrong-port, null, and duplicate Origin headers with 403.
    for bad_origin in [
        "https://evil.example".to_string(),
        "http://evil.example".to_string(),
        "null".to_string(),
        format!("https://127.0.0.1:{port}"),
        format!(
            "http://127.0.0.1:{}",
            if port == u16::MAX { port - 1 } else { port + 1 }
        ),
    ] {
        let (st, _, raw) = send_raw_http(
            port,
            &format!(
                "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {bad_origin}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "GET / must reject Origin: {bad_origin}");
        let v: Value = serde_json::from_slice(&raw).expect("json");
        assert_eq!(v["code"], "forbidden_origin");
    }

    // Duplicate Origin headers on GET / must also return 403 forbidden_origin.
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).expect("json")["code"],
        "forbidden_origin"
    );

    // Valid loopback Origins and omitted Origin succeed on GET /.
    for ok_origin in [
        None,
        Some(format!("http://127.0.0.1:{port}")),
        Some(format!("http://localhost:{port}")),
        Some(format!("http://LOCALHOST:{port}")),
        Some(format!("http://[::1]:{port}")),
    ] {
        let origin_line = ok_origin
            .as_deref()
            .map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
        let (st, _, _) = send_raw_http(
            port,
            &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{origin_line}Connection: close\r\n\r\n"),
        );
        assert_eq!(
            st, 200,
            "GET / should allow valid loopback Origin {ok_origin:?}"
        );
    }

    shutdown.stop();
    handle.join().expect("join live server");

    // Browser bridge HTTP discovery endpoints (/json/version, /json/list, /json) must also reject bad Origin.
    let transport = Arc::new(MockWebInspectorTransport::sample(true));
    let bridge = BrowserBridgeServer::bind(
        Arc::clone(&transport) as Arc<dyn WebInspectorTransport>,
        BrowserBridgeConfig {
            port: None,
            default_tab: None,
            cdp_compat: true,
        },
    )
    .expect("bind browser bridge");
    let bport = bridge.info().port;
    let bstop = bridge.shutdown_handle();
    let bhandle = thread::spawn(move || bridge.serve());

    for path in ["/json/version", "/json/list", "/json"] {
        let (status, body) = send_raw_http_request(
            bport,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{bport}\r\nOrigin: https://evil.example\r\n\r\n"
            ),
        );
        assert!(
            status.contains("403"),
            "expected 403 for bad Origin on {path}, got: {status}"
        );
        assert!(body.contains("forbidden_origin"), "unexpected body: {body}");
    }

    bstop.stop();
    bhandle.join().expect("join browser bridge");
}

#[test]
#[allow(clippy::too_many_lines)]
fn multi_device_form_factor_json_compact_markdown_and_vphone_classification() {
    use crate::backend::{
        format_devices_compact, format_devices_markdown, merge_simulator_devices, UnifiedDevice,
    };
    use crate::vphone::{VphoneDeviceInfo, VphoneEndpoint};
    use crate::wda::SimulatorDevice;
    use lusor_drivers::adb::{AdbConnection, AdbDevice, AdbDeviceState, DeviceOs, FormFactor};

    let android_tv = UnifiedDevice::from_adb(AdbDevice {
        serial: "192.168.1.50:5555".to_string(),
        state: AdbDeviceState::Device,
        connection: AdbConnection::Wifi,
        model: Some("SHIELD_Android_TV".to_string()),
        product: None,
        device: None,
        transport_id: Some("1".to_string()),
        form_factor: Some(FormFactor::Tv),
        device_os: Some(DeviceOs::AndroidTv),
    });
    let fire_tv = UnifiedDevice::from_adb(AdbDevice {
        serial: "192.168.1.51:5555".to_string(),
        state: AdbDeviceState::Device,
        connection: AdbConnection::Wifi,
        model: Some("AFTMM".to_string()),
        product: None,
        device: None,
        transport_id: Some("2".to_string()),
        form_factor: Some(FormFactor::Tv),
        device_os: Some(DeviceOs::FireTv),
    });
    let wear_os = UnifiedDevice::from_adb(AdbDevice {
        serial: "watch-01".to_string(),
        state: AdbDeviceState::Device,
        connection: AdbConnection::Usb,
        model: Some("Pixel_Watch_3".to_string()),
        product: None,
        device: None,
        transport_id: Some("3".to_string()),
        form_factor: Some(FormFactor::Watch),
        device_os: Some(DeviceOs::WearOs),
    });
    let unprobed_android = UnifiedDevice::from_adb(AdbDevice {
        serial: "unauth-01".to_string(),
        state: AdbDeviceState::Unauthorized,
        connection: AdbConnection::Usb,
        model: None,
        product: None,
        device: None,
        transport_id: None,
        form_factor: None,
        device_os: None,
    });

    let vphone_cases = [
        (
            "tv4k",
            "AppleTV18,1",
            "27.2",
            FormFactor::Tv,
            DeviceOs::TvOs,
        ),
        (
            "watch",
            "Watch7,18",
            "27.2",
            FormFactor::Watch,
            DeviceOs::WatchOs,
        ),
        (
            "ipad",
            "iPad16,3",
            "27.0.1",
            FormFactor::Tablet,
            DeviceOs::IpadOs,
        ),
        (
            "vision",
            "RealityDevice14,1",
            "27.2.1",
            FormFactor::Vision,
            DeviceOs::VisionOs,
        ),
        (
            "duo",
            "iPhone19,4",
            "27.2",
            FormFactor::Foldable,
            DeviceOs::Ios,
        ),
    ];

    let mut all_devices = vec![android_tv, fire_tv, wear_os, unprobed_android];
    for (vm, model, ver, want_ff, want_os) in vphone_cases {
        let dev = UnifiedDevice::from_vphone(VphoneDeviceInfo {
            id: format!("vphone:{vm}"),
            vm_name: Some(vm.to_string()),
            udid: None,
            name: Some(vm.to_string()),
            model: Some(model.to_string()),
            device_type: None,
            ios_version: Some(ver.to_string()),
            endpoint: VphoneEndpoint::UnixSocket(std::path::PathBuf::from(format!(
                "/tmp/{vm}/vphone.sock"
            ))),
        });
        assert_eq!(dev.platform, "ios");
        assert_eq!(dev.form_factor, Some(want_ff), "vm={vm}");
        assert_eq!(dev.device_os, Some(want_os), "vm={vm}");
        all_devices.push(dev);
    }

    let sims = vec![
        SimulatorDevice {
            udid: "SIM-TV".to_string(),
            name: "Apple TV 4K (3rd generation)".to_string(),
            runtime: "tvOS 18.2".to_string(),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-WATCH".to_string(),
            name: "Apple Watch Ultra 2".to_string(),
            runtime: "watchOS 11.2".to_string(),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Ultra-2-49mm".to_string(),
            ),
        },
    ];
    merge_simulator_devices(&mut all_devices, &sims);

    let tv_json = serde_json::to_value(&all_devices[0]).expect("serialize android tv");
    assert_eq!(tv_json["platform"], "android");
    assert_eq!(tv_json["formFactor"], "tv");
    assert_eq!(tv_json["deviceOs"], "android-tv");

    let fire_json = serde_json::to_value(&all_devices[1]).expect("serialize fire tv");
    assert_eq!(fire_json["platform"], "android");
    assert_eq!(fire_json["formFactor"], "tv");
    assert_eq!(fire_json["deviceOs"], "fire-tv");

    let wear_json = serde_json::to_value(&all_devices[2]).expect("serialize wear os");
    assert_eq!(wear_json["platform"], "android");
    assert_eq!(wear_json["formFactor"], "watch");
    assert_eq!(wear_json["deviceOs"], "wear-os");

    let unprobed_json = serde_json::to_value(&all_devices[3]).expect("serialize unprobed");
    assert!(unprobed_json.get("formFactor").is_none());
    assert!(unprobed_json.get("deviceOs").is_none());

    let compact = format_devices_compact(&all_devices);
    assert!(compact.contains("[tv/android-tv]"));
    assert!(compact.contains("[tv/fire-tv]"));
    assert!(compact.contains("[watch/wear-os]"));
    assert!(compact.contains("tv4k (tvOS 27.2)  [tv/tvos]"));
    assert!(compact.contains("watch (watchOS 27.2)  [watch/watchos]"));
    assert!(compact.contains("ipad (iPadOS 27.0.1)  [tablet/ipados]"));
    assert!(compact.contains("vision (visionOS 27.2.1)  [vision/visionos]"));
    assert!(compact.contains("duo (iOS 27.2)  [foldable/ios]"));
    assert!(compact.contains("Apple TV 4K (3rd generation) (tvOS 18.2)  [tv/tvos]"));

    let md = format_devices_markdown(&all_devices);
    assert!(md.starts_with("# Devices\n\n| Platform | Form Factor | OS |"));
    assert!(md.contains("| android | tv | android-tv | 192.168.1.50:5555 |"));
    assert!(md.contains("| android | tv | fire-tv | 192.168.1.51:5555 |"));
    assert!(md.contains("| android | watch | wear-os | watch-01 |"));
    assert!(md.contains("| ios | tv | tvos | vphone:tv4k |"));
    assert!(md.contains("| ios | vision | visionos | vphone:vision |"));
    assert!(md.contains("| ios | foldable | ios | vphone:duo |"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn tv_remote_and_watch_keys_parse_and_map_across_cli_vphone_cloud_and_mcp() {
    use crate::cli::{normalize_press_key_name, usage_for};
    use crate::cloud::build_cloud_press_action;
    use crate::mcp::{mcp_tool_definitions, parse_mcp_tool_call};
    use crate::vphone::{map_vphone_press_action, VphonePressAction};

    let cli_cases = [
        ("dpad_up", "up"),
        ("up", "up"),
        ("dpad_down", "down"),
        ("down", "down"),
        ("dpad_left", "left"),
        ("left", "left"),
        ("dpad_right", "right"),
        ("right", "right"),
        ("dpad_center", "dpad_center"),
        ("select", "dpad_center"),
        ("ok", "dpad_center"),
        ("menu", "menu"),
        ("play_pause", "play_pause"),
        ("media_play", "media_play"),
        ("media_pause", "media_pause"),
        ("media_next", "media_next"),
        ("media_prev", "media_prev"),
        ("rewind", "rewind"),
        ("fast_forward", "fast_forward"),
        ("channel_up", "channel_up"),
        ("channel_down", "channel_down"),
        ("mute", "mute"),
        ("captions", "captions"),
        ("guide", "guide"),
        ("info", "info"),
        ("stem_primary", "stem_primary"),
        ("crown", "stem_primary"),
        ("watch_button", "stem_primary"),
        ("stem_1", "stem_1"),
        ("stem_2", "stem_2"),
        ("stem_3", "stem_3"),
        ("sleep", "sleep"),
        ("wakeup", "wakeup"),
    ];

    for (raw, canonical) in cli_cases {
        assert_eq!(
            normalize_press_key_name(raw).expect("normalize key"),
            canonical,
            "raw={raw}"
        );
    }

    let help = usage_for(Some("press"));
    assert!(help.contains("dpad_center"));
    assert!(help.contains("play_pause"));
    assert!(help.contains("stem_primary"));
    assert!(help.contains("wakeup"));

    assert_eq!(
        map_vphone_press_action("home").expect("home"),
        VphonePressAction::Button("home")
    );
    assert_eq!(
        map_vphone_press_action("dpad_up").expect("dpad_up"),
        VphonePressAction::Key("up")
    );
    assert_eq!(
        map_vphone_press_action("dpad_center").expect("dpad_center"),
        VphonePressAction::Key("return")
    );
    assert_eq!(
        map_vphone_press_action("select").expect("select"),
        VphonePressAction::Key("return")
    );
    assert_eq!(
        map_vphone_press_action("menu").expect("menu"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0040
        }
    );
    assert_eq!(
        map_vphone_press_action("play_pause").expect("play_pause"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00CD
        }
    );
    assert_eq!(
        map_vphone_press_action("media_play").expect("media_play"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B0
        }
    );
    assert_eq!(
        map_vphone_press_action("media_pause").expect("media_pause"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B1
        }
    );
    assert_eq!(
        map_vphone_press_action("media_next").expect("media_next"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B5
        }
    );
    assert_eq!(
        map_vphone_press_action("media_prev").expect("media_prev"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B6
        }
    );
    assert_eq!(
        map_vphone_press_action("rewind").expect("rewind"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B4
        }
    );
    assert_eq!(
        map_vphone_press_action("fast_forward").expect("fast_forward"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00B3
        }
    );
    assert_eq!(
        map_vphone_press_action("channel_up").expect("channel_up"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x009C
        }
    );
    assert_eq!(
        map_vphone_press_action("channel_down").expect("channel_down"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x009D
        }
    );
    assert_eq!(
        map_vphone_press_action("mute").expect("mute"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x00E2
        }
    );
    assert_eq!(
        map_vphone_press_action("captions").expect("captions"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0061
        }
    );
    assert_eq!(
        map_vphone_press_action("guide").expect("guide"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x008D
        }
    );
    assert_eq!(
        map_vphone_press_action("info").expect("info"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0209
        }
    );
    assert_eq!(
        map_vphone_press_action("stem_primary").expect("stem_primary"),
        VphonePressAction::Button("home")
    );
    assert_eq!(
        map_vphone_press_action("crown").expect("crown"),
        VphonePressAction::Button("home")
    );
    assert_eq!(
        map_vphone_press_action("stem_1").expect("stem_1"),
        VphonePressAction::Button("side")
    );
    assert_eq!(
        map_vphone_press_action("stem_2").expect("stem_2"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0095
        }
    );
    assert_eq!(
        map_vphone_press_action("stem_3").expect("stem_3"),
        VphonePressAction::Hid {
            page: 0x0C,
            usage: 0x0096
        }
    );
    assert_eq!(
        map_vphone_press_action("sleep").expect("sleep"),
        VphonePressAction::Hid {
            page: 0x01,
            usage: 0x0082
        }
    );
    assert_eq!(
        map_vphone_press_action("wakeup").expect("wakeup"),
        VphonePressAction::Hid {
            page: 0x01,
            usage: 0x0083
        }
    );

    assert_eq!(
        build_cloud_press_action("dpad_center").expect("cloud dpad_center"),
        json!({ "type": "key", "keyCode": 23 })
    );
    assert_eq!(
        build_cloud_press_action("play_pause").expect("cloud play_pause"),
        json!({ "type": "key", "keyCode": 85 })
    );
    assert_eq!(
        build_cloud_press_action("stem_primary").expect("cloud stem_primary"),
        json!({ "type": "key", "keyCode": 264 })
    );

    let tools = mcp_tool_definitions();
    let press_tool = tools
        .iter()
        .find(|t| t["name"] == "phone_press")
        .expect("phone_press tool");
    let desc = press_tool["description"].as_str().unwrap_or("");
    assert!(desc.contains("dpad_center"));
    assert!(desc.contains("play_pause"));
    assert!(desc.contains("stem_primary"));

    let base_global = GlobalOptions::default();
    let (_, cmd_select) =
        parse_mcp_tool_call("phone_press", &json!({ "key": "select" }), &base_global)
            .expect("mcp select");
    assert_eq!(
        cmd_select,
        Command::Press {
            key: "dpad_center".to_string()
        }
    );
    let (_, cmd_crown) =
        parse_mcp_tool_call("phone_press", &json!({ "key": "crown" }), &base_global)
            .expect("mcp crown");
    assert_eq!(
        cmd_crown,
        Command::Press {
            key: "stem_primary".to_string()
        }
    );
    let (_, cmd_menu) = parse_mcp_tool_call("phone_press", &json!({ "key": "menu" }), &base_global)
        .expect("mcp menu");
    assert_eq!(
        cmd_menu,
        Command::Press {
            key: "menu".to_string()
        }
    );
    assert!(parse_mcp_tool_call(
        "phone_press",
        &json!({ "key": "nonexistent_key" }),
        &base_global
    )
    .is_err());
}

#[test]
fn focused_flag_preserves_from_android_uiautomator_and_vphone_and_renders_in_snapshot_and_read() {
    use crate::output::{format_snapshot_compact, format_snapshot_markdown, snapshot_to_json};
    use crate::vphone::parse_vphone_ui_tree;
    use lusor_drivers::uiautomator::{parse_uiautomator_hierarchy, ScreenSize};

    let tv_xml = r#"<hierarchy rotation="0">
  <node class="android.widget.FrameLayout" package="com.google.android.tvlauncher" bounds="[0,0][1920,1080]" enabled="true">
    <node class="android.widget.FrameLayout" package="com.google.android.tvlauncher" text="Netflix" clickable="true" focusable="true" focused="true" enabled="true" bounds="[100,200][420,380]" />
    <node class="android.widget.FrameLayout" package="com.google.android.tvlauncher" text="YouTube" clickable="true" focusable="true" focused="false" enabled="true" bounds="[460,200][780,380]" />
  </node>
</hierarchy>"#;
    let parsed = parse_uiautomator_hierarchy(tv_xml, Some(ScreenSize::new(1920, 1080)));
    let mut elements: Vec<InteractElement> = parsed
        .nodes
        .iter()
        .map(InteractElement::from_structured_node)
        .collect();
    for (idx, el) in elements.iter_mut().enumerate() {
        el.r#ref = Some(format!("e{idx}"));
    }
    assert_eq!(elements[1].focused, Some(true));
    assert_eq!(elements[2].focused, None);

    let screen = SnapshotScreen {
        seq: 1,
        size: Some(ScreenSize::new(1920, 1080)),
        app: Some("com.google.android.tvlauncher".to_string()),
        elements,
        formatted: None,
    };

    let compact_i = format_snapshot_compact(&screen, true);
    assert!(
        compact_i.contains("[e1] view \"Netflix\" [focused]"),
        "expected focused card in interactive compact snapshot: {compact_i}"
    );
    assert!(
        !compact_i.contains("\"YouTube\" [focused]"),
        "unfocused element must not have [focused]: {compact_i}"
    );

    let md = format_snapshot_markdown(&screen, true);
    assert!(
        md.contains("Netflix `[focused]`"),
        "expected `[focused]` badge in Markdown read: {md}"
    );

    let json_val = snapshot_to_json(&screen, false);
    assert_eq!(json_val["elements"][1]["focused"], json!(true));
    assert!(json_val["elements"][2].get("focused").is_none());

    let vphone_tree = json!({
        "elements": [
            {
                "role": "button",
                "label": "Play Movie",
                "focused": true,
                "frame": { "x": 100, "y": 200, "width": 300, "height": 80 }
            },
            {
                "role": "other",
                "label": "Settings Tile",
                "traits": 0x20_0000_u64,
                "frame": { "x": 420, "y": 200, "width": 300, "height": 80 }
            },
            {
                "role": "button",
                "label": "Other Tile",
                "frame": { "x": 740, "y": 200, "width": 300, "height": 80 }
            }
        ]
    });
    let vp_els = parse_vphone_ui_tree(&vphone_tree);
    assert_eq!(vp_els.len(), 3);
    assert_eq!(vp_els[0].focused, Some(true));
    assert_eq!(vp_els[1].focused, Some(true));
    assert_eq!(vp_els[2].focused, None);
}

struct ScopedEnvGuard {
    entries: Vec<(&'static str, Option<String>)>,
}

impl ScopedEnvGuard {
    fn set(vars: &[(&'static str, String)]) -> Self {
        let mut entries = Vec::with_capacity(vars.len());
        for (key, val) in vars {
            entries.push((*key, std::env::var(key).ok()));
            std::env::set_var(key, val);
        }
        Self { entries }
    }
}

impl Drop for ScopedEnvGuard {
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
#[allow(clippy::too_many_lines)]
fn vphone_explicit_endpoint_device_matching_alias_and_mismatch_refusal() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::backend::verify_explicit_vphone_device_match;
    use crate::device_aliases::{DeviceRegistry, DEVICES_FILE_ENV};
    use crate::vphone::{VphoneDeviceInfo, VphoneEndpoint};

    // 1. Unit checks for verify_explicit_vphone_device_match (ID, UDID, vm_name, name, endpoint, aliases).
    let probed = VphoneDeviceInfo {
        id: "00008110-HTTP00000001".to_string(),
        vm_name: Some("lab-ios27".to_string()),
        udid: Some("00008110-HTTP00000001".to_string()),
        name: Some("HTTP Virtual iPad".to_string()),
        model: Some("iPad16,3".to_string()),
        device_type: Some("iPad".to_string()),
        ios_version: Some("27.1".to_string()),
        endpoint: VphoneEndpoint::Http {
            base_url: "http://127.0.0.1:18080".to_string(),
            token: None,
        },
    };
    let mut registry = DeviceRegistry::default();
    registry
        .set_alias("00008110-HTTP00000001", "my-vphone")
        .expect("set matching alias");
    registry
        .set_alias("emulator-5554", "other-phone")
        .expect("set mismatched alias");
    registry
        .set_alias("emulator-9999", "HTTP Virtual iPad")
        .expect("set shadowing alias");

    for ok_selector in [
        "00008110-HTTP00000001",
        "00008110HTTP00000001",
        "lab-ios27",
        "vphone:lab-ios27",
        "http://127.0.0.1:18080",
        "http://127.0.0.1:18080/",
        "http://127.0.0.1:18080/v1/rpc",
        "vphone:http://127.0.0.1:18080",
        "my-vphone",
    ] {
        assert!(
            verify_explicit_vphone_device_match(&probed, ok_selector, &registry).is_ok(),
            "selector `{ok_selector}` should match probed endpoint"
        );
    }

    // Stored alias shadowing the display name for a different device must fail closed.
    let shadowed = verify_explicit_vphone_device_match(&probed, "HTTP Virtual iPad", &registry)
        .expect_err("alias pointing to another device must mismatch");
    assert_eq!(shadowed.code, "device_mismatch");
    assert_eq!(shadowed.exit_code, EXIT_BAD_REQUEST);

    // Without that shadowing alias, display name matches case-insensitively.
    let empty_registry = DeviceRegistry::default();
    assert!(
        verify_explicit_vphone_device_match(&probed, "http virtual ipad", &empty_registry).is_ok()
    );

    for bad_selector in [
        "other-phone",
        "emulator-5554",
        "00008110-WRONG0000001",
        "other-vm",
    ] {
        let err = verify_explicit_vphone_device_match(&probed, bad_selector, &registry)
            .expect_err("mismatched selector must fail");
        assert_eq!(err.code, "device_mismatch");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    }

    // 2. End-to-end CLI and MCP dispatch against a live loopback HTTP fixture.
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().expect("tempdir");
    let devices_file = tmp.path().join("devices.json");
    let mut disk_reg = DeviceRegistry::default();
    disk_reg
        .set_alias("00008110-HTTP00000001", "lab-alias")
        .expect("set lab-alias");
    disk_reg
        .set_alias("emulator-5554", "wrong-alias")
        .expect("set wrong-alias");
    std::fs::write(
        &devices_file,
        serde_json::to_string_pretty(&disk_reg).expect("encode reg"),
    )
    .expect("write devices.json");
    let _env = ScopedEnvGuard::set(&[
        ("HOME", tmp.path().display().to_string()),
        (DEVICES_FILE_ENV, devices_file.display().to_string()),
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vphone http");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_methods);

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let (_, _, body_bytes) = read_loopback_http_request(&mut stream);
                    let req_json: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    let method = req_json
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    seen_bg.lock().expect("lock methods").push(method.clone());

                    let resp_body = match method.as_str() {
                        "device.info" => json!({
                            "ok": true,
                            "result": {
                                "name": "HTTP Virtual iPad",
                                "udid": "00008110-HTTP00000001",
                                "model": "iPad16,3",
                                "os_version": "27.1"
                            }
                        }),
                        "device.screen" => json!({
                            "ok": true,
                            "result": { "width": 820, "height": 1180 }
                        }),
                        "apps.foreground" => json!({
                            "ok": true,
                            "result": { "bundle_id": "com.apple.mobilesafari" }
                        }),
                        "ui.tree" => json!({
                            "ok": true,
                            "result": {
                                "elements": [{
                                    "role": "button",
                                    "frame": { "x": 10, "y": 20, "width": 100, "height": 40 },
                                    "label": "Go",
                                    "enabled": true,
                                    "visible": true,
                                    "clickable": true
                                }]
                            }
                        }),
                        "input.tap" => json!({ "ok": true, "result": {} }),
                        _ => json!({ "ok": false, "error": "unexpected method" }),
                    };
                    let encoded = serde_json::to_string(&resp_body).expect("encode");
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{encoded}",
                        encoded.len()
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let base_url = format!("http://127.0.0.1:{port}");
    let sessions_dir = tmp.path().join(".phone-cli").join("sessions");

    // Mismatched CLI -d must fail with device_mismatch, zero action RPCs, and zero session files.
    let mismatch_cli = parse_args(&s(&[
        "--vphone-url",
        &base_url,
        "-d",
        "wrong-alias",
        "tap",
        "10",
        "20",
    ]))
    .expect("parse mismatch cli");
    let err = dispatch_command(&mismatch_cli.global, &mismatch_cli.command)
        .expect_err("mismatched -d must fail");
    assert_eq!(err.code, "device_mismatch");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    assert!(
        !sessions_dir.exists(),
        "mismatch must not open or create any session file"
    );

    // Mismatched MCP device + vphoneUrl must also fail with device_mismatch and zero action RPCs.
    let (mcp_global, mcp_cmd) = parse_mcp_tool_call(
        "phone_tap",
        &json!({
            "vphoneUrl": base_url,
            "device": "unrelated-device",
            "x": 10,
            "y": 20
        }),
        &GlobalOptions::default(),
    )
    .expect("parse mcp tap");
    let mcp_err =
        dispatch_command(&mcp_global, &mcp_cmd).expect_err("mismatched MCP device must fail");
    assert_eq!(mcp_err.code, "device_mismatch");
    assert_eq!(mcp_err.exit_code, EXIT_BAD_REQUEST);

    {
        let methods = seen_methods.lock().expect("lock methods");
        assert!(
            !methods.iter().any(|m| m == "input.tap" || m == "ui.tree"),
            "no action or UI read RPCs may be sent on mismatch: {methods:?}"
        );
    }

    // Matching alias succeeds and binds the persisted session device_id to probed.id (the UDID),
    // not the caller label.
    let match_cli = parse_args(&s(&[
        "--vphone-url",
        &base_url,
        "-d",
        "lab-alias",
        "snapshot",
        "--json",
    ]))
    .expect("parse matching cli");
    let out = dispatch_command(&match_cli.global, &match_cli.command)
        .expect("matching alias must succeed");
    assert_eq!(out.json["seq"], 1);

    let expected_key = default_session_key(false, Platform::Ios, "00008110-HTTP00000001");
    let saved = load_session_optional(&sessions_dir, &expected_key)
        .expect("load session")
        .expect("session keyed by probed.id must exist");
    assert_eq!(saved.device, "00008110-HTTP00000001");
    let alias_key = default_session_key(false, Platform::Ios, "lab-alias");
    assert!(
        load_session_optional(&sessions_dir, &alias_key)
            .expect("load alias key")
            .is_none(),
        "session must not be keyed by raw caller label"
    );

    stop.store(true, Ordering::Release);
    handle.join().expect("join http mock");
}

#[test]
#[allow(clippy::too_many_lines)]
fn vphone_explicit_endpoint_alias_rejects_spoofed_display_name() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::backend::verify_explicit_vphone_device_match;
    use crate::device_aliases::{DeviceRegistry, DEVICES_FILE_ENV};
    use crate::vphone::{VphoneDeviceInfo, VphoneEndpoint};

    let device_a_id = "00008110-DEVICEA00001";
    let guest_b_id = "00008110-GUESTB000002";

    let guest_b = VphoneDeviceInfo {
        id: guest_b_id.to_string(),
        vm_name: Some("guest-b-vm".to_string()),
        udid: Some(guest_b_id.to_string()),
        name: Some(device_a_id.to_string()),
        model: Some("iPhone17,1".to_string()),
        device_type: Some("iPhone".to_string()),
        ios_version: Some("27.1".to_string()),
        endpoint: VphoneEndpoint::Http {
            base_url: "http://127.0.0.1:18081".to_string(),
            token: None,
        },
    };
    let mut registry = DeviceRegistry::default();
    registry
        .set_alias(device_a_id, "device-a")
        .expect("set device-a alias");
    registry
        .set_alias(guest_b_id, "guest-b")
        .expect("set guest-b alias");

    let err = verify_explicit_vphone_device_match(&guest_b, "device-a", &registry)
        .expect_err("alias for device A must not match guest B via spoofed display name");
    assert_eq!(err.code, "device_mismatch");
    assert_eq!(err.exit_code, EXIT_BAD_REQUEST);

    assert!(
        verify_explicit_vphone_device_match(&guest_b, "guest-b", &registry).is_ok(),
        "alias pointing to guest B direct identity must match"
    );

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().expect("tempdir");
    let devices_file = tmp.path().join("devices.json");
    std::fs::write(
        &devices_file,
        serde_json::to_string_pretty(&registry).expect("encode registry"),
    )
    .expect("write devices.json");
    let _env = ScopedEnvGuard::set(&[
        ("HOME", tmp.path().display().to_string()),
        (DEVICES_FILE_ENV, devices_file.display().to_string()),
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vphone http");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_methods);

    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let (_, _, body_bytes) = read_loopback_http_request(&mut stream);
                    let req_json: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    let method = req_json
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    seen_bg.lock().expect("lock methods").push(method.clone());

                    let resp_body = match method.as_str() {
                        "device.info" => json!({
                            "ok": true,
                            "result": {
                                "name": device_a_id,
                                "udid": guest_b_id,
                                "model": "iPhone17,1",
                                "os_version": "27.1"
                            }
                        }),
                        "device.screen" => json!({
                            "ok": true,
                            "result": { "width": 393, "height": 852 }
                        }),
                        "input.tap" => json!({ "ok": true, "result": {} }),
                        _ => json!({ "ok": false, "error": "unexpected method" }),
                    };
                    let encoded = serde_json::to_string(&resp_body).expect("encode");
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{encoded}",
                        encoded.len()
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let base_url = format!("http://127.0.0.1:{port}");
    let mismatch_cli = parse_args(&s(&[
        "--vphone-url",
        &base_url,
        "-d",
        "device-a",
        "tap",
        "10",
        "10",
    ]))
    .expect("parse spoofed-name mismatch cli");
    let dispatch_err = dispatch_command(&mismatch_cli.global, &mismatch_cli.command)
        .expect_err("stored alias for device A must fail against guest B with spoofed name");
    assert_eq!(dispatch_err.code, "device_mismatch");
    assert_eq!(dispatch_err.exit_code, EXIT_BAD_REQUEST);
    {
        let methods = seen_methods.lock().expect("lock methods");
        assert!(
            !methods.iter().any(|m| m == "input.tap"),
            "no action RPCs may be sent on spoofed-name alias mismatch: {methods:?}"
        );
    }

    let ok_cli = parse_args(&s(&[
        "--vphone-url",
        &base_url,
        "-d",
        "guest-b",
        "tap",
        "10",
        "10",
    ]))
    .expect("parse matching alias cli");
    dispatch_command(&ok_cli.global, &ok_cli.command)
        .expect("matching direct alias must dispatch tap");
    {
        let methods = seen_methods.lock().expect("lock methods");
        assert!(
            methods.iter().any(|m| m == "input.tap"),
            "matching alias should send input.tap: {methods:?}"
        );
    }

    stop.store(true, Ordering::Release);
    handle.join().expect("join http mock");
}

#[test]
fn vphone_http_rpc_rejects_redirects_without_following() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::vphone::{probe_vphone_endpoint, VphoneBackend, VphoneEndpoint};

    let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect target");
    let target_port = target_listener.local_addr().expect("target addr").port();
    target_listener.set_nonblocking(true).expect("nonblocking");
    let target_hit = Arc::new(AtomicBool::new(false));
    let target_hit_bg = Arc::clone(&target_hit);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_target = Arc::clone(&stop);

    let target_thread = thread::spawn(move || {
        while !stop_target.load(Ordering::Acquire) {
            match target_listener.accept() {
                Ok((mut stream, _)) => {
                    target_hit_bg.store(true, Ordering::Release);
                    let body = r#"{"ok":true,"result":{}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
    let redirect_port = redirect_listener
        .local_addr()
        .expect("redirect addr")
        .port();
    redirect_listener
        .set_nonblocking(true)
        .expect("nonblocking");
    let stop_redirect = Arc::clone(&stop);
    let redirect_thread = thread::spawn(move || {
        while !stop_redirect.load(Ordering::Acquire) {
            match redirect_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = read_loopback_http_request(&mut stream);
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/v1/rpc\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let endpoint = VphoneEndpoint::Http {
        base_url: format!("http://127.0.0.1:{redirect_port}"),
        token: Some("loopback-token".to_string()),
    };

    let backend = VphoneBackend::new("vphone:redirect-test", endpoint.clone());
    let rpc_err = backend
        .rpc("device.info", &json!({}))
        .expect_err("302 redirect must be rejected");
    assert!(
        rpc_err.contains("302") && rpc_err.to_ascii_lowercase().contains("redirect"),
        "expected clear redirect error, got: {rpc_err}"
    );

    let probe_err = probe_vphone_endpoint(&endpoint, None)
        .expect_err("probe against redirecting HTTP endpoint must fail");
    assert!(
        probe_err.contains("302") && probe_err.to_ascii_lowercase().contains("redirect"),
        "expected clear redirect error from probe, got: {probe_err}"
    );

    assert!(
        !target_hit.load(Ordering::Acquire),
        "HTTP redirect target must never be contacted"
    );

    stop.store(true, Ordering::Release);
    redirect_thread.join().expect("join redirect server");
    target_thread.join().expect("join target server");
}

#[cfg(unix)]
#[test]
fn vphone_unix_socket_ping_only_without_guest_rpc_is_not_ready() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::vphone::{discover_vphone_devices_in_dirs, probe_vphone_endpoint, VphoneEndpoint};

    fn start_custom_unix_vphone(
        sock_path: &std::path::Path,
        screen_ok: bool,
    ) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        let listener = UnixListener::bind(sock_path).expect("bind unix sock");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Ok(cloned) = stream.try_clone() else {
                            continue;
                        };
                        let mut reader = BufReader::new(cloned);
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        let resp = match req.get("t").and_then(Value::as_str) {
                            Some("ping") => json!({ "ok": true, "pong": true }),
                            Some("rpc") => {
                                let method =
                                    req.get("method").and_then(Value::as_str).unwrap_or("");
                                if screen_ok && method == "device.screen" {
                                    json!({ "ok": true, "result": { "width": 393, "height": 852 } })
                                } else {
                                    json!({ "ok": false, "error": "guest agent unavailable" })
                                }
                            }
                            _ => json!({ "ok": false, "error": "bad request" }),
                        };
                        let encoded = serde_json::to_string(&resp).expect("encode");
                        let _ = stream.write_all(encoded.as_bytes());
                        let _ = stream.write_all(b"\n");
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (stop, handle)
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let machines_dir = tmp.path().join("machines");

    // Host answers ping, but all guest RPCs (device.info, udid.get, device.screen) fail.
    let ping_only_sock = machines_dir.join("booting-vm").join("vphone.sock");
    let (stop_ping_only, h1) = start_custom_unix_vphone(&ping_only_sock, false);

    // Host answers ping and device.screen succeeds even when device.info & udid.get fail.
    let screen_ok_sock = machines_dir.join("screen-only-vm").join("vphone.sock");
    let (stop_screen_ok, h2) = start_custom_unix_vphone(&screen_ok_sock, true);

    let err = probe_vphone_endpoint(
        &VphoneEndpoint::UnixSocket(ping_only_sock),
        Some("booting-vm".to_string()),
    )
    .expect_err("ping-only unix socket must not report ready");
    assert!(
        err.contains("not ready") || err.contains("guest agent unavailable"),
        "expected guest readiness error, got: {err}"
    );

    let ok_info = probe_vphone_endpoint(
        &VphoneEndpoint::UnixSocket(screen_ok_sock),
        Some("screen-only-vm".to_string()),
    )
    .expect("unix socket with working device.screen should report ready");
    assert_eq!(ok_info.id, "vphone:screen-only-vm");

    let discovered = discover_vphone_devices_in_dirs(std::slice::from_ref(&machines_dir));
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, "vphone:screen-only-vm");

    stop_ping_only.store(true, Ordering::Release);
    stop_screen_ok.store(true, Ordering::Release);
    h1.join().expect("join ping-only server");
    h2.join().expect("join screen-only server");
}

#[cfg(unix)]
#[test]
fn vphone_duplicate_vm_name_across_roots_disambiguates_and_rejects_bare_ambiguity() {
    use crate::backend::{merge_vphone_devices, resolve_vphone_query, UnifiedDevice};
    use crate::vphone::discover_vphone_devices_in_dirs;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root_a = tmp.path().join("root-a");
    let root_b = tmp.path().join("root-b");

    let sock_a = root_a.join("ios27").join("vphone.sock");
    let sock_b = root_b.join("ios27").join("vphone.sock");
    let sock_solo = root_a.join("ipad-solo").join("vphone.sock");

    let _srv_a = MockVphoneUnixServer::start(
        sock_a.clone(),
        Some("00008110-AAAA000000000001"),
        false,
        false,
        false,
    );
    let _srv_b = MockVphoneUnixServer::start(
        sock_b.clone(),
        Some("00008110-BBBB000000000002"),
        false,
        false,
        false,
    );
    let _srv_solo = MockVphoneUnixServer::start(
        sock_solo,
        Some("00008110-CCCC000000000003"),
        false,
        false,
        false,
    );

    let discovered = discover_vphone_devices_in_dirs(&[root_a.clone(), root_b.clone()]);
    assert_eq!(discovered.len(), 3, "all three VMs must be discovered");

    let solo = discovered
        .iter()
        .find(|d| d.vm_name.as_deref() == Some("ipad-solo"))
        .expect("solo VM");
    assert_eq!(
        solo.id, "vphone:ipad-solo",
        "unique vm_name keeps clean vphone:<name> ID"
    );

    let dup_a = discovered
        .iter()
        .find(|d| d.udid.as_deref() == Some("00008110-AAAA000000000001"))
        .expect("dup A");
    let dup_b = discovered
        .iter()
        .find(|d| d.udid.as_deref() == Some("00008110-BBBB000000000002"))
        .expect("dup B");
    assert!(dup_a.id.starts_with("vphone:ios27-"));
    assert!(dup_b.id.starts_with("vphone:ios27-"));
    assert_ne!(dup_a.id, dup_b.id);

    // Deterministic regardless of root discovery order.
    let reversed = discover_vphone_devices_in_dirs(&[root_b, root_a]);
    let rev_a = reversed
        .iter()
        .find(|d| d.udid.as_deref() == Some("00008110-AAAA000000000001"))
        .expect("rev A");
    let rev_b = reversed
        .iter()
        .find(|d| d.udid.as_deref() == Some("00008110-BBBB000000000002"))
        .expect("rev B");
    assert_eq!(rev_a.id, dup_a.id);
    assert_eq!(rev_b.id, dup_b.id);

    // merge_vphone_devices keeps both colliding VMs instead of dropping the second.
    let mut unified: Vec<UnifiedDevice> = Vec::new();
    merge_vphone_devices(&mut unified, discovered.clone());
    assert_eq!(unified.len(), 3);
    assert!(unified.iter().any(|d| d.id == dup_a.id));
    assert!(unified.iter().any(|d| d.id == dup_b.id));
    assert!(unified.iter().any(|d| d.id == "vphone:ipad-solo"));

    // Bare name and vphone:<name> must return ambiguous_device instead of silently picking the first.
    for ambiguous in ["ios27", "vphone:ios27"] {
        let err = resolve_vphone_query(&discovered, ambiguous)
            .expect_err("colliding bare name must fail with ambiguous_device");
        assert_eq!(err.code, "ambiguous_device");
        assert_eq!(err.exit_code, EXIT_BAD_REQUEST);
    }

    // Disambiguated IDs, unique UDIDs, and unique bare names resolve cleanly.
    assert_eq!(
        resolve_vphone_query(&discovered, &dup_a.id)
            .expect("exact dup A")
            .expect("some")
            .id,
        dup_a.id
    );
    assert_eq!(
        resolve_vphone_query(&discovered, &dup_b.id)
            .expect("exact dup B")
            .expect("some")
            .id,
        dup_b.id
    );
    assert_eq!(
        resolve_vphone_query(&discovered, "ipad-solo")
            .expect("unique bare name")
            .expect("some")
            .id,
        "vphone:ipad-solo"
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vphone_type_text_clear_propagates_cmd_a_and_delete_errors_before_typing() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use crate::vphone::{VphoneBackend, VphoneEndpoint};

    fn start_key_failing_server(
        sock_path: &std::path::Path,
        fail_key_name: &'static str,
    ) -> (
        Arc<Mutex<Vec<Value>>>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        let listener = UnixListener::bind(sock_path).expect("bind key-fail sock");
        listener.set_nonblocking(true).expect("nonblocking");
        let log = Arc::new(Mutex::new(Vec::<Value>::new()));
        let log_bg = Arc::clone(&log);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Ok(cloned) = stream.try_clone() else {
                            continue;
                        };
                        let mut reader = BufReader::new(cloned);
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        log_bg.lock().expect("lock log").push(req.clone());

                        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                        let key_name = req
                            .get("params")
                            .and_then(|p| p.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let resp = if method == "input.key" && key_name == fail_key_name {
                            json!({ "ok": false, "error": format!("injected {fail_key_name} failure") })
                        } else {
                            json!({ "ok": true, "result": {} })
                        };
                        let encoded = serde_json::to_string(&resp).expect("encode");
                        let _ = stream.write_all(encoded.as_bytes());
                        let _ = stream.write_all(b"\n");
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (log, stop, handle)
    }

    let tmp = tempfile::tempdir().expect("tempdir");

    // Case 1: Cmd+A fails -> propagate error, never send delete or input.type.
    let sock_a = tmp.path().join("fail-cmd-a.sock");
    let (log_a, stop_a, h_a) = start_key_failing_server(&sock_a, "a");
    let mut backend_a = VphoneBackend::new("vphone:clear-a", VphoneEndpoint::UnixSocket(sock_a));
    let err_a = backend_a
        .type_text("replacement", true)
        .expect_err("Cmd+A failure must propagate");
    assert!(
        err_a.contains("injected a failure"),
        "unexpected error: {err_a}"
    );
    {
        let calls = log_a.lock().expect("lock a");
        assert_eq!(
            calls.len(),
            1,
            "must abort immediately after Cmd+A failure: {calls:?}"
        );
        assert_eq!(calls[0]["method"], "input.key");
        assert_eq!(calls[0]["params"]["name"], "a");
    }
    stop_a.store(true, Ordering::Release);
    h_a.join().expect("join server a");

    // Case 2: Cmd+A succeeds, Delete fails -> propagate error, never send input.type.
    let sock_del = tmp.path().join("fail-delete.sock");
    let (log_del, stop_del, h_del) = start_key_failing_server(&sock_del, "delete");
    let mut backend_del =
        VphoneBackend::new("vphone:clear-del", VphoneEndpoint::UnixSocket(sock_del));
    let err_del = backend_del
        .type_text("replacement", true)
        .expect_err("Delete failure must propagate");
    assert!(
        err_del.contains("injected delete failure"),
        "unexpected error: {err_del}"
    );
    {
        let calls = log_del.lock().expect("lock del");
        assert_eq!(
            calls.len(),
            2,
            "must send Cmd+A and Delete, then abort before input.type: {calls:?}"
        );
        assert_eq!(calls[0]["method"], "input.key");
        assert_eq!(calls[0]["params"]["name"], "a");
        assert_eq!(calls[1]["method"], "input.key");
        assert_eq!(calls[1]["params"]["name"], "delete");
    }
    stop_del.store(true, Ordering::Release);
    h_del.join().expect("join server del");
}

struct EnvRestoreGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvRestoreGuard {
    fn set(key: &'static str, value: &std::ffi::OsStr) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        if let Some(val) = &self.prev {
            std::env::set_var(self.key, val);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

#[test]
fn live_html_hides_readonly_badge_and_renders_overlay_and_stop_controls() {
    use crate::live::{LiveServer, LiveServerConfig};

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(log),
        LiveServerConfig::default(),
    )
    .expect("bind live server");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    let (status, _, html_bytes) = send_raw_http(
        port,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(status, 200);
    let html = String::from_utf8(html_bytes).expect("utf8 html");
    assert!(
        html.contains("[hidden] { display: none !important; }"),
        "embedded CSS must force [hidden] elements to display: none !important"
    );
    assert!(
        html.contains(r#"<span id="readonly-badge" class="pill readonly" hidden>READ-ONLY</span>"#)
    );
    assert!(html.contains(r#"<div id="readonly-note" class="readonly-note" hidden>"#));
    assert!(html.contains(r#"id="action-overlay-layer""#));
    assert!(html.contains(r#"<svg id="gesture-svg"></svg>"#));
    assert!(html.contains(r#"id="action-banner""#));
    assert!(html.contains(r#"<button id="stop-btn" class="danger" type="button">Stop</button>"#));
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    assert!(!html.contains('\u{2014}'));
    assert!(
        !html.contains("lastEventId = data.event.id"),
        "sendAction must not advance lastEventId ahead of interleaved /events"
    );
    assert!(
        html.contains("seenEventIds.has(ev.id)"),
        "renderActionEvent must deduplicate browser events via seenEventIds"
    );

    shutdown.stop();
    handle.join().expect("join live server");
}

#[test]
fn live_events_store_symlink_safety_permissions_and_bounding() {
    use crate::live::{
        append_live_event_to_dir, live_event_file_path, read_live_events_from_dir, LiveActionEvent,
        MAX_LIVE_EVENT_FILE_BYTES, MAX_LIVE_EVENT_LINES,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let events_dir = tmp.path().join("live-events");

    // Physical iOS UDID normalization matches dashed and undashed lowercase forms to one file.
    let dashed = "00008110-001A2B3C4D5E001E";
    let undashed = "00008110001a2b3c4d5e001e";
    assert_eq!(
        live_event_file_path(&events_dir, Platform::Ios, dashed),
        live_event_file_path(&events_dir, Platform::Ios, undashed)
    );

    let tap_ev = LiveActionEvent::tap(
        "cli",
        "tap e1",
        Point { x: 120, y: 240 },
        Some(ScreenSize {
            width: 390,
            height: 844,
        }),
    );
    append_live_event_to_dir(&events_dir, Platform::Ios, dashed, &tap_ev).expect("append tap");

    let read_back = read_live_events_from_dir(&events_dir, Platform::Ios, undashed);
    assert_eq!(read_back.len(), 1);
    assert_eq!(read_back[0].action, "tap");
    assert_eq!(read_back[0].x, Some(120));
    assert_eq!(read_back[0].y, Some(240));

    let log_path = live_event_file_path(&events_dir, Platform::Ios, dashed);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(&events_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&log_path)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        // Symlinked target file must be refused on write and ignored on read.
        let victim = tmp.path().join("victim.txt");
        std::fs::write(&victim, "untouched").expect("write victim");
        let sym_path = live_event_file_path(&events_dir, Platform::Android, "sym-dev");
        std::os::unix::fs::symlink(&victim, &sym_path).expect("symlink");
        let err = append_live_event_to_dir(&events_dir, Platform::Android, "sym-dev", &tap_ev)
            .expect_err("symlink target must fail");
        assert_eq!(err.code, "unsafe_path");
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim"),
            "untouched"
        );
        assert!(read_live_events_from_dir(&events_dir, Platform::Android, "sym-dev").is_empty());
    }

    // Compaction keeps the log bounded by MAX_LIVE_EVENT_LINES and MAX_LIVE_EVENT_FILE_BYTES.
    for i in 0..240i32 {
        let ev = LiveActionEvent::gesture(
            "cli",
            "swipe",
            format!("swipe step {i} with padding text to trigger compaction"),
            Point { x: 100, y: 1800 },
            Point { x: 100, y: 400 },
            Some(ScreenSize {
                width: 1080,
                height: 2400,
            }),
        );
        append_live_event_to_dir(&events_dir, Platform::Android, "bounded-dev", &ev)
            .expect("append bounded");
    }
    let bounded_path = live_event_file_path(&events_dir, Platform::Android, "bounded-dev");
    let bounded_len = std::fs::metadata(&bounded_path)
        .expect("bounded meta")
        .len();
    assert!(
        bounded_len <= MAX_LIVE_EVENT_FILE_BYTES,
        "event log size {bounded_len} exceeded {MAX_LIVE_EVENT_FILE_BYTES}"
    );
    let bounded_events = read_live_events_from_dir(&events_dir, Platform::Android, "bounded-dev");
    assert!(!bounded_events.is_empty());
    assert!(bounded_events.len() <= MAX_LIVE_EVENT_LINES);
    assert!(bounded_events
        .last()
        .expect("last event")
        .label
        .contains("239"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn live_server_events_endpoint_external_cli_and_stop_shutdown() {
    use crate::live::{
        append_live_event_to_dir, LiveActionEvent, LiveServer, LiveServerConfig,
        LIVE_EVENTS_DIR_ENV,
    };

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().expect("tempdir");
    let events_dir = tmp.path().join("events");
    let _restore = EnvRestoreGuard::set(LIVE_EVENTS_DIR_ENV, events_dir.as_os_str());

    let log = Arc::new(Mutex::new(Vec::new()));
    let server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::clone(&log)),
        LiveServerConfig {
            port: None,
            interval_ms: 250,
            read_only: false,
        },
    )
    .expect("bind live server");
    let port = server.info().port;
    let token = server.info().token.clone();
    let handle = thread::spawn(move || server.serve());

    // Record external CLI tap + swipe events for the same device.
    let cli_tap = LiveActionEvent::tap(
        "cli",
        "tap e1",
        Point { x: 540, y: 260 },
        Some(ScreenSize {
            width: 1080,
            height: 2400,
        }),
    );
    let cli_swipe = LiveActionEvent::gesture(
        "cli",
        "swipe",
        "swipe up",
        Point { x: 540, y: 1800 },
        Point { x: 540, y: 600 },
        Some(ScreenSize {
            width: 1080,
            height: 2400,
        }),
    );
    append_live_event_to_dir(&events_dir, Platform::Android, "emulator-5554", &cli_tap)
        .expect("cli tap");
    append_live_event_to_dir(&events_dir, Platform::Android, "emulator-5554", &cli_swipe)
        .expect("cli swipe");

    // Also run a browser POST /action tap and confirm its event appears too.
    let body = r#"{"action":"tap","x":250,"y":600}"#;
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /action HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            body.len()
        ),
    );
    assert_eq!(st, 200);
    let act_val: Value = serde_json::from_slice(&raw).expect("action json");
    assert_eq!(act_val["ok"], true);
    assert_eq!(act_val["event"]["source"], "live");
    assert_eq!(act_val["event"]["x"], 250);
    assert_eq!(act_val["event"]["y"], 600);

    // Authenticated GET /events returns both external CLI and browser events.
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "GET /events HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let ev_resp: Value = serde_json::from_slice(&raw).expect("events json");
    assert_eq!(ev_resp["ok"], true);
    let events = ev_resp["events"].as_array().expect("events array");
    assert_eq!(events.len(), 3);
    assert!(events
        .iter()
        .any(|e| e["source"] == "cli" && e["action"] == "tap" && e["x"] == 540));
    assert!(events.iter().any(|e| e["source"] == "cli"
        && e["action"] == "swipe"
        && e["y1"] == 1800
        && e["y2"] == 600));
    assert!(events
        .iter()
        .any(|e| e["source"] == "live" && e["action"] == "tap" && e["x"] == 250));

    // ?since=<id> returns only subsequent events.
    let first_id = events[0]["id"].as_str().expect("first id");
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "GET /events?since={first_id} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let since_resp: Value = serde_json::from_slice(&raw).expect("since json");
    assert_eq!(since_resp["events"].as_array().expect("arr").len(), 2);

    // /frame.png remains clean raw PNG bytes.
    let (st, _, png_bytes) = send_raw_http(
        port,
        &format!(
            "GET /frame.png HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    // Bad Host, bad Origin, missing token, wrong token rejected on BOTH /events and /stop.
    for (method, path) in [("GET", "/events"), ("POST", "/stop")] {
        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: evil.example:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "bad Host must be rejected on {method} {path}");

        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "bad Origin must be rejected on {method} {path}");

        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "missing token must be rejected on {method} {path}");

        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: deadbeef\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 403, "wrong token must be rejected on {method} {path}");
    }

    // Wrong method on /events and /stop -> 405.
    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "POST /events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 405);
    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "GET /stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 405);

    // Authenticated POST /stop returns {"ok":true,"stopped":true} and shuts down cleanly.
    let (st, _, raw) = send_raw_http(
        port,
        &format!(
            "POST /stop HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Sec-Fetch-Site: same-origin\r\n\
             X-Phone-Live-Token: {token}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let stop_val: Value = serde_json::from_slice(&raw).expect("stop json");
    assert_eq!(stop_val, json!({ "ok": true, "stopped": true }));
    handle.join().expect("server exits cleanly on POST /stop");

    // POST /stop also works cleanly when --read-only is active.
    let ro_server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::new(Mutex::new(Vec::new()))),
        LiveServerConfig {
            port: None,
            interval_ms: 250,
            read_only: true,
        },
    )
    .expect("bind read-only server");
    let ro_port = ro_server.info().port;
    let ro_token = ro_server.info().token.clone();
    let ro_handle = thread::spawn(move || ro_server.serve());
    let (st, _, raw) = send_raw_http(
        ro_port,
        &format!(
            "POST /stop HTTP/1.1\r\nHost: 127.0.0.1:{ro_port}\r\nX-Phone-Live-Token: {ro_token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).expect("ro stop json"),
        json!({ "ok": true, "stopped": true })
    );
    ro_handle
        .join()
        .expect("read-only server exits cleanly on POST /stop");
}

#[test]
fn skill_cli_gemini_and_dir_alias_parsing() {
    let gemini = parse_args(&s(&["skill", "install", "--agent", "gemini"])).expect("gemini");
    assert_eq!(
        gemini.command,
        Command::Skill(SkillAction::Install {
            agent: Some(SkillAgent::Gemini),
            scope: SkillScope::User,
            target: None,
        })
    );

    let dir_space =
        parse_args(&s(&["skill", "install", "--dir", "/tmp/my-skills"])).expect("dir space");
    assert_eq!(
        dir_space.command,
        Command::Skill(SkillAction::Install {
            agent: None,
            scope: SkillScope::User,
            target: Some("/tmp/my-skills".to_string()),
        })
    );

    let dir_eq = parse_args(&s(&["skill", "install", "--dir=/tmp/eq-skills"])).expect("dir eq");
    assert_eq!(
        dir_eq.command,
        Command::Skill(SkillAction::Install {
            agent: None,
            scope: SkillScope::User,
            target: Some("/tmp/eq-skills".to_string()),
        })
    );

    assert!(parse_args(&s(&[
        "skill", "install", "--target", "/tmp/a", "--dir", "/tmp/b"
    ]))
    .is_err());
    assert!(parse_args(&s(&["skill", "show", "--dir", "/tmp/a"])).is_err());
}

#[test]
fn skill_install_multi_agent_auto_detect_and_dedup() {
    use crate::skill::resolve_install_targets_in_root;

    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    // 1. Empty root falls back to .agents/skills/phone/SKILL.md with auto_detected=false.
    let empty = resolve_install_targets_in_root(None, SkillScope::User, None, root);
    assert!(!empty.auto_detected);
    assert_eq!(empty.targets.len(), 1);
    assert_eq!(empty.targets[0].agent, None);
    assert_eq!(
        empty.targets[0].path,
        root.join(".agents/skills/phone/SKILL.md")
    );

    // 2. Explicit --agent gemini resolves to .gemini/skills/phone/SKILL.md.
    let gemini =
        resolve_install_targets_in_root(Some(SkillAgent::Gemini), SkillScope::User, None, root);
    assert!(!gemini.auto_detected);
    assert_eq!(gemini.targets.len(), 1);
    assert_eq!(gemini.targets[0].agent, Some("gemini"));
    assert_eq!(
        gemini.targets[0].path,
        root.join(".gemini/skills/phone/SKILL.md")
    );

    // 3. Multiple detected roots install into every detected agent directory in order.
    std::fs::create_dir_all(root.join(".claude")).expect("mkdir .claude");
    std::fs::create_dir_all(root.join(".codex")).expect("mkdir .codex");
    std::fs::create_dir_all(root.join(".gemini")).expect("mkdir .gemini");
    std::fs::create_dir_all(root.join(".pi/agent")).expect("mkdir .pi/agent");
    let detected_user = resolve_install_targets_in_root(None, SkillScope::User, None, root);
    assert!(detected_user.auto_detected);
    let user_agents: Vec<_> = detected_user
        .targets
        .iter()
        .filter_map(|t| t.agent)
        .collect();
    assert_eq!(user_agents, vec!["claude", "codex", "gemini", "pi"]);
    assert_eq!(
        detected_user.targets[3].path,
        root.join(".pi/agent/skills/phone/SKILL.md")
    );

    // Project scope checks .pi instead of .pi/agent.
    let detected_proj = resolve_install_targets_in_root(None, SkillScope::Project, None, root);
    assert!(detected_proj.auto_detected);
    assert_eq!(
        detected_proj.targets[3].path,
        root.join(".pi/skills/phone/SKILL.md")
    );

    // 4. Symlinked agent directories pointing to the same root are deduplicated.
    #[cfg(unix)]
    {
        let dedup_tmp = tempfile::tempdir().expect("dedup tmp");
        let dedup_root = dedup_tmp.path();
        std::fs::create_dir_all(dedup_root.join(".claude")).expect("mkdir claude");
        std::os::unix::fs::symlink(dedup_root.join(".claude"), dedup_root.join(".codex"))
            .expect("symlink codex -> claude");
        let deduped = resolve_install_targets_in_root(None, SkillScope::User, None, dedup_root);
        assert!(deduped.auto_detected);
        assert_eq!(deduped.targets.len(), 1);
        assert_eq!(deduped.targets[0].agent, Some("claude"));
    }
}

#[test]
fn skill_install_run_skill_auto_detect_and_empty_home_fallback() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let multi_home = tempfile::tempdir().expect("multi home");
    std::fs::create_dir_all(multi_home.path().join(".claude")).expect("mkdir .claude");
    std::fs::create_dir_all(multi_home.path().join(".codex")).expect("mkdir .codex");
    std::fs::create_dir_all(multi_home.path().join(".gemini")).expect("mkdir .gemini");
    {
        let _restore = EnvRestoreGuard::set("HOME", multi_home.path().as_os_str());
        let out = run_skill(&SkillAction::Install {
            agent: None,
            scope: SkillScope::User,
            target: None,
        })
        .expect("multi install");
        assert_eq!(out.json["autoDetected"], true);
        assert_eq!(out.json["agents"], json!(["claude", "codex", "gemini"]));
        let paths = out.json["paths"].as_array().expect("paths");
        assert_eq!(paths.len(), 3);
        assert_eq!(out.json["path"], paths[0]);
        assert_eq!(out.json["files"].as_array().expect("files").len(), 12);
        for p in paths {
            let p_str = p.as_str().expect("path str");
            assert!(out.text.contains(p_str), "compact text must list {p_str}");
            assert!(std::path::Path::new(p_str).is_file());
        }
    }

    let empty_home = tempfile::tempdir().expect("empty home");
    {
        let _restore = EnvRestoreGuard::set("HOME", empty_home.path().as_os_str());
        let out = run_skill(&SkillAction::Install {
            agent: None,
            scope: SkillScope::User,
            target: None,
        })
        .expect("fallback install");
        let expected = empty_home
            .path()
            .join(".agents/skills/phone/SKILL.md")
            .display()
            .to_string();
        assert_eq!(out.json["autoDetected"], false);
        assert_eq!(out.json["path"], expected);
        assert_eq!(out.json["paths"], json!([expected]));
        assert_eq!(out.json["agents"], json!([]));
        assert_eq!(out.json["files"].as_array().expect("files").len(), 4);
    }
}

#[test]
fn simulator_device_type_identifier_classifies_renamed_simulators() {
    use crate::backend::merge_simulator_devices;
    use crate::wda::{parse_booted_simulators, SimulatorDevice};
    use lusor_drivers::adb::{DeviceOs, FormFactor};

    let simctl_json = br#"{
      "devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-18-2": [
          { "udid": "SIM-IPAD-1", "name": "QA Tablet", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4" },
          { "udid": "SIM-IPAD-2", "name": "iPhone QA", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-11-inch-M2" }
        ],
        "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
          { "udid": "SIM-TV-1", "name": "Living Room Box", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K" }
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-11-2": [
          { "udid": "SIM-WATCH-1", "name": "Wrist Unit", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm" }
        ],
        "com.apple.CoreSimulator.SimRuntime.xrOS-2-2": [
          { "udid": "SIM-VISION-1", "name": "Spatial Lab", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro" }
        ]
      }
    }"#;

    let mut sims = parse_booted_simulators(simctl_json).expect("parse simctl");
    assert_eq!(sims.len(), 5);
    let by_udid = |udid: &str| sims.iter().find(|s| s.udid == udid).expect("sim");
    assert_eq!(
        by_udid("SIM-IPAD-1").device_type_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4")
    );
    assert_eq!(
        by_udid("SIM-TV-1").device_type_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K")
    );

    sims.extend([
        SimulatorDevice {
            udid: "SIM-TV-NORT".to_string(),
            name: "QA Box".to_string(),
            runtime: String::new(),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-WATCH-NORT".to_string(),
            name: "QA Wrist".to_string(),
            runtime: String::new(),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-VISION-NORT".to_string(),
            name: "QA Headset".to_string(),
            runtime: String::new(),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro".to_string(),
            ),
        },
    ]);

    let mut devices = Vec::new();
    merge_simulator_devices(&mut devices, &sims);
    let dev = |id: &str| devices.iter().find(|d| d.id == id).expect("merged device");

    assert_eq!(dev("SIM-IPAD-1").form_factor, Some(FormFactor::Tablet));
    assert_eq!(dev("SIM-IPAD-1").device_os, Some(DeviceOs::IpadOs));
    assert_eq!(dev("SIM-IPAD-2").form_factor, Some(FormFactor::Tablet));
    assert_eq!(dev("SIM-IPAD-2").device_os, Some(DeviceOs::IpadOs));
    assert_eq!(dev("SIM-TV-1").form_factor, Some(FormFactor::Tv));
    assert_eq!(dev("SIM-TV-1").device_os, Some(DeviceOs::TvOs));
    assert_eq!(dev("SIM-WATCH-1").form_factor, Some(FormFactor::Watch));
    assert_eq!(dev("SIM-WATCH-1").device_os, Some(DeviceOs::WatchOs));
    assert_eq!(dev("SIM-VISION-1").form_factor, Some(FormFactor::Vision));
    assert_eq!(dev("SIM-VISION-1").device_os, Some(DeviceOs::VisionOs));
    assert_eq!(dev("SIM-TV-NORT").form_factor, Some(FormFactor::Tv));
    assert_eq!(dev("SIM-TV-NORT").device_os, Some(DeviceOs::TvOs));
    assert_eq!(dev("SIM-WATCH-NORT").form_factor, Some(FormFactor::Watch));
    assert_eq!(dev("SIM-WATCH-NORT").device_os, Some(DeviceOs::WatchOs));
    assert_eq!(dev("SIM-VISION-NORT").form_factor, Some(FormFactor::Vision));
    assert_eq!(dev("SIM-VISION-NORT").device_os, Some(DeviceOs::VisionOs));
}

#[test]
fn live_action_events_omit_unknown_screen_dimensions_until_snapshot_exists() {
    use crate::backend::active_screen_size;
    use crate::live::{execute_live_action_on_engine, LiveAction};
    use lusor_drivers::interact::{InteractEngine, Point, Target};
    use lusor_drivers::uiautomator::ScreenSize;

    let mut engine = InteractEngine::new(MockBackend::sample_android());

    assert!(active_screen_size(&engine).is_none());

    let tap_out = execute_live_action_on_engine(
        &mut engine,
        &LiveAction::Tap {
            target: Target::Coords(Point { x: 700, y: 1200 }),
        },
    )
    .expect("coord tap");
    let tap_ev = tap_out.event.expect("tap event");
    assert_eq!(tap_ev.screen_width, None);
    assert_eq!(tap_ev.screen_height, None);
    let tap_json = serde_json::to_value(&tap_ev).expect("serialize tap");
    assert!(tap_json.get("screenWidth").is_none());
    assert!(tap_json.get("screenHeight").is_none());

    let swipe_out = execute_live_action_on_engine(
        &mut engine,
        &LiveAction::SwipeCoords {
            start: Point { x: 700, y: 2000 },
            end: Point { x: 700, y: 600 },
            duration_ms: 300,
        },
    )
    .expect("coord swipe");
    let swipe_ev = swipe_out.event.expect("swipe event");
    assert_eq!(swipe_ev.screen_width, None);
    assert_eq!(swipe_ev.screen_height, None);

    let _ = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(
        active_screen_size(&engine),
        Some(ScreenSize::new(1080, 2400))
    );

    let sized_tap = execute_live_action_on_engine(
        &mut engine,
        &LiveAction::Tap {
            target: Target::Coords(Point { x: 250, y: 250 }),
        },
    )
    .expect("sized tap");
    let sized_ev = sized_tap.event.expect("sized tap event");
    assert_eq!(sized_ev.screen_width, Some(1080));
    assert_eq!(sized_ev.screen_height, Some(2400));
}

#[test]
fn live_events_lock_serializes_concurrent_compaction_and_refuses_symlinks() {
    use crate::live::{
        append_live_event_to_dir, live_event_file_path, live_event_lock_path,
        read_live_events_from_dir, LiveActionEvent, LiveEventsLock, MAX_LIVE_EVENT_LINES,
    };
    use lusor_drivers::interact::Point;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    let tmp = tempfile::tempdir().expect("tempdir");
    let events_dir = tmp.path().join("live-events");
    let device_id = "emulator-5554";
    let jsonl_path = live_event_file_path(&events_dir, Platform::Android, device_id);

    let threads = 4usize;
    let per_thread = 60usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for t in 0..threads {
        let dir = events_dir.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            for i in 0..per_thread {
                let label = format!("t{t}-ev{i:03}-{}", "x".repeat(64));
                let ev = LiveActionEvent::tap(
                    if t % 2 == 0 { "cli" } else { "live" },
                    label,
                    Point {
                        x: i32::try_from(t * 100 + i).unwrap_or(0),
                        y: 500,
                    },
                    None,
                );
                append_live_event_to_dir(&dir, Platform::Android, device_id, &ev)
                    .expect("concurrent append");
            }
        }));
    }
    for h in handles {
        h.join().expect("writer thread");
    }

    assert!(live_event_lock_path(&jsonl_path).is_file());
    let raw = std::fs::read_to_string(&jsonl_path).expect("read jsonl");
    assert!(!raw.is_empty());
    for line in raw.lines() {
        let parsed: LiveActionEvent = serde_json::from_str(line).expect("valid event line");
        assert!(!parsed.id.is_empty());
    }
    let retained = read_live_events_from_dir(&events_dir, Platform::Android, device_id);
    assert!(!retained.is_empty());
    assert!(retained.len() <= MAX_LIVE_EVENT_LINES);

    let guard = LiveEventsLock::acquire_with_timeout(&jsonl_path, Duration::from_secs(1))
        .expect("acquire lock");
    let busy = LiveEventsLock::acquire_with_timeout(&jsonl_path, Duration::from_millis(30))
        .expect_err("second acquire must time out");
    assert_eq!(busy.code, "busy");
    drop(guard);
    let _reacquired = LiveEventsLock::acquire_with_timeout(&jsonl_path, Duration::from_secs(1))
        .expect("reacquire after drop");

    #[cfg(unix)]
    {
        let sym_dir = tmp.path().join("sym-events");
        std::fs::create_dir_all(&sym_dir).expect("mkdir sym_dir");
        let target_file = tmp.path().join("outside.txt");
        std::fs::write(&target_file, "outside").expect("write target");
        let sym_jsonl = live_event_file_path(&sym_dir, Platform::Android, "dev-sym");
        let sym_lock = live_event_lock_path(&sym_jsonl);
        std::os::unix::fs::symlink(&target_file, &sym_lock).expect("symlink lock");
        let err = append_live_event_to_dir(
            &sym_dir,
            Platform::Android,
            "dev-sym",
            &LiveActionEvent::banner("cli", "press", "press home"),
        )
        .expect_err("symlink lock must fail");
        assert_eq!(err.code, "unsafe_path");
    }
}

#[test]
fn live_open_action_labels_redact_url_userinfo_query_and_fragment() {
    use crate::live::{execute_live_action_on_engine, format_open_action_label, LiveAction};
    use lusor_drivers::interact::InteractEngine;

    assert_eq!(
        format_open_action_label("https://example.com/auth?token=secret"),
        "open https://example.com/auth"
    );
    assert_eq!(
        format_open_action_label("https://user:pass@example.com:8443/login?code=123#done"),
        "open https://example.com:8443/login"
    );
    assert_eq!(
        format_open_action_label("myapp://oauth/callback?code=abc&state=xyz#top"),
        "open myapp://oauth/callback"
    );
    assert_eq!(
        format_open_action_label("https://token@example.com?secret=1#frag"),
        "open https://example.com"
    );
    assert_eq!(
        format_open_action_label("mailto:alice@example.com?subject=Reset&body=otp999"),
        "open mailto:alice@example.com"
    );
    assert_eq!(
        format_open_action_label("com.apple.Preferences"),
        "open com.apple.Preferences"
    );

    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let out = execute_live_action_on_engine(
        &mut engine,
        &LiveAction::Open {
            target: "https://alice:topsecret@example.com/auth?token=tok_12345#frag".to_string(),
        },
    )
    .expect("open url");
    let ev = out.event.expect("open event");
    assert_eq!(ev.label, "open https://example.com/auth");
    assert!(!ev.label.contains("topsecret"));
    assert!(!ev.label.contains("tok_12345"));
    assert!(!ev.label.contains("frag"));
}

#[test]
fn live_open_action_labels_redact_non_authority_uris_with_nested_urls() {
    use crate::live::format_open_action_label;

    let mailto =
        format_open_action_label("mailto:user@example.com?body=https://secret.example/tok#frag");
    assert_eq!(mailto, "open mailto:user@example.com");
    assert!(!mailto.contains("secret.example"));
    assert!(!mailto.contains("tok"));

    let sms = format_open_action_label(
        "sms:+15551234567?body=https://token.example/reset?code=otp987#done",
    );
    assert_eq!(sms, "open sms:+15551234567");
    assert!(!sms.contains("token.example"));
    assert!(!sms.contains("otp987"));

    let mailto_upper = format_open_action_label(
        "MAILTO:alice@example.com?body=https://user:pass@secret.example/tok",
    );
    assert_eq!(mailto_upper, "open MAILTO:alice@example.com");
    assert!(!mailto_upper.contains("secret.example"));

    let sms_fragment = format_open_action_label("sms:+15551234567#https://secret.example/frag");
    assert_eq!(sms_fragment, "open sms:+15551234567");
    assert!(!sms_fragment.contains("secret.example"));
}

#[test]
fn live_ui_stop_handler_stays_retryable_until_confirmed() {
    use crate::live::{LiveServer, LiveServerConfig};
    use std::sync::{Arc, Mutex};
    use std::thread;

    let server = LiveServer::bind(
        MockLiveDevice::sample_android(Arc::new(Mutex::new(Vec::new()))),
        LiveServerConfig {
            port: None,
            interval_ms: 250,
            read_only: false,
        },
    )
    .expect("bind live server");
    let port = server.info().port;
    let token = server.info().token.clone();
    let handle = thread::spawn(move || server.serve());

    let (st, _, html_bytes) = send_raw_http(
        port,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(st, 200);
    let html = String::from_utf8(html_bytes).expect("utf8 html");
    assert!(html.contains("let stopInFlight = false;"));
    assert!(html.contains("if (!resp.ok || !data || data.ok !== true || data.stopped !== true)"));
    assert!(html.contains("Retry Stop."));
    assert!(html.contains("if (!stopped) {\n        stopBtn.disabled = false;"));
    let stop_fn_start = html
        .find("async function stopLiveView()")
        .expect("stopLiveView fn");
    let stop_fn_body = &html[stop_fn_start..stop_fn_start + 1200];
    let fetch_pos = stop_fn_body.find("fetch(\"/stop\"").expect("fetch /stop");
    let stopped_true_pos = stop_fn_body
        .find("stopped = true;")
        .expect("stopped = true");
    assert!(
        stopped_true_pos > fetch_pos,
        "stopLiveView must only set stopped = true after /stop confirmation"
    );

    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "POST /stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Phone-Live-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    handle.join().expect("server exits cleanly");
}
