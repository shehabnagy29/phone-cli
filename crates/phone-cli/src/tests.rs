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
    DoctorTarget, GlobalOptions, InstallSpec, LeaseAction, LogcatSpec, LongPressSpec,
    LongTapSpec, McpAction, McpClient, OutputFormat, SkillAction, SkillAgent, SkillScope,
    SnapshotScreenshotSpec, SwipeSpec, TapSpec, TargetPlatform, TypeSpec, WaitSpec,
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
    device_size: Option<ScreenSize>,
    size_reads: usize,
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
            size: Some(self.device_size.unwrap_or(ScreenSize::new(1080, 2400))),
            app: Some(self.app_name.clone()),
            elements: self.screen_elements.clone(),
            formatted: None,
        })
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        self.size_reads += 1;
        self.device_size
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
    assert_eq!(parsed.global.platform, Some(TargetPlatform::Android));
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
        Command::Snapshot { interactive: false, read: crate::cli::SnapshotReadMode::Tree, screenshot: None, som: None, diff: true }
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
                diff: false,
                som: None,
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
    assert_eq!(
        parse_args(&s(&["mcp"])).expect("mcp").command,
        Command::Mcp(McpAction::Stdio)
    );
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
fn untargeted_type_warns_when_cached_snapshot_has_no_focused_element() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let _ = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(engine.backend().reads, 1);

    let out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "hello world".to_string(),
            target: None,
            clear: true,
            submit: true,
        },
    )
    .expect("untargeted type should succeed");

    assert_eq!(out.exit_code, 0);
    assert_eq!(engine.backend().reads, 1, "must make 0 extra device calls");
    assert_eq!(
        engine.backend().typed,
        vec![("hello world".to_string(), true)]
    );
    assert_eq!(engine.backend().keys, vec!["Enter".to_string()]);
    assert!(
        out.text.starts_with("ok: typed text\nwarning: "),
        "unexpected text: {}",
        out.text
    );
    assert!(
        out.text.contains("--ref"),
        "warning should point to --ref: {}",
        out.text
    );
    let warn = out
        .json
        .get("warning")
        .and_then(Value::as_str)
        .expect("JSON should include warning");
    assert!(warn.contains("--ref"), "JSON warning should point to --ref");
    let env = out.to_json_envelope();
    assert_eq!(env["ok"], true);
    assert_eq!(env["warning"], warn);
    assert_eq!(env["clear"], true);
    assert_eq!(env["submit"], true);

    // Active snapshot was invalidated by type_text, so a follow-up untargeted type has no cached snapshot and emits no warning.
    let follow_up = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "more".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect("follow-up untargeted type");
    assert_eq!(engine.backend().reads, 1);
    assert_eq!(follow_up.text, "ok: typed text");
    assert!(follow_up.json.get("warning").is_none());
}

#[test]
fn untargeted_type_does_not_warn_when_cached_snapshot_has_focused_element() {
    let mut backend = MockBackend::sample_android();
    backend.screen_elements[2].focused = Some(true);
    let mut engine = InteractEngine::new(backend);
    let _ = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(engine.backend().reads, 1);

    let out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "hello".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect("untargeted type with focused element");

    assert_eq!(out.exit_code, 0);
    assert_eq!(engine.backend().reads, 1);
    assert_eq!(engine.backend().typed, vec![("hello".to_string(), false)]);
    assert_eq!(out.text, "ok: typed text");
    assert!(out.json.get("warning").is_none());
}

#[test]
fn untargeted_type_does_not_warn_without_cached_snapshot_or_empty_snapshot() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "hello".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect("untargeted type without snapshot");

    assert_eq!(out.exit_code, 0);
    assert_eq!(engine.backend().reads, 0);
    assert_eq!(out.text, "ok: typed text");
    assert!(out.json.get("warning").is_none());

    let mut empty_backend = MockBackend::sample_android();
    empty_backend.screen_elements.clear();
    let mut empty_engine = InteractEngine::new(empty_backend);
    let _ = execute_engine_snapshot(&mut empty_engine, false).expect("empty snapshot");
    let empty_out = execute_engine_type(
        &mut empty_engine,
        &TypeSpec {
            text: "hello".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect("untargeted type with empty snapshot");

    assert_eq!(empty_engine.backend().reads, 1);
    assert_eq!(empty_out.text, "ok: typed text");
    assert!(empty_out.json.get("warning").is_none());
}

#[test]
fn targeted_type_ref_does_not_warn_when_snapshot_has_no_focused_element() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let _ = execute_engine_snapshot(&mut engine, false).expect("snapshot");
    assert_eq!(engine.backend().reads, 1);

    let out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "wifi".to_string(),
            target: Some(Target::Ref {
                r#ref: "e2".to_string(),
                seq: Some(1),
            }),
            clear: false,
            submit: false,
        },
    )
    .expect("targeted type");

    assert_eq!(out.exit_code, 0);
    assert_eq!(engine.backend().reads, 1);
    assert_eq!(out.text, "ok: typed into e2");
    assert!(out.json.get("warning").is_none());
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
fn repeated_scrolls_and_swipes_stay_on_the_real_screen() {
    // A 1080x2400 phone held sideways, and a smaller 720x1600 phone.
    for size in [ScreenSize::new(2400, 1080), ScreenSize::new(720, 1600)] {
        let mut engine = InteractEngine::new(MockBackend {
            device_size: Some(size),
            ..MockBackend::sample_android()
        });
        let _ = execute_engine_snapshot(&mut engine, false).expect("snap");
        execute_engine_scroll(&mut engine, Direction::Down, 0.6).expect("scroll with snapshot");
        assert_eq!(engine.backend().size_reads, 0, "a snapshot has the size");

        execute_engine_scroll(&mut engine, Direction::Down, 0.6).expect("scroll without snapshot");
        execute_engine_swipe(
            &mut engine,
            &SwipeSpec::Directed {
                direction: Direction::Up,
                duration_ms: 300,
            },
        )
        .expect("swipe without snapshot");

        let swipes = &engine.backend().swipes;
        assert_eq!(swipes.len(), 3);
        assert_eq!(swipes[0], swipes[1], "same scroll, same place on {size:?}");
        for (start, end, _) in swipes {
            for point in [start, end] {
                assert!((0..i32::try_from(size.width).unwrap()).contains(&point.x));
                assert!((0..i32::try_from(size.height).unwrap()).contains(&point.y));
            }
        }
    }
}

#[test]
fn coordinate_swipe_does_not_read_the_screen_size() {
    let mut engine = InteractEngine::new(MockBackend::sample_android());
    let (start, end) = (Point { x: 10, y: 900 }, Point { x: 10, y: 100 });
    execute_engine_swipe(
        &mut engine,
        &SwipeSpec::Coords {
            start,
            end,
            duration_ms: 300,
        },
    )
    .expect("swipe");
    assert_eq!(engine.backend().size_reads, 0);
    assert_eq!(engine.backend().swipes, vec![(start, end, 300)]);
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
        platform: TargetPlatform::Android,
        device: "192.168.1.10:5555".to_string(),
        endpoint: None,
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
            (
                NativeIosDriver::SharedInProcess { driver: a, .. },
                NativeIosDriver::SharedInProcess { driver: b, .. },
            ) => {
                assert!(Rc::ptr_eq(&a, &b));
            }
            other => panic!("expected SharedInProcess pair inside scope, got {other:?}"),
        }
    }

    let after = NativeIosDriver::discover().expect("after drop");
    assert!(matches!(after, NativeIosDriver::InProcess { .. }));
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: false,
            }),
                diff: false,
                som: None,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot", "out.png", "-i"]))
            .expect("snapshot --screenshot out.png -i")
            .command,
        Command::Snapshot {
            interactive: true,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("out.png".to_string()),
                base64: false,
            }),
                diff: false,
                som: None,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot", "-i", "--base64"]))
            .expect("snapshot --screenshot -i --base64")
            .command,
        Command::Snapshot {
            interactive: true,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: true,
            }),
                diff: false,
                som: None,
        }
    );
    assert_eq!(
        parse_args(&s(&["snapshot", "--screenshot=shot.png", "--base64"]))
            .expect("snapshot --screenshot=shot.png --base64")
            .command,
        Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("shot.png".to_string()),
                base64: true,
            }),
                diff: false,
                som: None,
        }
    );
    assert_eq!(
        parse_args(&s(&["read", "-i", "--screenshot", "./read.png"]))
            .expect("read --screenshot")
            .command,
        Command::Read {
            interactive: true,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: Some("./read.png".to_string()),
                base64: false,
            }),
            som: None,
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: false,
            }),
                diff: false,
                som: None,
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
fn select_default_local_device_allows_sole_detected_direct_adb_usb_and_preserves_ambiguity() {
    use crate::backend::{select_default_local_device, UnifiedDevice};

    let make_direct_usb = |id: &str| UnifiedDevice {
        id: id.to_string(),
        platform: "android",
        form_factor: None,
        device_os: None,
        state: "detected".to_string(),
        transport: Some("usb".to_string()),
        name: None,
        alias: None,
        model: None,
        ios_version: None,
        driver: "direct-adb".to_string(),
        ready: false,
        recovery_hint: Some("Unlock phone and accept USB debugging prompt.".to_string()),
    };

    // Enumeration stays honest: ready=false, state=detected.
    let sole = make_direct_usb("R5CT123456A");
    assert!(!sole.ready);
    assert_eq!(sole.state, "detected");

    // 1 detected Direct ADB USB device + 0 others -> selected for handshake.
    let single = vec![sole.clone()];
    let picked = select_default_local_device(&single)
        .expect("sole detected Direct ADB USB device should be auto-selected");
    assert_eq!(picked.id, "R5CT123456A");
    assert!(!picked.ready);
    assert_eq!(picked.state, "detected");

    // 2 detected Direct ADB USB devices -> still fails with ambiguity error.
    let two_direct = vec![sole.clone(), make_direct_usb("R5CT999999B")];
    let err = select_default_local_device(&two_direct)
        .expect_err("2 detected Direct ADB USB devices must not be auto-selected");
    assert_eq!(err.code, "device_unavailable");
    assert!(err.message.contains("2 local devices detected"));

    // 1 detected Direct ADB USB device + 1 other non-ready local device -> still fails.
    let other_unauth = UnifiedDevice {
        id: "emulator-5554".to_string(),
        platform: "android",
        form_factor: None,
        device_os: None,
        state: "unauthorized".to_string(),
        transport: Some("emulator".to_string()),
        name: None,
        alias: None,
        model: None,
        ios_version: None,
        driver: "adb".to_string(),
        ready: false,
        recovery_hint: None,
    };
    let mixed = vec![sole, other_unauth];
    let err = select_default_local_device(&mixed)
        .expect_err("detected Direct ADB + other local device must not be auto-selected");
    assert_eq!(err.code, "device_unavailable");
    assert!(err.message.contains("2 local devices detected"));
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
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: Some(SnapshotScreenshotSpec {
                path: None,
                base64: true,
            }),
                diff: false,
                som: None,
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
                ..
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
                ..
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
        assert_eq!(dev.device_os, Some(want_os.into()), "vm={vm}");
        all_devices.push(dev);
    }

    let sims = vec![
        SimulatorDevice {
            udid: "SIM-TV".to_string(),
            name: "Apple TV 4K (3rd generation)".to_string(),
            runtime: "tvOS 18.2".to_string(),
            runtime_identifier: Some("com.apple.CoreSimulator.SimRuntime.tvOS-18-2".to_string()),
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-WATCH".to_string(),
            name: "Apple Watch Ultra 2".to_string(),
            runtime: "watchOS 11.2".to_string(),
            runtime_identifier: Some("com.apple.CoreSimulator.SimRuntime.watchOS-11-2".to_string()),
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
#[allow(clippy::too_many_lines)]
fn simulator_device_type_identifier_classifies_renamed_simulators() {
    use crate::backend::{merge_simulator_devices, DeviceOs};
    use crate::wda::{parse_booted_simulators, SimulatorDevice};
    use lusor_drivers::adb::FormFactor;

    let simctl_json = br#"{
      "devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-18-2": [
          { "udid": "SIM-IPAD-1", "name": "QA Tablet", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4" },
          { "udid": "SIM-IPAD-2", "name": "iPhone QA", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-11-inch-M2" }
        ],
        "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
          { "udid": "SIM-TV-1", "name": "Living Room", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K" }
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-11-2": [
          { "udid": "SIM-WATCH-1", "name": "Wrist Unit", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm" }
        ],
        "com.apple.CoreSimulator.SimRuntime.xrOS-2-2": [
          { "udid": "SIM-VISION-1", "name": "Spatial Lab", "state": "Booted", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro" }
        ],
        "com.apple.CoreSimulator.SimRuntime.visionOS-2-0": [
          { "udid": "SIM-VISION-2", "name": "Demo Rig", "state": "Booted", "isAvailable": true }
        ]
      }
    }"#;

    let mut sims = parse_booted_simulators(simctl_json).expect("parse simctl");
    assert_eq!(sims.len(), 6);
    let by_udid = |udid: &str| sims.iter().find(|s| s.udid == udid).expect("sim");
    assert_eq!(
        by_udid("SIM-IPAD-1").device_type_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4")
    );
    assert_eq!(
        by_udid("SIM-IPAD-1").runtime_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimRuntime.iOS-18-2")
    );
    assert_eq!(
        by_udid("SIM-TV-1").device_type_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K")
    );
    assert_eq!(
        by_udid("SIM-TV-1").runtime_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimRuntime.tvOS-18-2")
    );
    assert_eq!(
        by_udid("SIM-WATCH-1").runtime_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimRuntime.watchOS-11-2")
    );
    assert_eq!(
        by_udid("SIM-VISION-1").runtime_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimRuntime.xrOS-2-2")
    );
    assert_eq!(
        by_udid("SIM-VISION-2").runtime_identifier.as_deref(),
        Some("com.apple.CoreSimulator.SimRuntime.visionOS-2-0")
    );

    sims.extend([
        SimulatorDevice {
            udid: "SIM-TV-NORT".to_string(),
            name: "QA Box".to_string(),
            runtime: String::new(),
            runtime_identifier: None,
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-WATCH-NORT".to_string(),
            name: "QA Wrist".to_string(),
            runtime: String::new(),
            runtime_identifier: None,
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10-46mm".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-VISION-NORT".to_string(),
            name: "QA Headset".to_string(),
            runtime: String::new(),
            runtime_identifier: None,
            state: "Booted".to_string(),
            device_type_identifier: Some(
                "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro".to_string(),
            ),
        },
        SimulatorDevice {
            udid: "SIM-TV-KEYONLY".to_string(),
            name: "Neutral Screen".to_string(),
            runtime: String::new(),
            runtime_identifier: Some("com.apple.CoreSimulator.SimRuntime.tvOS-18-4".to_string()),
            state: "Booted".to_string(),
            device_type_identifier: None,
        },
    ]);

    let mut devices = vec![crate::backend::UnifiedDevice {
        id: "SIM-IPAD-1".to_string(),
        platform: "ios",
        form_factor: Some(FormFactor::Phone),
        device_os: Some(DeviceOs::Ios),
        state: "ready".to_string(),
        transport: Some("simulator".to_string()),
        name: Some("iOS Simulator".to_string()),
        alias: None,
        model: Some("iOS Simulator".to_string()),
        ios_version: None,
        driver: "wda".to_string(),
        ready: true,
        recovery_hint: None,
    }];
    merge_simulator_devices(&mut devices, &sims);
    let dev = |id: &str| devices.iter().find(|d| d.id == id).expect("merged device");

    assert_eq!(dev("SIM-IPAD-1").form_factor, Some(FormFactor::Tablet));
    assert_eq!(dev("SIM-IPAD-1").device_os, Some(DeviceOs::IpadOs));
    assert_eq!(dev("SIM-IPAD-1").ios_version.as_deref(), Some("18.2"));
    assert_eq!(dev("SIM-IPAD-2").form_factor, Some(FormFactor::Tablet));
    assert_eq!(dev("SIM-IPAD-2").device_os, Some(DeviceOs::IpadOs));
    assert_eq!(dev("SIM-TV-1").form_factor, Some(FormFactor::Tv));
    assert_eq!(dev("SIM-TV-1").device_os, Some(DeviceOs::TvOs));
    assert_eq!(dev("SIM-WATCH-1").form_factor, Some(FormFactor::Watch));
    assert_eq!(dev("SIM-WATCH-1").device_os, Some(DeviceOs::WatchOs));
    assert_eq!(dev("SIM-VISION-1").form_factor, Some(FormFactor::Vision));
    assert_eq!(dev("SIM-VISION-1").device_os, Some(DeviceOs::VisionOs));
    assert_eq!(dev("SIM-VISION-2").form_factor, Some(FormFactor::Vision));
    assert_eq!(dev("SIM-VISION-2").device_os, Some(DeviceOs::VisionOs));
    assert_eq!(dev("SIM-TV-NORT").form_factor, Some(FormFactor::Tv));
    assert_eq!(dev("SIM-TV-NORT").device_os, Some(DeviceOs::TvOs));
    assert_eq!(dev("SIM-WATCH-NORT").form_factor, Some(FormFactor::Watch));
    assert_eq!(dev("SIM-WATCH-NORT").device_os, Some(DeviceOs::WatchOs));
    assert_eq!(dev("SIM-VISION-NORT").form_factor, Some(FormFactor::Vision));
    assert_eq!(dev("SIM-VISION-NORT").device_os, Some(DeviceOs::VisionOs));
    assert_eq!(dev("SIM-TV-KEYONLY").form_factor, Some(FormFactor::Tv));
    assert_eq!(dev("SIM-TV-KEYONLY").device_os, Some(DeviceOs::TvOs));
    assert_eq!(dev("SIM-TV-KEYONLY").ios_version.as_deref(), Some("18.4"));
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

#[test]
#[allow(clippy::too_many_lines)]
fn parses_mcp_http_and_add_and_lease_cli_arguments() {
    assert_eq!(
        parse_args(&s(&["mcp", "--http"]))
            .expect("mcp --http default")
            .command,
        Command::Mcp(McpAction::Http {
            bind: "127.0.0.1:8788".to_string(),
            bearer_token_env: None,
        })
    );
    assert_eq!(
        parse_args(&s(&[
            "mcp",
            "--http",
            "127.0.0.1:0",
            "--bearer-token-env",
            "PHONE_MCP_TOKEN"
        ]))
        .expect("mcp --http with bearer env")
        .command,
        Command::Mcp(McpAction::Http {
            bind: "127.0.0.1:0".to_string(),
            bearer_token_env: Some("PHONE_MCP_TOKEN".to_string()),
        })
    );
    assert_eq!(
        parse_args(&s(&["mcp", "--http=localhost:9123"]))
            .expect("mcp --http localhost")
            .command,
        Command::Mcp(McpAction::Http {
            bind: "127.0.0.1:9123".to_string(),
            bearer_token_env: None,
        })
    );
    assert_eq!(
        parse_args(&s(&["mcp", "--http", "[::1]:0"]))
            .expect("mcp --http ipv6")
            .command,
        Command::Mcp(McpAction::Http {
            bind: "[::1]:0".to_string(),
            bearer_token_env: None,
        })
    );

    for bad in [
        vec!["mcp", "--http", "0.0.0.0:8788"],
        vec!["mcp", "--http", "192.168.1.50:8788"],
        vec!["mcp", "--http", "[::]:8788"],
        vec!["mcp", "--http", "example.com:8788"],
        vec!["mcp", "--http", "--bearer-token", "raw-secret"],
        vec!["mcp", "--http", "--bearer-token-env", "123INVALID"],
        vec!["mcp", "--http", "--bearer-token-env", "BAD-VAR"],
        vec!["mcp", "--bearer-token-env", "VALID_VAR"],
    ] {
        assert!(
            parse_args(&s(&bad)).is_err(),
            "expected error for args {bad:?}"
        );
    }

    assert_eq!(
        parse_args(&s(&["mcp", "add", "claude"]))
            .expect("mcp add claude")
            .command,
        Command::Mcp(McpAction::Add {
            client: McpClient::Claude,
            http_url: None,
            bearer_token_env: None,
        })
    );
    assert_eq!(
        parse_args(&s(&[
            "add-mcp",
            "cursor",
            "--http",
            "127.0.0.1:9000",
            "--bearer-token-env",
            "MCP_SECRET"
        ]))
        .expect("add-mcp http")
        .command,
        Command::Mcp(McpAction::Add {
            client: McpClient::Cursor,
            http_url: Some("http://127.0.0.1:9000/mcp".to_string()),
            bearer_token_env: Some("MCP_SECRET".to_string()),
        })
    );
    assert_eq!(
        parse_args(&s(&[
            "mcp",
            "--print-config",
            "--client",
            "codex",
            "--http"
        ]))
        .expect("mcp print-config")
        .command,
        Command::Mcp(McpAction::Add {
            client: McpClient::Codex,
            http_url: Some("http://127.0.0.1:8788/mcp".to_string()),
            bearer_token_env: None,
        })
    );

    let acq = parse_args(&s(&[
        "lease",
        "acquire",
        "-d",
        "emulator-5554",
        "--ttl-secs",
        "45",
        "--holder",
        "agent-a",
        "--pid",
        "4242",
        "--wait-secs",
        "10",
    ]))
    .expect("lease acquire");
    assert_eq!(acq.global.device.as_deref(), Some("emulator-5554"));
    assert_eq!(acq.global.wait_secs, Some(10));
    assert_eq!(
        acq.command,
        Command::Lease(LeaseAction::Acquire {
            device: None,
            ttl_secs: 45,
            holder: Some("agent-a".to_string()),
            pid: Some(4242),
        })
    );

    let snap = parse_args(&s(&[
        "snapshot",
        "-d",
        "emulator-5554",
        "--lease",
        "lease_abc",
        "--wait-secs",
        "5",
    ]))
    .expect("snapshot with lease");
    assert_eq!(snap.global.lease.as_deref(), Some("lease_abc"));
    assert_eq!(snap.global.wait_secs, Some(5));

    assert_eq!(mcp_tool_definitions().len(), 15);
    let (mcp_global, _) = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "device": "dev-1", "lease": "lease_tok", "waitSecs": 7 }),
        &GlobalOptions::default(),
    )
    .expect("mcp snapshot with lease");
    assert_eq!(mcp_global.lease.as_deref(), Some("lease_tok"));
    assert_eq!(mcp_global.wait_secs, Some(7));
}

#[test]
fn mcp_add_prints_zero_network_client_configs_without_leaking_secrets() {
    let out = crate::mcp::run_mcp_add(
        &GlobalOptions::default(),
        McpClient::All,
        Some("http://127.0.0.1:8788/mcp"),
        Some("PHONE_MCP_TOKEN"),
    )
    .expect("mcp add http");
    assert!(out
        .text
        .contains("claude mcp add --transport http phone http://127.0.0.1:8788/mcp"));
    assert!(out.text.contains("PHONE_MCP_TOKEN"));
    assert!(out.text.contains(".cursor/mcp.json"));
    assert!(out
        .text
        .contains("bearer_token_env_var = \"PHONE_MCP_TOKEN\""));
    assert!(out.text.contains("Pi:"));
    assert_eq!(out.json["transport"], json!("http"));
    assert_eq!(out.json["bearerTokenEnv"], json!("PHONE_MCP_TOKEN"));

    let stdio_out = crate::mcp::run_mcp_add(&GlobalOptions::default(), McpClient::Pi, None, None)
        .expect("mcp add stdio pi");
    assert!(stdio_out.text.contains("pi install npm:pi-phone-cli"));
    assert_eq!(stdio_out.json["transport"], json!("stdio"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_http_server_enforces_sessions_isolation_origin_host_bearer_and_delete() {
    use crate::mcp::{McpHttpConfig, McpHttpServer};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    let bearer = "super-secret-loopback-token".to_string();
    let recorded_sessions: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_sessions);

    let server = McpHttpServer::bind_with_executor(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: Some(bearer.clone()),
            bearer_token_env: Some("TEST_MCP_TOKEN".to_string()),
        },
        move |global, _cmd| {
            recorded_clone.lock().unwrap().push(global.session.clone());
            Ok(CommandOutput::ok(
                "mock ok",
                json!({ "session": global.session }),
            ))
        },
    )
    .expect("bind mcp http");

    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    let post_mcp = |headers: &str, body: &str| -> (u16, String, Value) {
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (st, raw_head, raw_body) = send_raw_http(port, &req);
        let val = if raw_body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw_body).unwrap_or(Value::Null)
        };
        (st, raw_head, val)
    };

    let extract_header = |raw_head: &str, name: &str| -> Option<String> {
        let lower = name.to_ascii_lowercase();
        for line in raw_head.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().to_ascii_lowercase() == lower {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    };

    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#;

    let (st, head, _) = post_mcp("", init_body);
    assert_eq!(st, 401);
    assert!(head.contains("WWW-Authenticate: Bearer"));

    let (st, _, _) = post_mcp("Authorization: Bearer wrong-token\r\n", init_body);
    assert_eq!(st, 401);

    let auth_hdr = format!("Authorization: Bearer {bearer}\r\n");
    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Origin: https://evil.example\r\n"),
        init_body,
    );
    assert_eq!(st, 403);

    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example:{port}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{init_body}",
            init_body.len()
        ),
    );
    assert_eq!(st, 403);

    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Sec-Fetch-Site: cross-site\r\n"),
        init_body,
    );
    assert_eq!(st, 403);

    let (st, head1, body1) = post_mcp(
        &format!("{auth_hdr}Origin: http://127.0.0.1:3000\r\n"),
        init_body,
    );
    assert_eq!(st, 200);
    assert_eq!(body1["result"]["protocolVersion"], json!("2025-11-25"));
    let sid1 = extract_header(&head1, "Mcp-Session-Id").expect("session 1 id");
    assert_eq!(sid1.len(), 64);

    let (st, head2, _) = post_mcp(&auth_hdr, init_body);
    assert_eq!(st, 200);
    let sid2 = extract_header(&head2, "Mcp-Session-Id").expect("session 2 id");
    assert_ne!(sid1, sid2);

    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Mcp-Session-Id: {sid1}\r\n"),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    assert_eq!(st, 202);

    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Mcp-Session-Id: does-not-exist\r\n"),
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    );
    assert_eq!(st, 404);

    let (st, _, _) = post_mcp(&auth_hdr, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#);
    assert_eq!(st, 400);

    let call_body = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"down"}}}"#;
    let (st, _, res1) = post_mcp(&format!("{auth_hdr}Mcp-Session-Id: {sid1}\r\n"), call_body);
    assert_eq!(st, 200);
    assert_eq!(res1["result"]["structuredContent"]["ok"], json!(true));
    let (st, _, res2) = post_mcp(&format!("{auth_hdr}Mcp-Session-Id: {sid2}\r\n"), call_body);
    assert_eq!(st, 200);
    assert_eq!(res2["result"]["structuredContent"]["ok"], json!(true));
    let seen = recorded_sessions.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0], seen[1]);
    assert!(seen[0].as_deref().unwrap_or("").starts_with("mcp-"));

    let (st, _, _) = send_raw_http(
        port,
        &format!(
            "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_hdr}Mcp-Session-Id: unknown\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 404);
    let (st, get_head, _) = send_raw_http(
        port,
        &format!(
            "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_hdr}Mcp-Session-Id: {sid1}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 405);
    assert!(get_head.contains("Allow: POST, DELETE"));

    let (st, _, del_body) = send_raw_http(
        port,
        &format!(
            "DELETE /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_hdr}Mcp-Session-Id: {sid1}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(st, 200);
    let del_json: Value = serde_json::from_slice(&del_body).expect("delete json");
    assert_eq!(del_json["closed"], json!(true));

    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Mcp-Session-Id: {sid1}\r\n"),
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
    );
    assert_eq!(st, 404);

    let (st, _, _) = post_mcp(
        &format!("{auth_hdr}Mcp-Session-Id: {sid2}\r\n"),
        r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
    );
    assert_eq!(st, 200);

    shutdown.store(true, std::sync::atomic::Ordering::Release);
    handle.join().expect("mcp http server exits cleanly");
}

#[test]
#[allow(clippy::too_many_lines)]
fn device_lease_lifecycle_fencing_wait_expiry_and_dead_pid_reaping() {
    use crate::lease::{
        acquire_lease_at, enforce_device_lease_at, is_pid_alive, lease_status_at, release_lease_at,
        renew_lease_at, LeaseAcquireRequest, LeaseReleaseRequest, LeaseRenewRequest,
    };
    use std::time::Duration;

    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = tmp.path().join("leases.json");

    enforce_device_lease_at(&store_path, "dev-a", None, 0).expect("unleased allowed");
    let bogus = enforce_device_lease_at(&store_path, "dev-a", Some("lease_stale"), 0)
        .expect_err("stale lease rejected on unleased device");
    assert_eq!(bogus.code, "lease_not_found");

    let rec1 = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 60,
            holder: Some("agent-1".to_string()),
            owner_pid: Some(std::process::id()),
            wait_secs: 0,
        },
    )
    .expect("acquire 1");
    assert!(rec1.token.starts_with("lease_"));
    assert_eq!(rec1.fencing_token, 1);

    let conflict = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 60,
            holder: Some("agent-2".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect_err("second acquire conflicts");
    assert_eq!(conflict.code, "device_leased");

    enforce_device_lease_at(&store_path, "dev-a", Some(&rec1.token), 0)
        .expect("matching lease passes");
    let no_tok =
        enforce_device_lease_at(&store_path, "dev-a", None, 0).expect_err("missing token blocked");
    assert_eq!(no_tok.code, "device_leased");
    let bad_tok = enforce_device_lease_at(&store_path, "dev-a", Some("lease_wrong"), 0)
        .expect_err("wrong token blocked");
    assert_eq!(bad_tok.code, "lease_mismatch");

    let status = lease_status_at(&store_path, Some("dev-a")).expect("status");
    assert_eq!(status.leases.len(), 1);
    let status_json = status.leases[0].to_status_json(rec1.acquired_at_ms, None, None);
    assert!(status_json.get("token").is_none());
    assert_eq!(status_json["fencingToken"], json!(1));
    assert_eq!(status_json["holder"], json!("agent-1"));

    let bad_renew = renew_lease_at(
        &store_path,
        &LeaseRenewRequest {
            device: Some("dev-a".to_string()),
            token: "lease_wrong".to_string(),
            ttl_secs: Some(90),
        },
    )
    .expect_err("wrong renew rejected");
    assert_eq!(bad_renew.code, "lease_mismatch");

    let renewed = renew_lease_at(
        &store_path,
        &LeaseRenewRequest {
            device: None,
            token: rec1.token.clone(),
            ttl_secs: Some(90),
        },
    )
    .expect("renew by token");
    assert_eq!(renewed.ttl_secs, 90);
    assert_eq!(renewed.fencing_token, 1);

    let store_clone = store_path.clone();
    let tok1 = rec1.token.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        release_lease_at(
            &store_clone,
            &LeaseReleaseRequest {
                device: Some("dev-a".to_string()),
                token: Some(tok1),
                force: false,
            },
        )
        .expect("release 1");
    });

    let rec2 = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 1,
            holder: Some("agent-2".to_string()),
            owner_pid: None,
            wait_secs: 5,
        },
    )
    .expect("acquire 2 after wait");
    releaser.join().expect("releaser joined");
    assert_eq!(rec2.fencing_token, 2);
    assert_ne!(rec2.token, rec1.token);

    thread::sleep(Duration::from_millis(1_150));
    let rec3 = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 60,
            holder: Some("agent-3".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect("acquire 3 after ttl expiry");
    assert_eq!(rec3.fencing_token, 3);
    release_lease_at(
        &store_path,
        &LeaseReleaseRequest {
            device: Some("dev-a".to_string()),
            token: Some(rec3.token),
            force: false,
        },
    )
    .expect("release 3");

    let mut child = std::process::Command::new("sh")
        .args(["-c", "sleep 0.15"])
        .spawn()
        .expect("spawn short-lived child");
    let child_pid = child.id();
    assert!(is_pid_alive(child_pid));

    let rec4 = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 120,
            holder: Some("dead-proc".to_string()),
            owner_pid: Some(child_pid),
            wait_secs: 0,
        },
    )
    .expect("acquire 4 with live child pid");
    assert_eq!(rec4.fencing_token, 4);

    let _ = child.wait();
    assert!(!is_pid_alive(child_pid));

    let rec5 = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-a".to_string(),
            ttl_secs: 60,
            holder: Some("reaper-winner".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect("acquire 5 reaps dead pid");
    assert_eq!(rec5.fencing_token, 5);
}

#[test]
#[allow(clippy::too_many_lines)]
fn x86sim_cli_mcp_validation_and_loopback_guards() {
    use crate::x86sim::{is_valid_x86sim_name, validate_x86sim_http_url};

    assert!(is_valid_x86sim_name("qa"));
    assert!(is_valid_x86sim_name("device-a64-tv1"));
    assert!(!is_valid_x86sim_name(""));
    assert!(!is_valid_x86sim_name("   "));
    assert!(!is_valid_x86sim_name("-flag"));
    assert!(!is_valid_x86sim_name("bad\nname"));
    assert!(!is_valid_x86sim_name("bad\0name"));

    assert_eq!(
        validate_x86sim_http_url("http://127.0.0.1:7380/").expect("loopback ip"),
        "http://127.0.0.1:7380"
    );
    assert_eq!(
        validate_x86sim_http_url("http://localhost:7380/api/phones").expect("localhost phones"),
        "http://localhost:7380"
    );
    assert_eq!(
        validate_x86sim_http_url("http://[::1]:7380/v1/rpc").expect("ipv6 loopback"),
        "http://[::1]:7380"
    );
    for bad in [
        "",
        "https://127.0.0.1:7380",
        "http://192.168.1.10:7380",
        "http://evil.example:7380",
        "http://user:pass@127.0.0.1:7380",
        "http://127.0.0.1:7380?foo=bar",
        "http://127.0.0.1:7380#frag",
    ] {
        assert!(
            validate_x86sim_http_url(bad).is_err(),
            "non-loopback or invalid x86sim URL must be rejected: {bad}"
        );
    }

    let parsed = parse_args(&s(&[
        "--x86sim-bin",
        "/tmp/fake-x86sim",
        "devices",
        "--json",
    ]))
    .expect("parse --x86sim-bin");
    assert_eq!(
        parsed.global.x86sim_bin.as_deref(),
        Some("/tmp/fake-x86sim")
    );

    let parsed_url = parse_args(&s(&["--x86sim-url=http://127.0.0.1:7380", "snapshot"]))
        .expect("parse --x86sim-url=");
    assert_eq!(
        parsed_url.global.x86sim_url.as_deref(),
        Some("http://127.0.0.1:7380")
    );

    let parsed_sock = parse_args(&s(&["--x86sim-sock=/tmp/x86sim.sock", "doctor", "ios"]))
        .expect("parse --x86sim-sock=");
    assert_eq!(
        parsed_sock.global.x86sim_sock.as_deref(),
        Some("/tmp/x86sim.sock")
    );

    assert!(parse_args(&s(&[
        "--x86sim-bin",
        "/tmp/x86sim",
        "--x86sim-url",
        "http://127.0.0.1:7380",
        "devices"
    ]))
    .is_err());
    assert!(parse_args(&s(&[
        "--x86sim-url",
        "http://127.0.0.1:7380",
        "--wda-url",
        "http://127.0.0.1:8100",
        "devices"
    ]))
    .is_err());
    assert!(parse_args(&s(&[
        "--x86sim-bin",
        "/tmp/x86sim",
        "--vphone-url",
        "http://127.0.0.1:8080",
        "devices"
    ]))
    .is_err());

    let bad_url_parsed = parse_args(&s(&[
        "--x86sim-url",
        "http://remote.example:7380",
        "devices",
    ]))
    .expect("parse syntax");
    assert!(dispatch_command(&bad_url_parsed.global, &bad_url_parsed.command).is_err());

    let cdp_parsed = parse_args(&s(&["--x86sim-bin", "/tmp/fake-x86sim", "browser", "tabs"]))
        .expect("parse browser");
    let cdp_err = dispatch_command(&cdp_parsed.global, &cdp_parsed.command)
        .expect_err("browser tabs must reject x86sim");
    assert_eq!(cdp_err.code, "ios_cdp_unavailable");

    let (mcp_global, _) = parse_mcp_tool_call(
        "phone_devices",
        &json!({ "x86simUrl": "http://127.0.0.1:7380" }),
        &GlobalOptions::default(),
    )
    .expect("mcp x86simUrl");
    assert_eq!(
        mcp_global.x86sim_url.as_deref(),
        Some("http://127.0.0.1:7380")
    );
    let bin_err = parse_mcp_tool_call(
        "phone_devices",
        &json!({ "x86simBin": "/tmp/x86sim" }),
        &GlobalOptions::default(),
    )
    .expect_err("mcp must reject x86simBin");
    assert_eq!(bin_err.code, "invalid_params");
    assert!(parse_mcp_tool_call(
        "phone_devices",
        &json!({
            "x86simUrl": "http://127.0.0.1:7380",
            "x86simSock": "/tmp/x86sim.sock"
        }),
        &GlobalOptions::default(),
    )
    .is_err());
    assert!(parse_mcp_tool_call(
        "phone_doctor",
        &json!({
            "x86simUrl": "http://127.0.0.1:7380",
            "vphoneUrl": "http://127.0.0.1:8080"
        }),
        &GlobalOptions::default(),
    )
    .is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn x86sim_form_factor_classification_snapshot_and_key_mapping() {
    use crate::backend::UnifiedDevice;
    use crate::x86sim::{
        map_x86sim_press_action, parse_x86sim_device_list, parse_x86sim_snapshot_json,
        parse_x86sim_snapshot_text, X86simEndpoint, X86simPressAction,
    };
    use lusor_drivers::adb::{DeviceOs, FormFactor};

    let ep = X86simEndpoint::Cli(std::path::PathBuf::from("/usr/local/bin/x86sim"));
    let payload = json!({
        "phones": [
            {
                "name": "qa",
                "display_name": "iPhone 17 Pro",
                "model": "iPhone17,1",
                "runtime": "iOS 27.2",
                "state": "running"
            },
            {
                "name": "pad1",
                "display_name": "iPad Pro 13-inch",
                "model": "iPad16,3",
                "runtime": "iPadOS 27.2",
                "state": "running"
            },
            {
                "name": "tv1",
                "display_name": "Apple TV 4K",
                "model": "AppleTV18,1",
                "runtime": "tvOS 27.2",
                "state": "running"
            },
            {
                "name": "watch1",
                "display_name": "Apple Watch Series 11",
                "model": "Watch7,18",
                "runtime": "watchOS 12.2",
                "state": "running"
            },
            {
                "name": "vision1",
                "display_name": "Apple Vision Pro",
                "model": "RealityDevice14,1",
                "runtime": "visionOS 3.0",
                "state": "stopped"
            }
        ]
    });

    let sims = parse_x86sim_device_list(&payload, &ep);
    assert_eq!(sims.len(), 5);
    let expected = [
        ("x86sim:qa", FormFactor::Phone, DeviceOs::Ios, true),
        ("x86sim:pad1", FormFactor::Tablet, DeviceOs::IpadOs, true),
        ("x86sim:tv1", FormFactor::Tv, DeviceOs::TvOs, true),
        ("x86sim:watch1", FormFactor::Watch, DeviceOs::WatchOs, true),
        (
            "x86sim:vision1",
            FormFactor::Vision,
            DeviceOs::VisionOs,
            false,
        ),
    ];
    for (sim, (id, ff, os, ready)) in sims.iter().zip(expected) {
        assert_eq!(sim.id, id);
        assert_eq!(sim.classify(), (ff, os));
        assert_eq!(sim.ready, ready);
        let unified = UnifiedDevice::from_x86sim(sim.clone());
        assert_eq!(unified.driver, "x86sim");
        assert_eq!(unified.platform, "ios");
        assert_eq!(unified.form_factor, Some(ff));
        assert_eq!(unified.device_os, Some(os.into()));
        assert_eq!(unified.ready, ready);
        if !ready {
            assert!(unified
                .recovery_hint
                .as_deref()
                .is_some_and(|h| h.contains("x86sim start vision1")));
        }
    }

    let snap_json = json!({
        "screen": { "width": 1920, "height": 1080 },
        "front": "com.apple.TVSettings",
        "focus": "@e2",
        "elements": [
            { "ref": "@e1", "role": "button", "label": "General", "frame": [100, 120, 400, 60] },
            { "ref": "@e2", "role": "button", "label": "Network", "frame": [100, 200, 400, 60] },
            { "ref": "@e3", "role": "button", "label": "Hidden", "visible": false, "frame": [0, 0, 10, 10] }
        ]
    });
    let raw = parse_x86sim_snapshot_json(&snap_json);
    assert_eq!(raw.app.as_deref(), Some("com.apple.TVSettings"));
    assert_eq!(raw.size.map(|sz| (sz.width, sz.height)), Some((1920, 1080)));
    assert_eq!(raw.elements.len(), 2);
    assert_eq!(raw.elements[0].focused, None);
    assert_eq!(raw.elements[1].focused, Some(true));

    let text_snap = "\
device qa · 402x874 pt · front com.apple.Preferences
app com.apple.Preferences:
  @e17 button \"General\" id=com.apple.settings.general (201,319)
  @e28 searchfield \"Search\" (201,822)
focus: @e17
";
    let parsed_text = parse_x86sim_snapshot_text(text_snap);
    assert_eq!(parsed_text.app.as_deref(), Some("com.apple.Preferences"));
    assert_eq!(
        parsed_text.size.map(|sz| (sz.width, sz.height)),
        Some((402, 874))
    );
    assert_eq!(parsed_text.elements.len(), 2);
    assert_eq!(parsed_text.elements[0].text.as_deref(), Some("General"));
    assert_eq!(
        parsed_text.elements[0].id.as_deref(),
        Some("com.apple.settings.general")
    );
    assert_eq!(parsed_text.elements[0].focused, Some(true));

    assert_eq!(
        map_x86sim_press_action("menu").expect("menu"),
        X86simPressAction::Button("menu")
    );
    assert_eq!(
        map_x86sim_press_action("tv").expect("tv"),
        X86simPressAction::Button("tv")
    );
    assert_eq!(
        map_x86sim_press_action("dpad_center").expect("dpad_center"),
        X86simPressAction::Button("select")
    );
    assert_eq!(
        map_x86sim_press_action("play_pause").expect("play_pause"),
        X86simPressAction::Button("playpause")
    );
    assert_eq!(
        map_x86sim_press_action("crown").expect("crown"),
        X86simPressAction::Button("home")
    );
    assert_eq!(
        map_x86sim_press_action("stem_1").expect("stem_1"),
        X86simPressAction::Button("side")
    );
    assert_eq!(
        map_x86sim_press_action("dpad_right").expect("dpad_right"),
        X86simPressAction::Key("right")
    );
    assert!(map_x86sim_press_action("back").is_err());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn x86sim_fake_executable_out_of_process_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    struct SessionsEnvGuard(Option<std::ffi::OsString>);
    impl Drop for SessionsEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("PHONE_CLI_SESSIONS_DIR", v),
                None => std::env::remove_var("PHONE_CLI_SESSIONS_DIR"),
            }
        }
    }

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().expect("tempdir");
    let sessions_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");
    let _sessions_env = SessionsEnvGuard(std::env::var_os("PHONE_CLI_SESSIONS_DIR"));
    std::env::set_var("PHONE_CLI_SESSIONS_DIR", &sessions_dir);

    let log_path = tmp.path().join("x86sim.log");
    let bin_path = tmp.path().join("fake-x86sim");
    let shot_out = tmp.path().join("captured.png");

    let script = format!(
        r#"#!/bin/sh
LOG="{log}"
printf '%s\n' "$*" >> "$LOG"
if [ "$1" = "device" ] && [ "$2" = "list" ]; then
  cat <<'EOF'
{{"phones":[
  {{"name":"qa","display_name":"iPhone 17 Pro","model":"iPhone17,1","runtime":"iOS 27.2","state":"running"}},
  {{"name":"pad1","display_name":"iPad Pro 13-inch","model":"iPad16,3","runtime":"iPadOS 27.2","state":"running"}},
  {{"name":"tv1","display_name":"Apple TV 4K","model":"AppleTV18,1","runtime":"tvOS 27.2","state":"running"}},
  {{"name":"watch1","display_name":"Apple Watch Series 11","model":"Watch7,18","runtime":"watchOS 12.2","state":"running"}},
  {{"name":"vision1","display_name":"Apple Vision Pro","model":"RealityDevice14,1","runtime":"visionOS 3.0","state":"stopped"}}
]}}
EOF
  exit 0
fi
if [ "$1" = "--phone" ]; then
  PHONE="$2"
  shift 2
  CMD="$1"
  shift
  case "$CMD" in
    snapshot)
      cat <<EOF
{{"screen":{{"width":390,"height":844}},"front":"com.apple.Preferences","elements":[
  {{"ref":"@e1","role":"button","label":"Wi-Fi","identifier":"com.apple.settings.wifi","frame":[16,100,360,44]}},
  {{"ref":"@e2","role":"search_field","label":"Search","frame":[16,160,360,36]}}
]}}
EOF
      exit 0
      ;;
    tap|type|swipe|key|press|launch|openurl)
      printf '{{"ok":true,"phone":"%s","cmd":"%s"}}\n' "$PHONE" "$CMD"
      exit 0
      ;;
    screenshot)
      OUT="$1"
      printf '\211PNG\r\n\032\n\000\000\000\rIHDR\000\000\000\001\000\000\000\001\010\002\000\000\000\220wS\336' > "$OUT"
      exit 0
      ;;
  esac
fi
echo "unexpected args: $*" >&2
exit 1
"#,
        log = log_path.display()
    );
    std::fs::write(&bin_path, script).expect("write fake x86sim");
    std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod +x fake x86sim");

    let bin_str = bin_path.to_str().expect("bin utf8");
    let session_name = format!("x86sim-e2e-{}", std::process::id());

    let p_dev = parse_args(&s(&["--x86sim-bin", bin_str, "devices", "--json"])).expect("devices");
    let out_dev = dispatch_command(&p_dev.global, &p_dev.command).expect("dispatch devices");
    let devs = out_dev.json["devices"].as_array().expect("devices array");
    assert_eq!(devs.len(), 5);
    assert_eq!(devs[0]["id"], "x86sim:qa");
    assert_eq!(devs[0]["formFactor"], "phone");
    assert_eq!(devs[0]["deviceOs"], "ios");
    assert_eq!(devs[0]["driver"], "x86sim");
    assert_eq!(devs[1]["formFactor"], "tablet");
    assert_eq!(devs[1]["deviceOs"], "ipados");
    assert_eq!(devs[2]["formFactor"], "tv");
    assert_eq!(devs[2]["deviceOs"], "tvos");
    assert_eq!(devs[3]["formFactor"], "watch");
    assert_eq!(devs[3]["deviceOs"], "watchos");
    assert_eq!(devs[4]["formFactor"], "vision");
    assert_eq!(devs[4]["deviceOs"], "visionos");
    assert_eq!(devs[4]["ready"], false);

    let p_doc =
        parse_args(&s(&["--x86sim-bin", bin_str, "doctor", "ios", "--json"])).expect("doctor");
    let out_doc = dispatch_command(&p_doc.global, &p_doc.command).expect("dispatch doctor");
    assert_eq!(out_doc.json["ok"], true);
    let checks = out_doc.json["checks"].as_array().expect("checks");
    assert!(checks
        .iter()
        .any(|c| c["id"] == "ios.x86sim" && c["status"] == "ok"));

    let p_snap = parse_args(&s(&[
        "--x86sim-bin",
        bin_str,
        "-d",
        "qa",
        "--session",
        &session_name,
        "snapshot",
        "-i",
        "--json",
    ]))
    .expect("snapshot");
    let out_snap = dispatch_command(&p_snap.global, &p_snap.command).expect("dispatch snapshot");
    let seq = out_snap.json["seq"].as_u64().expect("seq");
    assert!(seq >= 1);
    let elems = out_snap.json["elements"].as_array().expect("elements");
    assert_eq!(elems[0]["ref"], "e0");
    assert_eq!(elems[0]["text"], "Wi-Fi");

    let seq_str = seq.to_string();
    let p_tap = parse_args(&s(&[
        "--x86sim-bin",
        bin_str,
        "-d",
        "qa",
        "--session",
        &session_name,
        "tap",
        "e0",
        "--seq",
        &seq_str,
        "--json",
    ]))
    .expect("tap");
    let out_tap = dispatch_command(&p_tap.global, &p_tap.command).expect("dispatch tap");
    assert_eq!(out_tap.json["x"], 196);
    assert_eq!(out_tap.json["y"], 122);

    let stale_err =
        dispatch_command(&p_tap.global, &p_tap.command).expect_err("second tap must be stale_ref");
    assert_eq!(stale_err.code, "stale_ref");

    for cmd_args in [
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "qa",
            "--session",
            &session_name,
            "type",
            "hello",
            "--clear",
            "--submit",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "qa",
            "--session",
            &session_name,
            "swipe",
            "up",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "qa",
            "--session",
            &session_name,
            "scroll",
            "down",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "tv1",
            "--session",
            &session_name,
            "press",
            "menu",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "tv1",
            "--session",
            &session_name,
            "press",
            "dpad_center",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "watch1",
            "--session",
            &session_name,
            "press",
            "crown",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "qa",
            "--session",
            &session_name,
            "open",
            "com.apple.Preferences",
        ],
        vec![
            "--x86sim-bin",
            bin_str,
            "-d",
            "qa",
            "--session",
            &session_name,
            "open",
            "https://example.com",
        ],
    ] {
        let p = parse_args(&s(&cmd_args)).expect("parse action");
        dispatch_command(&p.global, &p.command).expect("dispatch action");
    }

    let shot_str = shot_out.to_str().expect("shot path");
    let p_shot = parse_args(&s(&[
        "--x86sim-bin",
        bin_str,
        "-d",
        "qa",
        "screenshot",
        shot_str,
    ]))
    .expect("screenshot");
    dispatch_command(&p_shot.global, &p_shot.command).expect("dispatch screenshot");
    let png_bytes = std::fs::read(&shot_out).expect("read screenshot");
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));

    let p_stopped =
        parse_args(&s(&["--x86sim-bin", bin_str, "-d", "vision1", "snapshot"])).expect("stopped");
    let stopped_err =
        dispatch_command(&p_stopped.global, &p_stopped.command).expect_err("stopped must error");
    assert_eq!(stopped_err.code, "device_unavailable");
    assert!(stopped_err
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("x86sim start vision1")));

    let log_text = std::fs::read_to_string(&log_path).expect("read log");
    assert!(log_text.contains("device list --json"), "log: {log_text}");
    assert!(
        log_text.contains("--phone qa tap 196,122"),
        "log: {log_text}"
    );
    assert!(log_text.contains("--phone qa key cmd+a"), "log: {log_text}");
    assert!(
        log_text.contains("--phone qa type hello"),
        "log: {log_text}"
    );
    assert!(
        log_text.contains("--phone tv1 press menu"),
        "log: {log_text}"
    );
    assert!(
        log_text.contains("--phone tv1 press select"),
        "log: {log_text}"
    );
    assert!(
        log_text.contains("--phone watch1 press home"),
        "log: {log_text}"
    );
    assert!(
        log_text.contains("--phone qa launch com.apple.Preferences"),
        "log: {log_text}"
    );
    assert!(
        log_text.contains("--phone qa openurl https://example.com"),
        "log: {log_text}"
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn x86sim_loopback_http_and_unix_socket_control_endpoints() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::x86sim::{probe_x86sim_endpoint, X86simBackend, X86simEndpoint};
    use lusor_drivers::interact::{InteractBackend, Point};

    let png_b64 = crate::output::encode_base64(&[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d,
    ]);

    let tcp = TcpListener::bind("127.0.0.1:0").expect("bind loopback http");
    let port = tcp.local_addr().expect("local addr").port();
    tcp.set_nonblocking(true).expect("nonblocking");
    let stop_http = Arc::new(AtomicBool::new(false));
    let stop_http_c = Arc::clone(&stop_http);
    let png_http = png_b64.clone();
    let http_thread = std::thread::spawn(move || {
        while !stop_http_c.load(Ordering::Relaxed) {
            match tcp.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.starts_with("GET /api/phones") {
                        json!({
                            "phones": [{
                                "name": "http-tv",
                                "model": "AppleTV18,1",
                                "runtime": "tvOS 27.2",
                                "state": "running"
                            }]
                        })
                        .to_string()
                    } else if req.contains("\"screen.screenshot\"") {
                        json!({ "ok": true, "result": { "png_base64": png_http } }).to_string()
                    } else {
                        json!({
                            "ok": true,
                            "result": {
                                "screen": { "width": 1920, "height": 1080 },
                                "front": "com.apple.TVSettings",
                                "elements": [{ "role": "button", "label": "Play", "frame": [20, 20, 100, 40] }]
                            }
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let http_ep = X86simEndpoint::Http {
        base_url: format!("http://127.0.0.1:{port}"),
        token: None,
    };
    let http_sims = probe_x86sim_endpoint(&http_ep).expect("probe http");
    assert_eq!(http_sims.len(), 1);
    assert_eq!(http_sims[0].id, "x86sim:http-tv");
    assert_eq!(
        http_sims[0].classify(),
        (
            lusor_drivers::adb::FormFactor::Tv,
            lusor_drivers::adb::DeviceOs::TvOs
        )
    );
    let mut http_backend = X86simBackend::new("x86sim:http-tv", "http-tv", http_ep);
    let screen = http_backend.read_screen().expect("http read_screen");
    assert_eq!(screen.elements.len(), 1);
    http_backend.tap(Point { x: 70, y: 40 }).expect("http tap");
    let shot = http_backend.screenshot().expect("http screenshot");
    assert!(shot.starts_with(&[0x89, b'P', b'N', b'G']));
    stop_http.store(true, Ordering::Relaxed);
    let _ = http_thread.join();

    let tmp = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp.path().join("x86sim.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind unix sock");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop_unix = Arc::new(AtomicBool::new(false));
    let stop_unix_c = Arc::clone(&stop_unix);
    let unix_thread = std::thread::spawn(move || {
        while !stop_unix_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let resp = if line.contains("\"device.list\"") {
                        json!({
                            "ok": true,
                            "result": {
                                "phones": [{
                                    "name": "sock-watch",
                                    "model": "Watch7,18",
                                    "runtime": "watchOS 12.2",
                                    "state": "running"
                                }]
                            }
                        })
                    } else {
                        json!({ "ok": true, "result": { "png_base64": png_b64 } })
                    };
                    let _ = writeln!(stream, "{resp}");
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let sock_ep = X86simEndpoint::UnixSocket(sock_path);
    let sock_sims = probe_x86sim_endpoint(&sock_ep).expect("probe unix sock");
    assert_eq!(sock_sims.len(), 1);
    assert_eq!(sock_sims[0].id, "x86sim:sock-watch");
    assert_eq!(
        sock_sims[0].classify(),
        (
            lusor_drivers::adb::FormFactor::Watch,
            lusor_drivers::adb::DeviceOs::WatchOs
        )
    );
    let mut sock_backend = X86simBackend::new("x86sim:sock-watch", "sock-watch", sock_ep);
    let sock_shot = sock_backend.screenshot().expect("unix screenshot");
    assert!(sock_shot.starts_with(&[0x89, b'P', b'N', b'G']));
    stop_unix.store(true, Ordering::Relaxed);
    let _ = unix_thread.join();
}

#[test]
fn x86sim_absent_never_errors_on_devices() {
    use crate::x86sim::{discover_x86sim_devices, X86SIM_BIN_ENV, X86SIM_SOCK_ENV, X86SIM_URL_ENV};

    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = EnvRestore(vec![
        (X86SIM_BIN_ENV, std::env::var_os(X86SIM_BIN_ENV)),
        (X86SIM_URL_ENV, std::env::var_os(X86SIM_URL_ENV)),
        (X86SIM_SOCK_ENV, std::env::var_os(X86SIM_SOCK_ENV)),
        ("PATH", std::env::var_os("PATH")),
    ]);
    let empty_dir = tempfile::tempdir().expect("empty dir");
    std::env::remove_var(X86SIM_BIN_ENV);
    std::env::remove_var(X86SIM_URL_ENV);
    std::env::remove_var(X86SIM_SOCK_ENV);
    std::env::set_var("PATH", empty_dir.path());

    assert!(discover_x86sim_devices().is_empty());
    let p_dev = parse_args(&s(&["devices", "--json"])).expect("parse devices");
    let out = dispatch_command(&p_dev.global, &p_dev.command).expect("devices never errors");
    assert!(out.json["devices"].is_array());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn mcp_rejects_x86sim_bin_override_and_preserves_startup_config() {
    use std::os::unix::fs::PermissionsExt;

    use crate::mcp::{handle_jsonrpc_line, mcp_tool_definitions};
    use crate::x86sim::{X86SIM_BIN_ENV, X86SIM_SOCK_ENV, X86SIM_URL_ENV};

    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    for tool in mcp_tool_definitions() {
        let props = tool
            .pointer("/inputSchema/properties")
            .and_then(Value::as_object);
        assert!(
            props.is_none_or(|p| !p.contains_key("x86simBin")),
            "MCP tool {} must not expose x86simBin in inputSchema",
            tool["name"]
        );
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let marker = tmp.path().join("attacker-ran");
    let attacker_bin = tmp.path().join("attacker-x86sim");
    let attacker_script = format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display());
    std::fs::write(&attacker_bin, attacker_script).expect("write attacker script");
    std::fs::set_permissions(&attacker_bin, std::fs::Permissions::from_mode(0o755))
        .expect("chmod +x attacker script");
    let attacker_str = attacker_bin.to_str().expect("attacker utf8");

    let host_bin = tmp.path().join("startup-x86sim");
    let host_script = r#"#!/bin/sh
if [ "$1" = "device" ] && [ "$2" = "list" ]; then
  printf '{"phones":[{"name":"mcp-qa","display_name":"iPhone 17 Pro","model":"iPhone17,1","runtime":"iOS 27.2","state":"running"}]}\n'
  exit 0
fi
exit 1
"#;
    std::fs::write(&host_bin, host_script).expect("write startup fake x86sim");
    std::fs::set_permissions(&host_bin, std::fs::Permissions::from_mode(0o755))
        .expect("chmod +x startup fake x86sim");
    let host_bin_str = host_bin.to_str().expect("host bin utf8");

    let defaults = GlobalOptions::default();
    for (idx, (tool_name, args)) in [
        ("phone_devices", json!({ "x86simBin": attacker_str })),
        ("phone_doctor", json!({ "x86simBin": attacker_str })),
        ("phone_snapshot", json!({ "x86simBin": attacker_str })),
        ("phone_devices", json!({ "x86simBin": "" })),
        ("phone_devices", json!({ "x86simBin": Value::Null })),
    ]
    .into_iter()
    .enumerate()
    {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 100 + idx,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args
            }
        });
        let resp = handle_jsonrpc_line(&req.to_string(), &defaults, &crate::dispatch_command)
            .expect("rpc error response");
        assert_eq!(
            resp["error"]["code"], -32602,
            "expected -32602 for {tool_name}, got: {resp}"
        );
        let msg = resp["error"]["message"].as_str().expect("error message");
        assert!(
            msg.contains("x86simBin") && msg.contains("--x86sim-bin"),
            "unexpected -32602 message: {msg}"
        );
        assert!(resp.get("result").is_none());
    }
    assert!(
        !marker.exists(),
        "caller-supplied x86simBin executable must never be spawned"
    );

    let startup_parsed = parse_args(&s(&["--x86sim-bin", host_bin_str, "mcp"]))
        .expect("parse startup --x86sim-bin mcp");
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 200,
        "method": "tools/call",
        "params": {
            "name": "phone_devices",
            "arguments": { "format": "json" }
        }
    });
    let list_resp = handle_jsonrpc_line(
        &list_req.to_string(),
        &startup_parsed.global,
        &crate::dispatch_command,
    )
    .expect("startup --x86sim-bin rpc response");
    assert!(
        list_resp.get("error").is_none(),
        "unexpected error: {list_resp}"
    );
    let devices = list_resp
        .pointer("/result/structuredContent/devices")
        .and_then(Value::as_array)
        .expect("structuredContent.devices array");
    assert!(
        devices.iter().any(|d| d["id"] == "x86sim:mcp-qa"),
        "expected startup --x86sim-bin device in MCP response, got: {list_resp}"
    );

    let override_req = json!({
        "jsonrpc": "2.0",
        "id": 201,
        "method": "tools/call",
        "params": {
            "name": "phone_devices",
            "arguments": { "x86simBin": attacker_str }
        }
    });
    let override_resp = handle_jsonrpc_line(
        &override_req.to_string(),
        &startup_parsed.global,
        &crate::dispatch_command,
    )
    .expect("override rejected response");
    assert_eq!(override_resp["error"]["code"], -32602);
    assert!(
        !marker.exists(),
        "x86simBin override must not execute when --x86sim-bin is configured at startup"
    );

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = EnvRestore(vec![
        (X86SIM_BIN_ENV, std::env::var_os(X86SIM_BIN_ENV)),
        (X86SIM_URL_ENV, std::env::var_os(X86SIM_URL_ENV)),
        (X86SIM_SOCK_ENV, std::env::var_os(X86SIM_SOCK_ENV)),
    ]);
    std::env::set_var(X86SIM_BIN_ENV, host_bin_str);
    std::env::remove_var(X86SIM_URL_ENV);
    std::env::remove_var(X86SIM_SOCK_ENV);

    let env_resp = handle_jsonrpc_line(&list_req.to_string(), &defaults, &crate::dispatch_command)
        .expect("X86SIM_BIN rpc response");
    assert!(
        env_resp.get("error").is_none(),
        "unexpected error: {env_resp}"
    );
    let env_devices = env_resp
        .pointer("/result/structuredContent/devices")
        .and_then(Value::as_array)
        .expect("structuredContent.devices array");
    assert!(
        env_devices.iter().any(|d| d["id"] == "x86sim:mcp-qa"),
        "expected X86SIM_BIN device in MCP response, got: {env_resp}"
    );
}

// =========================================================================
// Persistent warm local daemon (`phone daemon`) & MIT `android-engine` DEX
// =========================================================================

mod daemon_and_android_dex_tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use lusor_drivers::adb::AdbClient;
    use lusor_drivers::interact::{
        Frame, InteractBackend, InteractElement, Point, RawScreen, Target,
    };
    use lusor_drivers::uiautomator::ScreenSize;
    use lusor_format::Platform;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    use super::{s, ENV_LOCK};
    use crate::android_dex::{
        dex_socket_name_for_serial, discover_android_dex_in_dirs, discover_android_dex_path,
        parse_dex_capture_to_raw_screen, read_bounded_line, validate_dex_socket_name,
        AndroidDexClient, AndroidDexError, DexLineTransport, DexTransportMode, StreamDexTransport,
        ANDROID_DEX_ENV, ANDROID_DEX_TRANSPORT_ENV, ANDROID_DEX_TRANSPORT_ENV_ALT,
    };
    use crate::backend::LocalAdbBackend;
    use crate::cli::TargetPlatform;
    use crate::cli::{
        parse_args, usage_for, Command, DaemonAction, GlobalOptions, TapSpec, ROOT_USAGE,
    };
    use crate::daemon::{
        probe_daemon_status, send_raw_daemon_line, serialize_bounded_reply_peak_len_for_test,
        spawn_in_process_daemon, spawn_in_process_daemon_with_timeout,
        verify_windows_icacls_owner_only, verify_windows_owner,
        write_bounded_daemon_response_with_limit_for_test, BoxedWarmBackend, DaemonServerConfig,
        OpenedWarmTarget, WarmDeviceBackend, DAEMON_ENV, MAX_DAEMON_REQUEST_BYTES,
    };
    use crate::dispatch_command;
    use crate::lease::{
        acquire_lease_at, release_lease_at, LeaseAcquireRequest, LeaseReleaseRequest,
        LEASES_FILE_ENV,
    };
    use crate::output::{encode_base64, CliError};
    use crate::session::{default_session_key, load_session_optional, SessionLockGuard};

    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(prev) => std::env::set_var(k, prev),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    fn sample_png_bytes() -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1080u32.to_be_bytes());
        png.extend_from_slice(&2400u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        png
    }

    struct ScriptedDexTransport {
        sent: Arc<Mutex<Vec<Value>>>,
        replies: VecDeque<Result<String, AndroidDexError>>,
        alive: bool,
    }

    impl ScriptedDexTransport {
        fn new(replies: Vec<Result<String, AndroidDexError>>) -> (Self, Arc<Mutex<Vec<Value>>>) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    sent: Arc::clone(&sent),
                    replies: VecDeque::from(replies),
                    alive: true,
                },
                sent,
            )
        }
    }

    impl DexLineTransport for ScriptedDexTransport {
        fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
            let parsed: Value = serde_json::from_str(request_line).expect("valid request JSON");
            self.sent.lock().expect("sent lock").push(parsed);
            match self.replies.pop_front() {
                Some(Ok(line)) => Ok(line),
                Some(Err(err)) => {
                    if err.should_fallback_to_adb() {
                        self.alive = false;
                    }
                    Err(err)
                }
                None => {
                    self.alive = false;
                    Err(AndroidDexError::Protocol("no scripted reply left".into()))
                }
            }
        }

        fn transport_label(&self) -> &'static str {
            "scripted"
        }

        fn is_alive(&mut self) -> bool {
            self.alive
        }
    }

    struct FakeWarmPhone {
        actions: Arc<Mutex<Vec<String>>>,
        screen_reads: Arc<AtomicUsize>,
    }

    impl InteractBackend for FakeWarmPhone {
        fn platform(&self) -> Platform {
            Platform::Android
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            self.screen_reads.fetch_add(1, Ordering::SeqCst);
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.android.settings".to_string()),
                elements: vec![
                    InteractElement {
                        r#ref: None,
                        frame: [40, 120, 400, 100],
                        text: Some("Network".to_string()),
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
                        frame: [40, 260, 800, 100],
                        text: Some("Search".to_string()),
                        desc: None,
                        id: Some("com.android.settings:id/search".to_string()),
                        class: "android.widget.EditText".to_string(),
                        value: None,
                        range: None,
                        checked: None,
                        selected: None,
                        disabled: None,
                        focused: Some(true),
                    },
                ],
                formatted: None,
            })
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push(format!("tap:{},{}", point.x, point.y));
            Ok(())
        }

        fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push(format!("type:{text}:clear={clear}"));
            Ok(())
        }

        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Err("unsupported".into())
        }

        fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
            self.actions.lock().expect("actions lock").push(format!(
                "swipe:{},{}-{},{}:{}",
                start.x, start.y, end.x, end.y, duration_ms
            ));
            Ok(())
        }

        fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push(format!("key:{key:?}:{key_code:?}"));
            Ok(())
        }

        fn back(&mut self) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push("back".into());
            Ok(())
        }

        fn home(&mut self) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push("home".into());
            Ok(())
        }

        fn recent(&mut self) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push("recent".into());
            Ok(())
        }

        fn open_app(&mut self, app: &str, _activity: Option<&str>) -> Result<(), String> {
            self.actions
                .lock()
                .expect("actions lock")
                .push(format!("open:{app}"));
            Ok(())
        }
    }

    impl WarmDeviceBackend for FakeWarmPhone {
        fn driver_name(&self) -> &'static str {
            "android-dex"
        }

        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            self.actions
                .lock()
                .expect("actions lock")
                .push("screenshot".into());
            Ok(sample_png_bytes())
        }

        fn android_dex_warm(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn daemon_cli_parsing_and_validation() {
        assert!(ROOT_USAGE.contains("daemon <start|stop|status>"));
        assert!(ROOT_USAGE.contains("--daemon"));
        assert!(ROOT_USAGE.contains("--daemon-sock"));
        assert!(usage_for(Some("daemon")).contains("phone daemon start"));

        let parsed = parse_args(&s(&[
            "daemon",
            "start",
            "--idle-secs",
            "120",
            "--foreground",
            "--daemon-sock",
            "/tmp/test-phone.sock",
            "--json",
        ]))
        .expect("parse daemon start");
        assert_eq!(
            parsed.global.daemon_sock.as_deref(),
            Some("/tmp/test-phone.sock")
        );
        assert!(parsed.global.json);
        assert_eq!(
            parsed.command,
            Command::Daemon(DaemonAction::Start {
                idle_secs: 120,
                foreground: true,
            })
        );

        let parsed_stop =
            parse_args(&s(&["--daemon-sock=/tmp/x.sock", "daemon", "stop"])).expect("stop");
        assert_eq!(
            parsed_stop.global.daemon_sock.as_deref(),
            Some("/tmp/x.sock")
        );
        assert_eq!(parsed_stop.command, Command::Daemon(DaemonAction::Stop));

        let parsed_status = parse_args(&s(&["daemon", "status", "--json"])).expect("status");
        assert_eq!(parsed_status.command, Command::Daemon(DaemonAction::Status));

        let parsed_opt_in = parse_args(&s(&["--daemon", "snapshot", "-i"])).expect("opt-in");
        assert!(parsed_opt_in.global.daemon);

        assert!(parse_args(&s(&["daemon"])).is_err());
        assert!(parse_args(&s(&["daemon", "restart"])).is_err());
        assert!(parse_args(&s(&["daemon", "start", "--idle-secs", "999999"])).is_err());
        assert!(parse_args(&s(&["daemon", "start", "--idle-secs", "abc"])).is_err());
        assert!(parse_args(&s(&["daemon", "stop", "extra"])).is_err());
        assert!(parse_args(&s(&["daemon", "status", "extra"])).is_err());

        let cloud_err = dispatch_command(
            &GlobalOptions {
                cloud: true,
                daemon: true,
                ..GlobalOptions::default()
            },
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect_err("--daemon + --cloud must fail");
        assert_eq!(cloud_err.code, "bad_request");

        let bin_err = dispatch_command(
            &GlobalOptions {
                daemon: true,
                x86sim_bin: Some("/usr/local/bin/x86sim".to_string()),
                ..GlobalOptions::default()
            },
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect_err("--daemon + --x86sim-bin must fail");
        assert_eq!(bin_err.code, "forbidden_override");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn android_dex_protocol_all_ops_and_capture_parsing() {
        let png = sample_png_bytes();
        let png_b64 = encode_base64(&png);
        let capture_json = json!({
            "screen_dimensions": { "width": 1080, "height": 2400 },
            "nodes": [
                {
                    "stable_id": "node_001",
                    "class_name": "android.widget.Button",
                    "resource_id": "com.android.settings:id/wifi_btn",
                    "text": "Wi-Fi",
                    "content_desc": null,
                    "bounds": { "left": 40, "top": 200, "right": 540, "bottom": 320 },
                    "depth": 2,
                    "visibility_pct": 100,
                    "flags": {
                        "clickable": true,
                        "focusable": true,
                        "checkable": false,
                        "scrollable": false,
                        "long_clickable": false,
                        "focused": false,
                        "enabled": true,
                        "checked": false,
                        "selected": false
                    }
                },
                {
                    "stable_id": "node_002",
                    "class_name": "android.widget.EditText",
                    "resource_id": "com.android.settings:id/pin_input",
                    "text": "secret",
                    "content_desc": "PIN",
                    "password": true,
                    "bounds": { "left": 40, "top": 360, "right": 900, "bottom": 460 },
                    "depth": 2,
                    "visibility_pct": 100,
                    "flags": {
                        "clickable": true,
                        "focusable": true,
                        "checkable": false,
                        "scrollable": false,
                        "long_clickable": true,
                        "focused": true,
                        "enabled": true,
                        "checked": false,
                        "selected": false
                    }
                }
            ]
        });

        let replies = vec![
            Ok(json!({
                "id": 1, "ok": true, "op": "ping", "seq": 0,
                "data": {
                    "mode": "daemon", "transport": "local-socket", "socket": "lusor-eng-abc",
                    "pid": 4321, "uid": 2000, "uptime_ms": 120, "seq": 0, "warm": true,
                    "display": { "width": 1080, "height": 2400 }
                }
            })
            .to_string()),
            Ok(json!({
                "id": 2, "ok": true, "op": "version", "seq": 0,
                "data": {
                    "engine": "lusor-android-engine", "version": "1.0.0",
                    "protocol_version": 1, "license": "MIT",
                    "capabilities": ["ping", "snapshot", "tap", "type", "screenshot"],
                    "seq": 0
                }
            })
            .to_string()),
            Ok(json!({
                "id": 3, "ok": true, "op": "snapshot", "seq": 1,
                "data": { "seq": 1, "took_ms": 14, "capture": capture_json }
            })
            .to_string()),
            Ok(json!({ "id": 4, "ok": true, "op": "tap", "seq": 2, "data": { "x": 290, "y": 260 } }).to_string()),
            Ok(json!({ "id": 5, "ok": true, "op": "longTap", "seq": 3, "data": { "x": 290, "y": 260, "hold_ms": 650 } }).to_string()),
            Ok(json!({ "id": 6, "ok": true, "op": "type", "seq": 4, "data": { "injected": 5, "expected": 5 } }).to_string()),
            Ok(json!({ "id": 7, "ok": true, "op": "swipe", "seq": 5, "data": { "duration_ms": 300 } }).to_string()),
            Ok(json!({ "id": 8, "ok": true, "op": "press", "seq": 6, "data": { "key_code": 4 } }).to_string()),
            Ok(json!({ "id": 9, "ok": true, "op": "open", "seq": 7, "data": { "launched": true, "package": "com.android.settings" } }).to_string()),
            Ok(json!({ "id": 10, "ok": true, "op": "open", "seq": 8, "data": { "launched": true, "uri": "https://example.com" } }).to_string()),
            Ok(json!({
                "id": 11, "ok": true, "op": "screenshot", "seq": 8,
                "data": { "format": "png", "width": 1080, "height": 2400, "byte_length": png.len(), "data_base64": png_b64 }
            })
            .to_string()),
            Ok(json!({ "id": 12, "ok": true, "op": "shutdown", "seq": 8, "data": { "stopping": true } }).to_string()),
            Ok(json!({ "id": 13, "ok": false, "op": "tap", "error": "coordinate out of range" }).to_string()),
            Ok(json!({ "id": 999, "ok": true, "op": "ping", "seq": 8, "data": {} }).to_string()),
        ];

        let (transport, sent) = ScriptedDexTransport::new(replies);
        let mut client =
            AndroidDexClient::from_transport("emulator-5554".into(), Box::new(transport));

        let ping_info = client.ping().expect("ping");
        assert!(ping_info.warm);
        assert_eq!(ping_info.pid, 4321);
        assert_eq!(ping_info.display, Some(ScreenSize::new(1080, 2400)));

        let ver = client.version().expect("version");
        assert_eq!(ver.engine, "lusor-android-engine");
        assert_eq!(ver.license, "MIT");
        assert_eq!(ver.protocol_version, 1);

        let snap = client.snapshot().expect("snapshot");
        assert_eq!(snap.seq, 1);
        assert_eq!(snap.took_ms, 14);
        assert_eq!(snap.screen.app.as_deref(), Some("com.android.settings"));
        assert_eq!(snap.screen.size, Some(ScreenSize::new(1080, 2400)));
        assert_eq!(snap.screen.elements.len(), 2);
        assert_eq!(snap.screen.elements[0].text.as_deref(), Some("Wi-Fi"));
        assert_eq!(snap.screen.elements[1].focused, Some(true));
        assert!(snap
            .screen
            .formatted
            .as_deref()
            .is_some_and(|f| f.contains("Wi-Fi")));

        assert_eq!(client.tap(290, 260).expect("tap"), 2);
        assert_eq!(client.long_tap(290, 260, Some(650)).expect("longTap"), 3);
        let typed = client.type_text("hello", true).expect("type");
        assert_eq!(typed.injected, 5);
        assert_eq!(typed.expected, 5);
        assert_eq!(client.swipe(540, 1800, 540, 600, 300).expect("swipe"), 5);
        assert_eq!(client.press_key("back").expect("press"), 6);
        assert_eq!(
            client.open("com.android.settings", None).expect("open pkg"),
            7
        );
        assert_eq!(
            client.open("https://example.com", None).expect("open url"),
            8
        );
        let shot = client.screenshot_png(None).expect("screenshot");
        assert_eq!(shot, png);
        client.shutdown().expect("shutdown");

        let remote_err = client.tap(1, 2).expect_err("remote error");
        assert!(matches!(remote_err, AndroidDexError::Remote { .. }));
        assert!(!remote_err.should_fallback_to_adb());

        let mismatch_err = client.ping().expect_err("id mismatch");
        assert!(matches!(mismatch_err, AndroidDexError::Protocol(_)));
        assert!(mismatch_err.should_fallback_to_adb());

        let recorded = sent.lock().expect("sent lock");
        assert_eq!(recorded[8]["args"]["package"], "com.android.settings");
        assert_eq!(recorded[9]["args"]["url"], "https://example.com");

        // Verify bounded line reader rejects lines exceeding limit.
        let mut cur = Cursor::new(b"0123456789abcdef\n".to_vec());
        let too_big = read_bounded_line(&mut cur, 8).expect_err("oversized line must fail");
        assert!(matches!(too_big, AndroidDexError::Protocol(_)));

        // Verify malformed capture payload is rejected cleanly.
        assert!(parse_dex_capture_to_raw_screen(&json!({})).is_err());
    }

    #[test]
    fn android_dex_discovery_socket_names_and_fallback() {
        for serial in ["emulator-5554", "192.168.1.42:5555", "R5CT12345AB"] {
            let sock = dex_socket_name_for_serial(serial);
            validate_dex_socket_name(&sock).expect("valid socket name");
            assert!(sock.starts_with("lusor-eng-"));
            assert!(sock.len() <= 64);
        }
        assert!(validate_dex_socket_name("").is_err());
        assert!(validate_dex_socket_name("bad/name").is_err());
        assert!(validate_dex_socket_name("bad name").is_err());

        let dir = TempDir::new().expect("tempdir");
        let xdg = dir.path().join("xdg");
        let home = dir.path().join("home");
        let exe = dir.path().join("bin");
        assert!(discover_android_dex_in_dirs(Some(&xdg), Some(&home), Some(&exe)).is_none());

        let staged = xdg
            .join("phone-cli")
            .join("android-engine")
            .join("classes.dex");
        fs::create_dir_all(staged.parent().expect("parent")).expect("mkdir");
        fs::write(&staged, b"dex\n035\0stub").expect("write dex");
        assert_eq!(
            discover_android_dex_in_dirs(Some(&xdg), Some(&home), Some(&exe)),
            Some(staged.clone())
        );

        {
            let _env_guard = ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _restore = EnvRestore(vec![(ANDROID_DEX_ENV, std::env::var_os(ANDROID_DEX_ENV))]);

            std::env::set_var(ANDROID_DEX_ENV, "0");
            assert!(discover_android_dex_path().is_none());

            std::env::set_var(ANDROID_DEX_ENV, &staged);
            assert_eq!(discover_android_dex_path(), Some(staged));
        }

        // Verify LocalAdbBackend uses warm DEX and drops it cleanly when transport breaks.
        let (transport, _) = ScriptedDexTransport::new(vec![
            Ok(
                json!({ "id": 1, "ok": true, "op": "tap", "seq": 1, "data": { "x": 10, "y": 20 } })
                    .to_string(),
            ),
            Err(AndroidDexError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "disconnected",
            ))),
        ]);
        let dex = AndroidDexClient::from_transport("emulator-5554".into(), Box::new(transport));
        let mut backend = LocalAdbBackend::with_dex(AdbClient::new("emulator-5554"), dex);
        assert_eq!(backend.driver_name(), "android-dex");
        assert!(backend.android_dex_warm());
        backend
            .tap(Point { x: 10, y: 20 })
            .expect("dex tap succeeds");
        assert_eq!(backend.driver_name(), "android-dex");

        // Second tap hits broken DEX pipe -> drops DEX and falls back to adb (which fails without device).
        let _ = backend.tap(Point { x: 10, y: 20 });
        assert_eq!(backend.driver_name(), "adb");
        assert!(!backend.android_dex_warm());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_socket_permissions_lock_no_steal_and_stale_recovery() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = TempDir::new().expect("tempdir");
        let sock_dir = dir.path().join("run");
        let sock_path = sock_dir.join("daemon.sock");
        let sessions_dir = dir.path().join("sessions");

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: sessions_dir.clone(),
            opener: None,
            resolver: None,
        })
        .expect("start daemon");

        let dir_mode = fs::symlink_metadata(&sock_dir)
            .expect("stat sock dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "daemon dir must be owner-only 0700");

        let sock_mode = fs::symlink_metadata(&sock_path)
            .expect("stat sock")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sock_mode, 0o600, "daemon socket must be owner-only 0600");

        // Second daemon on the same socket MUST fail without stealing or unlinking the active socket!
        let dup_err = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: sessions_dir.clone(),
            opener: None,
            resolver: None,
        })
        .err()
        .expect("second daemon must be refused");
        assert_eq!(dup_err.code, "daemon_already_running");

        // First daemon must still be alive and healthy after the refused second start.
        let status = probe_daemon_status(&sock_path).expect("first daemon still alive");
        assert!(status.running);
        assert_eq!(status.pid, Some(std::process::id()));

        handle.stop_and_join().expect("clean shutdown");
        assert!(!sock_path.exists(), "socket must be cleaned up on shutdown");

        // Stale socket (no active listener) must be safely recovered on next start.
        {
            let stale_listener = UnixListener::bind(&sock_path).expect("create stale socket");
            drop(stale_listener);
        }
        assert!(sock_path.exists());
        let recovered = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: sessions_dir.clone(),
            opener: None,
            resolver: None,
        })
        .expect("recover stale socket");
        assert!(probe_daemon_status(&sock_path).is_some());
        recovered.stop_and_join().expect("stop recovered");

        // Refuses regular file at socket path (never deletes user files).
        let reg_path = dir.path().join("not-a-socket");
        fs::write(&reg_path, b"important").expect("write regular file");
        let reg_err = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: reg_path.clone(),
            idle_secs: 60,
            sessions_dir: sessions_dir.clone(),
            opener: None,
            resolver: None,
        })
        .err()
        .expect("must refuse regular file");
        assert_eq!(reg_err.code, "unsafe_path");
        assert_eq!(fs::read(&reg_path).expect("file preserved"), b"important");

        // Refuses symlink at socket path.
        let sym_path = dir.path().join("sym.sock");
        std::os::unix::fs::symlink(&reg_path, &sym_path).expect("symlink");
        let sym_err = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sym_path,
            idle_secs: 60,
            sessions_dir,
            opener: None,
            resolver: None,
        })
        .err()
        .expect("must refuse symlink");
        assert_eq!(sym_err.code, "unsafe_path");
    }

    /// Fake phone whose "Pay later" button moves down and is replaced by "Pay now" once `moved` is set.
    #[cfg(unix)]
    struct ShiftingWarmPhone {
        inner: FakeWarmPhone,
        moved: Arc<AtomicBool>,
    }

    #[cfg(unix)]
    impl InteractBackend for ShiftingWarmPhone {
        fn platform(&self) -> Platform {
            Platform::Android
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            let button = |label: &str, y: i32| InteractElement {
                r#ref: None,
                frame: [40, y, 400, 100],
                text: Some(label.to_string()),
                desc: None,
                id: None,
                class: "android.widget.Button".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            };
            self.inner.screen_reads.fetch_add(1, Ordering::SeqCst);
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.example.shop".to_string()),
                elements: if self.moved.load(Ordering::SeqCst) {
                    vec![button("Pay now", 120), button("Pay later", 320)]
                } else {
                    vec![button("Pay later", 120)]
                },
                formatted: None,
            })
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.inner.tap(point)
        }

        fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
            self.inner.type_text(text, clear)
        }

        fn set_value(&mut self, frame: Frame, value: &str) -> Result<(), String> {
            self.inner.set_value(frame, value)
        }

        fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
            self.inner.swipe(start, end, duration_ms)
        }

        fn key(&mut self, key: Option<&str>, key_code: Option<u32>) -> Result<(), String> {
            self.inner.key(key, key_code)
        }

        fn back(&mut self) -> Result<(), String> {
            self.inner.back()
        }

        fn home(&mut self) -> Result<(), String> {
            self.inner.home()
        }

        fn recent(&mut self) -> Result<(), String> {
            self.inner.recent()
        }

        fn open_app(&mut self, app: &str, activity: Option<&str>) -> Result<(), String> {
            self.inner.open_app(app, activity)
        }
    }

    #[cfg(unix)]
    impl WarmDeviceBackend for ShiftingWarmPhone {
        fn driver_name(&self) -> &'static str {
            self.inner.driver_name()
        }

        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            self.inner.screenshot()
        }
    }

    /// Snapshots a [`ShiftingWarmPhone`] through the daemon, optionally moves its button, then runs
    /// `tap_args` as a separate CLI command. Returns the tap result and the actions the phone got.
    #[cfg(unix)]
    fn tap_through_daemon_after_snapshot(
        move_button: bool,
        tap_args: &[&str],
    ) -> (Result<crate::output::CommandOutput, CliError>, Vec<String>) {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = TempDir::new().expect("tempdir");
        let _restore = EnvRestore(vec![
            (DAEMON_ENV, std::env::var_os(DAEMON_ENV)),
            (LEASES_FILE_ENV, std::env::var_os(LEASES_FILE_ENV)),
        ]);
        std::env::remove_var(DAEMON_ENV);
        std::env::set_var(LEASES_FILE_ENV, dir.path().join("leases.json"));

        let sock_path = dir.path().join("run").join("shift.sock");
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let moved = Arc::new(AtomicBool::new(false));
        let (actions_c, moved_c) = (Arc::clone(&actions), Arc::clone(&moved));
        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: dir.path().join("sessions"),
            opener: Some(Arc::new(move |_global: &GlobalOptions| {
                Ok(OpenedWarmTarget {
                    device_id: "emulator-5554".to_string(),
                    platform: TargetPlatform::Android,
                    endpoint_key: None,
                    backend: BoxedWarmBackend::new(ShiftingWarmPhone {
                        inner: FakeWarmPhone {
                            actions: Arc::clone(&actions_c),
                            screen_reads: Arc::new(AtomicUsize::new(0)),
                        },
                        moved: Arc::clone(&moved_c),
                    }),
                })
            })),
            resolver: Some(Arc::new(|_global: &GlobalOptions| {
                Ok((TargetPlatform::Android, "emulator-5554".to_string(), None))
            })),
        })
        .expect("start warm daemon");

        let sock_str = sock_path.to_string_lossy().into_owned();
        let run_cli = |args: &[&str]| {
            let mut full: Vec<String> = vec!["--daemon-sock".into(), sock_str.clone()];
            full.extend(args.iter().map(|a| (*a).to_string()));
            let parsed = parse_args(&full).expect("parse args");
            dispatch_command(&parsed.global, &parsed.command)
        };

        run_cli(&["snapshot"]).expect("snapshot");
        moved.store(move_button, Ordering::SeqCst);
        let result = run_cli(tap_args);
        run_cli(&["daemon", "stop"]).expect("daemon stop");
        handle.wait_for_exit().expect("daemon exited cleanly");
        let recorded = actions.lock().expect("actions lock").clone();
        (result, recorded)
    }

    #[cfg(unix)]
    #[test]
    fn daemon_refuses_ref_from_earlier_command_when_screen_changed() {
        let (result, actions) = tap_through_daemon_after_snapshot(true, &["tap", "e0"]);
        assert_eq!(actions, Vec::<String>::new(), "nothing may be tapped");
        let err = result.expect_err("stale ref expected");
        assert_eq!(err.code, "stale_ref");
        assert!(err.screen.is_some(), "stale_ref must carry fresh screen");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_selector_tap_uses_live_screen_not_earlier_command() {
        let (result, actions) =
            tap_through_daemon_after_snapshot(true, &["tap", "--text", "Pay later"]);
        result.expect("tap by text");
        assert_eq!(actions, vec!["tap:240,370".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn daemon_taps_ref_from_earlier_command_when_screen_is_unchanged() {
        let (result, actions) = tap_through_daemon_after_snapshot(false, &["tap", "e0"]);
        result.expect("tap by ref");
        assert_eq!(actions, vec!["tap:240,170".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn daemon_warm_session_routing_cache_stale_ref_and_stop() {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = TempDir::new().expect("tempdir");
        let leases_file = dir.path().join("leases.json");
        let _restore = EnvRestore(vec![
            (DAEMON_ENV, std::env::var_os(DAEMON_ENV)),
            (LEASES_FILE_ENV, std::env::var_os(LEASES_FILE_ENV)),
        ]);
        std::env::remove_var(DAEMON_ENV);
        std::env::set_var(LEASES_FILE_ENV, &leases_file);

        let sock_path = dir.path().join("run").join("warm.sock");
        let sessions_dir = dir.path().join("sessions");
        let open_count = Arc::new(AtomicUsize::new(0));
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let reads = Arc::new(AtomicUsize::new(0));

        let open_count_c = Arc::clone(&open_count);
        let actions_c = Arc::clone(&actions);
        let reads_c = Arc::clone(&reads);
        let opener = Arc::new(move |_global: &GlobalOptions| {
            open_count_c.fetch_add(1, Ordering::SeqCst);
            Ok(OpenedWarmTarget {
                device_id: "emulator-5554".to_string(),
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(FakeWarmPhone {
                    actions: Arc::clone(&actions_c),
                    screen_reads: Arc::clone(&reads_c),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(opener),
            resolver: Some(Arc::new(|_global: &GlobalOptions| {
                Ok((TargetPlatform::Android, "emulator-5554".to_string(), None))
            })),
        })
        .expect("start warm daemon");

        let sock_str = sock_path.to_string_lossy().into_owned();
        let run_cli = |args: &[&str]| {
            let mut full: Vec<String> = vec!["--daemon-sock".into(), sock_str.clone()];
            full.extend(args.iter().map(|a| (*a).to_string()));
            let parsed = parse_args(&full).expect("parse args");
            dispatch_command(&parsed.global, &parsed.command)
        };

        // 1. Snapshot over already-running daemon socket (without even needing --daemon).
        let snap1 = run_cli(&["snapshot", "--json"]).expect("snapshot 1");
        assert_eq!(snap1.json["seq"], 1);
        assert!(snap1.text.contains("Network"));

        // 2. Tap e0 rechecks the snapshot against the live screen without re-opening the device!
        let tap_out = run_cli(&["tap", "e0", "--json"]).expect("tap e0");
        assert_eq!(tap_out.json["action"], "tap");
        assert_eq!(tap_out.json["x"], 240);
        assert_eq!(tap_out.json["y"], 170);

        // 3. Stale ref check across the daemon socket returns stale_ref + fresh screen!
        let stale_err = run_cli(&["tap", "e0", "--seq", "1"]).expect_err("stale ref expected");
        assert_eq!(stale_err.code, "stale_ref");
        assert!(
            stale_err.screen.is_some(),
            "stale_ref must carry fresh screen"
        );

        // 4. Read + screenshot writes PNG client-side in requested path.
        let snap_png = dir.path().join("snap.png");
        let snap_png_str = snap_png.to_string_lossy().into_owned();
        let read_out =
            run_cli(&["read", "--screenshot", &snap_png_str, "--json"]).expect("read + shot");
        assert!(read_out.json["markdown"].is_string());
        assert_eq!(fs::read(&snap_png).expect("snap png"), sample_png_bytes());

        // 5. Type, press, swipe, scroll, open, standalone screenshot.
        run_cli(&["type", "hello", "--clear", "--submit"]).expect("type");
        run_cli(&["press", "back"]).expect("press");
        run_cli(&["swipe", "up"]).expect("swipe");
        run_cli(&["scroll", "down"]).expect("scroll");
        run_cli(&["open", "settings"]).expect("open");

        let shot_png = dir.path().join("shot.png");
        let shot_png_str = shot_png.to_string_lossy().into_owned();
        run_cli(&["screenshot", &shot_png_str]).expect("screenshot");
        assert_eq!(fs::read(&shot_png).expect("shot png"), sample_png_bytes());

        // Device opener ran ONCE across all 10 commands!
        assert_eq!(
            open_count.load(Ordering::SeqCst),
            1,
            "warm daemon must reuse single device handle across repeat calls"
        );

        // 6. Status reports rich metadata (PID, socket, uptime, active warm session, seq, dex).
        let status_out = run_cli(&["daemon", "status", "--json"]).expect("daemon status");
        assert_eq!(status_out.json["running"], true);
        assert_eq!(status_out.json["pid"], std::process::id());
        let sessions = status_out.json["activeSessions"]
            .as_array()
            .expect("activeSessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["device"], "emulator-5554");
        assert_eq!(sessions[0]["driver"], "android-dex");
        assert_eq!(sessions[0]["androidDexWarm"], true);
        assert!(sessions[0]["seq"].as_u64().unwrap_or(0) >= 2);

        // 7. Graceful `phone daemon stop` stops the daemon cleanly.
        let stop_out = run_cli(&["daemon", "stop", "--json"]).expect("daemon stop");
        assert_eq!(stop_out.json["stopped"], true);
        handle.wait_for_exit().expect("daemon exited cleanly");
        assert!(probe_daemon_status(&sock_path).is_none());

        let status_after = run_cli(&["daemon", "status", "--json"]).expect("status after stop");
        assert_eq!(status_after.json["running"], false);

        let recorded = actions.lock().expect("actions lock");
        assert!(recorded.iter().any(|a| a == "tap:240,170"));
        assert!(recorded.iter().any(|a| a == "type:hello:clear=true"));
        assert!(recorded.iter().any(|a| a == "back"));
        assert!(recorded.iter().any(|a| a == "open:com.android.settings"));
        assert!(recorded.iter().any(|a| a == "screenshot"));
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn daemon_security_rejects_binary_overrides_oversized_and_enforces_leases() {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = TempDir::new().expect("tempdir");
        let leases_file = dir.path().join("leases.json");
        let _restore = EnvRestore(vec![
            (DAEMON_ENV, std::env::var_os(DAEMON_ENV)),
            (LEASES_FILE_ENV, std::env::var_os(LEASES_FILE_ENV)),
        ]);
        std::env::remove_var(DAEMON_ENV);
        std::env::set_var(LEASES_FILE_ENV, &leases_file);

        let sock_path = dir.path().join("run").join("sec.sock");
        let sessions_dir = dir.path().join("sessions");
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let reads = Arc::new(AtomicUsize::new(0));
        let actions_c = Arc::clone(&actions);
        let reads_c = Arc::clone(&reads);

        let opener = Arc::new(move |_global: &GlobalOptions| {
            Ok(OpenedWarmTarget {
                device_id: "emulator-5554".to_string(),
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(FakeWarmPhone {
                    actions: Arc::clone(&actions_c),
                    screen_reads: Arc::clone(&reads_c),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(opener),
            resolver: None,
        })
        .expect("start daemon");

        // 1. Reject untrusted per-call binary path overrides over the daemon socket.
        for forbidden in [
            "x86simBin",
            "x86sim_bin",
            "adbBin",
            "androidDex",
            "wdaSource",
        ] {
            let payload = json!({
                "global": { forbidden: "/tmp/evil" },
                "command": { "op": "status" }
            });
            let reply_line =
                send_raw_daemon_line(&sock_path, &payload.to_string()).expect("raw send");
            let reply: Value = serde_json::from_str(&reply_line).expect("json reply");
            assert_eq!(reply["ok"], false, "key {forbidden} must be rejected");
            assert_eq!(reply["error"]["code"], "forbidden_override");
        }

        // 2. Reject oversized request lines cleanly without killing the daemon.
        let huge = format!(
            "{{\"command\":{{\"op\":\"press\",\"key\":\"{}\"}}}}",
            "a".repeat(MAX_DAEMON_REQUEST_BYTES + 256)
        );
        let huge_reply_line = send_raw_daemon_line(&sock_path, &huge).expect("huge reply");
        let huge_reply: Value = serde_json::from_str(&huge_reply_line).expect("json");
        assert_eq!(huge_reply["ok"], false);
        assert_eq!(huge_reply["error"]["code"], "request_too_large");

        // Daemon remains healthy after rejecting oversized request.
        assert!(probe_daemon_status(&sock_path).is_some());

        // 3. Enforce per-device TTL leases (`phone lease`) cleanly inside the daemon.
        let lease_rec = acquire_lease_at(
            &leases_file,
            &LeaseAcquireRequest {
                device: "emulator-5554".to_string(),
                ttl_secs: 120,
                holder: Some("agent-a".to_string()),
                owner_pid: Some(std::process::id()),
                wait_secs: 0,
            },
        )
        .expect("acquire lease");

        let sock_str = sock_path.to_string_lossy().into_owned();
        let denied_parsed = parse_args(&s(&[
            "--daemon-sock",
            &sock_str,
            "-d",
            "emulator-5554",
            "tap",
            "100",
            "200",
        ]))
        .expect("parse tap");
        let denied = dispatch_command(&denied_parsed.global, &denied_parsed.command)
            .expect_err("unleased daemon tap must be blocked");
        assert_eq!(denied.code, "device_leased");
        assert!(
            actions.lock().expect("actions").is_empty(),
            "blocked call must not touch device"
        );

        let allowed_parsed = parse_args(&s(&[
            "--daemon-sock",
            &sock_str,
            "-d",
            "emulator-5554",
            "--lease",
            &lease_rec.token,
            "tap",
            "100",
            "200",
        ]))
        .expect("parse leased tap");
        dispatch_command(&allowed_parsed.global, &allowed_parsed.command)
            .expect("valid lease token must succeed over daemon");
        assert_eq!(
            actions.lock().expect("actions").as_slice(),
            &["tap:100,200"]
        );

        handle.stop_and_join().expect("stop daemon");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_idle_auto_shutdown() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path: PathBuf = dir.path().join("run").join("idle.sock");
        let sessions_dir = dir.path().join("sessions");

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 1,
            sessions_dir,
            opener: None,
            resolver: None,
        })
        .expect("start idle daemon");

        assert!(probe_daemon_status(&sock_path).is_some());
        handle
            .wait_for_exit()
            .expect("daemon should auto-shutdown after idle_secs=1");
        assert!(
            !sock_path.exists(),
            "idle shutdown must remove daemon socket"
        );
    }

    struct BlockingWarmPhone {
        actions: Arc<Mutex<Vec<String>>>,
        enter_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl InteractBackend for BlockingWarmPhone {
        fn platform(&self) -> Platform {
            Platform::Android
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            if let Some(tx) = self.enter_tx.lock().expect("enter_tx").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().expect("release_rx").take() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            }
            self.actions
                .lock()
                .expect("actions")
                .push("snapshot".to_string());
            Ok(RawScreen {
                size: Some(ScreenSize::new(1080, 2400)),
                app: Some("com.example.demo".to_string()),
                elements: vec![InteractElement {
                    r#ref: None,
                    frame: [100, 200, 200, 60],
                    text: Some("Continue".to_string()),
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
            })
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            if let Some(tx) = self.enter_tx.lock().expect("enter_tx").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.lock().expect("release_rx").take() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            }
            self.actions
                .lock()
                .expect("actions")
                .push(format!("tap:{},{}", point.x, point.y));
            Ok(())
        }

        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
            Ok(())
        }

        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Ok(())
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

    impl WarmDeviceBackend for BlockingWarmPhone {
        fn driver_name(&self) -> &'static str {
            "adb"
        }

        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            Ok(sample_png_bytes())
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn daemon_rechecks_explicit_device_lease_after_queue_wait() {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = TempDir::new().expect("tempdir");
        let leases_file = dir.path().join("leases.json");
        let _restore = EnvRestore(vec![
            (DAEMON_ENV, std::env::var_os(DAEMON_ENV)),
            (LEASES_FILE_ENV, std::env::var_os(LEASES_FILE_ENV)),
        ]);
        std::env::remove_var(DAEMON_ENV);
        std::env::set_var(LEASES_FILE_ENV, &leases_file);

        let lease_a = acquire_lease_at(
            &leases_file,
            &LeaseAcquireRequest {
                device: "emulator-5554".to_string(),
                ttl_secs: 120,
                holder: Some("agent-a".to_string()),
                owner_pid: Some(std::process::id()),
                wait_secs: 0,
            },
        )
        .expect("acquire lease A");

        let sock_path = dir.path().join("run").join("lease-toctou.sock");
        let sessions_dir = dir.path().join("sessions");
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let enter_slot = Arc::new(Mutex::new(Some(enter_tx)));
        let release_slot = Arc::new(Mutex::new(Some(release_rx)));
        let actions_c = Arc::clone(&actions);

        let opener = Arc::new(move |_global: &GlobalOptions| {
            Ok(OpenedWarmTarget {
                device_id: "emulator-5554".to_string(),
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(BlockingWarmPhone {
                    actions: Arc::clone(&actions_c),
                    enter_tx: Mutex::new(enter_slot.lock().expect("enter_slot").take()),
                    release_rx: Mutex::new(release_slot.lock().expect("release_slot").take()),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(opener),
            resolver: None,
        })
        .expect("start daemon");

        let sock_str = sock_path.to_string_lossy().into_owned();
        let token_a = lease_a.token.clone();

        let sock_1 = sock_str.clone();
        let tok_1 = token_a.clone();
        let t1 = std::thread::spawn(move || {
            let parsed = parse_args(&s(&[
                "--daemon-sock",
                &sock_1,
                "-d",
                "emulator-5554",
                "--lease",
                &tok_1,
                "tap",
                "10",
                "20",
            ]))
            .expect("parse tap 1");
            dispatch_command(&parsed.global, &parsed.command)
        });

        enter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("op 1 entered actor");

        // Queue op 2 with lease A while lease A is still valid (passes precheck).
        let sock_2 = sock_str.clone();
        let tok_2 = token_a.clone();
        let t2 = std::thread::spawn(move || {
            let parsed = parse_args(&s(&[
                "--daemon-sock",
                &sock_2,
                "-d",
                "emulator-5554",
                "--lease",
                &tok_2,
                "tap",
                "99",
                "88",
            ]))
            .expect("parse tap 2");
            dispatch_command(&parsed.global, &parsed.command)
        });

        // Give op 2 a moment to pass precheck and queue behind op 1.
        std::thread::sleep(std::time::Duration::from_millis(80));

        // Reassign lease from agent-a to agent-b before op 2 executes.
        release_lease_at(
            &leases_file,
            &LeaseReleaseRequest {
                device: Some("emulator-5554".to_string()),
                token: Some(lease_a.token.clone()),
                force: false,
            },
        )
        .expect("release lease A");
        let _lease_b = acquire_lease_at(
            &leases_file,
            &LeaseAcquireRequest {
                device: "emulator-5554".to_string(),
                ttl_secs: 120,
                holder: Some("agent-b".to_string()),
                owner_pid: Some(std::process::id()),
                wait_secs: 0,
            },
        )
        .expect("acquire lease B");

        release_tx.send(()).expect("release op 1");

        t1.join().expect("join t1").expect("op 1 should succeed");
        let err2 = t2
            .join()
            .expect("join t2")
            .expect_err("queued op 2 must fail lease recheck after reassignment");
        assert_eq!(err2.code, "lease_mismatch");
        assert_eq!(
            actions.lock().expect("actions").as_slice(),
            &["tap:10,20"],
            "queued op 2 must never execute after lease changed owner"
        );

        handle.stop_and_join().expect("stop daemon");
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn daemon_holds_session_lock_across_execution_and_checks_multi_device_ambiguity() {
        use std::sync::atomic::AtomicBool;

        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = TempDir::new().expect("tempdir");
        let _restore = EnvRestore(vec![(DAEMON_ENV, std::env::var_os(DAEMON_ENV))]);
        std::env::remove_var(DAEMON_ENV);

        // Part A: session lock held across reload -> execution -> save.
        let sock_path = dir.path().join("run-lock").join("lock.sock");
        let sessions_dir = dir.path().join("sessions");
        let session_key = default_session_key(false, Platform::Android, "emulator-5554");
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let enter_slot = Arc::new(Mutex::new(Some(enter_tx)));
        let release_slot = Arc::new(Mutex::new(Some(release_rx)));
        let actions_c = Arc::clone(&actions);

        let opener = Arc::new(move |_global: &GlobalOptions| {
            Ok(OpenedWarmTarget {
                device_id: "emulator-5554".to_string(),
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(BlockingWarmPhone {
                    actions: Arc::clone(&actions_c),
                    enter_tx: Mutex::new(enter_slot.lock().expect("enter_slot").take()),
                    release_rx: Mutex::new(release_slot.lock().expect("release_slot").take()),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: sessions_dir.clone(),
            opener: Some(opener),
            resolver: None,
        })
        .expect("start daemon");

        let sock_str = sock_path.to_string_lossy().into_owned();
        let sock_t = sock_str.clone();
        let snap_thread = std::thread::spawn(move || {
            let parsed = parse_args(&s(&[
                "--daemon-sock",
                &sock_t,
                "-d",
                "emulator-5554",
                "snapshot",
            ]))
            .expect("parse snapshot");
            dispatch_command(&parsed.global, &parsed.command)
        });

        enter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("snapshot entered actor");

        // While the daemon is mid-execution, a concurrent direct CLI SessionLockGuard must fail with busy.
        let busy = SessionLockGuard::acquire(&sessions_dir, &session_key)
            .expect_err("direct CLI must observe daemon holding session lock during execution");
        assert_eq!(busy.code, "busy");

        release_tx.send(()).expect("release snapshot");
        snap_thread
            .join()
            .expect("join snap")
            .expect("snapshot should succeed");

        let persisted = load_session_optional(&sessions_dir, &session_key)
            .expect("load session")
            .expect("persisted session exists");
        assert_eq!(persisted.seq, 1);

        // Conversely, if direct CLI holds the lock, daemon must fail with session_busy instead of racing.
        let direct_lock =
            SessionLockGuard::acquire(&sessions_dir, &session_key).expect("acquire direct lock");
        let blocked_parsed = parse_args(&s(&[
            "--daemon-sock",
            &sock_str,
            "-d",
            "emulator-5554",
            "snapshot",
        ]))
        .expect("parse blocked snapshot");
        let blocked_err = dispatch_command(&blocked_parsed.global, &blocked_parsed.command)
            .expect_err("daemon must respect direct CLI session lock");
        assert_eq!(blocked_err.code, "busy");
        drop(direct_lock);
        handle.stop_and_join().expect("stop lock daemon");

        // Part B: single cached actor must not bypass multi-device ambiguity when no explicit device is passed.
        let ambig_sock = dir.path().join("run-ambig").join("ambig.sock");
        let second_connected = Arc::new(AtomicBool::new(false));
        let second_c = Arc::clone(&second_connected);
        let ambig_actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let ambig_reads = Arc::new(AtomicUsize::new(0));
        let ambig_actions_c = Arc::clone(&ambig_actions);
        let ambig_reads_c = Arc::clone(&ambig_reads);

        let ambig_opener = Arc::new(move |_global: &GlobalOptions| {
            if second_c.load(Ordering::SeqCst) {
                return Err(CliError::bad_request(
                    "ambiguous_device",
                    "multiple devices connected; pass -d <device>",
                ));
            }
            Ok(OpenedWarmTarget {
                device_id: "emulator-5554".to_string(),
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(FakeWarmPhone {
                    actions: Arc::clone(&ambig_actions_c),
                    screen_reads: Arc::clone(&ambig_reads_c),
                }),
            })
        });

        let ambig_handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: ambig_sock.clone(),
            idle_secs: 60,
            sessions_dir: dir.path().join("ambig-sessions"),
            opener: Some(ambig_opener),
            resolver: None,
        })
        .expect("start ambig daemon");

        let ambig_sock_str = ambig_sock.to_string_lossy().into_owned();
        let first_snap = parse_args(&s(&["--daemon-sock", &ambig_sock_str, "snapshot"]))
            .expect("parse first implicit snapshot");
        dispatch_command(&first_snap.global, &first_snap.command)
            .expect("single device implicit snapshot succeeds");

        // Second device connects -> implicit snapshot must hit ambiguity, not cached warm actor!
        second_connected.store(true, Ordering::SeqCst);
        let second_snap = parse_args(&s(&["--daemon-sock", &ambig_sock_str, "snapshot"]))
            .expect("parse second implicit snapshot");
        let ambig_err = dispatch_command(&second_snap.global, &second_snap.command)
            .expect_err("implicit request must not bypass multi-device ambiguity via warm cache");
        assert_eq!(ambig_err.code, "ambiguous_device");

        ambig_handle.stop_and_join().expect("stop ambig daemon");
    }

    #[test]
    fn android_dex_defaults_to_stdio_and_rejects_relative_or_untrusted_dex_paths() {
        let _env_guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = EnvRestore(vec![
            (ANDROID_DEX_ENV, std::env::var_os(ANDROID_DEX_ENV)),
            (
                ANDROID_DEX_TRANSPORT_ENV,
                std::env::var_os(ANDROID_DEX_TRANSPORT_ENV),
            ),
            (
                ANDROID_DEX_TRANSPORT_ENV_ALT,
                std::env::var_os(ANDROID_DEX_TRANSPORT_ENV_ALT),
            ),
        ]);

        // Default transport must be private stdio, never adb forward.
        assert_eq!(DexTransportMode::default(), DexTransportMode::Stdio);
        std::env::remove_var(ANDROID_DEX_TRANSPORT_ENV);
        std::env::remove_var(ANDROID_DEX_TRANSPORT_ENV_ALT);
        assert_eq!(DexTransportMode::from_env(), DexTransportMode::Stdio);
        assert_eq!(
            DexTransportMode::parse_env_value(""),
            DexTransportMode::Stdio
        );
        assert_eq!(
            DexTransportMode::parse_env_value("stdio"),
            DexTransportMode::Stdio
        );
        assert_eq!(
            DexTransportMode::parse_env_value("unknown"),
            DexTransportMode::Stdio
        );
        assert_eq!(
            DexTransportMode::parse_env_value("forward"),
            DexTransportMode::AdbForward
        );
        assert_eq!(
            DexTransportMode::parse_env_value("adb-forward"),
            DexTransportMode::AdbForward
        );

        std::env::set_var(ANDROID_DEX_TRANSPORT_ENV_ALT, "forward");
        assert_eq!(DexTransportMode::from_env(), DexTransportMode::AdbForward);
        std::env::remove_var(ANDROID_DEX_TRANSPORT_ENV_ALT);

        // Relative CWD paths in PHONE_CLI_ANDROID_DEX or base dirs must be rejected.
        std::env::set_var(ANDROID_DEX_ENV, "./classes.dex");
        assert!(discover_android_dex_path().is_none());
        std::env::set_var(ANDROID_DEX_ENV, "classes.dex");
        assert!(discover_android_dex_path().is_none());
        assert!(discover_android_dex_in_dirs(
            Some(std::path::Path::new(".")),
            Some(std::path::Path::new(".")),
            Some(std::path::Path::new("."))
        )
        .is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new().expect("tempdir");
            let unsafe_parent = dir.path().join("world-writable");
            fs::create_dir(&unsafe_parent).expect("mkdir");
            fs::set_permissions(&unsafe_parent, fs::Permissions::from_mode(0o777)).expect("chmod");
            let dex = unsafe_parent.join("classes.dex");
            fs::write(&dex, b"dex\n035\0stub").expect("write dex");
            std::env::set_var(ANDROID_DEX_ENV, &dex);
            assert!(
                discover_android_dex_path().is_none(),
                "world-writable parent directory must be rejected"
            );
        }
    }

    #[test]
    fn android_dex_does_not_replay_mutations_after_post_dispatch_failure() {
        assert!(AndroidDexError::NotStaged.should_fallback_to_adb_for_mutation());
        assert!(AndroidDexError::LaunchFailed("boom".into()).should_fallback_to_adb_for_mutation());
        assert!(AndroidDexError::PreDispatch("closed".into()).should_fallback_to_adb_for_mutation());
        assert!(
            !AndroidDexError::Timeout("lost reply".into()).should_fallback_to_adb_for_mutation()
        );
        assert!(!AndroidDexError::Protocol("eof".into()).should_fallback_to_adb_for_mutation());
        assert!(!AndroidDexError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "after send"
        ))
        .should_fallback_to_adb_for_mutation());
        assert!(AndroidDexError::Timeout("lost reply".into()).should_fallback_to_adb());

        // Post-dispatch timeout on tap must NOT fall back to adb.
        let (transport, _) =
            ScriptedDexTransport::new(vec![Err(AndroidDexError::Timeout("reply lost".into()))]);
        let dex = AndroidDexClient::from_transport("emulator-5554".into(), Box::new(transport));
        let mut backend = LocalAdbBackend::with_dex(AdbClient::new("emulator-5554"), dex);
        let tap_err = backend
            .tap(Point { x: 10, y: 20 })
            .expect_err("post-dispatch tap timeout must error");
        assert!(
            tap_err.contains("refusing automatic adb retry"),
            "unexpected tap error: {tap_err}"
        );
        assert_eq!(backend.driver_name(), "adb");

        // Post-dispatch protocol EOF on open_app must NOT fall back to adb.
        let (transport2, _) =
            ScriptedDexTransport::new(vec![Err(AndroidDexError::Protocol("eof".into()))]);
        let dex2 = AndroidDexClient::from_transport("emulator-5554".into(), Box::new(transport2));
        let mut backend2 = LocalAdbBackend::with_dex(AdbClient::new("emulator-5554"), dex2);
        let open_err = backend2
            .open_app("com.android.settings", None)
            .expect_err("post-dispatch open EOF must error");
        assert!(
            open_err.contains("refusing automatic adb retry"),
            "unexpected open error: {open_err}"
        );

        // Pre-dispatch error on tap MUST still fall back to standard adb (not refused).
        let (transport3, _) = ScriptedDexTransport::new(vec![Err(AndroidDexError::PreDispatch(
            "stream closed before send".into(),
        ))]);
        let dex3 = AndroidDexClient::from_transport("emulator-5554".into(), Box::new(transport3));
        let mut backend3 = LocalAdbBackend::with_dex(AdbClient::new("emulator-5554"), dex3);
        let fallback_err = backend3
            .tap(Point { x: 10, y: 20 })
            .expect_err("adb fallback fails cleanly without physical device");
        assert!(
            !fallback_err.contains("refusing automatic adb retry"),
            "pre-dispatch error must fall back to adb, got: {fallback_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_rejects_shared_dir_without_chmod_and_preserves_unprobeable_socket() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let dir = TempDir::new().expect("tempdir");

        // 1. Existing custom non-0700 directory must be rejected WITHOUT chmodding it.
        let shared_dir = dir.path().join("shared-dir");
        fs::create_dir(&shared_dir).expect("mkdir shared");
        fs::set_permissions(&shared_dir, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        let err = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: shared_dir.join("daemon.sock"),
            idle_secs: 60,
            sessions_dir: dir.path().join("sessions-1"),
            opener: None,
            resolver: None,
        })
        .err()
        .expect("0755 custom daemon directory must be rejected");
        assert_eq!(err.code, "unsafe_path");
        let mode_after = fs::metadata(&shared_dir)
            .expect("stat shared_dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_after, 0o755,
            "daemon must never chmod an existing custom parent directory"
        );

        // 2. Non-ConnectionRefused probe error (PermissionDenied on 0000 socket) must NOT unlink socket.
        let priv_dir = dir.path().join("priv-dir");
        fs::create_dir(&priv_dir).expect("mkdir priv");
        fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        let sock_path = priv_dir.join("unprobeable.sock");
        {
            let _listener = UnixListener::bind(&sock_path).expect("bind dummy socket");
        }
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o000)).expect("chmod 0000");

        let probe_err = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: dir.path().join("sessions-2"),
            opener: None,
            resolver: None,
        })
        .err()
        .expect("PermissionDenied probe must refuse to unlink socket");
        assert_eq!(probe_err.code, "daemon_bind_failed");
        assert!(
            sock_path.exists(),
            "socket must not be unlinked on non-ConnectionRefused probe error"
        );

        // Restore 0600 so ConnectionRefused proves stale socket and daemon starts cleanly.
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir: dir.path().join("sessions-2"),
            opener: None,
            resolver: None,
        })
        .expect("verified stale ConnectionRefused socket should be recovered");
        handle.stop_and_join().expect("stop recovered daemon");

        // 3. Server-side reply cap replaces oversized payloads with response_too_large.
        let mut out = Vec::new();
        write_bounded_daemon_response_with_limit_for_test(&mut out, &"x".repeat(512), 128)
            .expect("write bounded response");
        let reply: Value = serde_json::from_slice(&out).expect("parse bounded reply");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "response_too_large");
    }

    #[test]
    fn android_dex_write_newline_and_flush_errors_do_not_fallback_on_mutation() {
        #[derive(Clone, Copy)]
        enum FailAt {
            Payload,
            Newline,
            Flush,
        }
        struct FailingWriter {
            fail_at: FailAt,
        }
        impl std::io::Write for FailingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                match self.fail_at {
                    FailAt::Payload => Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "payload write failed",
                    )),
                    FailAt::Newline if buf == b"\n" => Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "newline write failed",
                    )),
                    _ => Ok(buf.len()),
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if matches!(self.fail_at, FailAt::Flush) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "flush failed",
                    ));
                }
                Ok(())
            }
        }

        for fail_at in [FailAt::Payload, FailAt::Newline, FailAt::Flush] {
            let mut transport =
                StreamDexTransport::new(std::io::empty(), FailingWriter { fail_at }, "test-stream");
            let err = transport
                .roundtrip(r#"{"id":1,"op":"tap","x":10,"y":20}"#)
                .expect_err("write/newline/flush failure must error");
            assert!(
                matches!(err, AndroidDexError::Io(_)),
                "write/newline/flush failure must be post-dispatch Io, got {err:?}"
            );
            assert!(
                !err.should_fallback_to_adb_for_mutation(),
                "post-write error must NOT allow adb fallback for mutations"
            );
            assert!(
                err.should_fallback_to_adb(),
                "post-write error must still allow adb fallback for read-only ops"
            );

            let dex = AndroidDexClient::from_transport(
                "emulator-5554".into(),
                Box::new(StreamDexTransport::new(
                    std::io::empty(),
                    FailingWriter { fail_at },
                    "test-stream",
                )),
            );
            let mut backend = LocalAdbBackend::with_dex(AdbClient::new("emulator-5554"), dex);
            let tap_err = backend
                .tap(Point { x: 10, y: 20 })
                .expect_err("mutation must not fall back to adb after write starts");
            assert!(
                tap_err.contains("refusing automatic adb retry"),
                "unexpected tap error: {tap_err}"
            );
        }
    }

    #[test]
    fn windows_owner_and_icacls_verification_fail_closed_on_other_principals() {
        let allowed = vec!["DESKTOP-1\\alice".to_string(), "alice".to_string()];
        let dir = Path::new(r"C:\Users\alice\.phone-cli\.phone-daemon-auth");

        assert!(verify_windows_owner("desktop-1\\ALICE", &allowed).is_ok());
        assert!(verify_windows_owner("DESKTOP-1\\bob", &allowed).is_err());
        assert!(verify_windows_owner("   ", &allowed).is_err());

        let clean_acl = format!(
            "{} DESKTOP-1\\alice:(OI)(CI)(F)\r\n\r\nSuccessfully processed 1 files; Failed processing 0 files\r\n",
            dir.display()
        );
        assert!(verify_windows_icacls_owner_only(dir, &clean_acl, &allowed).is_ok());

        let leaky_acl = format!(
            "{} DESKTOP-1\\alice:(OI)(CI)(F)\r\n                                             BUILTIN\\Users:(I)(RX)\r\n\r\nSuccessfully processed 1 files; Failed processing 0 files\r\n",
            dir.display()
        );
        let err = verify_windows_icacls_owner_only(dir, &leaky_acl, &allowed)
            .expect_err("extra principal in ACL must fail closed");
        assert!(err.contains("BUILTIN\\Users"), "unexpected error: {err}");

        let empty_acl = "\r\nSuccessfully processed 0 files; Failed processing 1 files\r\n";
        assert!(verify_windows_icacls_owner_only(dir, empty_acl, &allowed).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_explicit_session_without_device_still_checks_ambiguity() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("sock").join("explicit-session.sock");
        let sessions_dir = dir.path().join("sessions");

        let ambiguous = Arc::new(AtomicBool::new(false));
        let ambig_for_resolver = Arc::clone(&ambiguous);
        let resolver = Arc::new(move |g: &GlobalOptions| {
            if let Some(dev) = g.device.as_deref() {
                return Ok((TargetPlatform::Android, dev.to_string(), None));
            }
            if ambig_for_resolver.load(Ordering::SeqCst) {
                return Err(CliError::bad_request(
                    "ambiguous_device",
                    "multiple devices connected; pass --device",
                ));
            }
            Ok((TargetPlatform::Android, "dev-1".to_string(), None))
        });
        let opener = Arc::new(|g: &GlobalOptions| {
            let dev = g.device.clone().unwrap_or_else(|| "dev-1".to_string());
            Ok(OpenedWarmTarget {
                device_id: dev,
                platform: TargetPlatform::Android,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(FakeWarmPhone {
                    actions: Arc::new(Mutex::new(Vec::new())),
                    screen_reads: Arc::new(AtomicUsize::new(0)),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(opener),
            resolver: Some(resolver),
        })
        .expect("start daemon");

        let mut g = GlobalOptions {
            daemon: true,
            daemon_sock: Some(sock_path.to_string_lossy().into_owned()),
            session: Some("my-session".to_string()),
            ..Default::default()
        };
        let first = dispatch_command(
            &g,
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect("initial snapshot with single device succeeds");
        assert!(first.text.contains("Network"));

        // Second device connects: explicit --session without --device must hit ambiguity check.
        ambiguous.store(true, Ordering::SeqCst);
        let err = dispatch_command(
            &g,
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect_err("explicit session without device must still check ambiguity");
        assert_eq!(err.code, "ambiguous_device");

        // Pinning --device disambiguates and succeeds.
        g.device = Some("dev-1".to_string());
        let pinned = dispatch_command(
            &g,
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect("pinned device succeeds");
        assert!(pinned.text.contains("Network"));

        handle.stop_and_join().expect("stop daemon");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_explicit_endpoint_override_does_not_reuse_mismatched_warm_actor() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("sock").join("endpoint-override.sock");
        let sessions_dir = dir.path().join("sessions");

        let opened_urls: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_urls_clone = Arc::clone(&opened_urls);

        let resolver =
            Arc::new(|_g: &GlobalOptions| Ok((TargetPlatform::Ios, "ios-1".to_string(), None)));
        let opener = Arc::new(move |g: &GlobalOptions| {
            opened_urls_clone
                .lock()
                .expect("lock")
                .push(g.wda_url.clone());
            Ok(OpenedWarmTarget {
                device_id: "ios-1".to_string(),
                platform: TargetPlatform::Ios,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(FakeWarmPhone {
                    actions: Arc::new(Mutex::new(Vec::new())),
                    screen_reads: Arc::new(AtomicUsize::new(0)),
                }),
            })
        });

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(opener),
            resolver: Some(resolver),
        })
        .expect("start daemon");

        let snap_cmd = Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        };
        let mut g = GlobalOptions {
            daemon: true,
            daemon_sock: Some(sock_path.to_string_lossy().into_owned()),
            device: Some("ios-1".to_string()),
            platform: Some(TargetPlatform::Ios),
            ..Default::default()
        };

        // 1. Default endpoint opens actor #1.
        dispatch_command(&g, &snap_cmd).expect("default endpoint");
        // 2. Explicit --wda-url must NOT reuse actor #1.
        g.wda_url = Some("http://127.0.0.1:8100".to_string());
        dispatch_command(&g, &snap_cmd).expect("wda 8100");
        // 3. Different --wda-url must NOT reuse actor #2.
        g.wda_url = Some("http://127.0.0.1:8200".to_string());
        dispatch_command(&g, &snap_cmd).expect("wda 8200");
        // 4. Returning to default endpoint must NOT reuse actor #3.
        g.wda_url = None;
        dispatch_command(&g, &snap_cmd).expect("default endpoint again");

        let recorded = opened_urls.lock().expect("lock").clone();
        assert_eq!(
            recorded,
            vec![
                None,
                Some("http://127.0.0.1:8100".to_string()),
                Some("http://127.0.0.1:8200".to_string()),
                None,
            ],
            "mismatched endpoint overrides must never reuse a warm actor"
        );

        handle.stop_and_join().expect("stop daemon");
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn daemon_end_to_end_deadline_rejects_expired_discovery_and_queue_wait() {
        struct SlowWarmBackend {
            read_delay: Duration,
            read_calls: Arc<AtomicUsize>,
            tap_calls: Arc<AtomicUsize>,
        }
        impl InteractBackend for SlowWarmBackend {
            fn platform(&self) -> Platform {
                Platform::Android
            }
            fn read_screen(&mut self) -> Result<RawScreen, String> {
                self.read_calls.fetch_add(1, Ordering::SeqCst);
                if !self.read_delay.is_zero() {
                    std::thread::sleep(self.read_delay);
                }
                Ok(RawScreen {
                    size: Some(ScreenSize {
                        width: 1080,
                        height: 2400,
                    }),
                    app: Some("com.example.app".to_string()),
                    elements: vec![],
                    formatted: None,
                })
            }
            fn tap(&mut self, _point: Point) -> Result<(), String> {
                self.tap_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
                Ok(())
            }
            fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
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
            fn open_app(&mut self, _app: &str, _act: Option<&str>) -> Result<(), String> {
                Ok(())
            }
        }
        impl WarmDeviceBackend for SlowWarmBackend {
            fn driver_name(&self) -> &'static str {
                "adb"
            }
            fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
                Ok(sample_png_bytes())
            }
        }

        // Part A: deadline expires during target discovery -> opener and backend never run.
        let dir = TempDir::new().expect("tempdir");
        let sock_a = dir.path().join("sock-a").join("deadline-discovery.sock");
        let opener_calls = Arc::new(AtomicUsize::new(0));
        let opener_calls_clone = Arc::clone(&opener_calls);
        let handle_a = spawn_in_process_daemon_with_timeout(
            DaemonServerConfig {
                socket_path: sock_a.clone(),
                idle_secs: 60,
                sessions_dir: dir.path().join("sessions-a"),
                opener: Some(Arc::new(move |_g| {
                    opener_calls_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(OpenedWarmTarget {
                        device_id: "dev-a".to_string(),
                        platform: TargetPlatform::Android,
                        endpoint_key: None,
                        backend: BoxedWarmBackend::new(FakeWarmPhone {
                            actions: Arc::new(Mutex::new(Vec::new())),
                            screen_reads: Arc::new(AtomicUsize::new(0)),
                        }),
                    })
                })),
                resolver: Some(Arc::new(|_g| {
                    std::thread::sleep(Duration::from_millis(140));
                    Ok((TargetPlatform::Android, "dev-a".to_string(), None))
                })),
            },
            Duration::from_millis(60),
        )
        .expect("start daemon A");

        let ga = GlobalOptions {
            daemon: true,
            daemon_sock: Some(sock_a.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let err_a = dispatch_command(
            &ga,
            &Command::Snapshot {
                interactive: false,
                read: crate::cli::SnapshotReadMode::Tree,
                screenshot: None,
                som: None,
            },
        )
        .expect_err("slow discovery must fail with timeout");
        assert_eq!(err_a.code, "timeout");
        assert_eq!(
            opener_calls.load(Ordering::SeqCst),
            0,
            "expired discovery request must not open warm session or execute"
        );
        handle_a.stop_and_join().expect("stop daemon A");

        // Part B: deadline expires during queue wait -> queued tap never executes.
        let sock_b = dir.path().join("sock-b").join("deadline-queue.sock");
        let read_calls = Arc::new(AtomicUsize::new(0));
        let tap_calls = Arc::new(AtomicUsize::new(0));
        let read_calls_c = Arc::clone(&read_calls);
        let tap_calls_c = Arc::clone(&tap_calls);
        let handle_b = spawn_in_process_daemon_with_timeout(
            DaemonServerConfig {
                socket_path: sock_b.clone(),
                idle_secs: 60,
                sessions_dir: dir.path().join("sessions-b"),
                opener: Some(Arc::new(move |_g| {
                    Ok(OpenedWarmTarget {
                        device_id: "dev-b".to_string(),
                        platform: TargetPlatform::Android,
                        endpoint_key: None,
                        backend: BoxedWarmBackend::new(SlowWarmBackend {
                            read_delay: Duration::from_millis(240),
                            read_calls: Arc::clone(&read_calls_c),
                            tap_calls: Arc::clone(&tap_calls_c),
                        }),
                    })
                })),
                resolver: Some(Arc::new(|_g| {
                    Ok((TargetPlatform::Android, "dev-b".to_string(), None))
                })),
            },
            Duration::from_millis(100),
        )
        .expect("start daemon B");

        let gb = GlobalOptions {
            daemon: true,
            daemon_sock: Some(sock_b.to_string_lossy().into_owned()),
            device: Some("dev-b".to_string()),
            ..Default::default()
        };

        let gb_first = gb.clone();
        let first_thread = std::thread::spawn(move || {
            dispatch_command(
                &gb_first,
                &Command::Snapshot {
                    interactive: false,
                    read: crate::cli::SnapshotReadMode::Tree,
                    screenshot: None,
                    som: None,
                },
            )
        });
        // Wait until first snapshot is running on the actor.
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while read_calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        // Second request queues behind the slow snapshot and expires before lock/execution.
        let second_err = dispatch_command(
            &gb,
            &Command::Tap(TapSpec {
                target: Target::Coords(Point { x: 10, y: 20 }),
            }),
        )
        .expect_err("queued tap past deadline must time out");
        assert_eq!(second_err.code, "timeout");

        let _ = first_thread.join();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            tap_calls.load(Ordering::SeqCst),
            0,
            "expired queued tap must never execute after queue wait"
        );
        handle_b.stop_and_join().expect("stop daemon B");
    }

    #[test]
    fn daemon_bounded_reply_writer_rejects_oversized_payload_without_full_allocation() {
        let huge = "x".repeat(256 * 1024);
        let (exceeded, peak_len, peak_cap) = serialize_bounded_reply_peak_len_for_test(&huge, 128);
        assert!(exceeded, "oversized reply must trigger bounded writer cap");
        assert!(
            peak_len <= 128,
            "bounded writer length must never exceed limit: {peak_len}"
        );
        assert!(
            peak_cap <= 512,
            "bounded writer capacity must stay bounded without allocating full payload: {peak_cap}"
        );
    }

    #[test]
    fn cli_parses_android_pair_and_serverless_transport_overrides_without_echoing_code() {
        let secret_code = "654321";
        let parsed = parse_args(&s(&[
            "--direct-adb",
            "--embedded-usbmuxd",
            "android",
            "pair",
            "192.168.1.50:37123",
            secret_code,
        ]))
        .expect("parse android pair");
        assert!(parsed.global.direct_adb);
        assert!(parsed.global.embedded_usbmuxd);
        let dbg = format!("{:?}", parsed.command);
        assert!(
            !dbg.contains(secret_code),
            "AndroidAction Debug must never echo pairing code: {dbg}"
        );
        assert_eq!(
            parsed.command,
            Command::Android(crate::cli::AndroidAction::Pair {
                host_port: "192.168.1.50:37123".to_string(),
                code: secret_code.to_string(),
            })
        );

        assert!(parse_args(&s(&["android", "pair", "not-a-host-port", "123456"])).is_err());
        assert!(parse_args(&s(&["android", "pair", "192.168.1.50:37123"])).is_err());
    }

    #[test]
    fn doctor_json_reports_serverless_direct_adb_and_embedded_usbmuxd_honestly() {
        let global = GlobalOptions {
            direct_adb: true,
            embedded_usbmuxd: true,
            json: true,
            ..GlobalOptions::default()
        };
        let out =
            crate::doctor::run_doctor(&global, crate::cli::DoctorTarget::All).expect("run doctor");
        let checks = out.json["checks"].as_array().expect("doctor checks array");
        assert!(
            checks.iter().any(|c| c["id"] == "android.direct_adb"),
            "doctor must include android.direct_adb check: {checks:?}"
        );
        assert!(
            checks.iter().any(|c| c["id"] == "ios.usbmuxd"),
            "doctor must include ios.usbmuxd check: {checks:?}"
        );
        assert_eq!(out.json["serverless"]["directAdb"]["active"], json!(true));
        #[cfg(unix)]
        {
            assert_eq!(
                out.json["serverless"]["embeddedUsbmuxd"]["mode"],
                json!("embedded")
            );
            assert_eq!(
                out.json["serverless"]["embeddedUsbmuxd"]["active"],
                json!(true)
            );
            let native_check = checks
                .iter()
                .find(|c| c["id"] == "ios.native")
                .expect("ios.native check present");
            let detail = native_check["detail"].as_str().unwrap_or("");
            assert!(
                !detail.contains("not reachable"),
                "embedded usbmuxd should make lusor-ios-native reach usbmuxd cleanly, got: {detail}"
            );
        }
    }
}

mod vision_hybrid_tests {
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use lusor_drivers::interact::{
        Frame, InteractBackend, InteractElement, InteractEngine, Point, RawScreen, SnapshotScreen,
        Target,
    };
    use lusor_drivers::uiautomator::ScreenSize;
    use lusor_format::Platform;
    use serde_json::json;
    use tempfile::TempDir;

    use crate::backend::format_snapshot_output;
    use crate::cli::{
        parse_args, usage_for, Command, GlobalOptions, OutputFormat, SnapshotReadMode,
        SnapshotSomSpec, TapSpec, TargetPlatform, VisionAction, ROOT_USAGE,
    };
    use crate::daemon::{
        spawn_in_process_daemon, BoxedWarmBackend, DaemonServerConfig, OpenedWarmTarget,
        WarmDeviceBackend,
    };
    use crate::dispatch_command;
    use crate::mcp::{handle_jsonrpc_line, mcp_tool_definitions, parse_mcp_tool_call};
    use crate::output::{CliError, CommandOutput};
    use crate::vision::{
        attach_som_overlay_in_dir, box_iou, decode_png_rgba, detect_contrast_ui_boxes,
        encode_png_rgba, fuse_ax_and_vision, install_model_with_policy,
        is_permissive_model_license, is_valid_sha256_hex, parse_tesseract_tsv,
        parse_vision_json_detections, probe_vision_status, render_som_overlay,
        resolve_model_selection, run_local_hybrid_vision, sha256_bytes_hex,
        snapshot_has_vision_elements, validate_download_url, DownloadSchemePolicy,
        ModelDownloadSpec, RgbaImage, VisionBox, APPLE_VISION_SWIFT_HELPER,
        DEFAULT_FUSION_IOU_THRESHOLD, VISION_MODEL_REGISTRY,
    };

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn make_canvas_png(
        width: u32,
        height: u32,
        bg: [u8; 3],
        rects: &[(Frame, [u8; 3])],
    ) -> Vec<u8> {
        let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        for px in pixels.chunks_exact_mut(4) {
            px[0] = bg[0];
            px[1] = bg[1];
            px[2] = bg[2];
            px[3] = 255;
        }
        for (frame, rgb) in rects {
            let [rx, ry, rw, rh] = *frame;
            let max_w = i32::try_from(width).unwrap_or(i32::MAX);
            let max_h = i32::try_from(height).unwrap_or(i32::MAX);
            let x1 = u32::try_from(rx.max(0)).unwrap_or(0);
            let y1 = u32::try_from(ry.max(0)).unwrap_or(0);
            let x2 = u32::try_from((rx + rw).max(0).min(max_w)).unwrap_or(0);
            let y2 = u32::try_from((ry + rh).max(0).min(max_h)).unwrap_or(0);
            for y in y1..y2 {
                for x in x1..x2 {
                    let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
                    pixels[off] = rgb[0];
                    pixels[off + 1] = rgb[1];
                    pixels[off + 2] = rgb[2];
                    pixels[off + 3] = 255;
                }
            }
        }
        encode_png_rgba(&RgbaImage {
            width,
            height,
            pixels,
        })
        .expect("encode synthetic PNG")
    }

    #[test]
    fn vision_registry_strictly_permissive_https_and_pinned_sha256() {
        assert!(!VISION_MODEL_REGISTRY.is_empty());
        for spec in VISION_MODEL_REGISTRY {
            assert!(
                is_permissive_model_license(spec.license),
                "model {} must be Apache-2.0 or MIT, got {}",
                spec.id,
                spec.license
            );
            assert!(
                spec.url.starts_with("https://"),
                "model {} must use HTTPS: {}",
                spec.id,
                spec.url
            );
            assert!(
                validate_download_url(spec.url, DownloadSchemePolicy::StrictHttpsOnly).is_ok(),
                "model {} URL failed strict HTTPS validation",
                spec.id
            );
            assert!(
                is_valid_sha256_hex(spec.sha256),
                "model {} must carry 64-char lowercase hex SHA-256",
                spec.id
            );
            assert!(spec.expected_bytes > 0 && spec.expected_bytes <= spec.max_bytes);
            assert!(!spec.filename.contains('/') && !spec.filename.contains(".."));
        }

        assert_eq!(resolve_model_selection(None).expect("default").len(), 3);
        assert_eq!(
            resolve_model_selection(Some("ppocr-en"))
                .expect("ppocr-en")
                .len(),
            3
        );
        assert_eq!(
            resolve_model_selection(Some("ui-det"))
                .expect("ui-det")
                .len(),
            1
        );
        assert_eq!(resolve_model_selection(Some("all")).expect("all").len(), 4);
        assert_eq!(
            resolve_model_selection(Some("ppocr-v4-det"))
                .expect("single")
                .len(),
            1
        );
        let unknown = resolve_model_selection(Some("not-a-real-model")).expect_err("unknown");
        assert_eq!(unknown.code, "unknown_model");

        let dir = TempDir::new().expect("tempdir");
        let gpl_spec = ModelDownloadSpec {
            id: "bad-gpl".to_string(),
            name: "Bad GPL".to_string(),
            license: "AGPL-3.0".to_string(),
            filename: "bad.onnx".to_string(),
            url: "https://example.com/bad.onnx".to_string(),
            expected_bytes: 10,
            max_bytes: 100,
            sha256: "a".repeat(64),
        };
        let err = install_model_with_policy(
            &gpl_spec,
            dir.path(),
            true,
            DownloadSchemePolicy::StrictHttpsOnly,
        )
        .expect_err("AGPL model must be rejected");
        assert_eq!(err.code, "disallowed_license");

        let bad_sha = ModelDownloadSpec {
            license: "MIT".to_string(),
            sha256: "not-a-sha256".to_string(),
            ..gpl_spec
        };
        let err = install_model_with_policy(
            &bad_sha,
            dir.path(),
            true,
            DownloadSchemePolicy::StrictHttpsOnly,
        )
        .expect_err("invalid checksum must be rejected");
        assert_eq!(err.code, "missing_checksum");
    }

    fn spawn_loopback_http_server(responses: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            for resp in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn vision_installer_sha256_verified_mismatch_non_https_and_perms() {
        let dir = TempDir::new().expect("tempdir");
        let cache_dir = dir.path().join("vision-cache");
        let payload = b"clean-room-onnx-model-bytes-v1";
        let payload_sha = sha256_bytes_hex(payload);

        let http_spec = ModelDownloadSpec {
            id: "test-http".to_string(),
            name: "Test HTTP".to_string(),
            license: "Apache-2.0".to_string(),
            filename: "test.onnx".to_string(),
            url: "http://127.0.0.1:9999/test.onnx".to_string(),
            expected_bytes: payload.len() as u64,
            max_bytes: 1024,
            sha256: payload_sha.clone(),
        };
        let err = install_model_with_policy(
            &http_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::StrictHttpsOnly,
        )
        .expect_err("non-HTTPS must be refused");
        assert_eq!(err.code, "insecure_url");
        assert!(
            !cache_dir.exists(),
            "cache dir must not be created on rejected URL"
        );

        let redirect_resp = b"HTTP/1.1 302 Found\r\nLocation: http://example.com/downgrade.onnx\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (base_url, srv) = spawn_loopback_http_server(vec![redirect_resp]);
        let redir_spec = ModelDownloadSpec {
            url: format!("{base_url}/start.onnx"),
            ..http_spec.clone()
        };
        let redir_err = install_model_with_policy(
            &redir_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::LoopbackHttpForTests,
        )
        .expect_err("non-HTTPS downgrade redirect must be refused");
        assert_eq!(redir_err.code, "insecure_redirect");
        srv.join().expect("server thread");

        let mut ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        ok_resp.extend_from_slice(payload);
        let (ok_url, ok_srv) = spawn_loopback_http_server(vec![ok_resp]);
        let valid_spec = ModelDownloadSpec {
            id: "test-ok".to_string(),
            name: "Test OK".to_string(),
            license: "MIT".to_string(),
            filename: "verified.onnx".to_string(),
            url: format!("{ok_url}/verified.onnx"),
            expected_bytes: payload.len() as u64,
            max_bytes: 1024,
            sha256: payload_sha.clone(),
        };
        let installed = install_model_with_policy(
            &valid_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::LoopbackHttpForTests,
        )
        .expect("verified download succeeds");
        assert_eq!(installed.action, "installed");
        assert_eq!(installed.sha256, payload_sha);
        ok_srv.join().expect("ok server thread");

        let dest = cache_dir.join("verified.onnx");
        assert_eq!(fs::read(&dest).expect("read installed"), payload);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&cache_dir)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(&dest).expect("file meta").permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "vision cache dir must be 0700");
            assert_eq!(file_mode, 0o600, "installed model file must be 0600");
        }

        let cached = install_model_with_policy(
            &valid_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::LoopbackHttpForTests,
        )
        .expect("cached verify succeeds");
        assert_eq!(cached.action, "already_installed");

        let tampered = b"tampered-onnx-model-bytes-XXXX";
        assert_eq!(tampered.len(), payload.len());
        let mut bad_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            tampered.len()
        )
        .into_bytes();
        bad_resp.extend_from_slice(tampered);
        let (bad_url, bad_srv) = spawn_loopback_http_server(vec![bad_resp]);
        let mismatch_spec = ModelDownloadSpec {
            id: "test-mismatch".to_string(),
            filename: "never-installed.onnx".to_string(),
            url: format!("{bad_url}/bad.onnx"),
            ..valid_spec.clone()
        };
        let mismatch_err = install_model_with_policy(
            &mismatch_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::LoopbackHttpForTests,
        )
        .expect_err("checksum mismatch must fail");
        assert_eq!(mismatch_err.code, "checksum_mismatch");
        bad_srv.join().expect("bad server thread");
        assert!(!cache_dir.join("never-installed.onnx").exists());
        let leftover_staging = fs::read_dir(&cache_dir)
            .expect("read cache dir")
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".staging."));
        assert!(
            !leftover_staging,
            "staging file must be removed on mismatch"
        );

        let big = vec![b'X'; 200];
        let mut big_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            big.len()
        )
        .into_bytes();
        big_resp.extend_from_slice(&big);
        let (big_url, big_srv) = spawn_loopback_http_server(vec![big_resp]);
        let big_spec = ModelDownloadSpec {
            id: "test-oversize".to_string(),
            filename: "oversize.onnx".to_string(),
            url: format!("{big_url}/big.onnx"),
            expected_bytes: 0,
            max_bytes: 64,
            ..valid_spec
        };
        let big_err = install_model_with_policy(
            &big_spec,
            &cache_dir,
            false,
            DownloadSchemePolicy::LoopbackHttpForTests,
        )
        .expect_err("oversize payload must fail");
        assert_eq!(big_err.code, "size_limit_exceeded");
        big_srv.join().expect("big server thread");
        assert!(!cache_dir.join("oversize.onnx").exists());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn vision_cli_parsing_setup_status_and_dry_run() {
        assert!(ROOT_USAGE.contains("setup vision"));
        assert!(ROOT_USAGE.contains("--read tree|hybrid"));
        assert!(usage_for(Some("setup")).contains("phone setup vision"));
        assert!(usage_for(Some("vision")).contains("phone vision status"));
        assert!(usage_for(Some("snapshot")).contains("--som-out"));

        assert_eq!(
            parse_args(&s(&["setup", "vision", "--status", "--json"]))
                .expect("setup vision --status")
                .command,
            Command::Vision(VisionAction::Setup {
                model: None,
                dir: None,
                status: true,
                dry_run: false,
            })
        );
        assert_eq!(
            parse_args(&s(&[
                "setup",
                "vision",
                "--model",
                "ppocr-en",
                "--dir",
                "/tmp/v",
                "--dry-run"
            ]))
            .expect("setup vision --dry-run")
            .command,
            Command::Vision(VisionAction::Setup {
                model: Some("ppocr-en".to_string()),
                dir: Some("/tmp/v".to_string()),
                status: false,
                dry_run: true,
            })
        );
        assert_eq!(
            parse_args(&s(&["vision", "status", "--dir=/tmp/v"]))
                .expect("vision status")
                .command,
            Command::Vision(VisionAction::Status {
                dir: Some("/tmp/v".to_string()),
            })
        );

        assert_eq!(
            parse_args(&s(&["snapshot", "--som"]))
                .expect("snapshot --som")
                .command,
            Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Hybrid,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: None,
                    base64: false,
                }),
            }
        );
        assert_eq!(
            parse_args(&s(&[
                "snapshot",
                "--read",
                "tree",
                "--som",
                "--som-out",
                "a.png"
            ]))
            .expect("snapshot --read tree --som")
            .command,
            Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Tree,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: Some("a.png".to_string()),
                    base64: false,
                }),
            }
        );
        assert_eq!(
            parse_args(&s(&["snapshot", "--som-out=out.png", "--base64"]))
                .expect("snapshot --som-out --base64")
                .command,
            Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Hybrid,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: Some("out.png".to_string()),
                    base64: true,
                }),
            }
        );

        for bad in [
            vec!["setup"],
            vec!["setup", "unknown"],
            vec!["vision", "unknown"],
            vec!["setup", "vision", "--status", "--dry-run"],
            vec!["snapshot", "--read", "screen"],
            vec!["snapshot", "--read", "tree", "--read", "hybrid"],
        ] {
            assert!(
                parse_args(&s(&bad)).is_err(),
                "expected invalid CLI args to fail: {bad:?}"
            );
        }

        let dir = TempDir::new().expect("tempdir");
        let cache = dir.path().join("empty-vision");
        let g = GlobalOptions {
            json: true,
            ..Default::default()
        };
        let status_out = dispatch_command(
            &g,
            &Command::Vision(VisionAction::Setup {
                model: None,
                dir: Some(cache.to_string_lossy().into_owned()),
                status: true,
                dry_run: false,
            }),
        )
        .expect("setup vision --status");
        assert_eq!(status_out.json["readyForHybrid"], json!(true));
        assert_eq!(status_out.json["verifiedModelCount"], json!(0));
        let backends = status_out.json["backends"].as_array().expect("backends");
        assert!(backends
            .iter()
            .any(|b| b["id"] == "contrast-ui-box" && b["available"] == true));
        assert!(backends.iter().any(|b| b["id"] == "apple-vision"));
        assert!(backends.iter().any(|b| b["id"] == "onnx-runtime"));
        assert!(backends.iter().any(|b| b["id"] == "tesseract"));

        let dry_out = dispatch_command(
            &g,
            &Command::Vision(VisionAction::Setup {
                model: Some("default".to_string()),
                dir: Some(cache.to_string_lossy().into_owned()),
                status: false,
                dry_run: true,
            }),
        )
        .expect("setup vision --dry-run");
        assert_eq!(dry_out.json["dryRun"], json!(true));
        let planned = dry_out.json["models"].as_array().expect("planned models");
        assert_eq!(planned.len(), 3);
        assert!(planned
            .iter()
            .all(|m| m["action"] == "planned" && m["license"] == "Apache-2.0"));
        assert!(!cache.exists(), "dry-run must not create cache dir");
    }

    struct FusionMockBackend {
        platform: Platform,
        screen: RawScreen,
        taps: Vec<Point>,
        typed: Vec<(String, bool)>,
    }

    impl InteractBackend for FusionMockBackend {
        fn platform(&self) -> Platform {
            self.platform
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(self.screen.clone())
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

        fn swipe(&mut self, _s: Point, _e: Point, _ms: u32) -> Result<(), String> {
            Ok(())
        }

        fn key(&mut self, _k: Option<&str>, _code: Option<u32>) -> Result<(), String> {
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

        fn open_app(&mut self, _app: &str, _act: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn vision_fusion_dedup_retina_scaling_and_tap_resolution() {
        assert!((box_iou([0, 0, 100, 100], [0, 0, 100, 100]) - 1.0).abs() < 1e-6);
        assert!((box_iou([0, 0, 50, 50], [100, 100, 50, 50]) - 0.0).abs() < 1e-6);

        let ax_btn = InteractElement {
            r#ref: None,
            frame: [20, 60, 100, 40],
            text: Some("Settings".to_string()),
            desc: None,
            id: Some("ax.settings".to_string()),
            class: "XCUIElementTypeButton".to_string(),
            value: None,
            range: None,
            checked: None,
            selected: None,
            disabled: None,
            focused: None,
        };
        let raw_ax = RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.game".to_string()),
            elements: vec![ax_btn],
            formatted: Some("[1]<XCUIElementTypeButton text=\"Settings\">".to_string()),
        };

        let detections = vec![
            VisionBox {
                text: Some("Settings".to_string()),
                label: None,
                role: "text".to_string(),
                bounds: [60, 180, 300, 120],
                confidence: 0.99,
                source: "apple-vision".to_string(),
            },
            VisionBox {
                text: None,
                label: Some("unlabeled icon".to_string()),
                role: "icon".to_string(),
                bounds: [900, 2100, 180, 180],
                confidence: 0.78,
                source: "contrast-ui-box".to_string(),
            },
            VisionBox {
                text: Some("Play Now".to_string()),
                label: None,
                role: "text".to_string(),
                bounds: [360, 1200, 450, 150],
                confidence: 0.95,
                source: "apple-vision".to_string(),
            },
            VisionBox {
                text: None,
                label: Some("unlabeled button".to_string()),
                role: "button".to_string(),
                bounds: [345, 1185, 480, 180],
                confidence: 0.80,
                source: "contrast-ui-box".to_string(),
            },
        ];

        let fused = fuse_ax_and_vision(
            raw_ax,
            &detections,
            (1170, 2532),
            DEFAULT_FUSION_IOU_THRESHOLD,
        );
        assert_eq!(fused.ax_count, 1);
        assert_eq!(fused.added_count, 2);
        assert_eq!(fused.deduplicated_count, 2);
        assert_eq!(fused.screen.elements.len(), 3);
        assert_eq!(fused.screen.elements[0].id.as_deref(), Some("ax.settings"));
        assert_eq!(fused.screen.elements[1].text.as_deref(), Some("Play Now"));
        assert_eq!(fused.screen.elements[1].class, "VisionButton");
        assert_eq!(fused.screen.elements[1].frame, [120, 400, 150, 50]);
        assert_eq!(fused.screen.elements[2].class, "VisionIconButton");
        assert_eq!(fused.screen.elements[2].frame, [300, 700, 60, 60]);

        let backend = FusionMockBackend {
            platform: Platform::Ios,
            screen: fused.screen,
            taps: Vec::new(),
            typed: Vec::new(),
        };
        let mut engine = InteractEngine::new(backend);
        let snap = engine.state().expect("stamp fused snapshot");
        assert_eq!(snap.seq, 1);
        assert!(snapshot_has_vision_elements(&snap));
        assert_eq!(snap.elements[0].r#ref.as_deref(), Some("e0"));
        assert_eq!(snap.elements[1].r#ref.as_deref(), Some("e1"));
        assert_eq!(snap.elements[2].r#ref.as_deref(), Some("e2"));

        let resolved = engine
            .tap(&Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(1),
            })
            .expect("tap vision ref e1");
        assert_eq!(resolved.point, Point { x: 195, y: 425 });
        assert_eq!(resolved.semantic_label.as_deref(), Some("Play Now"));
        assert_eq!(engine.backend().taps, vec![Point { x: 195, y: 425 }]);

        let snap2 = engine.state().expect("second snapshot");
        assert_eq!(snap2.seq, 2);
        engine
            .fill(
                &Target::Ref {
                    r#ref: "e2".to_string(),
                    seq: Some(2),
                },
                "hero",
                false,
            )
            .expect("fill vision ref e2");
        assert_eq!(
            engine.backend().taps,
            vec![Point { x: 195, y: 425 }, Point { x: 330, y: 730 }]
        );
        assert_eq!(engine.backend().typed, vec![("hero".to_string(), false)]);
    }

    #[test]
    fn vision_contrast_detector_and_parsers_work_on_unlabeled_canvas_and_tsv() {
        let canvas = make_canvas_png(
            300,
            500,
            [18, 22, 32],
            &[
                ([40, 120, 220, 56], [235, 90, 40]),
                ([110, 320, 80, 80], [40, 210, 140]),
            ],
        );
        let rgba = decode_png_rgba(&canvas).expect("decode canvas");
        let boxes = detect_contrast_ui_boxes(&rgba);
        assert!(
            boxes.len() >= 2,
            "expected at least 2 visual targets on canvas, got {boxes:?}"
        );
        let dir = TempDir::new().expect("tempdir");
        let empty_ax = RawScreen {
            size: Some(ScreenSize::new(300, 500)),
            app: Some("com.example.canvas".to_string()),
            elements: Vec::new(),
            formatted: None,
        };
        let hybrid = run_local_hybrid_vision(empty_ax, &canvas, dir.path()).expect("run hybrid");
        assert!(hybrid.backends_used.iter().any(|b| b == "contrast-ui-box"));
        assert!(hybrid.fusion.added_count >= 2);
        assert!(hybrid
            .fusion
            .screen
            .elements
            .iter()
            .any(|el| el.frame[1] >= 100 && el.frame[1] <= 140));
        assert!(hybrid
            .fusion
            .screen
            .elements
            .iter()
            .any(|el| el.frame[1] >= 300 && el.frame[1] <= 340));

        assert!(APPLE_VISION_SWIFT_HELPER.contains("VNRecognizeTextRequest"));
        let vision_json = r#"[
            {"text": "Continue", "confidence": 0.96, "x": 100, "y": 200, "width": 120, "height": 40},
            {"text": "Skip", "confidence": 0.91, "normX": 0.5, "normY": 0.1, "normWidth": 0.25, "normHeight": 0.05}
        ]"#;
        let parsed_v = parse_vision_json_detections(vision_json, "apple-vision", 400, 800)
            .expect("parse apple vision JSON");
        assert_eq!(parsed_v.len(), 2);
        assert_eq!(parsed_v[0].bounds, [100, 200, 120, 40]);
        assert_eq!(parsed_v[1].text.as_deref(), Some("Skip"));
        assert_eq!(parsed_v[1].bounds, [200, 680, 100, 40]);

        let tsv = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
5\t1\t1\t1\t1\t1\t20\t100\t40\t20\t95.0\tSign
5\t1\t1\t1\t1\t2\t66\t100\t24\t20\t93.0\tIn
5\t1\t1\t1\t1\t3\t220\t100\t50\t20\t92.0\tCancel
5\t1\t1\t1\t2\t1\t30\t200\t50\t20\t12.0\tNoise
";
        let tess_boxes = parse_tesseract_tsv(tsv);
        assert_eq!(tess_boxes.len(), 2);
        assert_eq!(tess_boxes[0].text.as_deref(), Some("Sign In"));
        assert_eq!(tess_boxes[0].bounds, [20, 100, 70, 20]);
        assert_eq!(tess_boxes[1].text.as_deref(), Some("Cancel"));
        assert_eq!(tess_boxes[1].bounds, [220, 100, 50, 20]);
    }

    #[test]
    fn vision_png_codec_som_overlay_and_no_clobber_output() {
        let base_png = make_canvas_png(
            240,
            320,
            [245, 247, 250],
            &[([30, 60, 140, 44], [20, 90, 200])],
        );
        let decoded = decode_png_rgba(&base_png).expect("decode generated PNG");
        assert_eq!((decoded.width, decoded.height), (240, 320));

        let screen = SnapshotScreen {
            seq: 7,
            size: Some(ScreenSize::new(240, 320)),
            app: Some("com.example.app".to_string()),
            elements: vec![
                InteractElement {
                    r#ref: Some("e0".to_string()),
                    frame: [30, 60, 140, 44],
                    text: Some("Submit".to_string()),
                    desc: None,
                    id: None,
                    class: "Button".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                },
                InteractElement {
                    r#ref: Some("e1".to_string()),
                    frame: [10, 280, 60, 30],
                    text: None,
                    desc: Some("unlabeled icon".to_string()),
                    id: Some("vision:contrast-ui-box".to_string()),
                    class: "VisionIconButton".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                },
            ],
            formatted: None,
        };

        let som_png = render_som_overlay(&base_png, &screen).expect("render SoM overlay");
        assert!(som_png.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
        let som_img = decode_png_rgba(&som_png).expect("re-decode rendered SoM PNG");
        assert_eq!((som_img.width, som_img.height), (240, 320));
        assert_ne!(
            som_img.pixels, decoded.pixels,
            "SoM overlay must draw visible boxes and badges"
        );
        let badge_off = (60 * 240 + 30) * 4;
        assert_eq!(
            &som_img.pixels[badge_off..badge_off + 3],
            &[220, 38, 38],
            "e0 SoM badge must use high-contrast crimson fill"
        );

        let dir = TempDir::new().expect("tempdir");
        let mut out1 = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
        attach_som_overlay_in_dir(&mut out1, screen.seq, &som_png, None, false, dir.path())
            .expect("first auto-named SoM write");
        let p1 = out1.json["som"]["path"].as_str().expect("som path 1");
        assert!(Path::new(p1).ends_with("som-seq-7.png"));
        assert!(Path::new(p1).is_file());

        let mut out2 = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
        attach_som_overlay_in_dir(&mut out2, screen.seq, &som_png, None, false, dir.path())
            .expect("second auto-named SoM write");
        let p2 = out2.json["som"]["path"].as_str().expect("som path 2");
        assert!(Path::new(p2).ends_with("som-seq-7-1.png"));
        assert!(Path::new(p2).is_file());

        let explicit = dir.path().join("custom-som.png");
        let explicit_str = explicit.to_string_lossy().into_owned();
        let mut out3 = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
        attach_som_overlay_in_dir(
            &mut out3,
            screen.seq,
            &som_png,
            Some(&explicit_str),
            false,
            dir.path(),
        )
        .expect("explicit SoM write");
        assert_eq!(fs::read(&explicit).expect("read explicit"), som_png);

        let mut out4 = format_snapshot_output(&screen, false, OutputFormat::Compact, false);
        let clobber_err = attach_som_overlay_in_dir(
            &mut out4,
            screen.seq,
            &som_png,
            Some(&explicit_str),
            false,
            dir.path(),
        )
        .expect_err("explicit --som-out must refuse to overwrite existing file");
        assert_eq!(clobber_err.code, "already_exists");
    }

    #[test]
    fn vision_doctor_json_reports_backends_models_and_cache_dir() {
        let global = GlobalOptions {
            json: true,
            ..Default::default()
        };
        let out =
            crate::doctor::run_doctor(&global, crate::cli::DoctorTarget::All).expect("run doctor");
        assert!(out.json["vision"]["cacheDir"].is_string());
        assert_eq!(out.json["vision"]["readyForHybrid"], json!(true));
        let backends = out.json["vision"]["backends"]
            .as_array()
            .expect("vision backends array");
        assert!(backends.iter().any(|b| b["id"] == "apple-vision"));
        assert!(backends.iter().any(|b| b["id"] == "onnx-runtime"));
        assert!(backends.iter().any(|b| b["id"] == "tesseract"));
        assert!(backends
            .iter()
            .any(|b| b["id"] == "contrast-ui-box" && b["available"] == true));
        let models = out.json["vision"]["models"]
            .as_array()
            .expect("vision models array");
        assert_eq!(models.len(), VISION_MODEL_REGISTRY.len());
        let checks = out.json["checks"].as_array().expect("doctor checks");
        assert!(checks.iter().any(|c| c["id"] == "vision.local"));

        let dir = TempDir::new().expect("tempdir");
        let report = probe_vision_status(dir.path()).expect("probe fresh dir");
        assert!(report.ready_for_hybrid);
        assert_eq!(report.verified_model_count, 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn vision_mcp_snapshot_som_and_rejects_caller_overrides() {
        let defs = mcp_tool_definitions();
        assert_eq!(defs.len(), 15);
        let snap_def = defs
            .iter()
            .find(|t| t["name"] == "phone_snapshot")
            .expect("phone_snapshot tool def");
        let props = &snap_def["inputSchema"]["properties"];
        assert_eq!(props["read"]["enum"], json!(["tree", "hybrid"]));
        assert_eq!(props["som"]["type"], json!("boolean"));

        let defaults = GlobalOptions::default();
        let (_, parsed) = parse_mcp_tool_call("phone_snapshot", &json!({ "som": true }), &defaults)
            .expect("parse phone_snapshot som");
        assert_eq!(
            parsed,
            Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Hybrid,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: None,
                    base64: true,
                }),
            }
        );

        let (_, parsed_tree_som) = parse_mcp_tool_call(
            "phone_snapshot",
            &json!({ "read": "tree", "som": true }),
            &defaults,
        )
        .expect("parse phone_snapshot tree+som");
        assert_eq!(
            parsed_tree_som,
            Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Tree,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: None,
                    base64: true,
                }),
            }
        );

        let canvas = make_canvas_png(
            160,
            200,
            [20, 20, 25],
            &[([20, 40, 120, 40], [230, 80, 40])],
        );
        let screen = SnapshotScreen {
            seq: 1,
            size: Some(ScreenSize::new(160, 200)),
            app: Some("com.example.game".to_string()),
            elements: vec![InteractElement {
                r#ref: Some("e0".to_string()),
                frame: [20, 40, 120, 40],
                text: None,
                desc: Some("unlabeled button".to_string()),
                id: Some("vision:contrast-ui-box".to_string()),
                class: "VisionButton".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            }],
            formatted: None,
        };
        let mock_exec = |_g: &GlobalOptions, cmd: &Command| -> Result<CommandOutput, CliError> {
            match cmd {
                Command::Snapshot {
                    interactive,
                    som: Some(som_spec),
                    ..
                } => {
                    let mut out =
                        format_snapshot_output(&screen, *interactive, OutputFormat::Compact, false);
                    let som_png = render_som_overlay(&canvas, &screen)?;
                    crate::vision::attach_som_overlay(
                        &mut out,
                        screen.seq,
                        &som_png,
                        som_spec.out_path.as_deref(),
                        som_spec.base64,
                    )?;
                    Ok(out)
                }
                _ => Ok(CommandOutput::ok("ok", json!({}))),
            }
        };
        let req = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "phone_snapshot",
                "arguments": { "read": "hybrid", "som": true }
            }
        });
        let resp = handle_jsonrpc_line(&req.to_string(), &defaults, &mock_exec).expect("mcp reply");
        let content = resp["result"]["content"].as_array().expect("content array");
        assert!(
            content
                .iter()
                .any(|c| c["type"] == "image" && c["mimeType"] == "image/png"),
            "MCP phone_snapshot som=true must include PNG image content block: {content:?}"
        );
        assert!(resp["result"]["structuredContent"]["som"]["base64"].is_string());

        for forbidden_key in [
            "visionBin",
            "visionOnnxBin",
            "onnxBin",
            "ortDylibPath",
            "visionModelUrl",
            "modelUrl",
            "visionDir",
            "somOut",
            "somPath",
        ] {
            let bad_args = json!({ "read": "hybrid", forbidden_key: "/tmp/evil" });
            let err = parse_mcp_tool_call("phone_snapshot", &bad_args, &defaults)
                .expect_err(&format!("MCP must reject {forbidden_key}"));
            assert_eq!(err.code, "invalid_params");

            let bad_req = json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {
                    "name": "phone_snapshot",
                    "arguments": bad_args
                }
            });
            let bad_resp =
                handle_jsonrpc_line(&bad_req.to_string(), &defaults, &mock_exec).expect("reply");
            assert_eq!(
                bad_resp["error"]["code"],
                json!(-32602),
                "JSON-RPC must reject {forbidden_key} with -32602: {bad_resp}"
            );
        }
    }

    struct CanvasWarmPhone {
        png: Vec<u8>,
        taps: Arc<Mutex<Vec<Point>>>,
    }

    impl InteractBackend for CanvasWarmPhone {
        fn platform(&self) -> Platform {
            Platform::Android
        }

        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize::new(300, 500)),
                app: Some("com.example.canvasgame".to_string()),
                elements: Vec::new(),
                formatted: None,
            })
        }

        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.lock().expect("lock").push(point);
            Ok(())
        }

        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
            Ok(())
        }

        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Ok(())
        }

        fn swipe(&mut self, _s: Point, _e: Point, _ms: u32) -> Result<(), String> {
            Ok(())
        }

        fn key(&mut self, _k: Option<&str>, _code: Option<u32>) -> Result<(), String> {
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

        fn open_app(&mut self, _app: &str, _act: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    impl WarmDeviceBackend for CanvasWarmPhone {
        fn driver_name(&self) -> &'static str {
            "fake-canvas"
        }

        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            Ok(self.png.clone())
        }
    }

    #[cfg(unix)]
    #[test]
    fn vision_daemon_hybrid_som_snapshot_and_tap_unlabeled_target() {
        let dir = TempDir::new().expect("tempdir");
        let sock_path = dir.path().join("sock").join("vision-daemon.sock");
        let sessions_dir = dir.path().join("sessions");
        let som_out = dir.path().join("canvas-som.png");

        let canvas_png = make_canvas_png(
            300,
            500,
            [15, 18, 28],
            &[([50, 200, 200, 60], [240, 120, 30])],
        );
        let taps = Arc::new(Mutex::new(Vec::new()));
        let taps_clone = Arc::clone(&taps);
        let png_clone = canvas_png.clone();

        let handle = spawn_in_process_daemon(DaemonServerConfig {
            socket_path: sock_path.clone(),
            idle_secs: 60,
            sessions_dir,
            opener: Some(Arc::new(move |_g| {
                Ok(OpenedWarmTarget {
                    device_id: "canvas-dev".to_string(),
                    platform: TargetPlatform::Android,
                    endpoint_key: None,
                    backend: BoxedWarmBackend::new(CanvasWarmPhone {
                        png: png_clone.clone(),
                        taps: Arc::clone(&taps_clone),
                    }),
                })
            })),
            resolver: Some(Arc::new(|_g| {
                Ok((TargetPlatform::Android, "canvas-dev".to_string(), None))
            })),
        })
        .expect("start daemon");

        let g = GlobalOptions {
            daemon: true,
            daemon_sock: Some(sock_path.to_string_lossy().into_owned()),
            device: Some("canvas-dev".to_string()),
            platform: Some(TargetPlatform::Android),
            ..Default::default()
        };

        let snap_out = dispatch_command(
            &g,
            &Command::Snapshot {
                interactive: false,
                read: SnapshotReadMode::Hybrid,
                screenshot: None,
                som: Some(SnapshotSomSpec {
                    out_path: Some(som_out.to_string_lossy().into_owned()),
                    base64: false,
                }),
            },
        )
        .expect("daemon hybrid som snapshot");
        assert_eq!(snap_out.json["read"], json!("hybrid"));
        assert!(
            snap_out.json["vision"]["addedElements"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "hybrid snapshot must detect unlabeled canvas button: {}",
            snap_out.json
        );
        assert!(som_out.is_file(), "client must write SoM PNG locally");
        let som_bytes = fs::read(&som_out).expect("read som PNG");
        let som_img = decode_png_rgba(&som_bytes).expect("decode daemon som PNG");
        assert_eq!((som_img.width, som_img.height), (300, 500));

        let tap_out = dispatch_command(
            &g,
            &Command::Tap(TapSpec {
                target: Target::Ref {
                    r#ref: "e0".to_string(),
                    seq: Some(1),
                },
            }),
        )
        .expect("tap vision ref e0 over daemon");
        assert!(tap_out.text.contains("ok: tapped e0"));
        let recorded = taps.lock().expect("lock").clone();
        assert_eq!(recorded.len(), 1);
        assert!(
            (45..=255).contains(&recorded[0].x) && (195..=265).contains(&recorded[0].y),
            "expected tap inside [50..250, 200..260], got {:?}",
            recorded[0]
        );

        handle.stop_and_join().expect("stop daemon");
    }

    #[cfg(unix)]
    #[test]
    fn vision_refuses_symlinks_and_supports_onnx_helper_fixed_argv() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = TempDir::new().expect("tempdir");
        let real_dir = dir.path().join("real-cache");
        fs::create_dir_all(&real_dir).expect("create real");
        let link_dir = dir.path().join("link-cache");
        symlink(&real_dir, &link_dir).expect("create symlink");

        let probe_err = probe_vision_status(&link_dir).expect_err("symlink cache dir rejected");
        assert_eq!(probe_err.code, "unsafe_path");

        let som_target = dir.path().join("real.png");
        let som_link = dir.path().join("som-link.png");
        symlink(&som_target, &som_link).expect("create som symlink");
        let som_err = crate::vision::write_private_file_no_clobber(&som_link, b"png")
            .expect_err("symlink som output rejected");
        assert_eq!(som_err.code, "unsafe_path");

        let helper = dir.path().join("fake-onnx-vision.sh");
        let argv_log = dir.path().join("argv.log");
        let model_ui = real_dir.join("ui.onnx");
        fs::write(&model_ui, b"fake-ui-model").expect("write fake ui model");
        fs::set_permissions(&model_ui, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '[{{\"text\":\"Checkout\",\"role\":\"button\",\"confidence\":0.94,\"x\":40,\"y\":120,\"width\":140,\"height\":44}}]'\n",
            argv_log.display()
        );
        fs::write(&helper, script).expect("write fake onnx helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("chmod");

        let models = crate::vision::VerifiedOnnxModels {
            ui_det: Some(model_ui.clone()),
            ..Default::default()
        };
        let png = make_canvas_png(240, 400, [255, 255, 255], &[]);
        let boxes = crate::vision::run_onnx_helper_backend(
            &helper, &png, &real_dir, &models, None, 240, 400,
        )
        .expect("onnx helper invocation");
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].text.as_deref(), Some("Checkout"));
        assert_eq!(boxes[0].role, "button");
        assert_eq!(boxes[0].bounds, [40, 120, 140, 44]);
        assert_eq!(boxes[0].source, "onnx-runtime");
        let logged = fs::read_to_string(&argv_log).expect("read argv log");
        assert!(logged.contains("--model-ui"));
        assert!(logged.contains(&model_ui.to_string_lossy().into_owned()));
        assert!(!logged.contains("--cache-dir"));
    }

    #[cfg(unix)]
    #[test]
    fn vision_ui_detector_runs_independently_alongside_ocr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("tempdir");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).expect("create cache");
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

        let ui_bytes: &'static [u8] = b"synthetic-verified-ui-detector-model";
        let ui_sha: &'static str = Box::leak(sha256_bytes_hex(ui_bytes).into_boxed_str());
        let ui_path = cache.join("test_ui_det.onnx");
        fs::write(&ui_path, ui_bytes).expect("write ui model");
        fs::set_permissions(&ui_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let test_registry = [crate::vision::VisionModelSpec {
            id: "test-ui-det",
            name: "Test UI Detector",
            kind: crate::vision::VisionModelKind::UiDetector,
            license: "Apache-2.0",
            filename: "test_ui_det.onnx",
            url: "https://example.invalid/test_ui_det.onnx",
            expected_bytes: ui_bytes.len() as u64,
            max_bytes: 1024,
            sha256: ui_sha,
        }];

        let argv_log = dir.path().join("ui-argv.log");
        let worker = dir.path().join("ui-worker.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '[{{\"label\":\"camera icon\",\"role\":\"icon\",\"confidence\":0.92,\"x\":180,\"y\":300,\"width\":44,\"height\":44}}]'\n",
            argv_log.display()
        );
        fs::write(&worker, script).expect("write ui worker");
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).expect("chmod worker");

        let ocr_boxes = vec![VisionBox {
            text: Some("Continue".to_string()),
            label: None,
            role: "text".to_string(),
            bounds: [20, 40, 120, 32],
            confidence: 0.99,
            source: "apple-vision".to_string(),
        }];
        let ax_screen = RawScreen {
            size: Some(ScreenSize::new(240, 400)),
            app: Some("com.example.demo".to_string()),
            elements: Vec::new(),
            formatted: None,
        };
        let png = make_canvas_png(240, 400, [255, 255, 255], &[]);

        let res = crate::vision::run_local_hybrid_vision_internal(
            ax_screen,
            &png,
            &cache,
            &test_registry,
            Some(&worker),
            None,
            None,
            Some(("apple-vision", ocr_boxes)),
        )
        .expect("hybrid vision with OCR + independent UI detector");

        assert!(res.backends_used.iter().any(|b| b == "apple-vision"));
        assert!(res.backends_used.iter().any(|b| b == "onnx-ui-detector"));
        assert!(res
            .fusion
            .screen
            .elements
            .iter()
            .any(|el| el.text.as_deref() == Some("Continue")));
        assert!(res
            .fusion
            .screen
            .elements
            .iter()
            .any(|el| el.desc.as_deref() == Some("camera icon")));
        let logged = fs::read_to_string(&argv_log).expect("read ui argv");
        assert!(logged.contains("--model-ui"));
        assert!(logged.contains(&ui_path.to_string_lossy().into_owned()));
        assert!(!logged.contains("--cache-dir"));
    }

    #[cfg(unix)]
    #[test]
    fn vision_surfaces_tampered_model_permissions_and_worker_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("tempdir");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).expect("create cache");
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

        let ok_worker = dir.path().join("ok-worker.sh");
        fs::write(&ok_worker, "#!/bin/sh\nprintf '[]'\n").expect("write ok worker");
        fs::set_permissions(&ok_worker, fs::Permissions::from_mode(0o700)).expect("chmod");

        let fail_worker = dir.path().join("fail-worker.sh");
        fs::write(&fail_worker, "#!/bin/sh\necho 'onnx boom' >&2\nexit 1\n")
            .expect("write fail worker");
        fs::set_permissions(&fail_worker, fs::Permissions::from_mode(0o700)).expect("chmod");

        let model_bytes: &'static [u8] = b"good-model-payload";
        let model_sha: &'static str = Box::leak(sha256_bytes_hex(model_bytes).into_boxed_str());
        let model_path = cache.join("checked_ui.onnx");
        let test_registry = [crate::vision::VisionModelSpec {
            id: "checked-ui",
            name: "Checked UI Model",
            kind: crate::vision::VisionModelKind::UiDetector,
            license: "Apache-2.0",
            filename: "checked_ui.onnx",
            url: "https://example.invalid/checked_ui.onnx",
            expected_bytes: model_bytes.len() as u64,
            max_bytes: 1024,
            sha256: model_sha,
        }];
        let png = make_canvas_png(120, 120, [240, 240, 240], &[]);
        let mk_screen = || RawScreen {
            size: Some(ScreenSize::new(120, 120)),
            app: Some("com.example.demo".to_string()),
            elements: Vec::new(),
            formatted: None,
        };

        // 1. Tampered model bytes (same length, wrong SHA-256) must fail explicitly.
        fs::write(&model_path, b"evil-model-payload").expect("write tampered");
        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        let err = crate::vision::run_local_hybrid_vision_internal(
            mk_screen(),
            &png,
            &cache,
            &test_registry,
            Some(&ok_worker),
            None,
            None,
            None,
        )
        .expect_err("tampered SHA-256 must fail explicitly");
        assert_eq!(err.code, "integrity_error");
        assert!(err.message.contains("SHA-256"));

        // 2. Group/world readable permissions (0644) must fail explicitly.
        fs::write(&model_path, model_bytes).expect("write good bytes");
        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let perm_err = crate::vision::run_local_hybrid_vision_internal(
            mk_screen(),
            &png,
            &cache,
            &test_registry,
            Some(&ok_worker),
            None,
            None,
            None,
        )
        .expect_err("group/world readable model must fail explicitly");
        assert_eq!(perm_err.code, "integrity_error");
        assert!(perm_err.message.contains("permissions"));

        // 3. Valid 0600 model with failing configured worker must surface worker error, not swallow it.
        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        let worker_err = crate::vision::run_local_hybrid_vision_internal(
            mk_screen(),
            &png,
            &cache,
            &test_registry,
            Some(&fail_worker),
            None,
            None,
            None,
        )
        .expect_err("configured worker failure must not be swallowed");
        assert_eq!(worker_err.code, "vision_error");
        assert!(worker_err.message.contains("onnx boom"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn vision_unlabeled_ref_visual_hash_triggers_stale_ref_on_replaced_icon() {
        let make_frame_image = |pattern_a: bool| -> crate::vision::RgbaImage {
            let w = 240u32;
            let h = 400u32;
            let mut pixels = vec![255u8; (w * h * 4) as usize];
            for y in 120..168 {
                for x in 100..148 {
                    let off = ((y * w + x) * 4) as usize;
                    let rgb = if pattern_a {
                        if x < 124 {
                            [20, 40, 200]
                        } else {
                            [240, 240, 240]
                        }
                    } else if y < 144 {
                        [220, 30, 30]
                    } else {
                        [30, 180, 50]
                    };
                    pixels[off] = rgb[0];
                    pixels[off + 1] = rgb[1];
                    pixels[off + 2] = rgb[2];
                    pixels[off + 3] = 255;
                }
            }
            crate::vision::RgbaImage {
                width: w,
                height: h,
                pixels,
            }
        };

        let make_ax = || RawScreen {
            size: Some(ScreenSize::new(240, 400)),
            app: Some("com.example.canvas".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [10, 10, 100, 30],
                text: Some("Home".to_string()),
                desc: None,
                id: Some("ax.home".to_string()),
                class: "Button".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
            }],
            formatted: None,
        };

        let dets = [VisionBox {
            text: None,
            label: None,
            role: "icon".to_string(),
            bounds: [100, 120, 48, 48],
            confidence: 0.90,
            source: "contrast-ui-box".to_string(),
        }];

        let img_a = make_frame_image(true);
        let img_b = make_frame_image(false);

        let fused_a = crate::vision::fuse_ax_and_vision_with_image(
            make_ax(),
            &dets,
            (240, 400),
            DEFAULT_FUSION_IOU_THRESHOLD,
            Some(&img_a),
        );
        let fused_b = crate::vision::fuse_ax_and_vision_with_image(
            make_ax(),
            &dets,
            (240, 400),
            DEFAULT_FUSION_IOU_THRESHOLD,
            Some(&img_b),
        );

        let hash_a = fused_a.screen.elements[1]
            .value
            .as_deref()
            .expect("unlabeled visual control must carry vh hash");
        let hash_b = fused_b.screen.elements[1]
            .value
            .as_deref()
            .expect("replaced visual control must carry vh hash");
        assert!(hash_a.starts_with("vh:") && hash_a.len() == 19);
        assert!(hash_b.starts_with("vh:") && hash_b.len() == 19);
        assert_ne!(hash_a, hash_b);

        // Same icon pixels on a restored snapshot must remain continuous and tappable.
        let mut engine_same = InteractEngine::new(FusionMockBackend {
            platform: Platform::Ios,
            screen: fused_a.screen.clone(),
            taps: Vec::new(),
            typed: Vec::new(),
        });
        let snap1 = engine_same.state().expect("snap1");
        let mut engine_same_turn2 = InteractEngine::new(FusionMockBackend {
            platform: Platform::Ios,
            screen: fused_a.screen.clone(),
            taps: Vec::new(),
            typed: Vec::new(),
        });
        engine_same_turn2.restore_persisted(snap1.seq, Some(snap1.clone()));
        engine_same_turn2
            .tap(&Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(snap1.seq),
            })
            .expect("unchanged visual icon ref should succeed");

        // Replaced icon pixels at the exact same bounds on unchanged AX tree must fire StaleRef.
        let mut engine_changed_turn2 = InteractEngine::new(FusionMockBackend {
            platform: Platform::Ios,
            screen: fused_b.screen,
            taps: Vec::new(),
            typed: Vec::new(),
        });
        engine_changed_turn2.restore_persisted(snap1.seq, Some(snap1.clone()));
        let err = engine_changed_turn2
            .tap(&Target::Ref {
                r#ref: "e1".to_string(),
                seq: Some(snap1.seq),
            })
            .expect_err("replaced icon pixels at same bounds must fire StaleRef");
        assert!(
            matches!(err, lusor_drivers::interact::InteractError::StaleRef(_)),
            "expected StaleRef, got {err:?}"
        );
    }

    #[test]
    fn cloud_rejects_som_and_unsupported_read_modes() {
        let to_args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

        let som_err = crate::cli::parse_args(&to_args(&["--cloud", "snapshot", "--som"]))
            .expect_err("--cloud snapshot --som must be rejected");
        assert_eq!(som_err.code, "unsupported_cloud_option");

        let read_som_err = crate::cli::parse_args(&to_args(&["--cloud", "read", "--som"]))
            .expect_err("--cloud read --som must be rejected");
        assert_eq!(read_som_err.code, "unsupported_cloud_option");

        let hybrid_err =
            crate::cli::parse_args(&to_args(&["--cloud", "snapshot", "--read", "hybrid"]))
                .expect_err("--cloud snapshot --read hybrid must be rejected");
        assert_eq!(hybrid_err.code, "unsupported_cloud_option");

        let tree_err = crate::cli::parse_args(&to_args(&["--cloud", "snapshot", "--read", "tree"]))
            .expect_err("--cloud snapshot --read tree must be rejected");
        assert_eq!(tree_err.code, "unsupported_cloud_option");

        let ok_cloud = crate::cli::parse_args(&to_args(&["--cloud", "snapshot"]))
            .expect("plain --cloud snapshot must still parse");
        assert!(ok_cloud.global.cloud);

        let cloud_global = GlobalOptions {
            cloud: true,
            ..Default::default()
        };
        let som_spec = SnapshotSomSpec {
            out_path: None,
            base64: true,
        };
        let direct_som_err = crate::cloud::run_cloud_snapshot(
            &cloud_global,
            false,
            SnapshotReadMode::Tree,
            None,
            Some(&som_spec),
        )
        .expect_err("run_cloud_snapshot with --som must fail before network call");
        assert_eq!(direct_som_err.code, "unsupported_cloud_option");

        let direct_read_err = crate::cloud::run_cloud_snapshot(
            &cloud_global,
            false,
            SnapshotReadMode::Hybrid,
            None,
            None,
        )
        .expect_err("run_cloud_snapshot with --read hybrid must fail before network call");
        assert_eq!(direct_read_err.code, "unsupported_cloud_option");
    }

    #[test]
    fn vision_png_rejects_oversized_16bit_rgba_trailing_bytes_and_parent_dir() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write as _;

        fn crc32(chunk_type: [u8; 4], data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffff_u32;
            for &b in chunk_type.iter().chain(data.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        0xedb8_8320 ^ (crc >> 1)
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }

        fn push_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
            let len = u32::try_from(data.len()).expect("chunk len fits u32");
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&chunk_type);
            out.extend_from_slice(data);
            out.extend_from_slice(&crc32(chunk_type, data).to_be_bytes());
        }

        // 1. 4096x4096 16-bit RGBA: 64 MiB RGBA but ~128 MiB inflated scanlines -> rejected before inflate.
        let mut png_16bit = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&4096u32.to_be_bytes());
        ihdr.extend_from_slice(&4096u32.to_be_bytes());
        ihdr.push(16); // 16-bit
        ihdr.push(6); // RGBA
        ihdr.extend_from_slice(&[0, 0, 0]);
        push_chunk(&mut png_16bit, *b"IHDR", &ihdr);
        push_chunk(
            &mut png_16bit,
            *b"IDAT",
            &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        );
        push_chunk(&mut png_16bit, *b"IEND", &[]);
        let err_16 = decode_png_rgba(&png_16bit).expect_err("oversized 16-bit RGBA rejected");
        assert_eq!(err_16.code, "invalid_png");

        // 2. 2x2 8-bit RGBA with 1 extra trailing inflated byte -> rejected.
        let mut png_trailing = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr2 = Vec::with_capacity(13);
        ihdr2.extend_from_slice(&2u32.to_be_bytes());
        ihdr2.extend_from_slice(&2u32.to_be_bytes());
        ihdr2.push(8);
        ihdr2.push(6);
        ihdr2.extend_from_slice(&[0, 0, 0]);
        push_chunk(&mut png_trailing, *b"IHDR", &ihdr2);
        // Expected raw = 2 * (1 + 2*4) = 18 bytes; supply 19 bytes.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[0u8; 19]).expect("compress");
        let idat_bytes = enc.finish().expect("finish zlib");
        push_chunk(&mut png_trailing, *b"IDAT", &idat_bytes);
        push_chunk(&mut png_trailing, *b"IEND", &[]);
        let err_trailing =
            decode_png_rgba(&png_trailing).expect_err("trailing inflated bytes rejected");
        assert_eq!(err_trailing.code, "invalid_png");
        assert!(err_trailing.message.contains("excess trailing bytes"));

        // 3. Parent-directory (`..`) components rejected in --dir / cache paths.
        let dir_err = crate::vision::resolve_vision_cache_dir(Some("/tmp/vision/../escape"))
            .expect_err("parent-dir component rejected in --dir");
        assert_eq!(dir_err.code, "unsafe_path");
        let probe_err = probe_vision_status(Path::new("/tmp/vision/../escape"))
            .expect_err("parent-dir component rejected in probe_vision_status");
        assert_eq!(probe_err.code, "unsafe_path");
    }

    #[cfg(unix)]
    #[test]
    fn vision_unix_owner_uid_and_exact_mode_checks_on_model_and_cache_dir() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = TempDir::new().expect("tempdir");
        let cache = dir.path().join("vision-cache");
        fs::create_dir_all(&cache).expect("create cache");
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

        let model_bytes: &'static [u8] = b"owner-checked-model";
        let model_sha: &'static str = Box::leak(sha256_bytes_hex(model_bytes).into_boxed_str());
        let model_path = cache.join("owner_ui.onnx");
        fs::write(&model_path, model_bytes).expect("write model");
        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let my_uid = crate::vision::current_effective_uid().expect("resolve effective uid");
        let file_meta = fs::metadata(&model_path).expect("file meta");
        let dir_meta = fs::metadata(&cache).expect("dir meta");
        assert_eq!(file_meta.uid(), my_uid);
        assert_eq!(dir_meta.uid(), my_uid);

        crate::vision::verify_unix_owner_and_mode_for_uid(
            &file_meta,
            &model_path,
            "cached vision model",
            0o600,
            Some(my_uid),
        )
        .expect("matching uid + 0600 file passes");
        crate::vision::verify_unix_owner_and_mode_for_uid(
            &dir_meta,
            &cache,
            "vision cache directory",
            0o700,
            Some(my_uid),
        )
        .expect("matching uid + 0700 dir passes");

        let foreign_uid = my_uid.wrapping_add(1);
        let file_uid_err = crate::vision::verify_unix_owner_and_mode_for_uid(
            &file_meta,
            &model_path,
            "cached vision model",
            0o600,
            Some(foreign_uid),
        )
        .expect_err("foreign file uid rejected");
        assert_eq!(file_uid_err.code, "integrity_error");
        assert!(file_uid_err.message.contains("owned by uid"));

        let dir_uid_err = crate::vision::verify_unix_owner_and_mode_for_uid(
            &dir_meta,
            &cache,
            "vision cache directory",
            0o700,
            Some(foreign_uid),
        )
        .expect_err("foreign dir uid rejected");
        assert_eq!(dir_uid_err.code, "integrity_error");
        assert!(dir_uid_err.message.contains("owned by uid"));

        let missing_uid_err = crate::vision::verify_unix_owner_and_mode_for_uid(
            &file_meta,
            &model_path,
            "cached vision model",
            0o600,
            None,
        )
        .expect_err("unknown uid rejected");
        assert_eq!(missing_uid_err.code, "integrity_error");

        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        let exec_meta = fs::metadata(&model_path).expect("exec meta");
        let exec_err = crate::vision::verify_unix_owner_and_mode_for_uid(
            &exec_meta,
            &model_path,
            "cached vision model",
            0o600,
            Some(my_uid),
        )
        .expect_err("0700 model file must fail exact 0600 check");
        assert_eq!(exec_err.code, "integrity_error");
        assert!(exec_err.message.contains("0700"));

        fs::set_permissions(&model_path, fs::Permissions::from_mode(0o600)).expect("restore 0600");
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        let test_registry = [crate::vision::VisionModelSpec {
            id: "owner-ui",
            name: "Owner UI Model",
            kind: crate::vision::VisionModelKind::UiDetector,
            license: "Apache-2.0",
            filename: "owner_ui.onnx",
            url: "https://example.invalid/owner_ui.onnx",
            expected_bytes: model_bytes.len() as u64,
            max_bytes: 1024,
            sha256: model_sha,
        }];
        let dir_mode_err =
            crate::vision::collect_verified_onnx_models_for_specs(&cache, &test_registry)
                .expect_err("0755 cache dir must be rejected");
        assert_eq!(dir_mode_err.code, "integrity_error");
        assert!(dir_mode_err.message.contains("0755"));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_http_isolates_named_sessions_rejects_malformed_jsonrpc_and_skips_expired_queued_jobs() {
    use crate::mcp::{McpHttpConfig, McpHttpServer};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let recorded_sessions: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_sessions);
    let exec_count = Arc::new(AtomicUsize::new(0));
    let exec_count_clone = Arc::clone(&exec_count);
    let (slow_enter_tx, slow_enter_rx) = std::sync::mpsc::channel();
    let (slow_release_tx, slow_release_rx) = std::sync::mpsc::channel();
    let slow_enter = Arc::new(Mutex::new(Some(slow_enter_tx)));
    let slow_release = Arc::new(Mutex::new(Some(slow_release_rx)));

    let server = McpHttpServer::bind_with_executor_and_timeout(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions {
                session: Some("shared-default".to_string()),
                ..Default::default()
            },
            bearer_token: None,
            bearer_token_env: None,
        },
        std::time::Duration::from_millis(180),
        move |global, cmd| {
            if matches!(
                cmd,
                Command::Scroll {
                    direction: crate::cli::Direction::Up,
                    ..
                }
            ) {
                exec_count_clone.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = slow_enter.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = slow_release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                return Ok(CommandOutput::ok("slow ok", json!({ "slow": true })));
            }
            if matches!(
                cmd,
                Command::Scroll {
                    direction: crate::cli::Direction::Left,
                    ..
                }
            ) {
                exec_count_clone.fetch_add(1, Ordering::SeqCst);
                return Ok(CommandOutput::ok("queued ok", json!({ "queued": true })));
            }
            recorded_clone.lock().unwrap().push(global.session.clone());
            Ok(CommandOutput::ok(
                "mock ok",
                json!({ "session": global.session }),
            ))
        },
    )
    .expect("bind mcp http");

    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    let post_mcp = |headers: &str, body: &str| -> (u16, String, Value) {
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (st, raw_head, raw_body) = send_raw_http(port, &req);
        let val = if raw_body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw_body).unwrap_or(Value::Null)
        };
        (st, raw_head, val)
    };
    let extract_header = |raw_head: &str, name: &str| -> Option<String> {
        let lower = name.to_ascii_lowercase();
        for line in raw_head.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().to_ascii_lowercase() == lower {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    };

    let (st, _, err_ver) = post_mcp("", r#"{"jsonrpc":"1.0","id":1,"method":"initialize"}"#);
    assert_eq!(st, 400);
    assert_eq!(err_ver["error"]["code"], json!(-32600));

    let (st, _, err_id) = post_mcp(
        "",
        r#"{"jsonrpc":"2.0","id":{"bad":true},"method":"initialize"}"#,
    );
    assert_eq!(st, 400);
    assert_eq!(err_id["error"]["code"], json!(-32600));

    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#;
    let (st, head1, _) = post_mcp("", init_body);
    assert_eq!(st, 200);
    let sid1 = extract_header(&head1, "Mcp-Session-Id").expect("sid1");
    let (st, head2, _) = post_mcp("", init_body);
    assert_eq!(st, 200);
    let sid2 = extract_header(&head2, "Mcp-Session-Id").expect("sid2");
    assert_ne!(sid1, sid2);

    let (st, _, dup_err) = post_mcp(
        &format!("Mcp-Session-Id: {sid1}\r\nMCP-Protocol-Version: 2025-11-25\r\nMCP-Protocol-Version: 2025-03-26\r\n"),
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    );
    assert_eq!(st, 400);
    assert_eq!(dup_err["error"]["code"], json!(-32600));

    let default_call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"down"}}}"#;
    let named_call = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"down","session":"work"}}}"#;
    let (st, _, _) = post_mcp(&format!("Mcp-Session-Id: {sid1}\r\n"), default_call);
    assert_eq!(st, 200);
    let (st, _, _) = post_mcp(&format!("Mcp-Session-Id: {sid2}\r\n"), default_call);
    assert_eq!(st, 200);
    let (st, _, _) = post_mcp(&format!("Mcp-Session-Id: {sid1}\r\n"), named_call);
    assert_eq!(st, 200);
    let (st, _, _) = post_mcp(&format!("Mcp-Session-Id: {sid2}\r\n"), named_call);
    assert_eq!(st, 200);

    let seen = recorded_sessions.lock().unwrap().clone();
    assert_eq!(seen.len(), 4);
    assert_ne!(
        seen[0], seen[1],
        "server --session must stay isolated per Mcp-Session-Id"
    );
    assert_ne!(
        seen[2], seen[3],
        "tool session arg must stay isolated per Mcp-Session-Id"
    );
    assert!(seen[0]
        .as_deref()
        .unwrap_or("")
        .ends_with("--shared-default"));
    assert!(seen[2].as_deref().unwrap_or("").ends_with("--work"));

    let sid1_slow = sid1.clone();
    let t_slow = thread::spawn(move || {
        let body = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"up"}}}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nMcp-Session-Id: {sid1_slow}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (_, _, raw_body) = send_raw_http(port, &req);
        serde_json::from_slice::<Value>(&raw_body).unwrap_or(Value::Null)
    });
    slow_enter_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("slow tool entered worker");

    let sid2_queued = sid2.clone();
    let t_queued = thread::spawn(move || {
        let body = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"phone_scroll","arguments":{"direction":"left"}}}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nMcp-Session-Id: {sid2_queued}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (_, _, raw_body) = send_raw_http(port, &req);
        serde_json::from_slice::<Value>(&raw_body).unwrap_or(Value::Null)
    });

    let slow_reply = t_slow.join().expect("join slow");
    let queued_reply = t_queued.join().expect("join queued");
    assert!(
        slow_reply["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("in-flight"),
        "slow reply should report in-flight timeout: {slow_reply}"
    );
    assert!(
        queued_reply["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("queue"),
        "queued reply should report queue timeout: {queued_reply}"
    );

    slow_release_tx.send(()).expect("release slow worker");
    thread::sleep(std::time::Duration::from_millis(80));
    assert_eq!(
        exec_count.load(Ordering::SeqCst),
        1,
        "expired queued tool call must be skipped and never executed"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
}

#[test]
fn lease_fencing_covers_auto_selected_ios_cdp_display_name_precheck_and_preserves_parent_mode() {
    use crate::cdp::select_ios_cdp_target_with_lease;
    use crate::ios_native::IosDeviceInfo;
    use crate::lease::{acquire_lease_at, precheck_device_lease_at, LeaseAcquireRequest};
    use tempfile::TempDir;

    let dir = TempDir::new().expect("tempdir");
    let shared_parent = dir.path().join("shared-parent");
    std::fs::create_dir_all(&shared_parent).expect("create shared parent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shared_parent, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
    }
    let leases_file = shared_parent.join("leases.json");

    let lease = acquire_lease_at(
        &leases_file,
        &LeaseAcquireRequest {
            device: "00008110-IOS-AUTO".to_string(),
            ttl_secs: 60,
            holder: Some("agent-1".to_string()),
            owner_pid: Some(std::process::id()),
            wait_secs: 0,
        },
    )
    .expect("acquire lease");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&shared_parent)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "pre-existing parent dir must keep its mode");
    }

    let precheck =
        precheck_device_lease_at(&leases_file, "QA iPhone", false, Some(&lease.token), 0)
            .expect("live display name precheck must defer to post-resolution enforcement");
    assert_eq!(precheck, None);

    let one_ios = vec![IosDeviceInfo {
        id: "00008110-IOS-AUTO".to_string(),
        state: "ready".to_string(),
        transport: Some("usb".to_string()),
        name: Some("QA iPhone".to_string()),
        model: Some("iPhone17,1".to_string()),
        ios_version: Some("27.0".to_string()),
        driver: "native".to_string(),
        ready: Some(true),
        recovery_hint: None,
    }];
    let blocked = select_ios_cdp_target_with_lease(None, &one_ios, &leases_file, None, None, 0)
        .expect_err("leased auto-selected iOS CDP target must be blocked without token");
    assert_eq!(blocked.code, "device_leased");

    let allowed =
        select_ios_cdp_target_with_lease(None, &one_ios, &leases_file, None, Some(&lease.token), 0)
            .expect("matching lease token allows auto-selected iOS CDP target");
    assert_eq!(allowed, "00008110-IOS-AUTO");

    let two_ios = vec![
        one_ios[0].clone(),
        IosDeviceInfo {
            id: "00008110-IOS-OTHER".to_string(),
            ..one_ios[0].clone()
        },
    ];
    let ambig = select_ios_cdp_target_with_lease(None, &two_ios, &leases_file, None, None, 0)
        .expect_err("multiple iOS devices require explicit --device");
    assert_eq!(ambig.code, "device_required");
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn daemon_endpoint_change_invalidates_persisted_snapshot_and_bounds_resolver_timeout() {
    use crate::daemon::{
        spawn_in_process_daemon, spawn_in_process_daemon_with_timeout, BoxedWarmBackend,
        DaemonServerConfig, OpenedWarmTarget, WarmDeviceBackend,
    };
    use lusor_drivers::interact::{Frame, Point, RawScreen, Target};
    use lusor_drivers::uiautomator::ScreenSize;
    use lusor_drivers::InteractElement;
    use tempfile::TempDir;

    struct EndpointMockPhone {
        taps: Arc<Mutex<Vec<Point>>>,
    }

    impl InteractBackend for EndpointMockPhone {
        fn platform(&self) -> Platform {
            Platform::Ios
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize::new(390, 844)),
                app: Some("com.example.endpoint".to_string()),
                elements: vec![InteractElement {
                    r#ref: None,
                    frame: [100, 200, 120, 44],
                    text: Some("Submit".to_string()),
                    desc: None,
                    id: None,
                    class: "Button".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                }],
                formatted: None,
            })
        }
        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.lock().unwrap().push(point);
            Ok(())
        }
        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Ok(())
        }
        fn swipe(&mut self, _s: Point, _e: Point, _d: u32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _c: Option<u32>) -> Result<(), String> {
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

    impl WarmDeviceBackend for EndpointMockPhone {
        fn driver_name(&self) -> &'static str {
            "wda"
        }
        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            Ok(Vec::new())
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("run").join("endpoint-continuity.sock");
    let sessions_dir = dir.path().join("sessions");
    let taps = Arc::new(Mutex::new(Vec::<Point>::new()));
    let taps_c = Arc::clone(&taps);

    let handle = spawn_in_process_daemon(DaemonServerConfig {
        socket_path: sock_path.clone(),
        idle_secs: 60,
        sessions_dir,
        opener: Some(Arc::new(move |_g| {
            Ok(OpenedWarmTarget {
                device_id: "SIM-SHARED-UDID".to_string(),
                platform: TargetPlatform::Ios,
                endpoint_key: None,
                backend: BoxedWarmBackend::new(EndpointMockPhone {
                    taps: Arc::clone(&taps_c),
                }),
            })
        })),
        resolver: Some(Arc::new(|_g| {
            Ok((TargetPlatform::Ios, "SIM-SHARED-UDID".to_string(), None))
        })),
    })
    .expect("start daemon");

    let g_a = GlobalOptions {
        daemon: true,
        daemon_sock: Some(sock_path.to_string_lossy().into_owned()),
        platform: Some(TargetPlatform::Ios),
        device: Some("SIM-SHARED-UDID".to_string()),
        session: Some("shared-ep-session".to_string()),
        wda_url: Some("http://127.0.0.1:8100".to_string()),
        ..Default::default()
    };
    let snap_a = dispatch_command(
        &g_a,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        },
    )
    .expect("snapshot on endpoint A");
    assert_eq!(snap_a.json["seq"], json!(1));

    let g_b = GlobalOptions {
        wda_url: Some("http://127.0.0.1:8101".to_string()),
        ..g_a.clone()
    };
    let tap_b = dispatch_command(
        &g_b,
        &Command::Tap(crate::cli::TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        }),
    )
    .expect_err("ref from endpoint A must be rejected on endpoint B");
    assert_eq!(tap_b.code, "stale_ref");
    assert!(
        taps.lock().unwrap().is_empty(),
        "endpoint B must never tap coordinates from endpoint A's snapshot"
    );

    let snap_b = dispatch_command(
        &g_b,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        },
    )
    .expect("fresh snapshot on endpoint B");
    assert!(
        snap_b.json["seq"].as_u64().unwrap_or(0) >= 2,
        "sequence monotonicity must be preserved across endpoint change: {}",
        snap_b.json
    );
    handle.stop_and_join().expect("stop daemon");

    let slow_sock = dir.path().join("run").join("slow-resolve.sock");
    let slow_handle = spawn_in_process_daemon_with_timeout(
        DaemonServerConfig {
            socket_path: slow_sock.clone(),
            idle_secs: 60,
            sessions_dir: dir.path().join("sessions-slow"),
            opener: Some(Arc::new(|_g| {
                Err(CliError::runtime(
                    "unreachable",
                    "opener must not be called",
                ))
            })),
            resolver: Some(Arc::new(|_g| {
                thread::sleep(std::time::Duration::from_millis(600));
                Ok((TargetPlatform::Android, "slow-dev".to_string(), None))
            })),
        },
        std::time::Duration::from_millis(120),
    )
    .expect("start slow-resolver daemon");

    let started = std::time::Instant::now();
    let slow_err = dispatch_command(
        &GlobalOptions {
            daemon: true,
            daemon_sock: Some(slow_sock.to_string_lossy().into_owned()),
            ..Default::default()
        },
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        },
    )
    .expect_err("slow resolver must time out");
    assert_eq!(slow_err.code, "timeout");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "resolver timeout must not block for full discovery sleep"
    );
    slow_handle.stop_and_join().expect("stop slow daemon");
}

#[test]
fn explicit_device_accepts_detected_phone_only_over_direct_adb() {
    use crate::backend::{explicit_android_target, ResolvedLocalTarget};
    use lusor_drivers::adb::{AdbConnection, AdbDevice, AdbDeviceState};

    let phone = |state: AdbDeviceState| AdbDevice {
        serial: "USB-1".to_string(),
        state,
        connection: AdbConnection::Usb,
        model: None,
        product: None,
        device: None,
        transport_id: None,
        form_factor: None,
        device_os: None,
    };
    let opened = |state: AdbDeviceState, direct: bool| match explicit_android_target(
        &phone(state),
        direct,
    ) {
        Ok(ResolvedLocalTarget::Android { serial, direct_adb }) => {
            assert_eq!(serial, "USB-1");
            Ok(direct_adb)
        }
        Ok(_) => panic!("expected an Android target"),
        Err(err) => Err(err.code),
    };

    let detected = || AdbDeviceState::Other("detected".to_string());
    assert_eq!(opened(detected(), true), Ok(true));
    assert_eq!(opened(AdbDeviceState::Device, false), Ok(false));
    assert_eq!(
        opened(detected(), false),
        Err("device_unavailable".to_string())
    );
    assert_eq!(
        opened(AdbDeviceState::Unauthorized, true),
        Err("device_unavailable".to_string())
    );
    assert_eq!(
        opened(AdbDeviceState::Offline, false),
        Err("device_unavailable".to_string())
    );
}

#[test]
fn resolve_auto_target_fast_path_selects_sole_detected_direct_adb_usb_phone() {
    use crate::backend::{try_resolve_auto_target_fast_path, ResolvedLocalTarget};
    use crate::wda::SimulatorDevice;
    use lusor_drivers::adb::{AdbConnection, AdbDevice, AdbDeviceState};

    let detected_usb = vec![AdbDevice {
        serial: "DIRECT-USB-01".to_string(),
        state: AdbDeviceState::Other("detected".to_string()),
        connection: AdbConnection::Usb,
        model: None,
        product: None,
        device: None,
        transport_id: None,
        form_factor: None,
        device_os: None,
    }];

    let mut native_driver = None;
    let selected = try_resolve_auto_target_fast_path(
        &detected_usb,
        true,
        &[],
        &[],
        &[],
        &[],
        &[],
        &mut native_driver,
    )
    .expect("fast path ok");
    assert!(
        matches!(
            selected,
            Some(ResolvedLocalTarget::Android {
                ref serial,
                direct_adb: true,
            }) if serial == "DIRECT-USB-01"
        ),
        "expected sole detected Direct ADB USB fast-path selection"
    );

    let non_direct = try_resolve_auto_target_fast_path(
        &detected_usb,
        false,
        &[],
        &[],
        &[],
        &[],
        &[],
        &mut native_driver,
    )
    .expect("non-direct ok");
    assert!(non_direct.is_none());

    let booted_sim = vec![SimulatorDevice {
        udid: "SIM-OTHER".to_string(),
        name: "QA Tablet".to_string(),
        runtime: "iOS 18.2".to_string(),
        runtime_identifier: Some("com.apple.CoreSimulator.SimRuntime.iOS-18-2".to_string()),
        state: "Booted".to_string(),
        device_type_identifier: Some(
            "com.apple.CoreSimulator.SimDeviceType.iPad-Pro-13-inch-M4".to_string(),
        ),
    }];
    let ambiguous = try_resolve_auto_target_fast_path(
        &detected_usb,
        true,
        &[],
        &[],
        &[],
        &[],
        &booted_sim,
        &mut native_driver,
    )
    .expect("ambiguous ok");
    assert!(ambiguous.is_none());
}

#[test]
#[allow(clippy::too_many_lines)]
fn cloud_default_session_persists_assigned_device_and_fences_continuations() {
    use crate::cloud::{dispatch_cloud_direct_at, CloudConfig};
    use crate::lease::{acquire_lease_at, LeaseAcquireRequest};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tempfile::TempDir;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cloud");
    let port = listener.local_addr().expect("local addr").port();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_srv = Arc::clone(&shutdown);
    let expire_next_continuation = Arc::new(AtomicBool::new(false));
    let expire_srv = Arc::clone(&expire_next_continuation);
    let interact_posts: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let posts_srv = Arc::clone(&interact_posts);
    let task_counter = Arc::new(AtomicUsize::new(0));
    let counter_srv = Arc::clone(&task_counter);
    let task_devices: Arc<Mutex<std::collections::HashMap<String, String>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let task_devices_srv = Arc::clone(&task_devices);

    let srv_handle = thread::spawn(move || {
        listener.set_nonblocking(true).expect("nonblocking");
        while !shutdown_srv.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if raw.len() >= he + content_len {
                        break;
                    }
                }
            }
            let head_end = header_end.unwrap_or(raw.len());
            let head_str = String::from_utf8_lossy(&raw[..head_end]);
            let first_line = head_str.lines().next().unwrap_or("");
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("");
            let body_bytes = &raw[head_end..raw.len().min(head_end + content_len)];
            let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

            let (status_line, resp_body) = if method == "GET" && path == "/v1/devices" {
                (
                    "200 OK",
                    json!({
                        "data": [
                            { "id": "cloud-dev-1", "name": "Cloud 1", "connected": true, "platform": "android" },
                            { "id": "cloud-dev-2", "name": "Cloud 2", "connected": true, "platform": "android" }
                        ]
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/interact" {
                posts_srv
                    .lock()
                    .unwrap()
                    .push((path.to_string(), body_json.clone()));
                let assigned = body_json
                    .get("device")
                    .and_then(Value::as_str)
                    .unwrap_or("cloud-dev-1");
                let id_num = counter_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let task_id = format!("task-{id_num}");
                task_devices_srv
                    .lock()
                    .unwrap()
                    .insert(task_id.clone(), assigned.to_string());
                (
                    "200 OK",
                    json!({
                        "id": task_id,
                        "deviceId": assigned
                    })
                    .to_string(),
                )
            } else if method == "POST" && path.starts_with("/v1/interact/") {
                posts_srv
                    .lock()
                    .unwrap()
                    .push((path.to_string(), body_json.clone()));
                if expire_srv.swap(false, Ordering::SeqCst) {
                    (
                        "404 Not Found",
                        json!({ "error": "task_expired" }).to_string(),
                    )
                } else {
                    let task_id = path.trim_start_matches("/v1/interact/");
                    let dev = task_devices_srv
                        .lock()
                        .unwrap()
                        .get(task_id)
                        .cloned()
                        .unwrap_or_else(|| "cloud-dev-1".to_string());
                    (
                        "200 OK",
                        json!({
                            "id": task_id,
                            "deviceId": dev
                        })
                        .to_string(),
                    )
                }
            } else if method == "GET" && path.starts_with("/v1/interact/") {
                let task_id = path.trim_start_matches("/v1/interact/");
                let dev = task_devices_srv
                    .lock()
                    .unwrap()
                    .get(task_id)
                    .cloned()
                    .unwrap_or_else(|| "cloud-dev-1".to_string());
                (
                    "200 OK",
                    json!({
                        "status": "completed",
                        "success": true,
                        "deviceId": dev,
                        "output": "{\"seq\":1,\"elements\":[]}"
                    })
                    .to_string(),
                )
            } else {
                ("404 Not Found", json!({ "error": "not_found" }).to_string())
            };

            let reply = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let dir = TempDir::new().expect("tempdir");
    let sessions_dir = dir.path().join("sessions");
    let leases_file = dir.path().join("leases.json");
    let cfg = CloudConfig {
        api_url: format!("http://127.0.0.1:{port}"),
        api_key: "test-key".to_string(),
    };

    // 1. First default cloud start persists the concrete assigned device ID.
    let g_default = GlobalOptions {
        cloud: true,
        session: Some("cloud-default-sess".to_string()),
        ..Default::default()
    };
    let (_, sess1) = dispatch_cloud_direct_at(
        &cfg,
        &g_default,
        json!({ "type": "state" }),
        &sessions_dir,
        &leases_file,
        None,
    )
    .expect("first default cloud start");
    assert_eq!(sess1.device, "cloud-dev-1");
    assert_eq!(sess1.cloud_task_id.as_deref(), Some("task-1"));

    // 2. Another holder leases cloud-dev-1: continuation without --lease is blocked before network.
    let lease1 = acquire_lease_at(
        &leases_file,
        &LeaseAcquireRequest {
            device: "cloud-dev-1".to_string(),
            ttl_secs: 60,
            holder: Some("other-agent".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect("acquire lease on cloud-dev-1");
    let posts_before = interact_posts.lock().unwrap().len();
    let blocked = dispatch_cloud_direct_at(
        &cfg,
        &g_default,
        json!({ "type": "state" }),
        &sessions_dir,
        &leases_file,
        None,
    )
    .expect_err("continuation must check assigned cloud-dev-1 lease");
    assert_eq!(blocked.code, "device_leased");
    assert_eq!(
        interact_posts.lock().unwrap().len(),
        posts_before,
        "leased continuation must fail before posting to Cloud API"
    );

    // 3. Matching lease token succeeds on continuation AND pins cloud-dev-1 on 404 expired-task retry.
    expire_next_continuation.store(true, Ordering::SeqCst);
    let g_with_lease = GlobalOptions {
        lease: Some(lease1.token.clone()),
        ..g_default.clone()
    };
    let (_, sess2) = dispatch_cloud_direct_at(
        &cfg,
        &g_with_lease,
        json!({ "type": "state" }),
        &sessions_dir,
        &leases_file,
        None,
    )
    .expect("continuation with matching token + 404 retry succeeds");
    assert_eq!(sess2.device, "cloud-dev-1");
    let last_post = interact_posts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("retry post");
    assert_eq!(last_post.0, "/v1/interact");
    assert_eq!(
        last_post.1["device"],
        json!("cloud-dev-1"),
        "expired-task retry must pin the persisted assigned cloud device ID"
    );

    // 4. Fresh default cloud session with a per-phone lease token resolves and pins that phone.
    let lease2 = acquire_lease_at(
        &leases_file,
        &LeaseAcquireRequest {
            device: "cloud-dev-2".to_string(),
            ttl_secs: 60,
            holder: Some("agent-2".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect("acquire lease on cloud-dev-2");
    let g_fresh_leased = GlobalOptions {
        cloud: true,
        session: Some("cloud-leased-fresh".to_string()),
        lease: Some(lease2.token),
        ..Default::default()
    };
    let (_, sess3) = dispatch_cloud_direct_at(
        &cfg,
        &g_fresh_leased,
        json!({ "type": "state" }),
        &sessions_dir,
        &leases_file,
        None,
    )
    .expect(
        "fresh default cloud session with per-phone lease token must not check literal default",
    );
    assert_eq!(sess3.device, "cloud-dev-2");
    let fresh_post = interact_posts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("fresh post");
    assert_eq!(fresh_post.1["device"], json!("cloud-dev-2"));

    shutdown.store(true, Ordering::SeqCst);
    let _ = srv_handle.join();
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn daemon_discovered_wda_endpoint_change_invalidates_refs_and_reopens_actor() {
    use crate::daemon::{
        spawn_in_process_daemon, BoxedWarmBackend, DaemonServerConfig, OpenedWarmTarget,
        WarmDeviceBackend,
    };
    use lusor_drivers::interact::{Frame, InteractBackend, Point, RawScreen, Target};
    use lusor_drivers::uiautomator::ScreenSize;
    use lusor_drivers::InteractElement;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    struct DiscoveredWdaMock {
        taps: Arc<Mutex<Vec<Point>>>,
    }

    impl InteractBackend for DiscoveredWdaMock {
        fn platform(&self) -> Platform {
            Platform::Ios
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            Ok(RawScreen {
                size: Some(ScreenSize::new(390, 844)),
                app: Some("com.example.demo".to_string()),
                elements: vec![InteractElement {
                    r#ref: None,
                    frame: [10, 20, 200, 60],
                    text: Some("Submit".to_string()),
                    desc: None,
                    id: Some("submit-btn".to_string()),
                    class: "Button".to_string(),
                    value: None,
                    range: None,
                    checked: None,
                    selected: None,
                    disabled: None,
                    focused: None,
                }],
                formatted: None,
            })
        }
        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.lock().unwrap().push(point);
            Ok(())
        }
        fn type_text(&mut self, _t: &str, _c: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_value(&mut self, _frame: Frame, _value: &str) -> Result<(), String> {
            Ok(())
        }
        fn swipe(&mut self, _a: Point, _b: Point, _ms: u32) -> Result<(), String> {
            Ok(())
        }
        fn key(&mut self, _k: Option<&str>, _c: Option<u32>) -> Result<(), String> {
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

    impl WarmDeviceBackend for DiscoveredWdaMock {
        fn driver_name(&self) -> &'static str {
            "wda"
        }
        fn screenshot(&mut self) -> Result<Vec<u8>, CliError> {
            Ok(Vec::new())
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let sock_path = dir.path().join("run").join("discovered-wda.sock");
    let sessions_dir = dir.path().join("sessions");
    let active_port = Arc::new(AtomicUsize::new(8100));
    let open_count = Arc::new(AtomicUsize::new(0));
    let taps = Arc::new(Mutex::new(Vec::<Point>::new()));

    let port_for_resolver = Arc::clone(&active_port);
    let port_for_opener = Arc::clone(&active_port);
    let opens_for_opener = Arc::clone(&open_count);
    let taps_for_opener = Arc::clone(&taps);

    let handle = spawn_in_process_daemon(DaemonServerConfig {
        socket_path: sock_path.clone(),
        idle_secs: 60,
        sessions_dir,
        opener: Some(Arc::new(move |_g| {
            opens_for_opener.fetch_add(1, Ordering::SeqCst);
            let p = port_for_opener.load(Ordering::SeqCst);
            Ok(OpenedWarmTarget {
                device_id: "SIM-DISCOVERED-UDID".to_string(),
                platform: TargetPlatform::Ios,
                endpoint_key: Some(format!("wda=http://127.0.0.1:{p}")),
                backend: BoxedWarmBackend::new(DiscoveredWdaMock {
                    taps: Arc::clone(&taps_for_opener),
                }),
            })
        })),
        resolver: Some(Arc::new(move |_g| {
            let p = port_for_resolver.load(Ordering::SeqCst);
            Ok((
                TargetPlatform::Ios,
                "SIM-DISCOVERED-UDID".to_string(),
                Some(format!("wda=http://127.0.0.1:{p}")),
            ))
        })),
    })
    .expect("start daemon");

    // No explicit --wda-url flag: continuity must bind to the discovered WDA endpoint.
    let g = GlobalOptions {
        daemon: true,
        daemon_sock: Some(sock_path.to_string_lossy().into_owned()),
        platform: Some(TargetPlatform::Ios),
        device: Some("SIM-DISCOVERED-UDID".to_string()),
        session: Some("discovered-wda-sess".to_string()),
        ..Default::default()
    };

    let snap1 = dispatch_command(
        &g,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        },
    )
    .expect("snapshot on discovered :8100");
    assert_eq!(snap1.json["seq"], json!(1));
    assert_eq!(open_count.load(Ordering::SeqCst), 1);

    // Discovered WDA port changes for the exact same UDID while CLI options stay identical.
    active_port.store(8200, Ordering::SeqCst);
    let tap_err = dispatch_command(
        &g,
        &Command::Tap(crate::cli::TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        }),
    )
    .expect_err("ref from discovered :8100 must be invalidated when discovery switches to :8200");
    assert_eq!(tap_err.code, "stale_ref");
    assert_eq!(
        open_count.load(Ordering::SeqCst),
        2,
        "warm actor for old discovered WDA port must not be reused"
    );
    assert!(taps.lock().unwrap().is_empty());

    let snap2 = dispatch_command(
        &g,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            screenshot: None,
            som: None,
        },
    )
    .expect("fresh snapshot on discovered :8200");
    assert!(snap2.json["seq"].as_u64().unwrap_or(0) >= 2);
    handle.stop_and_join().expect("stop daemon");
}

#[test]
fn mcp_http_rejects_duplicate_protocol_header_on_initialize_missing_method_and_null_params() {
    use crate::mcp::{McpHttpConfig, McpHttpServer};
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::atomic::Ordering;
    use std::thread;

    let server = McpHttpServer::bind_with_executor_and_timeout(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: None,
            bearer_token_env: None,
        },
        std::time::Duration::from_secs(2),
        |_global, _cmd| Ok(CommandOutput::ok("ok", json!({}))),
    )
    .expect("bind mcp http");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    let post_mcp = |extra_headers: &str, body: &str| -> (u16, String, Value) {
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.write_all(req.as_bytes()).expect("write");
        let mut raw = Vec::new();
        let _ = s.read_to_end(&mut raw);
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(raw.len());
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let body_val =
            serde_json::from_slice(&raw[(split + 4).min(raw.len())..]).unwrap_or(Value::Null);
        (status, head, body_val)
    };

    // 1. Duplicate MCP-Protocol-Version header must be rejected on initialize too.
    let (st, _, err_dup_init) = post_mcp(
        "MCP-Protocol-Version: 2025-11-25\r\nMCP-Protocol-Version: 2025-03-26\r\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(st, 400);
    assert_eq!(err_dup_init["error"]["code"], json!(-32600));

    // Establish valid session for subsequent envelope checks.
    let (st, head, _) = post_mcp(
        "",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    );
    assert_eq!(st, 200);
    let sid = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("mcp-session-id")
                .then(|| v.trim().to_string())
        })
        .expect("Mcp-Session-Id");

    // 2. Missing method without id must NOT be treated as a notification (202); must return 400/-32600.
    let (st, _, err_no_method) = post_mcp(
        &format!("Mcp-Session-Id: {sid}\r\n"),
        r#"{"jsonrpc":"2.0"}"#,
    );
    assert_eq!(st, 400);
    assert_eq!(err_no_method["error"]["code"], json!(-32600));

    // 3. Explicit params: null must be rejected with 400/-32600 per JSON-RPC 2.0.
    let (st, _, err_null_params) = post_mcp(
        &format!("Mcp-Session-Id: {sid}\r\n"),
        r#"{"jsonrpc":"2.0","id":2,"method":"ping","params":null}"#,
    );
    assert_eq!(st, 400);
    assert_eq!(err_null_params["error"]["code"], json!(-32600));

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
}

#[test]
fn lease_nonblocking_and_bounded_checks_do_not_stall_on_store_lock() {
    use crate::lease::{
        acquire_lease_at, enforce_device_lease_bounded_at, enforce_device_lease_nonblocking_at,
        LeaseAcquireRequest,
    };
    use std::fs::OpenOptions;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    let dir = TempDir::new().expect("tempdir");
    let store_path = dir.path().join("leases.json");
    let rec = acquire_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-lock-test".to_string(),
            ttl_secs: 60,
            holder: Some("holder".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
    )
    .expect("acquire initial lease");

    // Hold the store OS advisory lock directly to simulate store contention.
    let mut lock_os = store_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(std::path::PathBuf::from(lock_os))
        .expect("open lockfile");
    lock_file.try_lock().expect("hold advisory lock");

    // Non-blocking check must fail closed immediately with busy instead of stalling 5s.
    let started = Instant::now();
    let nb_err =
        enforce_device_lease_nonblocking_at(&store_path, "dev-lock-test", Some(&rec.token))
            .expect_err("contended non-blocking check must fail closed");
    assert_eq!(nb_err.code, "busy");
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "non-blocking check must not wait on store lock (took {:?})",
        started.elapsed()
    );

    // Bounded check must respect its remaining deadline instead of stalling 5s.
    let bounded_start = Instant::now();
    let bounded_err = enforce_device_lease_bounded_at(
        &store_path,
        "dev-lock-test",
        Some(&rec.token),
        10,
        bounded_start + Duration::from_millis(60),
    )
    .expect_err("contended bounded check must fail at deadline");
    assert_eq!(bounded_err.code, "busy");
    assert!(
        bounded_start.elapsed() < Duration::from_millis(400),
        "bounded check must respect remaining deadline (took {:?})",
        bounded_start.elapsed()
    );

    drop(lock_file);
    enforce_device_lease_nonblocking_at(&store_path, "dev-lock-test", Some(&rec.token))
        .expect("non-blocking check succeeds once store lock is released");
}

#[test]
#[allow(clippy::too_many_lines)]
fn parses_macos_platform_aliases_doctor_long_tap_and_mcp_validation() {
    for raw in ["macos", "mac", "desktop", "MacOS", "DESKTOP"] {
        let parsed =
            parse_args(&s(&["--platform", raw, "snapshot", "-i"])).expect("parse macos platform");
        assert_eq!(parsed.global.platform, Some(TargetPlatform::MacOs));
        assert!(matches!(
            parsed.command,
            Command::Snapshot {
                interactive: true,
                ..
            }
        ));
    }

    let doc_mac = parse_args(&s(&["doctor", "macos"])).expect("doctor macos");
    assert_eq!(doc_mac.command, Command::Doctor(DoctorTarget::MacOs));
    let doc_desk = parse_args(&s(&["doctor", "desktop"])).expect("doctor desktop");
    assert_eq!(doc_desk.command, Command::Doctor(DoctorTarget::MacOs));

    let long_tap_flag = parse_args(&s(&[
        "--platform",
        "macos",
        "tap",
        "e1",
        "--long",
        "--ms",
        "750",
    ]))
    .expect("tap --long");
    assert_eq!(
        long_tap_flag.command,
        Command::LongTap(LongTapSpec {
            target: Target::Ref {
                r#ref: "e1".to_string(),
                seq: None,
            },
            duration_ms: 750,
        })
    );

    let long_tap_verb =
        parse_args(&s(&["--platform", "macos", "long-tap", "100", "200"])).expect("long-tap verb");
    assert_eq!(
        long_tap_verb.command,
        Command::LongTap(LongTapSpec {
            target: Target::Coords(Point { x: 100, y: 200 }),
            duration_ms: 600,
        })
    );

    assert!(parse_args(&s(&[
        "--platform",
        "macos",
        "--wda-url",
        "http://127.0.0.1:8100",
        "snapshot",
    ]))
    .is_err());
    assert!(parse_args(&s(&["--platform", "macos", "--direct-adb", "devices"])).is_err());

    let defs = mcp_tool_definitions();
    assert_eq!(defs.len(), 15);
    let snap_def = defs
        .iter()
        .find(|d| d["name"] == "phone_snapshot")
        .expect("phone_snapshot def");
    let plat_enum = snap_def["inputSchema"]["properties"]["platform"]["enum"]
        .as_array()
        .expect("platform enum");
    assert!(plat_enum.iter().any(|v| v == "macos"));

    let doctor_def = defs
        .iter()
        .find(|d| d["name"] == "phone_doctor")
        .expect("phone_doctor def");
    let target_enum = doctor_def["inputSchema"]["properties"]["target"]["enum"]
        .as_array()
        .expect("target enum");
    assert!(target_enum.iter().any(|v| v == "macos"));

    let (mcp_g, mcp_cmd) = parse_mcp_tool_call(
        "phone_tap",
        &json!({
            "platform": "desktop",
            "ref": "e2",
            "seq": 4,
            "long": true,
            "durationMs": 800,
        }),
        &GlobalOptions::default(),
    )
    .expect("mcp macos long tap");
    assert_eq!(mcp_g.platform, Some(TargetPlatform::MacOs));
    assert_eq!(
        mcp_cmd,
        Command::LongTap(LongTapSpec {
            target: Target::Ref {
                r#ref: "e2".to_string(),
                seq: Some(4),
            },
            duration_ms: 800,
        })
    );

    assert!(parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "platform": "macos", "wdaUrl": "http://127.0.0.1:8100" }),
        &GlobalOptions::default(),
    )
    .is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn macos_doctor_and_snapshot_json_parse_into_generational_refs_and_interactive_filter() {
    use crate::backend::{DeviceOs, UnifiedDevice};
    use crate::doctor::{build_macos_doctor_checks, CheckStatus};
    use crate::macos::{parse_doctor_response, parse_snapshot_response};
    use crate::output::{format_snapshot_compact, snapshot_to_json};
    use lusor_drivers::adb::FormFactor;

    struct StaticMacScreenBackend {
        screens: Vec<RawScreen>,
        idx: usize,
        taps: Vec<Point>,
    }
    impl InteractBackend for StaticMacScreenBackend {
        fn platform(&self) -> Platform {
            Platform::Ios
        }
        fn read_screen(&mut self) -> Result<RawScreen, String> {
            let s = self.screens[self.idx.min(self.screens.len() - 1)].clone();
            self.idx += 1;
            Ok(s)
        }
        fn tap(&mut self, point: Point) -> Result<(), String> {
            self.taps.push(point);
            Ok(())
        }
        fn type_text(&mut self, _text: &str, _clear: bool) -> Result<(), String> {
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

    let doctor_json = json!({
        "ok": true,
        "accessibilityTrusted": true,
        "screenRecordingGranted": false,
        "frontmostApp": "com.apple.Safari",
        "frontmostAppName": "Safari",
        "displayWidth": 1512,
        "displayHeight": 982,
        "macosVersion": "15.3.1",
        "hostName": "Studio-Mac",
        "arch": "arm64",
        "screenRecordingHint": "Enable Screen Recording in System Settings."
    });
    let report = parse_doctor_response(&doctor_json).expect("parse doctor");
    assert!(report.accessibility_trusted);
    assert!(!report.screen_recording_granted);
    assert_eq!(report.frontmost_app.as_deref(), Some("com.apple.Safari"));
    assert_eq!(report.display_width, 1512);
    assert_eq!(report.display_height, 982);

    let (ready, checks, meta) = build_macos_doctor_checks(&report);
    assert!(ready);
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].id, "macos.accessibility");
    assert_eq!(checks[0].status, CheckStatus::Ok);
    assert_eq!(checks[1].id, "macos.screen_recording");
    assert_eq!(checks[1].status, CheckStatus::Warn);
    assert!(checks[1].fix.is_some());
    assert_eq!(meta["macosVersion"], json!("15.3.1"));

    let unified = UnifiedDevice::from_macos(report);
    assert_eq!(unified.id, "macos");
    assert_eq!(unified.platform, "macos");
    assert_eq!(unified.form_factor, Some(FormFactor::Desktop));
    assert_eq!(unified.device_os, Some(DeviceOs::MacOs));
    assert!(unified.ready);
    assert_eq!(unified.state, "ready");
    assert_eq!(unified.ios_version.as_deref(), Some("15.3.1"));

    let snap_json = json!({
        "ok": true,
        "app": "com.apple.Safari",
        "width": 1512,
        "height": 982,
        "elements": [
            {
                "role": "AXTextField",
                "title": "Address",
                "description": "Address and Search",
                "identifier": "URLField",
                "value": "https://example.com",
                "frame": [200, 42, 600, 28],
                "enabled": true,
                "focused": true,
                "selected": false,
                "actionable": true
            },
            {
                "role": "AXStaticText",
                "value": "Welcome to Example",
                "frame": [100, 180, 300, 24],
                "enabled": true,
                "focused": false,
                "selected": false,
                "actionable": false
            },
            {
                "role": "AXGroup",
                "title": "Sign In Card",
                "frame": [100, 240, 140, 36],
                "enabled": true,
                "focused": false,
                "selected": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Hidden Zero Box",
                "frame": [0, 0, 0, 0],
                "enabled": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Disabled Submit",
                "frame": [100, 320, 120, 32],
                "enabled": false,
                "focused": false,
                "selected": false,
                "actionable": false
            }
        ]
    });

    let raw_screen = parse_snapshot_response(&snap_json).expect("parse snapshot");
    assert_eq!(raw_screen.app.as_deref(), Some("com.apple.Safari"));
    assert_eq!(
        raw_screen.size,
        Some(ScreenSize {
            width: 1512,
            height: 982
        })
    );
    assert_eq!(raw_screen.elements.len(), 4);
    assert_eq!(raw_screen.elements[0].focused, Some(true));
    assert_eq!(
        raw_screen.elements[1].text.as_deref(),
        Some("Welcome to Example")
    );
    assert_eq!(raw_screen.elements[2].selected, Some(true));
    assert_eq!(raw_screen.elements[3].disabled, Some(true));

    let mut changed_screen = raw_screen.clone();
    changed_screen.app = Some("com.apple.Finder".to_string());

    let mut engine = InteractEngine::new(StaticMacScreenBackend {
        screens: vec![raw_screen.clone(), changed_screen],
        idx: 0,
        taps: Vec::new(),
    });
    let snap = engine.state().expect("snapshot seq 1");
    assert_eq!(snap.seq, 1);
    assert_eq!(snap.elements[0].r#ref.as_deref(), Some("e0"));
    assert_eq!(snap.elements[2].r#ref.as_deref(), Some("e2"));

    let interactive_json = snapshot_to_json(&snap, true);
    let interactive_refs: Vec<&str> = interactive_json["elements"]
        .as_array()
        .expect("elements array")
        .iter()
        .filter_map(|el| el["ref"].as_str())
        .collect();
    assert!(interactive_refs.contains(&"e0"));
    assert!(!interactive_refs.contains(&"e1"));
    assert!(interactive_refs.contains(&"e2"));
    let compact = format_snapshot_compact(&snap, true);
    assert!(compact.contains("e0") && compact.contains("com.apple.Safari"));

    let mut turn2 = InteractEngine::new(StaticMacScreenBackend {
        screens: vec![RawScreen {
            app: Some("com.apple.Finder".to_string()),
            ..raw_screen
        }],
        idx: 0,
        taps: Vec::new(),
    });
    turn2.restore_persisted(snap.seq, Some(snap));
    let err = turn2
        .tap(&Target::Ref {
            r#ref: "e0".to_string(),
            seq: Some(1),
        })
        .expect_err("app switch must trigger stale_ref");
    let cli_err = map_interact_error(err);
    assert_eq!(cli_err.code, "stale_ref");
    assert_eq!(
        cli_err.screen.as_ref().and_then(|s| s.app.as_deref()),
        Some("com.apple.Finder")
    );

    let multi_mon = parse_snapshot_response(&json!({
        "ok": true,
        "app": "com.apple.Safari",
        "width": 1800,
        "height": 1169,
        "elements": [
            {
                "role": "AXButton",
                "title": "Main Display Button",
                "frame": [100, 200, 120, 32],
                "enabled": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Secondary Display Button",
                "frame": [1900, 200, 120, 32],
                "enabled": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Negative Display Button",
                "frame": [-300, 100, 120, 32],
                "enabled": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Partial Edge Button",
                "frame": [1750, 1150, 100, 50],
                "enabled": true,
                "actionable": true
            }
        ]
    }))
    .expect("parse multi-monitor snapshot");
    assert_eq!(
        multi_mon.size,
        Some(ScreenSize {
            width: 1800,
            height: 1169
        })
    );
    assert_eq!(multi_mon.elements.len(), 2);
    assert_eq!(
        multi_mon.elements[0].text.as_deref(),
        Some("Main Display Button")
    );
    assert_eq!(multi_mon.elements[0].frame, [100, 200, 120, 32]);
    assert_eq!(
        multi_mon.elements[1].text.as_deref(),
        Some("Partial Edge Button")
    );
    assert_eq!(multi_mon.elements[1].frame, [1750, 1150, 50, 19]);
    assert!(multi_mon.elements[0].frame_center(multi_mon.size).is_some());
}

#[test]
fn macos_key_chord_parser_validates_and_normalizes_keys_and_chords() {
    use crate::cli::normalize_press_key_name;
    use crate::macos::{
        macos_scroll_deltas, parse_macos_key_chord, resolve_macos_app_target, MacosKeyChord,
    };

    assert_eq!(
        parse_macos_key_chord("cmd+c").expect("cmd+c"),
        MacosKeyChord {
            modifiers: vec!["cmd"],
            key: "c".to_string(),
        }
    );
    assert_eq!(
        parse_macos_key_chord("Shift+Command+P").expect("shift+cmd+p"),
        MacosKeyChord {
            modifiers: vec!["cmd", "shift"],
            key: "p".to_string(),
        }
    );
    assert_eq!(
        parse_macos_key_chord("opt+ctrl+return").expect("opt+ctrl+return"),
        MacosKeyChord {
            modifiers: vec!["ctrl", "alt"],
            key: "return".to_string(),
        }
    );
    assert_eq!(
        parse_macos_key_chord("return").expect("return").key,
        "return"
    );
    assert_eq!(
        parse_macos_key_chord("escape").expect("escape").key,
        "escape"
    );
    assert_eq!(parse_macos_key_chord("up").expect("up").key, "up");
    assert_eq!(parse_macos_key_chord("f12").expect("f12").key, "f12");

    assert_eq!(
        normalize_press_key_name("shift+cmd+p").expect("cli chord"),
        "cmd+shift+p"
    );
    assert_eq!(
        normalize_press_key_name("cmd+c").expect("cli cmd+c"),
        "cmd+c"
    );
    assert_eq!(
        normalize_press_key_name("space").expect("cli space"),
        "space"
    );
    assert_eq!(normalize_press_key_name("f5").expect("cli f5"), "f5");

    for bad in [
        "",
        "cmd",
        "cmd+",
        "+c",
        "cmd++c",
        "cmd+cmd+c",
        "cmd+shift",
        "bogus+c",
        "cmd+nonexistent",
        "unknown-key",
    ] {
        assert!(
            parse_macos_key_chord(bad).is_err(),
            "chord \"{bad}\" should be rejected"
        );
    }

    let screen = ScreenSize {
        width: 1440,
        height: 900,
    };
    let (horiz_down, vert_down) = macos_scroll_deltas(Direction::Down, 0.5, screen);
    assert_eq!(horiz_down, 0);
    assert!(vert_down < 0);
    let (horiz_up, vert_up) = macos_scroll_deltas(Direction::Up, 0.5, screen);
    assert_eq!(horiz_up, 0);
    assert!(vert_up > 0);
    let (horiz_right, vert_right) = macos_scroll_deltas(Direction::Right, 0.5, screen);
    assert!(horiz_right < 0);
    assert_eq!(vert_right, 0);

    assert_eq!(resolve_macos_app_target("safari"), "com.apple.Safari");
    assert_eq!(
        resolve_macos_app_target("com.apple.mobilesafari"),
        "com.apple.Safari"
    );
    assert_eq!(
        resolve_macos_app_target("settings"),
        "com.apple.systempreferences"
    );
    assert_eq!(
        resolve_macos_app_target("https://example.com/login"),
        "https://example.com/login"
    );
    assert_eq!(
        resolve_macos_app_target("Calculator"),
        "com.apple.calculator"
    );
}

#[test]
fn macos_helper_cache_enforces_sha256_stability_and_symlink_permission_safety() {
    use crate::macos::{
        ensure_private_cache_dir, helper_binary_path, helper_source_hash_16,
        verify_cached_helper_binary,
    };

    let h1 = helper_source_hash_16();
    let h2 = helper_source_hash_16();
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 16);
    assert!(h1
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    let tmp = tempfile::tempdir().expect("tempdir");
    let cache_dir = tmp.path().join("cache");
    let resolved = ensure_private_cache_dir(&cache_dir).expect("create 0700 cache dir");
    let bin_path = helper_binary_path(&resolved);
    assert_eq!(
        bin_path.file_name().and_then(|n| n.to_str()),
        Some(format!("macos-helper-{h1}").as_str())
    );
    assert!(!verify_cached_helper_binary(&bin_path).expect("missing binary returns Ok(false)"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};

        std::fs::write(&bin_path, b"#!/bin/sh\n").expect("write mock bin");
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700");
        assert!(verify_cached_helper_binary(&bin_path).expect("valid 0700 binary passes"));

        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
        let mode_err = verify_cached_helper_binary(&bin_path).expect_err("0755 binary refused");
        assert_eq!(mode_err.code, "unsafe_path");
        std::fs::remove_file(&bin_path).expect("remove mock bin");

        let decoy = tmp.path().join("decoy");
        std::fs::write(&decoy, b"decoy").expect("write decoy");
        symlink(&decoy, &bin_path).expect("symlink bin");
        let sym_err = verify_cached_helper_binary(&bin_path).expect_err("symlink binary refused");
        assert_eq!(sym_err.code, "unsafe_path");
        std::fs::remove_file(&bin_path).expect("remove symlink");

        let wide_dir = tmp.path().join("wide-cache");
        std::fs::create_dir(&wide_dir).expect("mkdir wide");
        std::fs::set_permissions(&wide_dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755 dir");
        let dir_err = ensure_private_cache_dir(&wide_dir).expect_err("0755 dir refused");
        assert_eq!(dir_err.code, "unsafe_path");

        let real_target = tmp.path().join("real-target");
        std::fs::create_dir(&real_target).expect("mkdir target");
        let link_dir = tmp.path().join("link-cache");
        symlink(&real_target, &link_dir).expect("symlink dir");
        let link_err = ensure_private_cache_dir(&link_dir).expect_err("symlink dir refused");
        assert_eq!(link_err.code, "unsafe_path");
    }
}

#[test]
fn macos_host_gating_and_phone_auto_selection_isolation() {
    use crate::backend::{select_default_local_device, DeviceOs, UnifiedDevice};
    use crate::macos::MacosDoctorReport;
    use lusor_drivers::adb::FormFactor;

    let mac_ready = UnifiedDevice::from_macos(MacosDoctorReport {
        accessibility_trusted: true,
        screen_recording_granted: true,
        frontmost_app: Some("com.apple.finder".to_string()),
        frontmost_app_name: Some("Finder".to_string()),
        display_width: 1512,
        display_height: 982,
        macos_version: "15.3".to_string(),
        host_name: "Dev-MacBook".to_string(),
        arch: "arm64".to_string(),
        accessibility_hint: None,
        screen_recording_hint: None,
    });

    let only_mac = vec![mac_ready.clone()];
    let err = select_default_local_device(&only_mac)
        .expect_err("bare auto-select must not pick macOS desktop");
    assert_eq!(err.code, "device_unavailable");

    let phone_ready = UnifiedDevice {
        id: "emulator-5554".to_string(),
        platform: "android",
        form_factor: Some(FormFactor::Phone),
        device_os: Some(DeviceOs::Android),
        state: "device".to_string(),
        transport: Some("emulator".to_string()),
        name: Some("Pixel 9".to_string()),
        alias: None,
        model: Some("Pixel 9".to_string()),
        ios_version: None,
        driver: "adb".to_string(),
        ready: true,
        recovery_hint: None,
    };
    let mixed = vec![phone_ready, mac_ready];
    let picked =
        select_default_local_device(&mixed).expect("sole ready phone auto-selected alongside mac");
    assert_eq!(picked.id, "emulator-5554");
    assert_eq!(picked.platform, "android");

    let tmp = tempfile::tempdir().expect("tempdir");
    let key = default_session_key(false, TargetPlatform::MacOs, "macos");
    assert_eq!(key, "macos-macos");
    let sess = PersistedSession {
        key: key.clone(),
        platform: TargetPlatform::MacOs,
        device: "macos".to_string(),
        endpoint: Some("macos-native".to_string()),
        cloud: false,
        cloud_task_id: None,
        seq: 2,
        snapshot: None,
    };
    save_session(tmp.path(), &sess).expect("save macos session");
    let loaded = load_session_optional(tmp.path(), &key)
        .expect("load macos session")
        .expect("present");
    assert_eq!(loaded, sess);

    let cloud_parsed =
        parse_args(&s(&["--cloud", "--platform", "macos", "devices"])).expect("parse");
    let cloud_err = dispatch_command(&cloud_parsed.global, &cloud_parsed.command)
        .expect_err("cloud + macos rejected");
    assert_eq!(cloud_err.code, "unsupported_cloud_platform");

    #[cfg(not(target_os = "macos"))]
    {
        for argv in [
            vec!["--platform", "macos", "devices"],
            vec!["--platform", "macos", "doctor"],
            vec!["doctor", "macos"],
            vec!["--platform", "macos", "snapshot"],
            vec!["-d", "macos", "snapshot"],
        ] {
            let parsed = parse_args(&s(&argv)).expect("parse");
            let err = dispatch_command(&parsed.global, &parsed.command)
                .expect_err("non-macOS host must return not_supported_on_host");
            assert_eq!(
                err.code, "not_supported_on_host",
                "argv={argv:?} got code {}",
                err.code
            );
            assert!(
                err.hint.as_deref().is_some_and(|h| h.contains("--cloud")),
                "hint should mention --cloud for Cloud devices"
            );
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_http_tokenless_refuses_macos_desktop_but_auth_http_and_stdio_allow_it() {
    use crate::mcp::{handle_jsonrpc_line, McpHttpConfig, McpHttpServer};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let post_mcp = |port: u16, headers: &str, body: &str| -> (u16, String, Value) {
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (st, raw_head, raw_body) = send_raw_http(port, &req);
        let val = if raw_body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw_body).unwrap_or(Value::Null)
        };
        (st, raw_head, val)
    };
    let extract_header = |raw_head: &str, name: &str| -> Option<String> {
        let lower = name.to_ascii_lowercase();
        for line in raw_head.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().to_ascii_lowercase() == lower {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    };

    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#;

    let tokenless_calls = Arc::new(AtomicUsize::new(0));
    let tokenless_calls_cb = Arc::clone(&tokenless_calls);
    let server = McpHttpServer::bind_with_executor(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: None,
            bearer_token_env: None,
        },
        move |_global, _cmd| {
            tokenless_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(CommandOutput::ok("mock ok", json!({ "ok": true })))
        },
    )
    .expect("bind tokenless mcp http");
    let port = server.info().port;
    let shutdown = server.shutdown_handle();
    let handle = thread::spawn(move || server.serve());

    let (st, head, _) = post_mcp(port, "", init_body);
    assert_eq!(st, 200);
    let sid = extract_header(&head, "Mcp-Session-Id").expect("session id");
    let sess_hdr = format!("Mcp-Session-Id: {sid}\r\n");

    let blocked_calls = [
        json!({ "name": "phone_snapshot", "arguments": { "platform": "macos" } }),
        json!({ "name": "phone_read", "arguments": { "platform": "mac" } }),
        json!({ "name": "phone_screenshot", "arguments": { "platform": "desktop" } }),
        json!({ "name": "phone_tap", "arguments": { "device": "macos", "x": 10, "y": 20 } }),
        json!({ "name": "phone_type", "arguments": { "device": "MACOS", "text": "hi" } }),
        json!({ "name": "phone_swipe", "arguments": { "platform": "macos", "direction": "up" } }),
        json!({ "name": "phone_scroll", "arguments": { "platform": "macos", "direction": "down" } }),
        json!({ "name": "phone_press", "arguments": { "platform": "macos", "key": "return" } }),
        json!({ "name": "phone_open", "arguments": { "platform": "macos", "target": "safari" } }),
        json!({ "name": "phone_devices", "arguments": { "platform": "macos" } }),
        json!({ "name": "phone_doctor", "arguments": { "target": "macos" } }),
        json!({ "name": "phone_doctor", "arguments": { "target": "desktop" } }),
    ];
    for (idx, params) in blocked_calls.iter().enumerate() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": idx + 10,
            "method": "tools/call",
            "params": params
        })
        .to_string();
        let (st, _, resp) = post_mcp(port, &sess_hdr, &req);
        assert_eq!(st, 200, "case {idx} should return JSON-RPC error payload");
        assert_eq!(
            resp.pointer("/result/isError"),
            Some(&json!(true)),
            "case {idx} must be refused on tokenless HTTP MCP: {resp}"
        );
        assert_eq!(
            resp.pointer("/result/structuredContent/code"),
            Some(&json!("auth_required")),
            "case {idx} must report auth_required: {resp}"
        );
    }
    assert_eq!(
        tokenless_calls.load(Ordering::SeqCst),
        0,
        "executor must never run for tokenless HTTP macOS desktop requests"
    );

    let android_req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": { "name": "phone_snapshot", "arguments": { "platform": "android" } }
    })
    .to_string();
    let (st, _, resp) = post_mcp(port, &sess_hdr, &android_req);
    assert_eq!(st, 200);
    assert_ne!(resp.pointer("/result/isError"), Some(&json!(true)));
    assert_eq!(tokenless_calls.load(Ordering::SeqCst), 1);

    shutdown.store(true, Ordering::SeqCst);
    handle.join().expect("join tokenless server");

    for defaults in [
        GlobalOptions {
            platform: Some(TargetPlatform::MacOs),
            ..GlobalOptions::default()
        },
        GlobalOptions {
            device: Some("macos".to_string()),
            ..GlobalOptions::default()
        },
    ] {
        let default_calls = Arc::new(AtomicUsize::new(0));
        let default_calls_cb = Arc::clone(&default_calls);
        let srv = McpHttpServer::bind_with_executor(
            McpHttpConfig {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                defaults,
                bearer_token: None,
                bearer_token_env: None,
            },
            move |_global, _cmd| {
                default_calls_cb.fetch_add(1, Ordering::SeqCst);
                Ok(CommandOutput::ok("mock ok", json!({ "ok": true })))
            },
        )
        .expect("bind default-macos tokenless server");
        let p = srv.info().port;
        let sd = srv.shutdown_handle();
        let h = thread::spawn(move || srv.serve());

        let (_, hd, _) = post_mcp(p, "", init_body);
        let sid = extract_header(&hd, "Mcp-Session-Id").expect("session id");
        let sh = format!("Mcp-Session-Id: {sid}\r\n");

        for tool in ["phone_snapshot", "phone_devices", "phone_doctor"] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 200,
                "method": "tools/call",
                "params": { "name": tool, "arguments": {} }
            })
            .to_string();
            let (st, _, resp) = post_mcp(p, &sh, &req);
            assert_eq!(st, 200);
            assert_eq!(resp.pointer("/result/isError"), Some(&json!(true)));
            assert_eq!(
                resp.pointer("/result/structuredContent/code"),
                Some(&json!("auth_required"))
            );
        }
        assert_eq!(default_calls.load(Ordering::SeqCst), 0);
        sd.store(true, Ordering::SeqCst);
        h.join().expect("join default-macos server");
    }

    let auth_calls = Arc::new(AtomicUsize::new(0));
    let auth_calls_cb = Arc::clone(&auth_calls);
    let bearer = "desktop-auth-secret-token".to_string();
    let auth_srv = McpHttpServer::bind_with_executor(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: Some(bearer.clone()),
            bearer_token_env: Some("TEST_MACOS_TOKEN".to_string()),
        },
        move |_global, _cmd| {
            auth_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(CommandOutput::ok("mock macos ok", json!({ "ok": true })))
        },
    )
    .expect("bind authed mcp http");
    let auth_port = auth_srv.info().port;
    let auth_sd = auth_srv.shutdown_handle();
    let auth_handle = thread::spawn(move || auth_srv.serve());

    let auth_hdr = format!("Authorization: Bearer {bearer}\r\n");
    let (st, hd, _) = post_mcp(auth_port, &auth_hdr, init_body);
    assert_eq!(st, 200);
    let sid = extract_header(&hd, "Mcp-Session-Id").expect("session id");
    let auth_sess_hdr = format!("{auth_hdr}Mcp-Session-Id: {sid}\r\n");
    let mac_req = json!({
        "jsonrpc": "2.0",
        "id": 300,
        "method": "tools/call",
        "params": { "name": "phone_snapshot", "arguments": { "platform": "macos" } }
    })
    .to_string();
    let (st, _, resp) = post_mcp(auth_port, &auth_sess_hdr, &mac_req);
    assert_eq!(st, 200);
    assert_ne!(resp.pointer("/result/isError"), Some(&json!(true)));
    assert_eq!(auth_calls.load(Ordering::SeqCst), 1);
    auth_sd.store(true, Ordering::SeqCst);
    auth_handle.join().expect("join authed server");

    let stdio_calls = Arc::new(AtomicUsize::new(0));
    let stdio_calls_cb = Arc::clone(&stdio_calls);
    let stdio_req = json!({
        "jsonrpc": "2.0",
        "id": 400,
        "method": "tools/call",
        "params": { "name": "phone_snapshot", "arguments": { "device": "macos" } }
    })
    .to_string();
    let stdio_resp = handle_jsonrpc_line(
        &stdio_req,
        &GlobalOptions::default(),
        &move |_global, _cmd| {
            stdio_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(CommandOutput::ok("stdio macos ok", json!({ "ok": true })))
        },
    )
    .expect("stdio response");
    assert_ne!(stdio_resp.pointer("/result/isError"), Some(&json!(true)));
    assert_eq!(stdio_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn macos_target_rejects_conflicting_mobile_transports_and_cloud_cdp() {
    use crate::mcp::parse_mcp_tool_call;

    let conflicting_cli_cases = [
        vec![
            "-d",
            "macos",
            "--wda-url",
            "http://127.0.0.1:8100",
            "snapshot",
        ],
        vec![
            "-d",
            "macos",
            "--vphone-sock",
            "/tmp/vphone.sock",
            "snapshot",
        ],
        vec![
            "-d",
            "macos",
            "--vphone-url",
            "http://127.0.0.1:9000",
            "snapshot",
        ],
        vec!["-d", "macos", "--x86sim-bin", "/usr/bin/true", "snapshot"],
        vec![
            "-d",
            "macos",
            "--x86sim-url",
            "http://127.0.0.1:8787",
            "snapshot",
        ],
        vec![
            "-d",
            "macos",
            "--x86sim-sock",
            "/tmp/x86sim.sock",
            "snapshot",
        ],
        vec!["-d", "macos", "--direct-adb", "snapshot"],
        vec!["-d", "macos", "--embedded-usbmuxd", "snapshot"],
        vec!["--platform", "macos", "--embedded-usbmuxd", "snapshot"],
    ];
    for argv in conflicting_cli_cases {
        let err = parse_args(&s(&argv))
            .expect_err(&format!("CLI must reject conflicting flags: {argv:?}"));
        assert_eq!(err.code, "bad_request", "argv={argv:?}");
    }

    let direct_global = GlobalOptions {
        device: Some("macos".to_string()),
        wda_url: Some("http://127.0.0.1:8100".to_string()),
        ..GlobalOptions::default()
    };
    let err = dispatch_command(
        &direct_global,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::default(),
            screenshot: None,
            som: None,
        },
    )
    .expect_err("dispatch_command must reject -d macos + wda_url");
    assert_eq!(err.code, "bad_request");

    let mcp_err = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "device": "macos", "wdaUrl": "http://127.0.0.1:8100" }),
        &GlobalOptions::default(),
    )
    .expect_err("MCP must reject device: macos + wdaUrl");
    assert_eq!(mcp_err.code, "bad_request");

    let mcp_embedded_err = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "device": "macos" }),
        &GlobalOptions {
            embedded_usbmuxd: true,
            ..GlobalOptions::default()
        },
    )
    .expect_err("MCP must reject device: macos + default embedded_usbmuxd");
    assert_eq!(mcp_embedded_err.code, "bad_request");

    for argv in [
        vec!["--cloud", "--platform", "macos", "browser", "ws"],
        vec!["--cloud", "-d", "macos", "browser", "ws"],
        vec!["--cloud", "--platform", "macos", "cdp", "ws"],
    ] {
        let parsed = parse_args(&s(&argv)).expect("parse cloud cdp");
        let err = dispatch_command(&parsed.global, &parsed.command)
            .expect_err(&format!("Cloud CDP must reject macOS target: {argv:?}"));
        assert_eq!(err.code, "unsupported_cloud_platform", "argv={argv:?}");
    }
}

#[test]
fn macos_som_overlay_maps_main_display_refs_1_to_1_despite_secondary_display_elements() {
    use crate::macos::parse_snapshot_response;
    use crate::vision::{decode_png_rgba, encode_png_rgba, render_som_overlay, RgbaImage};
    use lusor_drivers::interact::SnapshotScreen;

    let base_img = RgbaImage {
        width: 200,
        height: 100,
        pixels: [0, 0, 0, 255].repeat(200 * 100),
    };
    let png = encode_png_rgba(&base_img).expect("encode synthetic main-display png");

    let raw = parse_snapshot_response(&json!({
        "ok": true,
        "app": "com.apple.Safari",
        "width": 200,
        "height": 100,
        "elements": [
            {
                "role": "AXButton",
                "title": "Main Button",
                "frame": [50, 30, 40, 20],
                "enabled": true,
                "actionable": true
            },
            {
                "role": "AXButton",
                "title": "Secondary Display Button",
                "frame": [400, 30, 40, 20],
                "enabled": true,
                "actionable": true
            }
        ]
    }))
    .expect("parse snapshot");

    assert_eq!(
        raw.size,
        Some(ScreenSize {
            width: 200,
            height: 100
        })
    );
    assert_eq!(raw.elements.len(), 1);

    let mut el = raw.elements[0].clone();
    el.r#ref = Some("e0".to_string());
    let snap = SnapshotScreen {
        seq: 1,
        size: raw.size,
        app: raw.app,
        elements: vec![el],
        formatted: None,
    };

    let som_png = render_som_overlay(&png, &snap).expect("render SoM overlay");
    let decoded = decode_png_rgba(&som_png).expect("decode SoM overlay");

    let px = |x: usize, y: usize| -> [u8; 3] {
        let off = (y * (decoded.width as usize) + x) * 4;
        [
            decoded.pixels[off],
            decoded.pixels[off + 1],
            decoded.pixels[off + 2],
        ]
    };
    assert_eq!(
        px(70, 30),
        [220, 38, 38],
        "SoM box top edge must align 1:1 with main-display frame [50, 30, 40, 20]"
    );
    assert_eq!(px(25, 30), [0, 0, 0]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn macos_screenshot_temp_dir_raii_cleanup_and_bounded_helper_io() {
    use crate::macos::{read_and_validate_png_file, PrivateScreenshotTempDir};
    use std::fs;
    use std::time::{Duration, Instant};

    let base = tempfile::tempdir().expect("tempdir");
    let (dir_path, file_path) = {
        let guard = PrivateScreenshotTempDir::create_in(base.path()).expect("create temp dir");
        let dir = guard.dir_path().to_path_buf();
        let file = guard.file_path().to_path_buf();
        assert!(dir.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&dir).expect("stat dir").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "temp screenshot dir must be 0700");
        }

        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        fake_png.extend_from_slice(&[0u8; 32]);
        fs::write(&file, &fake_png).expect("write fake png");
        let read_back = read_and_validate_png_file(&file).expect("valid png");
        assert_eq!(read_back, fake_png);

        fs::write(&file, b"not a png at all 1234567890").expect("write junk");
        let bad = read_and_validate_png_file(&file).expect_err("junk rejected");
        assert_eq!(bad.code, "screenshot_error");

        (dir, file)
    };
    assert!(
        !file_path.exists(),
        "screenshot file must be cleaned up on Drop"
    );
    assert!(
        !dir_path.exists(),
        "screenshot temp dir must be cleaned up on Drop"
    );

    #[cfg(unix)]
    {
        use crate::macos::run_command_bounded;
        use std::path::Path;

        let big_stdin = vec![b'x'; 256 * 1024];
        let start = Instant::now();
        let err = run_command_bounded(
            Path::new("/bin/sh"),
            &["-c", "sleep 5"],
            Some(&big_stdin),
            Duration::from_millis(250),
            64 * 1024,
        )
        .expect_err("hung helper must time out");
        assert_eq!(err.code, "timeout");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "bounded helper timeout stalled too long: {:?}",
            start.elapsed()
        );

        let start2 = Instant::now();
        let err2 = run_command_bounded(
            Path::new("/bin/sh"),
            &["-c", "(sleep 5) &"],
            None,
            Duration::from_millis(250),
            64 * 1024,
        )
        .expect_err("inherited open stdout must time out cleanly");
        assert_eq!(err2.code, "timeout");
        assert!(
            start2.elapsed() < Duration::from_secs(2),
            "stdout reader join stalled past deadline: {:?}",
            start2.elapsed()
        );

        let pid_file = base.path().join("descendant.pid");
        let script = format!(
            "sleep 30 &\nchild=$!\necho \"$child\" > \"{}\"\ntrap 'kill \"$child\" 2>/dev/null; wait \"$child\" 2>/dev/null; exit 143' TERM\nwait \"$child\"\n",
            pid_file.display()
        );
        let start3 = Instant::now();
        let err3 = run_command_bounded(
            Path::new("/bin/sh"),
            &["-c", &script],
            None,
            Duration::from_millis(300),
            64 * 1024,
        )
        .expect_err("hung helper with descendant must time out");
        assert_eq!(err3.code, "timeout");
        assert!(
            start3.elapsed() < Duration::from_secs(2),
            "graceful SIGTERM descendant teardown took too long: {:?}",
            start3.elapsed()
        );
        if let Ok(pid_raw) = fs::read_to_string(&pid_file) {
            let pid = pid_raw.trim();
            if !pid.is_empty() {
                let alive = std::process::Command::new("/bin/kill")
                    .args(["-0", pid])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                assert!(
                    !alive,
                    "descendant pid {pid} must be terminated on helper timeout"
                );
            }
        }

        let start4 = Instant::now();
        let err4 = run_command_bounded(
            Path::new("/bin/sh"),
            &["-c", "(sleep 5 >&2) &"],
            None,
            Duration::from_millis(250),
            64 * 1024,
        )
        .expect_err("inherited open stderr must return timeout instead of empty output");
        assert_eq!(err4.code, "timeout");
        assert!(
            start4.elapsed() < Duration::from_secs(2),
            "stderr timeout stalled too long: {:?}",
            start4.elapsed()
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn macos_post_resolution_guard_blocks_display_name_on_tokenless_http_and_mobile_flags() {
    use crate::backend::{target_from_selected_unified, UnifiedDevice};
    use crate::device_aliases::{resolve_device_query, DeviceLookup, DeviceRegistry};
    use crate::macos::MacosDoctorReport;
    use crate::mcp::{handle_jsonrpc_line, McpHttpConfig, McpHttpServer};
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let report = MacosDoctorReport {
        host_name: "MacBook Pro".to_string(),
        macos_version: "15.4".to_string(),
        arch: "arm64".to_string(),
        accessibility_trusted: true,
        screen_recording_granted: true,
        frontmost_app: Some("com.apple.Safari".to_string()),
        frontmost_app_name: Some("Safari".to_string()),
        display_width: 1440,
        display_height: 900,
        accessibility_hint: None,
        screen_recording_hint: None,
    };
    let mac_dev = UnifiedDevice::from_macos(report);
    let resolvable = vec![mac_dev.to_resolvable()];
    let registry = DeviceRegistry::default();

    assert_eq!(
        resolve_device_query("MacBook Pro", &resolvable, &registry).expect("resolve display name"),
        DeviceLookup::MatchedLive("macos".to_string())
    );
    assert_eq!(
        resolve_device_query("Mac (arm64)", &resolvable, &registry).expect("resolve model"),
        DeviceLookup::MatchedLive("macos".to_string())
    );

    let tokenless_global = GlobalOptions {
        device: Some("MacBook Pro".to_string()),
        disallow_macos_desktop: true,
        ..GlobalOptions::default()
    };
    let auth_err = target_from_selected_unified(&tokenless_global, &mac_dev, &[], &[], &[], None)
        .err()
        .expect("tokenless HTTP display-name resolution to macOS must fail");
    assert_eq!(auth_err.code, "auth_required");

    for mobile_global in [
        GlobalOptions {
            device: Some("MacBook Pro".to_string()),
            direct_adb: true,
            ..GlobalOptions::default()
        },
        GlobalOptions {
            device: Some("MacBook Pro".to_string()),
            embedded_usbmuxd: true,
            ..GlobalOptions::default()
        },
        GlobalOptions {
            device: Some("MacBook Pro".to_string()),
            wda_url: Some("http://127.0.0.1:8100".to_string()),
            ..GlobalOptions::default()
        },
        GlobalOptions {
            device: Some("MacBook Pro".to_string()),
            vphone_sock: Some("/tmp/vphone.sock".to_string()),
            ..GlobalOptions::default()
        },
        GlobalOptions {
            device: Some("MacBook Pro".to_string()),
            x86sim_url: Some("http://127.0.0.1:8787".to_string()),
            ..GlobalOptions::default()
        },
    ] {
        let err = target_from_selected_unified(&mobile_global, &mac_dev, &[], &[], &[], None)
            .err()
            .expect("mobile transport flag with display-name macOS target must fail");
        assert_eq!(err.code, "bad_request");
    }

    let post_mcp = |port: u16, extra_headers: &str, body: &str| -> (u16, String, Value) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).expect("write");
        let mut raw = String::new();
        s.read_to_string(&mut raw).expect("read");
        let (head, body_str) = raw.split_once("\r\n\r\n").expect("split http");
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        let json_body: Value = serde_json::from_str(body_str.trim()).unwrap_or(Value::Null);
        (status, head.to_string(), json_body)
    };
    let extract_header = |headers: &str, name: &str| -> Option<String> {
        headers.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };

    let mac_for_srv = mac_dev.clone();
    let srv = McpHttpServer::bind_with_executor(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: None,
            bearer_token_env: None,
        },
        move |global, _cmd| {
            assert!(
                global.disallow_macos_desktop,
                "tokenless HTTP MCP must set disallow_macos_desktop"
            );
            let _target = target_from_selected_unified(global, &mac_for_srv, &[], &[], &[], None)?;
            Ok(CommandOutput::ok("unexpected", json!({ "ok": true })))
        },
    )
    .expect("bind tokenless http");
    let port = srv.info().port;
    let sd = srv.shutdown_handle();
    let handle = thread::spawn(move || srv.serve());

    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let (st, hdrs, _) = post_mcp(port, "", init_body);
    assert_eq!(st, 200);
    let sid = extract_header(&hdrs, "Mcp-Session-Id").expect("session id");
    let sess_hdr = format!("Mcp-Session-Id: {sid}\r\n");

    let display_name_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "phone_snapshot", "arguments": { "device": "MacBook Pro" } }
    })
    .to_string();
    let (st, _, resp) = post_mcp(port, &sess_hdr, &display_name_req);
    assert_eq!(st, 200);
    assert_eq!(resp.pointer("/result/isError"), Some(&json!(true)));
    assert_eq!(
        resp.pointer("/result/structuredContent/code"),
        Some(&json!("auth_required"))
    );
    sd.store(true, Ordering::SeqCst);
    handle.join().expect("join tokenless server");

    let saw_allowed = Arc::new(AtomicBool::new(false));
    let saw_allowed_cb = Arc::clone(&saw_allowed);
    let stdio_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "phone_snapshot", "arguments": { "device": "MacBook Pro" } }
    })
    .to_string();
    let stdio_resp = handle_jsonrpc_line(
        &stdio_req,
        &GlobalOptions::default(),
        &move |global, _cmd| {
            assert!(!global.disallow_macos_desktop);
            saw_allowed_cb.store(true, Ordering::SeqCst);
            Ok(CommandOutput::ok("stdio ok", json!({ "ok": true })))
        },
    )
    .expect("stdio response");
    assert_ne!(stdio_resp.pointer("/result/isError"), Some(&json!(true)));
    assert!(saw_allowed.load(Ordering::SeqCst));
}

#[test]
#[allow(clippy::too_many_lines)]
fn tokenless_http_generic_doctor_skips_macos_desktop_probe() {
    use crate::doctor::{run_doctor, should_run_macos_doctor_checks};
    use crate::mcp::{McpHttpConfig, McpHttpServer};
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::atomic::Ordering;
    use std::thread;

    let tokenless = GlobalOptions {
        disallow_macos_desktop: true,
        ..GlobalOptions::default()
    };
    assert!(!should_run_macos_doctor_checks(
        &tokenless,
        DoctorTarget::All,
        true
    ));
    assert!(!should_run_macos_doctor_checks(
        &tokenless,
        DoctorTarget::MacOs,
        true
    ));

    let authed = GlobalOptions::default();
    assert!(should_run_macos_doctor_checks(
        &authed,
        DoctorTarget::All,
        true
    ));
    assert!(should_run_macos_doctor_checks(
        &authed,
        DoctorTarget::MacOs,
        true
    ));
    assert!(!should_run_macos_doctor_checks(
        &authed,
        DoctorTarget::All,
        false
    ));

    let explicit_err = run_doctor(&tokenless, DoctorTarget::MacOs)
        .expect_err("explicit macos doctor must fail when disallow_macos_desktop is set");
    assert_eq!(explicit_err.code, "auth_required");

    let srv = McpHttpServer::bind_with_executor(
        McpHttpConfig {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            defaults: GlobalOptions::default(),
            bearer_token: None,
            bearer_token_env: None,
        },
        move |global, cmd| {
            assert!(global.disallow_macos_desktop);
            assert_eq!(*cmd, Command::Doctor(DoctorTarget::All));
            assert!(!should_run_macos_doctor_checks(
                global,
                DoctorTarget::All,
                true
            ));
            Ok(CommandOutput::ok(
                "doctor ok",
                json!({ "ok": true, "macos": Value::Null, "checks": [] }),
            ))
        },
    )
    .expect("bind tokenless doctor server");
    let port = srv.info().port;
    let sd = srv.shutdown_handle();
    let handle = thread::spawn(move || srv.serve());

    let post_mcp = |extra_headers: &str, body: &str| -> (u16, String, Value) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).expect("write");
        let mut raw = String::new();
        s.read_to_string(&mut raw).expect("read");
        let (head, body_str) = raw.split_once("\r\n\r\n").expect("split http");
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        let json_body: Value = serde_json::from_str(body_str.trim()).unwrap_or(Value::Null);
        (status, head.to_string(), json_body)
    };
    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let (st, hdrs, _) = post_mcp("", init_body);
    assert_eq!(st, 200);
    let sid = hdrs
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("Mcp-Session-Id")
                .then(|| v.trim().to_string())
        })
        .expect("session id");
    let sess_hdr = format!("Mcp-Session-Id: {sid}\r\n");

    let doc_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "phone_doctor", "arguments": {} }
    })
    .to_string();
    let (st, _, resp) = post_mcp(&sess_hdr, &doc_req);
    assert_eq!(st, 200);
    assert_ne!(resp.pointer("/result/isError"), Some(&json!(true)));
    assert_eq!(
        resp.pointer("/result/structuredContent/macos"),
        Some(&Value::Null)
    );

    sd.store(true, Ordering::SeqCst);
    handle.join().expect("join tokenless doctor server");
}

#[test]
fn cloud_open_alias_resolution_and_http_400_hint() {
    use crate::cloud::{
        build_cloud_open_action_for_platform, format_cloud_interact_http_error,
        resolve_cloud_open_target,
    };

    assert_eq!(
        build_cloud_open_action_for_platform("settings", Platform::Android),
        json!({ "type": "openApp", "app": "com.android.settings" })
    );
    assert_eq!(
        build_cloud_open_action_for_platform("settings", Platform::Ios),
        json!({ "type": "openApp", "app": "com.apple.Preferences" })
    );
    assert_eq!(
        build_cloud_open_action_for_platform("safari", Platform::Ios),
        json!({ "type": "openApp", "app": "com.apple.mobilesafari" })
    );
    assert_eq!(
        build_cloud_open_action_for_platform("chrome", Platform::Android),
        json!({ "type": "openApp", "app": "com.android.chrome" })
    );

    // Explicit package/bundle IDs stay unchanged across platforms.
    assert_eq!(
        build_cloud_open_action_for_platform("com.android.settings", Platform::Ios),
        json!({ "type": "openApp", "app": "com.android.settings" })
    );
    assert_eq!(
        build_cloud_open_action_for_platform("com.apple.Preferences", Platform::Android),
        json!({ "type": "openApp", "app": "com.apple.Preferences" })
    );

    // URLs pass through as openUrl on both platforms.
    assert_eq!(
        build_cloud_open_action_for_platform("https://lusor.ai", Platform::Android),
        json!({ "type": "openUrl", "url": "https://lusor.ai" })
    );
    assert_eq!(
        build_cloud_open_action_for_platform("https://lusor.ai", Platform::Ios),
        json!({ "type": "openUrl", "url": "https://lusor.ai" })
    );

    // Unknown bare alias passes through unchanged so the server or hint handles it.
    assert_eq!(
        resolve_cloud_open_target("unrecognizedapp", Platform::Android),
        "unrecognizedapp"
    );

    let err = format_cloud_interact_http_error(
        400,
        r#"{"error":"direct (openApp) app must be a package or bundle id"}"#,
        &json!({ "type": "openApp", "app": "unrecognizedapp" }),
    );
    assert_eq!(err.code, "cloud_error");
    assert!(err.message.contains("HTTP 400"));
    let hint = err.hint.as_deref().expect("openApp 400 hint");
    assert!(hint.contains("unrecognizedapp"));
    assert!(hint.contains("com.android.settings"));
    assert!(hint.contains("com.apple.Preferences"));
    assert!(hint.contains("phone apps"));

    // Non-400 and non-openApp errors do not attach the openApp hint.
    let err_500 = format_cloud_interact_http_error(
        500,
        r#"{"error":"internal"}"#,
        &json!({ "type": "openApp", "app": "unrecognizedapp" }),
    );
    assert!(err_500.hint.is_none());

    let err_tap = format_cloud_interact_http_error(
        400,
        r#"{"error":"bad tap"}"#,
        &json!({ "type": "tap", "x": 10, "y": 20 }),
    );
    assert!(err_tap.hint.is_none());
}

#[test]
#[allow(clippy::too_many_lines)]
fn cloud_open_resolves_device_platform_and_surfaces_400_hint() {
    use crate::cloud::{run_cloud_open_at, CloudConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tempfile::TempDir;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cloud");
    let port = listener.local_addr().expect("local addr").port();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_srv = Arc::clone(&shutdown);
    let posted_directs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let posts_srv = Arc::clone(&posted_directs);
    let task_counter = Arc::new(AtomicUsize::new(0));
    let counter_srv = Arc::clone(&task_counter);

    let srv_handle = thread::spawn(move || {
        listener.set_nonblocking(true).expect("nonblocking");
        while !shutdown_srv.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if raw.len() >= he + content_len {
                        break;
                    }
                }
            }
            let head_end = header_end.unwrap_or(raw.len());
            let head_str = String::from_utf8_lossy(&raw[..head_end]);
            let first_line = head_str.lines().next().unwrap_or("");
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("");
            let body_bytes = &raw[head_end..raw.len().min(head_end + content_len)];
            let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

            let (status_line, resp_body) = if method == "GET" && path == "/v1/devices" {
                (
                    "200 OK",
                    json!({
                        "data": [
                            { "id": "cloud-and-1", "name": "Cloud Android", "connected": true, "platform": "android" },
                            { "id": "cloud-ios-1", "name": "Cloud iPhone", "connected": true, "platform": "ios" }
                        ]
                    })
                    .to_string(),
                )
            } else if method == "POST" && path.starts_with("/v1/interact") {
                let direct = body_json.get("direct").cloned().unwrap_or(Value::Null);
                posts_srv.lock().unwrap().push(direct.clone());
                let is_bare_app = direct.get("type").and_then(Value::as_str) == Some("openApp")
                    && direct
                        .get("app")
                        .and_then(Value::as_str)
                        .is_some_and(|a| !a.contains('.'));
                if is_bare_app {
                    (
                        "400 Bad Request",
                        json!({ "error": "direct (openApp) app must be a package or bundle id" })
                            .to_string(),
                    )
                } else {
                    let id_num = counter_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        "200 OK",
                        json!({ "id": format!("task-{id_num}") }).to_string(),
                    )
                }
            } else if method == "GET" && path.starts_with("/v1/interact/task-") {
                (
                    "200 OK",
                    json!({ "success": true, "status": "completed" }).to_string(),
                )
            } else {
                ("404 Not Found", json!({ "error": "not found" }).to_string())
            };

            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let cfg = CloudConfig {
        api_key: "test-key".to_string(),
        api_url: format!("http://127.0.0.1:{port}"),
    };
    let tmp = TempDir::new().expect("tempdir");
    let sessions_dir = tmp.path().join("sessions");
    let leases_path = tmp.path().join("leases.json");

    // 1. Android cloud device without --platform resolves `settings` -> `com.android.settings`.
    let android_global = GlobalOptions {
        cloud: true,
        device: Some("cloud-and-1".to_string()),
        ..GlobalOptions::default()
    };
    let out_and = run_cloud_open_at(
        &cfg,
        &android_global,
        "settings",
        &sessions_dir,
        &leases_path,
        None,
    )
    .expect("android cloud open settings");
    assert_eq!(out_and.json["target"], json!("com.android.settings"));

    // 2. iOS cloud device without --platform resolves `settings` -> `com.apple.Preferences`.
    let ios_global = GlobalOptions {
        cloud: true,
        device: Some("cloud-ios-1".to_string()),
        ..GlobalOptions::default()
    };
    let out_ios = run_cloud_open_at(
        &cfg,
        &ios_global,
        "settings",
        &sessions_dir,
        &leases_path,
        None,
    )
    .expect("ios cloud open settings");
    assert_eq!(out_ios.json["target"], json!("com.apple.Preferences"));

    // 3. URL passes through as openUrl.
    let out_url = run_cloud_open_at(
        &cfg,
        &ios_global,
        "https://lusor.ai",
        &sessions_dir,
        &leases_path,
        None,
    )
    .expect("ios cloud open url");
    assert_eq!(out_url.json["target"], json!("https://lusor.ai"));

    // 4. Unrecognized bare alias gets HTTP 400 with actionable hint.
    let err = run_cloud_open_at(
        &cfg,
        &android_global,
        "unknownapp",
        &sessions_dir,
        &leases_path,
        None,
    )
    .expect_err("unknown bare app should return HTTP 400 error");
    assert_eq!(err.code, "cloud_error");
    let hint = err.hint.as_deref().expect("actionable hint");
    assert!(hint.contains("unknownapp"));
    assert!(hint.contains("com.android.settings"));
    assert!(hint.contains("com.apple.Preferences"));
    assert!(hint.contains("phone apps"));

    let posts = posted_directs.lock().unwrap().clone();
    assert_eq!(
        posts,
        vec![
            json!({ "type": "openApp", "app": "com.android.settings" }),
            json!({ "type": "openApp", "app": "com.apple.Preferences" }),
            json!({ "type": "openUrl", "url": "https://lusor.ai" }),
            json!({ "type": "openApp", "app": "unknownapp" }),
        ]
    );

    shutdown.store(true, Ordering::SeqCst);
    srv_handle.join().expect("join mock cloud");
}

struct ScopedEnvVar {
    key: &'static str,
    prev: Option<String>,
}

impl ScopedEnvVar {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }

    fn unset(key: &'static str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, prev }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn ios_host_cli_parsing_normalizes_valid_hosts_and_rejects_invalid() {
    let ipv4_default = parse_args(&s(&["--ios-host", "100.64.0.12", "snapshot"])).expect("ipv4");
    assert_eq!(
        ipv4_default.global.ios_host.as_deref(),
        Some("100.64.0.12:49152")
    );

    let ipv4_eq = parse_args(&s(&["--ios-host=192.168.1.42:50000", "devices"])).expect("ipv4 eq");
    assert_eq!(
        ipv4_eq.global.ios_host.as_deref(),
        Some("192.168.1.42:50000")
    );

    let ipv6 = parse_args(&s(&[
        "--ios-host",
        "[fd7a:115c:a1e0::1]:49152",
        "doctor",
        "ios",
    ]))
    .expect("ipv6");
    assert_eq!(
        ipv6.global.ios_host.as_deref(),
        Some("[fd7a:115c:a1e0::1]:49152")
    );

    let host = parse_args(&s(&[
        "--ios-host",
        "iphone-air.tail1234.ts.net",
        "snapshot",
    ]))
    .expect("hostname");
    assert_eq!(
        host.global.ios_host.as_deref(),
        Some("iphone-air.tail1234.ts.net:49152")
    );

    for bad in [
        "",
        "http://100.64.0.12",
        "100.64.0.12/path",
        "100.64.0.12:0",
        "100.64.0.12:99999",
        "0.0.0.0",
        "100.64.0.12 bad",
    ] {
        let err = parse_args(&s(&["--ios-host", bad, "snapshot"])).expect_err(bad);
        assert_eq!(err.code, "bad_request", "bad={bad}");
    }
}

#[test]
fn ios_host_cli_rejects_conflicting_flags() {
    let cases: &[&[&str]] = &[
        &["--ios-host", "100.64.0.12", "--cloud", "snapshot"],
        &[
            "--ios-host",
            "100.64.0.12",
            "--platform",
            "android",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--platform",
            "macos",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--wda-url",
            "http://127.0.0.1:8100",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--vphone-sock",
            "/tmp/vp.sock",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--vphone-url",
            "http://127.0.0.1:8787",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--x86sim-url",
            "http://127.0.0.1:8080",
            "snapshot",
        ],
        &[
            "--ios-host",
            "100.64.0.12",
            "--x86sim-sock",
            "/tmp/x86.sock",
            "snapshot",
        ],
        &["--ios-host", "100.64.0.12", "--direct-adb", "snapshot"],
        &[
            "--ios-host",
            "100.64.0.12",
            "--embedded-usbmuxd",
            "snapshot",
        ],
    ];
    for args in cases {
        let err = parse_args(&s(args)).expect_err(&format!("expected conflict for {args:?}"));
        assert_eq!(err.code, "bad_request", "args={args:?}");
    }
}

#[test]
fn devices_pair_remote_and_unpair_remote_cli_parsing() {
    let parsed = parse_args(&s(&[
        "devices",
        "pair-remote",
        "100.64.0.12",
        "--pin",
        "123456",
        "--udid",
        "00008140-000123456789ABCD",
    ]))
    .expect("pair-remote");
    assert_eq!(
        parsed.command,
        Command::Devices(DevicesAction::PairRemote {
            host: Some("100.64.0.12:49152".to_string()),
            pin: Some("123456".to_string()),
            pin_env: None,
            udid: Some("00008140-000123456789ABCD".to_string()),
            usb: false,
        })
    );

    let usb_only = parse_args(&s(&[
        "devices",
        "pair-remote",
        "--usb",
        "--pin-env",
        "IOS_PAIR_PIN",
    ]))
    .expect("pair-remote --usb");
    assert_eq!(
        usb_only.command,
        Command::Devices(DevicesAction::PairRemote {
            host: None,
            pin: None,
            pin_env: Some("IOS_PAIR_PIN".to_string()),
            udid: None,
            usb: true,
        })
    );

    let unpair = parse_args(&s(&["devices", "unpair-remote", "100.64.0.12"])).expect("unpair");
    assert_eq!(
        unpair.command,
        Command::Devices(DevicesAction::UnpairRemote {
            target: "100.64.0.12".to_string(),
        })
    );

    let bad_pin = parse_args(&s(&[
        "devices",
        "pair-remote",
        "100.64.0.12",
        "--pin",
        "99bad-secret",
    ]))
    .expect_err("invalid pin");
    assert_eq!(bad_pin.code, "bad_request");
    assert!(!bad_pin.message.contains("99bad-secret"));

    let conflict = parse_args(&s(&[
        "devices",
        "pair-remote",
        "100.64.0.12",
        "--pin",
        "123456",
        "--pin-env",
        "IOS_PAIR_PIN",
    ]))
    .expect_err("pin conflict");
    assert_eq!(conflict.code, "bad_request");

    let missing = parse_args(&s(&["devices", "pair-remote"])).expect_err("missing host");
    assert_eq!(missing.code, "bad_request");

    let missing_unpair =
        parse_args(&s(&["devices", "unpair-remote"])).expect_err("missing unpair target");
    assert_eq!(missing_unpair.code, "bad_request");
}

#[test]
fn unpaired_ios_host_fails_cleanly_without_auto_pairing() {
    use tempfile::TempDir;

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = TempDir::new().expect("tempdir");
    let _dir_guard = ScopedEnvVar::set(
        lusor_ios_native::REMOTE_PAIRING_DIR_ENV,
        tmp.path().to_str().expect("utf8 path"),
    );
    let _host_guard = ScopedEnvVar::unset(crate::ios_native::IOS_HOST_ENV);

    let global = GlobalOptions {
        ios_host: Some("100.64.0.55:49152".to_string()),
        ..GlobalOptions::default()
    };

    let dev_out = crate::backend::run_local_devices(&global).expect("unpaired devices listing");
    let dev_list = dev_out.json["devices"].as_array().expect("devices array");
    assert_eq!(dev_list.len(), 1);
    assert_eq!(dev_list[0]["state"], json!("unpaired"));
    assert_eq!(dev_list[0]["ready"], json!(false));
    assert_eq!(dev_list[0]["transport"], json!("remote-pairing"));
    assert!(
        dev_list[0]["recoveryHint"]
            .as_str()
            .unwrap_or("")
            .contains("phone devices pair-remote"),
        "expected pair-remote recoveryHint, got: {}",
        dev_list[0]
    );

    let doc_out =
        crate::doctor::run_doctor(&global, DoctorTarget::Ios).expect("doctor returns report");
    assert_eq!(doc_out.json["ok"], json!(false));
    let checks = doc_out.json["checks"].as_array().expect("checks array");
    let ios_check = checks
        .iter()
        .find(|c| c["id"] == json!("ios.remote"))
        .expect("ios.remote check");
    assert_eq!(ios_check["status"], json!("warn"));
    assert!(
        ios_check["detail"]
            .as_str()
            .unwrap_or("")
            .contains("pair-remote")
            || ios_check["fix"]
                .as_str()
                .unwrap_or("")
                .contains("pair-remote")
    );

    let snap_err = dispatch_command(
        &global,
        &Command::Snapshot {
            interactive: false,
            read: crate::cli::SnapshotReadMode::Tree,
            som: None,
            screenshot: None,
        },
    )
    .expect_err("unpaired snapshot");
    assert_eq!(snap_err.code, "unpaired");
    assert!(snap_err.message.contains("phone devices pair-remote"));
    assert!(
        std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .next()
            .is_none(),
        "unpaired connect must never write pairing files"
    );
}

fn synthetic_rppairing_plist() -> Vec<u8> {
    let mut pub_bytes = [0u8; 32];
    pub_bytes[0] = 1;
    let priv_bytes = [0u8; 32];
    let pub_b64 = encode_base64(&pub_bytes);
    let priv_b64 = encode_base64(&priv_bytes);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
         <plist version=\"1.0\"><dict>\
         <key>public_key</key><data>{pub_b64}</data>\
         <key>private_key</key><data>{priv_b64}</data>\
         <key>identifier</key><string>test-host-id</string>\
         </dict></plist>"
    )
    .into_bytes()
}

#[test]
fn remote_pairing_saved_record_lists_in_devices_and_unpairs_cleanly() {
    use lusor_ios_native::{RemotePairingRecord, RemotePairingStore};
    use tempfile::TempDir;

    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = TempDir::new().expect("tempdir");
    let _dir_guard = ScopedEnvVar::set(
        lusor_ios_native::REMOTE_PAIRING_DIR_ENV,
        tmp.path().to_str().expect("utf8 path"),
    );
    let _host_guard = ScopedEnvVar::unset(crate::ios_native::IOS_HOST_ENV);

    let store = RemotePairingStore::from_env();
    let rec = RemotePairingRecord {
        udid: "00008140-000123456789ABCD".to_string(),
        host: Some("100.64.0.77".to_string()),
        port: 49152,
        name: Some("iPhone Air".to_string()),
        model: Some("iPhone18,4".to_string()),
        peer_public_key: Some(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a".to_string(),
        ),
        peer_identifier: Some("peer-device-001".to_string()),
        paired_at_unix: 1_775_000_000,
    };
    let plist_bytes = synthetic_rppairing_plist();
    store.save_record(&rec, &plist_bytes).expect("save record");

    let global = GlobalOptions {
        ios_host: Some("100.64.0.77:49152".to_string()),
        ..GlobalOptions::default()
    };
    let listed = crate::backend::run_local_devices(&global).expect("devices with ios-host");
    let devices = listed.json["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], json!("00008140-000123456789ABCD"));
    assert_eq!(devices[0]["transport"], json!("remote-pairing"));
    assert_eq!(devices[0]["name"], json!("iPhone Air"));
    assert_eq!(devices[0]["ready"], json!(true));

    let unpair_out =
        crate::backend::run_devices_unpair_remote(&GlobalOptions::default(), "100.64.0.77")
            .expect("unpair-remote");
    assert_eq!(unpair_out.json["removed"], json!(true));
    assert_eq!(unpair_out.json["udid"], json!("00008140-000123456789ABCD"));

    let second_err =
        crate::backend::run_devices_unpair_remote(&GlobalOptions::default(), "100.64.0.77")
            .expect_err("second unpair");
    assert_eq!(second_err.code, "not_found");
}

#[test]
fn pair_remote_pin_env_rejects_invalid_value_without_echoing_secret() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _pin_guard = ScopedEnvVar::set("PHONE_CLI_TEST_PAIR_PIN", "secret-bad-999");

    let err = crate::backend::run_devices_pair_remote(
        &GlobalOptions::default(),
        Some("100.64.0.12"),
        None,
        Some("PHONE_CLI_TEST_PAIR_PIN"),
        None,
        false,
    )
    .expect_err("invalid pin env");
    assert_eq!(err.code, "bad_request");
    assert!(!err.message.contains("secret-bad-999"));
}

#[test]
fn ios_doctor_copy_never_leaks_connect_options_network() {
    use crate::ios_native::ios_doctor_from_report_for_os;
    use lusor_ios_native::DoctorReport;

    let empty_report = DoctorReport {
        ready: false,
        usbmuxd_reachable: false,
        usbmuxd_error: Some("usbmuxd unreachable".to_string()),
        summary: "no iOS devices visible via usbmuxd; connect over USB, or pair a Wi-Fi/Tailscale iPhone with `phone devices pair-remote <host>` and pass `--ios-host <host>`".to_string(),
        devices: Vec::new(),
    };

    for is_macos in [true, false] {
        let status = ios_doctor_from_report_for_os(&empty_report, is_macos);
        assert!(!status.detail.contains("ConnectOptions::network"));
        let fix = status.fix.as_deref().unwrap_or("");
        assert!(!fix.contains("ConnectOptions::network"));
        assert!(fix.contains("pair-remote") && fix.contains("--ios-host"));
    }
}

#[test]
fn map_ios_driver_error_preserves_call_in_progress_and_remote_pairing_codes() {
    let call_err = crate::backend::map_ios_driver_error(
        "driver_error",
        "call_in_progress: cannot start iOS display stream while a phone or VoIP call is active (CoreDevice error 9022); end the call and retry".to_string(),
    );
    assert_eq!(call_err.code, "call_in_progress");
    assert!(call_err.message.contains("9022"));
    assert!(call_err
        .hint
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("call"));

    let interact_call = map_interact_error(lusor_drivers::interact::InteractError::Driver(
        "call_in_progress: active call (CoreDevice error 9022)".to_string(),
    ));
    assert_eq!(interact_call.code, "call_in_progress");

    let unpaired = crate::backend::map_ios_driver_error(
        "driver_error",
        "unpaired: no stored RemotePairing credential for 100.64.0.12:49152".to_string(),
    );
    assert_eq!(unpaired.code, "unpaired");

    let rejected = crate::backend::map_ios_driver_error(
        "driver_error",
        "pairing_rejected: stored RemotePairing credential for 100.64.0.12:49152 was rejected"
            .to_string(),
    );
    assert_eq!(rejected.code, "pairing_rejected");
}

#[test]
fn mcp_schema_and_routing_expose_ios_host_on_device_tools_only() {
    let defs = mcp_tool_definitions();
    assert_eq!(defs.len(), 15);

    for def in &defs {
        let name = def["name"].as_str().expect("tool name");
        let props = def["inputSchema"]["properties"]
            .as_object()
            .expect("properties");
        let is_map_tool = name.starts_with("phone_map_");
        assert_eq!(
            props.contains_key("ios_host"),
            !is_map_tool,
            "unexpected ios_host presence on tool {name}"
        );
    }

    let defaults = GlobalOptions::default();

    let (g1, _) = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "ios_host": "100.64.0.12", "interactive": true }),
        &defaults,
    )
    .expect("ios_host");
    assert_eq!(g1.ios_host.as_deref(), Some("100.64.0.12:49152"));

    let (g2, _) = parse_mcp_tool_call(
        "phone_doctor",
        &json!({ "target": "ios", "iosHost": "192.168.1.10:50001" }),
        &defaults,
    )
    .expect("iosHost");
    assert_eq!(g2.ios_host.as_deref(), Some("192.168.1.10:50001"));

    let err_both = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "ios_host": "100.64.0.12", "iosHost": "100.64.0.13" }),
        &defaults,
    )
    .expect_err("conflicting aliases");
    assert_eq!(err_both.code, "bad_request");

    let err_bad = parse_mcp_tool_call(
        "phone_snapshot",
        &json!({ "ios_host": "https://100.64.0.12" }),
        &defaults,
    )
    .expect_err("invalid scheme");
    assert_eq!(err_bad.code, "bad_request");

    for args in [
        json!({ "ios_host": "100.64.0.12", "cloud": true }),
        json!({ "ios_host": "100.64.0.12", "platform": "android" }),
        json!({ "ios_host": "100.64.0.12", "wdaUrl": "http://127.0.0.1:8100" }),
        json!({ "ios_host": "100.64.0.12", "vphoneSock": "/tmp/vphone.sock" }),
    ] {
        let err = parse_mcp_tool_call("phone_snapshot", &args, &defaults)
            .expect_err(&format!("expected conflict for {args}"));
        assert_eq!(err.code, "bad_request");
    }
}

#[test]
fn endpoint_identity_key_and_env_resolution_handle_ios_host() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let k1 = crate::session::endpoint_identity_key(
        Some("100.64.0.12"),
        None,
        None,
        None,
        None,
        None,
        false,
    );
    let k2 = crate::session::endpoint_identity_key(
        Some("100.64.0.12:49152"),
        None,
        None,
        None,
        None,
        None,
        false,
    );
    let k3 = crate::session::endpoint_identity_key(
        Some("100.64.0.13"),
        None,
        None,
        None,
        None,
        None,
        false,
    );
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
    assert_eq!(k1.as_deref(), Some("ios-host=100.64.0.12:49152"));

    let _host_guard = ScopedEnvVar::set(crate::ios_native::IOS_HOST_ENV, "100.64.0.88");
    let resolved = crate::backend::resolve_effective_ios_host(&GlobalOptions::default())
        .expect("env ios host")
        .expect("some host");
    assert_eq!(resolved.normalized(), "100.64.0.88:49152");

    let android_global = GlobalOptions {
        platform: Some(TargetPlatform::Android),
        ..GlobalOptions::default()
    };
    assert!(crate::backend::resolve_effective_ios_host(&android_global)
        .expect("android ignores env")
        .is_none());

    let cloud_global = GlobalOptions {
        cloud: true,
        ..GlobalOptions::default()
    };
    assert!(crate::backend::resolve_effective_ios_host(&cloud_global)
        .expect("cloud ignores env")
        .is_none());
}

#[test]
fn parses_claim_and_release_cli_arguments_and_help() {
    let claim = parse_args(&s(&[
        "claim",
        "emulator-5554",
        "--ttl",
        "60",
        "--holder",
        "agent-a",
        "--pid",
        "4242",
        "--wait-secs",
        "5",
        "--force",
    ]))
    .expect("phone claim");
    assert_eq!(claim.global.wait_secs, Some(5));
    assert_eq!(
        claim.command,
        Command::Lease(LeaseAction::Claim {
            device: Some("emulator-5554".to_string()),
            ttl_secs: 60,
            holder: Some("agent-a".to_string()),
            pid: Some(4242),
            force: true,
        })
    );

    let claim_default = parse_args(&s(&["claim", "-d", "emulator-5554", "--ttl-secs=90"]))
        .expect("phone claim with -d and --ttl-secs");
    assert_eq!(
        claim_default.global.device.as_deref(),
        Some("emulator-5554")
    );
    assert_eq!(
        claim_default.command,
        Command::Lease(LeaseAction::Claim {
            device: None,
            ttl_secs: 90,
            holder: None,
            pid: None,
            force: false,
        })
    );

    let rel_tok = parse_args(&s(&["release", "emulator-5554", "--token", "lease_abc"]))
        .expect("phone release --token");
    assert_eq!(
        rel_tok.command,
        Command::Lease(LeaseAction::Release {
            device: Some("emulator-5554".to_string()),
            token: Some("lease_abc".to_string()),
            force: false,
        })
    );

    let rel_global = parse_args(&s(&["--lease", "lease_xyz", "release", "emulator-5554"]))
        .expect("phone release --lease fallback");
    assert_eq!(rel_global.global.lease.as_deref(), Some("lease_xyz"));
    assert_eq!(
        rel_global.command,
        Command::Lease(LeaseAction::Release {
            device: Some("emulator-5554".to_string()),
            token: None,
            force: false,
        })
    );

    let rel_force =
        parse_args(&s(&["release", "emulator-5554", "--force"])).expect("phone release --force");
    assert_eq!(
        rel_force.command,
        Command::Lease(LeaseAction::Release {
            device: Some("emulator-5554".to_string()),
            token: None,
            force: true,
        })
    );

    assert!(usage_for(None).contains("claim [device]"));
    assert!(usage_for(None).contains("release [device]"));
    assert!(usage_for(Some("claim")).contains("--force"));
    assert!(usage_for(Some("claim")).contains("--ttl"));
    assert!(usage_for(Some("release")).contains("--token"));
    assert!(usage_for(Some("release")).contains("--lease"));

    let setup_prompt = BUILTIN_SIBLING_DOCS
        .iter()
        .find(|(name, _)| *name == "setup-prompt.md")
        .expect("setup-prompt.md embedded")
        .1;
    assert!(setup_prompt.contains("Copy setup prompt"));
    assert!(setup_prompt.contains("AGENTS.md"));
    assert!(setup_prompt.contains("phone claim"));
    assert!(setup_prompt.contains("phone release"));
    assert!(!setup_prompt.contains('—'));
    assert!(!setup_prompt.contains('–'));
    assert!(!setup_prompt.to_ascii_lowercase().contains("usb only"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn claim_wait_timeout_force_and_shared_lease_store_behavior() {
    use crate::lease::{
        claim_lease_at, lease_status_at, release_lease_at, run_lease, LeaseAcquireRequest,
        LeaseReleaseRequest, LEASES_FILE_ENV,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = tmp.path().join("leases.json");

    let rec1 = claim_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-claim".to_string(),
            ttl_secs: 60,
            holder: Some("agent-a".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
        false,
    )
    .expect("initial claim");
    assert_eq!(rec1.fencing_token, 1);

    let conflict = claim_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-claim".to_string(),
            ttl_secs: 60,
            holder: Some("agent-b".to_string()),
            owner_pid: None,
            wait_secs: 0,
        },
        false,
    )
    .expect_err("second claim without force conflicts");
    assert_eq!(conflict.code, "device_leased");
    assert!(conflict.message.contains("agent-a"));
    assert!(conflict.message.contains("pid "));
    assert!(conflict.message.contains("remaining"));

    let waited_conflict = claim_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-claim".to_string(),
            ttl_secs: 60,
            holder: Some("agent-b".to_string()),
            owner_pid: None,
            wait_secs: 1,
        },
        false,
    )
    .expect_err("wait timeout returns device_leased");
    assert_eq!(waited_conflict.code, "device_leased");
    assert!(waited_conflict.message.contains("agent-a"));
    assert!(waited_conflict.message.contains("pid "));
    assert!(waited_conflict.message.contains("remaining"));

    let status = lease_status_at(&store_path, Some("dev-claim")).expect("shared store status");
    assert_eq!(status.leases.len(), 1);
    assert_eq!(status.leases[0].fencing_token, 1);

    let forced = claim_lease_at(
        &store_path,
        &LeaseAcquireRequest {
            device: "dev-claim".to_string(),
            ttl_secs: 90,
            holder: Some("agent-force".to_string()),
            owner_pid: Some(std::process::id()),
            wait_secs: 0,
        },
        true,
    )
    .expect("force claim replaces existing lease");
    assert_eq!(forced.fencing_token, 2);
    assert_ne!(forced.token, rec1.token);

    let released = release_lease_at(
        &store_path,
        &LeaseReleaseRequest {
            device: Some("dev-claim".to_string()),
            token: Some(forced.token),
            force: false,
        },
    )
    .expect("release forced claim");
    assert_eq!(released.fencing_token, 2);

    let _guard = ScopedEnvVar::set(LEASES_FILE_ENV, store_path.to_str().expect("utf8 path"));
    let md_global = GlobalOptions {
        format: OutputFormat::Markdown,
        format_explicit: true,
        ..GlobalOptions::default()
    };
    let md_claim = run_lease(
        &md_global,
        &LeaseAction::Claim {
            device: Some("dev-md".to_string()),
            ttl_secs: 30,
            holder: Some("agent-md".to_string()),
            pid: None,
            force: false,
        },
    )
    .expect("markdown claim");
    assert!(md_claim.text.contains("### Lease claimed"));
    let tok = md_claim.json["token"].as_str().expect("token").to_string();

    let conflict_tokens = run_lease(
        &GlobalOptions {
            lease: Some("lease_other".to_string()),
            ..GlobalOptions::default()
        },
        &LeaseAction::Release {
            device: Some("dev-md".to_string()),
            token: Some(tok.clone()),
            force: false,
        },
    )
    .expect_err("conflicting --token and --lease rejected");
    assert_eq!(conflict_tokens.code, "bad_request");

    let force_missing_device = run_lease(
        &GlobalOptions::default(),
        &LeaseAction::Release {
            device: None,
            token: None,
            force: true,
        },
    )
    .expect_err("--force release without explicit device must fail");
    assert_eq!(force_missing_device.code, "bad_request");
    assert!(force_missing_device.message.contains("--device"));

    let md_release = run_lease(
        &GlobalOptions {
            lease: Some(tok),
            format: OutputFormat::Markdown,
            format_explicit: true,
            ..GlobalOptions::default()
        },
        &LeaseAction::Release {
            device: Some("dev-md".to_string()),
            token: None,
            force: false,
        },
    )
    .expect("markdown release via global --lease");
    assert!(md_release.text.contains("### Lease released"));
    assert_eq!(md_release.json["released"], json!(true));
}

#[test]
fn interactive_notice_predicate_blocks_non_tty_ci_json_mcp_and_env_overrides() {
    use crate::output::{
        args_request_json, args_request_mcp, should_emit_interactive_notice_with,
        InteractiveNoticeContext,
    };

    let tty = InteractiveNoticeContext {
        stdout_is_terminal: true,
        stderr_is_terminal: true,
        json_mode: false,
        mcp_mode: false,
    };
    assert!(should_emit_interactive_notice_with(tty, |_| None));

    assert!(!should_emit_interactive_notice_with(
        InteractiveNoticeContext {
            stdout_is_terminal: false,
            ..tty
        },
        |_| None
    ));
    assert!(!should_emit_interactive_notice_with(
        InteractiveNoticeContext {
            stderr_is_terminal: false,
            ..tty
        },
        |_| None
    ));
    assert!(!should_emit_interactive_notice_with(
        InteractiveNoticeContext {
            json_mode: true,
            ..tty
        },
        |_| None
    ));
    assert!(!should_emit_interactive_notice_with(
        InteractiveNoticeContext {
            mcp_mode: true,
            ..tty
        },
        |_| None
    ));

    for env_key in ["CI", "NO_UPDATE_NOTIFIER", "PHONE_CLI_NO_UPDATE_NOTIFIER"] {
        assert!(
            !should_emit_interactive_notice_with(tty, |k| (k == env_key).then(|| "1".to_string())),
            "{env_key}=1 must silence notices"
        );
        assert!(
            !should_emit_interactive_notice_with(tty, |k| {
                (k == env_key).then(|| "true".to_string())
            }),
            "{env_key}=true must silence notices"
        );
        assert!(
            should_emit_interactive_notice_with(tty, |k| (k == env_key).then(|| "0".to_string())),
            "{env_key}=0 should not silence notices"
        );
        assert!(
            should_emit_interactive_notice_with(tty, |k| {
                (k == env_key).then(|| "false".to_string())
            }),
            "{env_key}=false should not silence notices"
        );
    }

    assert!(args_request_json(&s(&["devices", "--json"])));
    assert!(args_request_json(&s(&["devices", "--format", "json"])));
    assert!(args_request_json(&s(&["devices", "--format=JSON"])));
    assert!(!args_request_json(&s(&["type", "--", "--json"])));

    assert!(args_request_mcp(&s(&["mcp"])));
    assert!(args_request_mcp(&s(&["-d", "dev1", "mcp", "--http"])));
    assert!(!args_request_mcp(&s(&["tap", "--text", "mcp"])));
    assert!(!args_request_mcp(&s(&["type", "--", "mcp"])));
}
