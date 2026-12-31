//! Unit tests for MIT `--humanize` natural touch motion and `swipe_catch` across Android and iOS.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use lusor_drivers::adb::AdbClient;
use lusor_drivers::humanize::{
    plan_host_swipe_catch, plan_humanized_swipe, plan_humanized_tap, plan_humanized_type,
    HumanizeRng, SwipeCatchOpts, SwipeCatchOutcome, MAX_DEX_HUMANIZED_TYPE_CHARS, MAX_TAP_HOLD_MS,
    MIN_TAP_HOLD_MS,
};
use lusor_drivers::interact::{
    InteractBackend, InteractElement, InteractEngine, Point, RawScreen, Target,
};
use lusor_drivers::uiautomator::ScreenSize;
use lusor_drivers::wda::WdaClient;
use lusor_format::Platform;
use serde_json::{json, Value};

use crate::android_dex::{AndroidDexClient, AndroidDexError, DexLineTransport};
use crate::backend::{
    execute_engine_scroll_with_humanize, execute_engine_swipe_catch,
    execute_engine_swipe_with_humanize, execute_engine_tap, execute_engine_tap_with_humanize,
    execute_engine_type, execute_engine_type_with_humanize, LocalAdbBackend,
};
use crate::cli::{
    parse_args, Command, Direction, GlobalOptions, SwipeCatchSpec, SwipeCatchTarget, SwipeSpec,
    TapSpec, TypeSpec,
};
use crate::dispatch_command;
use crate::mcp::{mcp_tool_definitions, parse_mcp_tool_call};

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end = None;
    let mut content_len = 0_usize;
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&raw[..end]);
                for line in headers.lines() {
                    if let Some((name, val)) = line.split_once(':') {
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            content_len = val.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if raw.len() >= end + content_len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

struct RecordingDexTransport {
    sent: Arc<Mutex<Vec<Value>>>,
    replies: VecDeque<String>,
}

impl RecordingDexTransport {
    fn new(replies: Vec<Value>) -> (Self, Arc<Mutex<Vec<Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let queue = replies.into_iter().map(|v| v.to_string()).collect();
        (
            Self {
                sent: Arc::clone(&sent),
                replies: queue,
            },
            sent,
        )
    }
}

impl DexLineTransport for RecordingDexTransport {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        let parsed: Value = serde_json::from_str(request_line)
            .map_err(|e| AndroidDexError::Protocol(e.to_string()))?;
        let req_id = parsed.get("id").and_then(Value::as_u64).unwrap_or(1);
        self.sent.lock().expect("lock sent").push(parsed);
        let mut reply_val: Value = self
            .replies
            .pop_front()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "ok": true, "seq": 1, "data": {} }));
        if let Some(obj) = reply_val.as_object_mut() {
            obj.insert("id".to_string(), json!(req_id));
        }
        Ok(reply_val.to_string())
    }

    fn transport_label(&self) -> &'static str {
        "mock-dex"
    }

    fn is_alive(&mut self) -> bool {
        true
    }
}

#[derive(Default)]
struct RecordingMockBackend {
    platform: Option<Platform>,
    screen: Option<RawScreen>,
    taps: Vec<Point>,
    swipes: Vec<(Point, Point, u32)>,
    typed: Vec<(String, bool)>,
}

impl InteractBackend for RecordingMockBackend {
    fn platform(&self) -> Platform {
        self.platform.unwrap_or(Platform::Ios)
    }

    fn read_screen(&mut self) -> Result<RawScreen, String> {
        Ok(self.screen.clone().unwrap_or(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [100, 200, 60, 40],
                text: Some("Continue".to_string()),
                desc: None,
                id: None,
                class: "Button".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: Some(true),
                clickable: false,
            }],
            formatted: None,
        }))
    }

    fn current_screen_size(&mut self) -> Option<ScreenSize> {
        self.screen
            .as_ref()
            .and_then(|s| s.size)
            .or(Some(ScreenSize::new(390, 844)))
    }

    fn tap(&mut self, point: Point) -> Result<(), String> {
        self.taps.push(point);
        Ok(())
    }

    fn type_text(&mut self, text: &str, clear: bool) -> Result<(), String> {
        self.typed.push((text.to_string(), clear));
        Ok(())
    }

    fn set_value(&mut self, _frame: [i32; 4], _value: &str) -> Result<(), String> {
        Ok(())
    }

    fn swipe(&mut self, start: Point, end: Point, duration_ms: u32) -> Result<(), String> {
        self.swipes.push((start, end, duration_ms));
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
fn cli_parses_humanize_flag_and_swipe_catch_options() {
    let parsed_tap = parse_args(&args(&["tap", "e0", "--humanize"])).expect("tap --humanize");
    assert_eq!(parsed_tap.global.humanize, Some(true));
    assert!(matches!(parsed_tap.command, Command::Tap(_)));

    let parsed_no_humanize =
        parse_args(&args(&["tap", "e0", "--no-humanize"])).expect("tap --no-humanize");
    assert_eq!(parsed_no_humanize.global.humanize, Some(false));
    assert!(!parsed_no_humanize
        .global
        .effective_humanize_with_env(Some("1")));

    let parsed_override =
        parse_args(&args(&["--humanize", "tap", "e0", "--no-humanize"])).expect("last flag wins");
    assert_eq!(parsed_override.global.humanize, Some(false));
    assert!(!parsed_override
        .global
        .effective_humanize_with_env(Some("1")));

    let parsed_global =
        parse_args(&args(&["--humanize", "scroll", "down"])).expect("--humanize scroll");
    assert_eq!(parsed_global.global.humanize, Some(true));
    assert!(matches!(
        parsed_global.command,
        Command::Scroll {
            direction: Direction::Down,
            ..
        }
    ));

    let parsed_type = parse_args(&args(&["type", "hello", "--humanize"])).expect("type --humanize");
    assert_eq!(parsed_type.global.humanize, Some(true));
    assert!(matches!(parsed_type.command, Command::Type(_)));

    let parsed_sc_dir = parse_args(&args(&[
        "swipe-catch",
        "up",
        "--ms",
        "240",
        "--catch-after-ms",
        "120",
        "--catch-hold-ms",
        "180",
        "--catch-back-px",
        "32",
        "--humanize",
    ]))
    .expect("swipe-catch directed");
    assert_eq!(parsed_sc_dir.global.humanize, Some(true));
    assert_eq!(
        parsed_sc_dir.command,
        Command::SwipeCatch(SwipeCatchSpec {
            target: SwipeCatchTarget::Directed {
                direction: Direction::Up,
            },
            opts: SwipeCatchOpts {
                duration_ms: 240,
                catch_after_ms: 120,
                catch_hold_ms: 180,
                catch_back_px: 32,
            },
        })
    );

    let parsed_sc_coords = parse_args(&args(&["swipe_catch", "540", "1800", "540", "500"]))
        .expect("swipe_catch coords");
    assert_eq!(parsed_sc_coords.global.humanize, None);
    assert!(parsed_sc_coords
        .global
        .effective_humanize_with_env(Some("1")));
    assert!(!parsed_sc_coords
        .global
        .effective_humanize_with_env(Some("0")));
    assert_eq!(
        parsed_sc_coords.command,
        Command::SwipeCatch(SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 540, y: 1800 },
                end: Point { x: 540, y: 500 },
            },
            opts: SwipeCatchOpts::default(),
        })
    );

    assert!(parse_args(&args(&["swipe-catch", "up", "--catch-after-ms", "301"])).is_err());
    assert!(parse_args(&args(&["swipe-catch", "up", "--catch-hold-ms", "99"])).is_err());
    assert!(parse_args(&args(&["swipe-catch", "up", "--catch-hold-ms", "301"])).is_err());
    assert!(parse_args(&args(&["swipe-catch", "up", "--ms", "5001"])).is_err());
    assert!(parse_args(&args(&["swipe-catch", "up", "--catch-back-px", "5001"])).is_err());
}

#[test]
fn mcp_exposes_humanize_and_swipe_catch_and_validates_params() {
    let defs = mcp_tool_definitions();
    for tool_name in [
        "phone_tap",
        "phone_type",
        "phone_swipe",
        "phone_scroll",
        "phone_swipe_catch",
    ] {
        let def = defs
            .iter()
            .find(|t| t["name"] == tool_name)
            .unwrap_or_else(|| panic!("missing MCP tool {tool_name}"));
        assert_eq!(
            def["inputSchema"]["properties"]["humanize"]["type"],
            json!("boolean"),
            "{tool_name} must expose boolean humanize parameter"
        );
    }

    let sc_def = defs
        .iter()
        .find(|t| t["name"] == "phone_swipe_catch")
        .expect("phone_swipe_catch definition");
    let sc_props = sc_def["inputSchema"]["properties"]
        .as_object()
        .expect("properties object");
    for key in [
        "direction",
        "x1",
        "y1",
        "x2",
        "y2",
        "ms",
        "catchAfterMs",
        "catchHoldMs",
        "catchBackPx",
        "humanize",
        "ios_host",
    ] {
        assert!(sc_props.contains_key(key), "missing property {key}");
    }

    let (g_tap, cmd_tap) = parse_mcp_tool_call(
        "phone_tap",
        &json!({ "ref": "e0", "humanize": true }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_tap humanize");
    assert_eq!(g_tap.humanize, Some(true));
    assert!(matches!(cmd_tap, Command::Tap(_)));

    let (g_default, _) = parse_mcp_tool_call(
        "phone_swipe",
        &json!({ "direction": "up" }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_swipe default");
    assert_eq!(g_default.humanize, None);

    assert!(parse_mcp_tool_call(
        "phone_type",
        &json!({ "text": "hi", "humanize": "yes" }),
        &GlobalOptions::default(),
    )
    .is_err());

    let (g_sc, cmd_sc) = parse_mcp_tool_call(
        "phone_swipe_catch",
        &json!({
            "x1": 540,
            "y1": 1800,
            "x2": 540,
            "y2": 500,
            "ms": 280,
            "catch_after_ms": 140,
            "catch_hold_ms": 200,
            "catch_back_px": 25,
            "humanize": true
        }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_swipe_catch");
    assert_eq!(g_sc.humanize, Some(true));
    assert_eq!(
        cmd_sc,
        Command::SwipeCatch(SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 540, y: 1800 },
                end: Point { x: 540, y: 500 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 280,
                catch_after_ms: 140,
                catch_hold_ms: 200,
                catch_back_px: 25,
            },
        })
    );

    assert!(parse_mcp_tool_call(
        "phone_swipe_catch",
        &json!({ "direction": "up", "catchHoldMs": 50 }),
        &GlobalOptions::default(),
    )
    .is_err());
}

#[test]
fn cloud_swipe_catch_returns_unsupported_cloud_option() {
    let global = GlobalOptions {
        cloud: true,
        ..GlobalOptions::default()
    };
    let cmd = Command::SwipeCatch(SwipeCatchSpec {
        target: SwipeCatchTarget::Directed {
            direction: Direction::Up,
        },
        opts: SwipeCatchOpts::default(),
    });
    let err = dispatch_command(&global, &cmd).expect_err("cloud swipe-catch must error");
    assert_eq!(err.code, "unsupported_cloud_option");
}

#[test]
fn android_dex_capability_negotiation_and_wire_payloads() {
    // 1. Version advertises humanize: true and swipe_catch_schema: 2
    let (transport, sent) = RecordingDexTransport::new(vec![
        json!({
            "ok": true,
            "seq": 1,
            "data": {
                "engine": "lusor-android-engine",
                "version": "1.1.0",
                "protocol_version": 1,
                "license": "MIT",
                "humanize": true,
                "swipe_catch_schema": 2,
                "capabilities": ["ping", "version", "tap", "swipe", "swipe_catch", "type", "humanize"],
                "seq": 1
            }
        }),
        json!({ "ok": true, "seq": 2, "data": {} }),
        json!({ "ok": true, "seq": 3, "data": { "duration_ms": 300 } }),
        json!({ "ok": true, "seq": 4, "data": { "injected": 5, "expected": 5 } }),
        json!({
            "ok": true,
            "seq": 5,
            "data": {
                "lift_ms": 382,
                "catch_gap_ms": 152,
                "late_ms": 3,
                "catch_moved_px": 0.0,
                "skip_reason": null
            }
        }),
        json!({ "ok": true, "seq": 6, "data": {} }),
    ]);
    let mut client = AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(transport));
    assert!(client.supports_humanize());
    assert!(client.supports_swipe_catch());

    client.tap_humanized(120, 340).expect("tap_humanized");
    client
        .swipe_humanized(540, 1800, 540, 500, 300)
        .expect("swipe_humanized");
    let typed = client
        .type_text_with_options("hello", true, true, true)
        .expect("humanized secret type");
    assert_eq!(typed.injected, 5);

    // Humanized text > 750 chars is rejected locally before dispatch.
    let over_limit = "a".repeat(MAX_DEX_HUMANIZED_TYPE_CHARS + 1);
    let err = client
        .type_text_with_options(&over_limit, false, true, false)
        .expect_err("over 750 chars must be rejected");
    assert!(matches!(err, AndroidDexError::InvalidInput(_)));

    let sc = client
        .swipe_catch(
            540,
            1800,
            540,
            500,
            SwipeCatchOpts {
                duration_ms: 280,
                catch_after_ms: 140,
                catch_hold_ms: 160,
                catch_back_px: 40,
            },
        )
        .expect("swipe_catch");
    assert_eq!(sc.lift_ms, Some(382));
    assert_eq!(sc.catch_gap_ms, Some(152));
    assert_eq!(sc.late_ms, Some(3));
    assert_eq!(sc.skip_reason, None);

    // Non-humanized tap must NOT send "humanize" key.
    client.tap(10, 20).expect("plain tap");

    let recorded = sent.lock().expect("lock sent");
    assert_eq!(recorded.len(), 6);
    assert_eq!(recorded[0]["op"], json!("version"));
    assert_eq!(
        recorded[1]["args"],
        json!({ "x": 120, "y": 340, "humanize": true })
    );
    assert!(recorded[1]["args"].get("hold_ms").is_none());
    assert!(recorded[1]["args"].get("count").is_none());
    assert_eq!(
        recorded[2]["args"],
        json!({ "x1": 540, "y1": 1800, "x2": 540, "y2": 500, "duration_ms": 300, "humanize": true })
    );
    assert_eq!(
        recorded[3]["args"],
        json!({ "text": "hello", "clear": true, "humanize": true, "secret": true })
    );
    assert_eq!(recorded[4]["op"], json!("swipe_catch"));
    assert_eq!(
        recorded[4]["args"],
        json!({
            "x1": 540,
            "y1": 1800,
            "x2": 540,
            "y2": 500,
            "duration_ms": 280,
            "catch_after_ms": 140,
            "catch_hold_ms": 160,
            "catch_back_px": 40
        })
    );
    assert_eq!(recorded[5]["args"], json!({ "x": 10, "y": 20 }));
    assert!(recorded[5]["args"].get("humanize").is_none());
}

#[test]
fn android_dex_capability_variants() {
    let (cap_transport, _) = RecordingDexTransport::new(vec![json!({
        "ok": true,
        "seq": 1,
        "data": {
            "capabilities": ["tap", "swipe", "type", "humanize"],
            "seq": 1
        }
    })]);
    let mut cap_client =
        AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(cap_transport));
    assert!(cap_client.supports_humanize());
    assert!(!cap_client.supports_swipe_catch());

    let (old_transport, _) = RecordingDexTransport::new(vec![json!({
        "ok": true,
        "seq": 1,
        "data": {
            "swipe_catch_schema": 2,
            "capabilities": ["tap", "swipe", "swipe_catch", "type"],
            "seq": 1
        }
    })]);
    let mut old_client =
        AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(old_transport));
    assert!(!old_client.supports_humanize());
    assert!(old_client.supports_swipe_catch());
}

#[test]
fn local_adb_backend_routes_humanize_and_swipe_catch_over_helper_dex_with_constraints() {
    let (transport, sent) = RecordingDexTransport::new(vec![
        // version check
        json!({
            "ok": true,
            "seq": 1,
            "data": {
                "humanize": true,
                "swipe_catch_schema": 2,
                "capabilities": ["tap", "swipe", "swipe_catch", "type", "humanize"],
                "seq": 1
            }
        }),
        // humanized tap
        json!({ "ok": true, "seq": 2, "data": {} }),
        // humanized swipe
        json!({ "ok": true, "seq": 3, "data": { "duration_ms": 300 } }),
        // humanized short type
        json!({ "ok": true, "seq": 4, "data": { "injected": 4, "expected": 4 } }),
        // swipe_catch with skip_reason
        json!({
            "ok": true,
            "seq": 5,
            "data": {
                "lift_ms": 370,
                "catch_gap_ms": -1,
                "late_ms": 2,
                "catch_moved_px": 0.0,
                "skip_reason": "end_on_control"
            }
        }),
    ]);
    let dex = AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(transport));
    let backend = LocalAdbBackend::with_dex(AdbClient::new("emu-5554"), dex);
    let mut engine = InteractEngine::new(backend);

    let tap_out = execute_engine_tap_with_humanize(
        &mut engine,
        &TapSpec {
            target: Target::Coords(Point { x: 250, y: 500 }),
        },
        true,
    )
    .expect("humanized dex tap");
    assert_eq!(tap_out.json["humanize"], json!(true));

    let swipe_out = execute_engine_swipe_with_humanize(
        &mut engine,
        &SwipeSpec::Coords {
            start: Point { x: 540, y: 1800 },
            end: Point { x: 540, y: 600 },
            duration_ms: 300,
        },
        true,
    )
    .expect("humanized dex swipe");
    assert_eq!(swipe_out.json["humanize"], json!(true));

    let type_out = execute_engine_type_with_humanize(
        &mut engine,
        &TypeSpec {
            text: "test".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
        true,
    )
    .expect("humanized dex type");
    assert_eq!(type_out.json["humanize"], json!(true));

    let sc_out = execute_engine_swipe_catch(
        &mut engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 540, y: 1800 },
                end: Point { x: 540, y: 600 },
            },
            opts: SwipeCatchOpts::default(),
        },
        false,
    )
    .expect("dex swipe_catch");
    assert_eq!(sc_out.json["mode"], json!("android-dex"));
    assert_eq!(sc_out.json["skipReason"], json!("end_on_control"));
    assert!(sc_out.text.contains("(catch skipped: end_on_control)"));

    let recorded = sent.lock().expect("lock sent");
    assert_eq!(recorded[1]["op"], json!("tap"));
    assert_eq!(recorded[1]["args"]["humanize"], json!(true));
    assert_eq!(recorded[2]["op"], json!("swipe"));
    assert_eq!(recorded[2]["args"]["humanize"], json!(true));
    assert_eq!(recorded[3]["op"], json!("type"));
    assert_eq!(recorded[3]["args"]["humanize"], json!(true));
    assert_eq!(recorded[4]["op"], json!("swipe_catch"));
}

#[test]
fn local_adb_backend_falls_back_to_host_jitter_when_dex_lacks_humanize() {
    let (transport, sent) = RecordingDexTransport::new(vec![
        // version without humanize
        json!({
            "ok": true,
            "seq": 1,
            "data": {
                "capabilities": ["tap", "swipe", "type"],
                "seq": 1
            }
        }),
        // snapshot? no, we use restore_persisted + raw coords or ref
        json!({ "ok": true, "seq": 2, "data": {} }),
    ]);
    let dex = AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(transport));
    let backend = LocalAdbBackend::with_dex(AdbClient::new("emu-5554"), dex);
    let mut engine = InteractEngine::new(backend);

    let out = execute_engine_tap_with_humanize(
        &mut engine,
        &TapSpec {
            target: Target::Coords(Point { x: 200, y: 400 }),
        },
        true,
    )
    .expect("fallback host-jittered tap over non-humanize dex");
    assert_eq!(out.json["humanize"], json!(true));

    let recorded = sent.lock().expect("lock sent");
    assert_eq!(recorded[1]["op"], json!("tap"));
    assert!(
        recorded[1]["args"].get("humanize").is_none(),
        "must not send humanize:true to DEX without humanize capability"
    );
    assert!(
        recorded[1]["args"].get("hold_ms").is_none(),
        "must not send sub-300ms hold_ms to DEX tap"
    );
}

#[test]
fn non_regression_when_humanize_is_false_and_host_swipe_catch_fallback() {
    let mut engine = InteractEngine::new(RecordingMockBackend::default());
    let _ = engine.state().expect("snapshot");

    // Non-humanized tap hits exact element center (100 + 60/2 = 130, 200 + 40/2 = 220).
    let tap_out = execute_engine_tap(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        },
    )
    .expect("plain tap");
    assert_eq!(tap_out.json["x"], json!(130));
    assert_eq!(tap_out.json["y"], json!(220));
    assert!(tap_out.json.get("humanize").is_none());
    assert_eq!(engine.backend().taps, vec![Point { x: 130, y: 220 }]);

    // Non-humanized type sends whole text in one call.
    let type_out = execute_engine_type(
        &mut engine,
        &TypeSpec {
            text: "exact text".to_string(),
            target: None,
            clear: true,
            submit: false,
        },
    )
    .expect("plain type");
    assert!(type_out.json.get("humanize").is_none());
    assert_eq!(
        engine.backend().typed,
        vec![("exact text".to_string(), true)]
    );

    // Humanized scroll passes through swipe_humanized and sets humanize: true.
    let scroll_out = execute_engine_scroll_with_humanize(&mut engine, Direction::Down, 0.5, true)
        .expect("humanized scroll");
    assert_eq!(scroll_out.json["humanize"], json!(true));
    assert_eq!(engine.backend().swipes.len(), 1);

    // Host fallback swipe_catch runs flick + stationary catch hold inside screen bounds.
    let sc_out = execute_engine_swipe_catch(
        &mut engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 200, y: 700 },
                end: Point { x: 200, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 140,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("host fallback swipe_catch");
    assert_eq!(sc_out.json["mode"], json!("host-fallback"));
    assert_eq!(engine.backend().swipes.len(), 3);
    // Flick then stationary catch hold at (200, 220) for 140ms.
    assert_eq!(
        engine.backend().swipes[1],
        (Point { x: 200, y: 700 }, Point { x: 200, y: 200 }, 260)
    );
    assert_eq!(
        engine.backend().swipes[2],
        (Point { x: 200, y: 220 }, Point { x: 200, y: 220 }, 140)
    );
}

#[test]
fn wda_client_swipe_catch_serializes_catch_fields() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            *captured_srv.lock().expect("lock body") = read_http_request(&mut stream);
            let body = r#"{"ok":true,"lift_ms":310,"catch_gap_ms":140}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let client = WdaClient::new(&format!("http://{addr}")).expect("wda client");
    let reply = client
        .swipe_catch(
            195,
            700,
            195,
            180,
            SwipeCatchOpts {
                duration_ms: 280,
                catch_after_ms: 140,
                catch_hold_ms: 160,
                catch_back_px: 0,
            },
        )
        .expect("wda swipe_catch");
    handle.join().expect("server thread");

    assert_eq!(reply["ok"], json!(true));
    let raw = captured.lock().expect("lock captured");
    assert!(raw.starts_with("POST /gestures/swipe "));
    let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("");
    let body: Value = serde_json::from_str(body_str).expect("valid json body");
    assert_eq!(body["direction"], json!("up"));
    assert_eq!(body["duration_ms"], json!(280));
    assert_eq!(body["end_x"], json!(195));
    assert_eq!(body["end_y"], json!(180));
    assert_eq!(body["catch_after_ms"], json!(140));
    assert_eq!(body["catch_hold_ms"], json!(160));
}

#[test]
fn seeded_humanize_planners_respect_element_frame_and_screen_bounds() {
    let screen = ScreenSize::new(390, 844);
    let mut rng = HumanizeRng::new(2026);
    let tap = plan_humanized_tap(
        Point { x: 15, y: 15 },
        Some([10, 10, 10, 10]),
        Some(screen),
        &mut rng,
    );
    assert!((MIN_TAP_HOLD_MS..=MAX_TAP_HOLD_MS).contains(&tap.hold_ms));
    assert!((10..=19).contains(&tap.point.x));
    assert!((10..=19).contains(&tap.point.y));

    let swipe = plan_humanized_swipe(
        Point { x: 195, y: 740 },
        Point { x: 195, y: 120 },
        300,
        Some(screen),
        &mut rng,
    );
    assert!(swipe.waypoints.len() >= 6);
    for wp in &swipe.waypoints {
        assert!(wp.point.x >= 0 && wp.point.x < 390);
        assert!(wp.point.y >= 0 && wp.point.y < 844);
    }

    let steps = plan_humanized_type("natural typing.", &mut rng);
    let joined: String = steps.iter().map(|s| s.chunk.as_str()).collect();
    assert_eq!(joined, "natural typing.");

    let plan = plan_host_swipe_catch(
        Point { x: 195, y: 740 },
        Point { x: 195, y: 120 },
        SwipeCatchOpts {
            duration_ms: 300,
            catch_after_ms: 150,
            catch_hold_ms: 150,
            catch_back_px: 30,
        },
        Some(screen),
    )
    .expect("host swipe catch plan");
    assert_eq!(plan.catch_point, Point { x: 195, y: 150 });
}

#[test]
fn local_adb_backend_chunks_humanized_type_over_750_chars_without_failing() {
    let mut replies = Vec::new();
    for seq in 1..=300 {
        replies.push(json!({ "ok": true, "seq": seq, "data": { "injected": 1, "expected": 1 } }));
    }
    let (transport, sent) = RecordingDexTransport::new(replies);
    let dex = AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(transport));
    let backend = LocalAdbBackend::with_dex(AdbClient::new("emu-5554"), dex);
    let mut engine = InteractEngine::new(backend);

    let long_text = "x".repeat(MAX_DEX_HUMANIZED_TYPE_CHARS + 30);
    let out = execute_engine_type_with_humanize(
        &mut engine,
        &TypeSpec {
            text: long_text.clone(),
            target: None,
            clear: true,
            submit: false,
        },
        true,
    )
    .expect("long humanized type falls back to chunked host cadence");
    assert_eq!(out.json["humanize"], json!(true));

    let recorded = sent.lock().expect("lock sent");
    let type_calls: Vec<&Value> = recorded
        .iter()
        .filter(|msg| msg["op"] == json!("type"))
        .collect();
    assert!(type_calls.len() > 1, "expected multiple cadence chunks");
    assert_eq!(type_calls[0]["args"]["clear"], json!(true));
    for later in &type_calls[1..] {
        assert_eq!(later["args"]["clear"], json!(false));
    }
    let reassembled: String = type_calls
        .iter()
        .filter_map(|msg| msg["args"]["text"].as_str())
        .collect();
    assert_eq!(reassembled, long_text);
}

struct MockIosCatchDriver {
    native_catch: bool,
    swipes: Arc<Mutex<Vec<(Point, Point, u32)>>>,
}

impl crate::ios_native::IosNativeBackend for MockIosCatchDriver {
    fn list_devices(&self) -> Result<Vec<crate::ios_native::IosDeviceInfo>, String> {
        Ok(Vec::new())
    }
    fn doctor(&self) -> crate::ios_native::IosDoctorStatus {
        crate::ios_native::IosDoctorStatus {
            ok: true,
            driver: "mock".to_string(),
            detail: "ok".to_string(),
            fix: None,
        }
    }
    fn snapshot(&mut self, _device: Option<&str>) -> Result<RawScreen, String> {
        Ok(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: None,
            elements: Vec::new(),
            formatted: None,
        })
    }
    fn tap(&mut self, _device: Option<&str>, _point: Point) -> Result<(), String> {
        Ok(())
    }
    fn type_text(
        &mut self,
        _device: Option<&str>,
        _text: &str,
        _clear: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn swipe(
        &mut self,
        _device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        self.swipes
            .lock()
            .expect("lock swipes")
            .push((start, end, duration_ms));
        Ok(())
    }
    fn swipe_catch(
        &mut self,
        _device: Option<&str>,
        start: Point,
        end: Point,
        opts: SwipeCatchOpts,
    ) -> Result<Option<SwipeCatchOutcome>, String> {
        if !self.native_catch {
            return Ok(None);
        }
        Ok(Some(SwipeCatchOutcome {
            start,
            end,
            duration_ms: opts.duration_ms,
            catch_after_ms: opts.catch_after_ms,
            catch_hold_ms: opts.catch_hold_ms,
            catch_back_px: opts.catch_back_px,
            lift_ms: Some(320),
            catch_gap_ms: Some(0),
            late_ms: None,
            catch_moved_px: Some(0.0),
            skip_reason: None,
            mode: "ios-native-hold".to_string(),
        }))
    }
    fn press_key(&mut self, _device: Option<&str>, _key: &str) -> Result<(), String> {
        Ok(())
    }
    fn open_app(&mut self, _device: Option<&str>, _app_or_url: &str) -> Result<(), String> {
        Ok(())
    }
    fn screenshot(&mut self, _device: Option<&str>) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
    fn cdp(
        &mut self,
        _device: Option<&str>,
        _request: &crate::ios_native::IosCdpRequest,
    ) -> Result<Value, String> {
        Ok(Value::Null)
    }
}

#[test]
fn ios_backend_uses_native_swipe_catch_when_available_and_falls_back_cleanly() {
    let swipes_native = Arc::new(Mutex::new(Vec::new()));
    let mut native_driver = MockIosCatchDriver {
        native_catch: true,
        swipes: Arc::clone(&swipes_native),
    };
    let native_res = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut native_driver,
        Some("udid-1"),
        Point { x: 195, y: 700 },
        Point { x: 195, y: 200 },
        SwipeCatchOpts::default(),
    )
    .expect("native swipe_catch")
    .expect("native outcome");
    assert_eq!(native_res.mode, "ios-native-hold");
    assert!(swipes_native.lock().expect("lock").is_empty());

    let swipes_fallback = Arc::new(Mutex::new(Vec::new()));
    let mut fallback_driver = MockIosCatchDriver {
        native_catch: false,
        swipes: Arc::clone(&swipes_fallback),
    };
    let fallback_none = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut fallback_driver,
        Some("udid-1"),
        Point { x: 195, y: 700 },
        Point { x: 195, y: 200 },
        SwipeCatchOpts::default(),
    )
    .expect("fallback check");
    assert!(fallback_none.is_none());
}

#[test]
fn direct_adb_motionevent_wrapper_captures_status_for_success_unsupported_and_error() {
    use crate::direct_adb::{
        classify_motionevent_shell_output, wrap_android_motionevent_status_command,
        MotioneventShellStatus,
    };
    use lusor_drivers::humanize::{build_android_motionevent_script, SwipeWaypoint};

    let waypoints = [
        SwipeWaypoint {
            point: Point { x: 100, y: 600 },
            at_ms: 0,
        },
        SwipeWaypoint {
            point: Point { x: 108, y: 400 },
            at_ms: 5,
        },
        SwipeWaypoint {
            point: Point { x: 100, y: 200 },
            at_ms: 10,
        },
    ];
    let script = build_android_motionevent_script(&waypoints).expect("motionevent script");
    let wrapped = wrap_android_motionevent_status_command(&script);

    // 1. Success path: inner `exit 0` must not suppress outer `echo __RC=0`.
    let ok_cmd = format!("input() {{ echo \"CALL:$*\"; return 0; }}; {wrapped}");
    let ok_out = std::process::Command::new("sh")
        .args(["-c", &ok_cmd])
        .output()
        .expect("run sh ok");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert_eq!(
        classify_motionevent_shell_output(&ok_stdout),
        MotioneventShellStatus::Succeeded,
        "expected Succeeded, got stdout: {ok_stdout}"
    );
    assert!(ok_stdout.contains("CALL:motionevent DOWN 100 600"));
    assert!(ok_stdout.contains("CALL:motionevent MOVE 108 400"));
    assert!(ok_stdout.contains("CALL:motionevent UP 100 200"));

    // 2. Unsupported path: inner `exit 42` on DOWN must still print `__RC=42` without calling UP.
    let unsup_cmd = format!("input() {{ echo \"CALL:$*\"; return 1; }}; {wrapped}");
    let unsup_out = std::process::Command::new("sh")
        .args(["-c", &unsup_cmd])
        .output()
        .expect("run sh unsupported");
    let unsup_stdout = String::from_utf8_lossy(&unsup_out.stdout);
    assert_eq!(
        classify_motionevent_shell_output(&unsup_stdout),
        MotioneventShellStatus::Unsupported,
        "expected Unsupported, got stdout: {unsup_stdout}"
    );
    assert!(!unsup_stdout.contains("CALL:motionevent MOVE"));
    assert!(!unsup_stdout.contains("CALL:motionevent UP"));

    // 3. Mid-gesture MOVE failure: UP still runs and outer status reports Failed (`__RC=1`).
    let fail_cmd = format!(
        "input() {{ echo \"CALL:$*\"; if [ \"$2\" = \"MOVE\" ]; then return 1; fi; return 0; }}; {wrapped}"
    );
    let fail_out = std::process::Command::new("sh")
        .args(["-c", &fail_cmd])
        .output()
        .expect("run sh fail");
    let fail_stdout = String::from_utf8_lossy(&fail_out.stdout);
    assert_eq!(
        classify_motionevent_shell_output(&fail_stdout),
        MotioneventShellStatus::Failed,
        "expected Failed, got stdout: {fail_stdout}"
    );
    assert!(fail_stdout.contains("CALL:motionevent UP 100 200"));
}

#[test]
fn interact_backend_defaults_propagate_tap_hold_and_report_swipe_limitation() {
    let mut engine = InteractEngine::new(RecordingMockBackend::default());
    let _ = engine.state().expect("snapshot");

    let tap_out = execute_engine_tap_with_humanize(
        &mut engine,
        &TapSpec {
            target: Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        },
        true,
    )
    .expect("humanized tap");
    assert_eq!(tap_out.json["humanize"], json!(true));
    assert_eq!(tap_out.json["holdApplied"], json!(true));
    let hold_ms =
        u32::try_from(tap_out.json["holdMs"].as_u64().expect("holdMs")).expect("holdMs fits u32");
    assert!((MIN_TAP_HOLD_MS..=MAX_TAP_HOLD_MS).contains(&hold_ms));
    // Default tap_with_hold dispatches a stationary press-and-hold swipe with hold_ms instead of discarding it.
    assert!(engine.backend().taps.is_empty());
    assert_eq!(engine.backend().swipes.len(), 1);
    let (s, e, dur) = engine.backend().swipes[0];
    assert_eq!(s, e);
    assert_eq!(dur, hold_ms);

    let swipe_out = execute_engine_swipe_with_humanize(
        &mut engine,
        &SwipeSpec::Coords {
            start: Point { x: 195, y: 700 },
            end: Point { x: 195, y: 180 },
            duration_ms: 280,
        },
        true,
    )
    .expect("humanized swipe");
    assert_eq!(swipe_out.json["humanize"], json!(true));
    assert_eq!(swipe_out.json["curved"], json!(false));
    assert!(
        swipe_out.json["limitation"]
            .as_str()
            .is_some_and(|s| s.contains("2-point")),
        "expected explicit limitation when 2-point driver collapses curved waypoints"
    );
}

#[test]
fn ios_wda_tap_humanized_uses_long_press_hold_and_swipe_reports_2pt_limitation() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let reqs_srv = Arc::clone(&requests);

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut stream, _)) = listener.accept() {
                reqs_srv
                    .lock()
                    .expect("lock requests")
                    .push(read_http_request(&mut stream));
                let body = r#"{"message":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let adapter =
        crate::ios_native::WdaIosAdapter::new(&format!("http://{addr}")).expect("wda adapter");
    let backend = crate::backend::LocalIosBackend::from_inner(Box::new(adapter));
    let mut engine = InteractEngine::new(backend);

    let tap_out = execute_engine_tap_with_humanize(
        &mut engine,
        &TapSpec {
            target: Target::Coords(Point { x: 150, y: 300 }),
        },
        true,
    )
    .expect("wda humanized tap");
    assert_eq!(tap_out.json["holdApplied"], json!(true));
    let hold_ms =
        u32::try_from(tap_out.json["holdMs"].as_u64().expect("holdMs")).expect("holdMs fits u32");
    assert!((MIN_TAP_HOLD_MS..=MAX_TAP_HOLD_MS).contains(&hold_ms));

    let swipe_out = execute_engine_swipe_with_humanize(
        &mut engine,
        &SwipeSpec::Coords {
            start: Point { x: 195, y: 700 },
            end: Point { x: 195, y: 200 },
            duration_ms: 280,
        },
        true,
    )
    .expect("wda humanized swipe");
    assert_eq!(swipe_out.json["curved"], json!(false));
    assert!(swipe_out.json["limitation"].as_str().is_some());

    handle.join().expect("server thread");
    let captured = requests.lock().expect("lock requests");
    assert_eq!(captured.len(), 2);
    assert!(
        captured[0].starts_with("POST /gestures/longPress "),
        "expected WDA humanized tap to dispatch /gestures/longPress with hold_ms, got: {}",
        captured[0]
    );
    let tap_body: Value =
        serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
    assert_eq!(tap_body["duration_ms"], json!(hold_ms));
    assert!(captured[1].starts_with("POST /gestures/swipe "));
}

#[test]
fn wda_swipe_catch_reads_catch_skipped_without_inventing_gap_and_keeps_skip_reason_compat() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let handle = thread::spawn(move || {
        let bodies = [
            r#"{"message":"swiped","catch_check_ms":14,"catch_skipped":"end on control"}"#,
            r#"{"message":"swiped","skip_reason":"end_outside_list","catch_gap_ms":-1}"#,
            r#"{"message":"swiped","catch_check_ms":11}"#,
        ];
        for body in bodies {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let mut adapter =
        crate::ios_native::WdaIosAdapter::new(&format!("http://{addr}")).expect("wda adapter");
    let opts = SwipeCatchOpts {
        duration_ms: 280,
        catch_after_ms: 140,
        catch_hold_ms: 160,
        catch_back_px: 0,
    };

    // 1. WDA native `catch_skipped` field is surfaced and no fake catch_gap_ms is invented.
    let res_skipped = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut adapter,
        None,
        Point { x: 195, y: 700 },
        Point { x: 195, y: 180 },
        opts,
    )
    .expect("wda swipe_catch")
    .expect("wda outcome");
    assert_eq!(res_skipped.skip_reason.as_deref(), Some("end on control"));
    assert!(res_skipped.catch_skipped());
    assert_eq!(res_skipped.catch_gap_ms, None);
    assert_eq!(res_skipped.catch_back_px, 0);

    // 2. Backwards-compatible `skip_reason` and explicit `catch_gap_ms` are preserved.
    let res_compat = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut adapter,
        None,
        Point { x: 195, y: 700 },
        Point { x: 195, y: 180 },
        opts,
    )
    .expect("wda swipe_catch compat")
    .expect("wda outcome");
    assert_eq!(res_compat.skip_reason.as_deref(), Some("end_outside_list"));
    assert_eq!(res_compat.catch_gap_ms, Some(-1));

    // 3. Unskipped response without `catch_gap_ms` leaves `catch_gap_ms` as None (not invented).
    let res_ran = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut adapter,
        None,
        Point { x: 195, y: 700 },
        Point { x: 195, y: 180 },
        opts,
    )
    .expect("wda swipe_catch ran")
    .expect("wda outcome");
    assert_eq!(res_ran.skip_reason, None);
    assert!(!res_ran.catch_skipped());
    assert_eq!(res_ran.catch_gap_ms, None);

    handle.join().expect("server thread");
}

#[test]
fn ios_swipe_catch_does_not_echo_unapplied_catch_back_px_and_honors_it_in_host_fallback() {
    // 1. Direct WdaClient::swipe_catch rejects non-zero catch_back_px rather than silently dropping it.
    let wda = WdaClient::new("http://127.0.0.1:9").expect("wda client");
    let err = wda
        .swipe_catch(
            195,
            700,
            195,
            180,
            SwipeCatchOpts {
                duration_ms: 280,
                catch_after_ms: 140,
                catch_hold_ms: 160,
                catch_back_px: 30,
            },
        )
        .expect_err("WdaClient must reject non-zero catch_back_px");
    assert!(matches!(err, lusor_drivers::wda::WdaError::InvalidInput(_)));

    // 2. InProcessIosNativeDriver returns Ok(None) on non-zero catch_back_px so it never echoes it unapplied.
    let mut in_proc =
        crate::ios_native::InProcessIosNativeDriver::new().expect("in-process driver");
    let in_proc_res = crate::ios_native::IosNativeBackend::swipe_catch(
        &mut in_proc,
        None,
        Point { x: 195, y: 700 },
        Point { x: 195, y: 180 },
        SwipeCatchOpts {
            duration_ms: 280,
            catch_after_ms: 140,
            catch_hold_ms: 160,
            catch_back_px: 30,
        },
    )
    .expect("in-process catch_back_px check");
    assert!(in_proc_res.is_none());

    // 3. WdaIosAdapter returns Ok(None) on non-zero catch_back_px, and LocalIosBackend honors it
    // via guarded host fallback (flick -> /state guard -> hold at stepped-back catch_point).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let reqs_srv = Arc::clone(&requests);

    let handle = thread::spawn(move || {
        let replies = [
            r#"{"message":"swiped"}"#,
            r#"{"a11y_tree":"[0] ScrollView, {{0, 0}, {390, 844}}","phone_state":{"packageName":"com.example.app"}}"#,
            r#"{"message":"swiped"}"#,
        ];
        for body in replies {
            if let Ok((mut stream, _)) = listener.accept() {
                reqs_srv
                    .lock()
                    .expect("lock reqs")
                    .push(read_http_request(&mut stream));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let adapter =
        crate::ios_native::WdaIosAdapter::new(&format!("http://{addr}")).expect("wda adapter");
    let backend = crate::backend::LocalIosBackend::from_inner(Box::new(adapter));
    let mut engine = InteractEngine::new(backend);

    let out = execute_engine_swipe_catch(
        &mut engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 195, y: 700 },
                end: Point { x: 195, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 5,
                catch_hold_ms: 140,
                catch_back_px: 30,
            },
        },
        false,
    )
    .expect("host fallback honors catch_back_px");
    assert_eq!(out.json["mode"], json!("host-fallback"));
    assert_eq!(out.json["catchBackPx"], json!(30));
    assert_eq!(out.json["catchSkipped"], json!(false));

    handle.join().expect("server thread");
    let captured = requests.lock().expect("lock reqs");
    assert_eq!(captured.len(), 3);
    assert!(captured[0].starts_with("POST /gestures/swipe "));
    assert!(captured[1].starts_with("POST /state "));
    assert!(captured[2].starts_with("POST /gestures/swipe "));
    let catch_body: Value =
        serde_json::from_str(captured[2].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
    // Stepped back 30px from end (195, 200) toward start (195, 700) => (195, 230).
    assert_eq!(catch_body["end_x"], json!(195));
    assert_eq!(catch_body["end_y"], json!(230));
    assert_eq!(catch_body["duration_ms"], json!(140));
}

#[test]
fn explicit_no_humanize_and_mcp_false_override_env_var() {
    let cli_false =
        parse_args(&args(&["tap", "e0", "--no-humanize"])).expect("cli tap --no-humanize");
    assert_eq!(cli_false.global.humanize, Some(false));
    assert!(!cli_false.global.effective_humanize_with_env(Some("1")));

    let cli_true = parse_args(&args(&["tap", "e0", "--humanize"])).expect("cli tap --humanize");
    assert_eq!(cli_true.global.humanize, Some(true));
    assert!(cli_true.global.effective_humanize_with_env(Some("0")));

    let cli_unset = parse_args(&args(&["tap", "e0"])).expect("cli tap unset");
    assert_eq!(cli_unset.global.humanize, None);
    assert!(cli_unset.global.effective_humanize_with_env(Some("1")));
    assert!(!cli_unset.global.effective_humanize_with_env(Some("0")));

    let (mcp_false, _) = parse_mcp_tool_call(
        "phone_tap",
        &json!({ "ref": "e0", "humanize": false }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_tap humanize false");
    assert_eq!(mcp_false.humanize, Some(false));
    assert!(!mcp_false.effective_humanize_with_env(Some("1")));

    let (mcp_true, _) = parse_mcp_tool_call(
        "phone_swipe",
        &json!({ "direction": "up", "humanize": true }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_swipe humanize true");
    assert_eq!(mcp_true.humanize, Some(true));
    assert!(mcp_true.effective_humanize_with_env(Some("0")));

    let (mcp_unset, _) = parse_mcp_tool_call(
        "phone_swipe",
        &json!({ "direction": "up" }),
        &GlobalOptions::default(),
    )
    .expect("mcp phone_swipe unset");
    assert_eq!(mcp_unset.humanize, None);
    assert!(mcp_unset.effective_humanize_with_env(Some("1")));
    assert!(!mcp_unset.effective_humanize_with_env(None));
}

struct GuardedIosMock {
    swipes: Arc<Mutex<Vec<(Point, Point, u32)>>>,
    screen_err: bool,
}

impl crate::ios_native::IosNativeBackend for GuardedIosMock {
    fn list_devices(&self) -> Result<Vec<crate::ios_native::IosDeviceInfo>, String> {
        Ok(Vec::new())
    }
    fn doctor(&self) -> crate::ios_native::IosDoctorStatus {
        crate::ios_native::IosDoctorStatus {
            ok: true,
            driver: "mock".to_string(),
            detail: "ok".to_string(),
            fix: None,
        }
    }
    fn snapshot(&mut self, _device: Option<&str>) -> Result<RawScreen, String> {
        if self.screen_err {
            return Err("ax timeout".to_string());
        }
        Ok(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [170, 200, 60, 40],
                text: Some("Follow".to_string()),
                desc: None,
                id: None,
                class: "XCUIElementTypeButton".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
                clickable: false,
            }],
            formatted: None,
        })
    }
    fn tap(&mut self, _device: Option<&str>, _point: Point) -> Result<(), String> {
        Ok(())
    }
    fn type_text(
        &mut self,
        _device: Option<&str>,
        _text: &str,
        _clear: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn swipe(
        &mut self,
        _device: Option<&str>,
        start: Point,
        end: Point,
        duration_ms: u32,
    ) -> Result<(), String> {
        self.swipes
            .lock()
            .expect("lock swipes")
            .push((start, end, duration_ms));
        Ok(())
    }
    fn press_key(&mut self, _device: Option<&str>, _key: &str) -> Result<(), String> {
        Ok(())
    }
    fn open_app(&mut self, _device: Option<&str>, _app_or_url: &str) -> Result<(), String> {
        Ok(())
    }
    fn screenshot(&mut self, _device: Option<&str>) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
    fn cdp(
        &mut self,
        _device: Option<&str>,
        _request: &crate::ios_native::IosCdpRequest,
    ) -> Result<Value, String> {
        Ok(Value::Null)
    }
}

#[test]
fn host_fallback_swipe_catch_skips_hold_on_actionable_controls() {
    let mock = RecordingMockBackend {
        screen: Some(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [100, 200, 60, 40],
                text: Some("Subscribe".to_string()),
                desc: None,
                id: None,
                class: "android.widget.Button".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
                clickable: false,
            }],
            formatted: None,
        }),
        ..Default::default()
    };
    let mut engine = InteractEngine::new(mock);
    let out = execute_engine_swipe_catch(
        &mut engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 130, y: 700 },
                end: Point { x: 130, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("guarded host fallback on button");
    assert_eq!(out.json["mode"], json!("host-fallback"));
    assert_eq!(out.json["catchSkipped"], json!(true));
    assert_eq!(out.json["skipReason"], json!("end_on_control"));
    assert_eq!(out.json["catchGapMs"], json!(-1));
    assert!(out.text.contains("(catch skipped: end_on_control)"));
    assert_eq!(engine.backend().swipes.len(), 1);

    let toggle_mock = RecordingMockBackend {
        screen: Some(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [100, 200, 60, 40],
                text: Some("Wi-Fi".to_string()),
                desc: None,
                id: None,
                class: "XCUIElementTypeSwitch".to_string(),
                value: None,
                range: None,
                checked: Some(true),
                selected: None,
                disabled: None,
                focused: None,
                clickable: false,
            }],
            formatted: None,
        }),
        ..Default::default()
    };
    let mut toggle_engine = InteractEngine::new(toggle_mock);
    let toggle_out = execute_engine_swipe_catch(
        &mut toggle_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 130, y: 700 },
                end: Point { x: 130, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("guarded host fallback on switch");
    assert_eq!(toggle_out.json["catchSkipped"], json!(true));
    assert_eq!(toggle_out.json["skipReason"], json!("end_on_toggle"));
    assert_eq!(toggle_engine.backend().swipes.len(), 1);
}

#[test]
fn ios_host_fallback_swipe_catch_skips_on_control_and_unreadable_screen() {
    let ios_swipes = Arc::new(Mutex::new(Vec::new()));
    let ios_backend = crate::backend::LocalIosBackend::from_inner(Box::new(GuardedIosMock {
        swipes: Arc::clone(&ios_swipes),
        screen_err: false,
    }));
    let mut ios_engine = InteractEngine::new(ios_backend);
    let ios_out = execute_engine_swipe_catch(
        &mut ios_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 200, y: 700 },
                end: Point { x: 200, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("ios host fallback guarded");
    assert_eq!(ios_out.json["catchSkipped"], json!(true));
    assert_eq!(ios_out.json["skipReason"], json!("end_on_control"));
    assert_eq!(ios_swipes.lock().expect("lock").len(), 1);

    let err_swipes = Arc::new(Mutex::new(Vec::new()));
    let err_backend = crate::backend::LocalIosBackend::from_inner(Box::new(GuardedIosMock {
        swipes: Arc::clone(&err_swipes),
        screen_err: true,
    }));
    let mut err_engine = InteractEngine::new(err_backend);
    let err_out = execute_engine_swipe_catch(
        &mut err_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 200, y: 700 },
                end: Point { x: 200, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("unreadable screen skips catch");
    assert_eq!(err_out.json["catchSkipped"], json!(true));
    assert_eq!(err_out.json["skipReason"], json!("end_not_readable"));
    assert_eq!(err_swipes.lock().expect("lock").len(), 1);
}

#[test]
fn host_swipe_catch_treats_clickable_android_textview_as_control_and_non_clickable_as_safe() {
    let xml = r#"<hierarchy rotation="0">
      <node index="0" text="Wi-Fi" resource-id="com.android.settings:id/title" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,200][300,260]" />
      <node index="1" text="Static subtitle" resource-id="" class="android.widget.TextView" package="com.android.settings" content-desc="" checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[100,400][300,460]" />
    </hierarchy>"#;
    let parsed = lusor_drivers::uiautomator::parse_uiautomator_snapshot(
        xml,
        Some(ScreenSize::new(1080, 2400)),
    );
    assert_eq!(parsed.elements.len(), 2);
    assert!(parsed.elements[0].clickable);
    assert!(!parsed.elements[1].clickable);

    // Ensure `clickable` is skipped during JSON serialization so the element schema stays unchanged.
    let serialized = serde_json::to_value(&parsed.elements[0]).expect("serialize element");
    assert!(serialized.get("clickable").is_none());

    // Clickable TextView at the catch point must skip the catch hold with `end_on_control`.
    let mut clickable_engine = InteractEngine::new(RecordingMockBackend {
        platform: Some(Platform::Android),
        screen: Some(parsed.clone()),
        ..Default::default()
    });
    let clickable_out = execute_engine_swipe_catch(
        &mut clickable_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 200, y: 700 },
                end: Point { x: 200, y: 210 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("clickable textview swipe_catch");
    assert_eq!(clickable_out.json["catchSkipped"], json!(true));
    assert_eq!(clickable_out.json["skipReason"], json!("end_on_control"));
    assert_eq!(clickable_out.json["catchGapMs"], json!(-1));
    assert_eq!(clickable_engine.backend().swipes.len(), 1);

    // Non-clickable TextView at the catch point stays safe and dispatches the catch hold.
    let mut static_engine = InteractEngine::new(RecordingMockBackend {
        platform: Some(Platform::Android),
        screen: Some(parsed),
        ..Default::default()
    });
    let static_out = execute_engine_swipe_catch(
        &mut static_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 200, y: 700 },
                end: Point { x: 200, y: 410 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("non-clickable textview swipe_catch");
    assert_eq!(static_out.json["catchSkipped"], json!(false));
    assert!(static_out.json["skipReason"].is_null());
    assert_eq!(static_engine.backend().swipes.len(), 2);
}

#[test]
fn host_swipe_catch_treats_empty_or_zero_frame_screen_as_not_readable() {
    let empty_mock = RecordingMockBackend {
        platform: Some(Platform::Android),
        screen: Some(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: Vec::new(),
            formatted: None,
        }),
        ..Default::default()
    };
    let mut empty_engine = InteractEngine::new(empty_mock);
    let empty_out = execute_engine_swipe_catch(
        &mut empty_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 195, y: 700 },
                end: Point { x: 195, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("empty screen swipe_catch");
    assert_eq!(empty_out.json["catchSkipped"], json!(true));
    assert_eq!(empty_out.json["skipReason"], json!("end_not_readable"));
    assert_eq!(empty_out.json["catchGapMs"], json!(-1));
    assert_eq!(empty_engine.backend().swipes.len(), 1);

    let zero_frame_mock = RecordingMockBackend {
        platform: Some(Platform::Android),
        screen: Some(RawScreen {
            size: Some(ScreenSize::new(390, 844)),
            app: Some("com.example.app".to_string()),
            elements: vec![InteractElement {
                r#ref: None,
                frame: [0, 0, 0, 0],
                text: Some("Ghost".to_string()),
                desc: None,
                id: None,
                class: "android.widget.TextView".to_string(),
                value: None,
                range: None,
                checked: None,
                selected: None,
                disabled: None,
                focused: None,
                clickable: false,
            }],
            formatted: None,
        }),
        ..Default::default()
    };
    let mut zero_engine = InteractEngine::new(zero_frame_mock);
    let zero_out = execute_engine_swipe_catch(
        &mut zero_engine,
        &SwipeCatchSpec {
            target: SwipeCatchTarget::Coords {
                start: Point { x: 195, y: 700 },
                end: Point { x: 195, y: 200 },
            },
            opts: SwipeCatchOpts {
                duration_ms: 260,
                catch_after_ms: 10,
                catch_hold_ms: 150,
                catch_back_px: 20,
            },
        },
        false,
    )
    .expect("zero-frame screen swipe_catch");
    assert_eq!(zero_out.json["catchSkipped"], json!(true));
    assert_eq!(zero_out.json["skipReason"], json!("end_not_readable"));
    assert_eq!(zero_out.json["catchGapMs"], json!(-1));
    assert_eq!(zero_engine.backend().swipes.len(), 1);
}

#[test]
fn android_helper_dex_humanized_tap_omits_unapplied_host_hold_ms() {
    let (transport, sent) = RecordingDexTransport::new(vec![
        json!({
            "ok": true,
            "seq": 1,
            "data": {
                "humanize": true,
                "capabilities": ["tap", "humanize"],
                "seq": 1
            }
        }),
        json!({ "ok": true, "seq": 2, "data": {} }),
    ]);
    let dex = AndroidDexClient::from_transport("emu-5554".to_string(), Box::new(transport));
    let backend = LocalAdbBackend::with_dex(AdbClient::new("emu-5554"), dex);
    let mut engine = InteractEngine::new(backend);

    let out = execute_engine_tap_with_humanize(
        &mut engine,
        &TapSpec {
            target: Target::Coords(Point { x: 140, y: 260 }),
        },
        true,
    )
    .expect("dex humanized tap");

    assert_eq!(out.json["humanize"], json!(true));
    assert_eq!(out.json["holdApplied"], json!(true));
    assert!(
        out.json.get("holdMs").is_none(),
        "Helper DEX humanized tap must not fabricate an unapplied host holdMs: {}",
        out.json
    );
    let captured = sent.lock().expect("lock sent");
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[1]["op"], json!("tap"));
    assert_eq!(captured[1]["args"]["humanize"], json!(true));
    assert!(captured[1]["args"].get("hold_ms").is_none());
}

#[test]
fn ios_tap_with_hold_clamps_sub_50ms_and_reports_effective_50ms() {
    // 1. WDA adapter clamps < 50 ms to 50 ms on both wire payload and returned effective hold.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let reqs_srv = Arc::clone(&requests);

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut stream, _)) = listener.accept() {
                reqs_srv
                    .lock()
                    .expect("lock requests")
                    .push(read_http_request(&mut stream));
                let body = r#"{"message":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let mut adapter =
        crate::ios_native::WdaIosAdapter::new(&format!("http://{addr}")).expect("wda adapter");
    let clamped = crate::ios_native::IosNativeBackend::tap_with_hold(
        &mut adapter,
        None,
        Point { x: 120, y: 240 },
        45,
    )
    .expect("wda tap_with_hold 45ms");
    assert_eq!(clamped, Some(crate::ios_native::IOS_MIN_TAP_HOLD_MS));

    let passthrough = crate::ios_native::IosNativeBackend::tap_with_hold(
        &mut adapter,
        None,
        Point { x: 120, y: 240 },
        75,
    )
    .expect("wda tap_with_hold 75ms");
    assert_eq!(passthrough, Some(75));

    handle.join().expect("server thread");
    let captured = requests.lock().expect("lock requests");
    assert_eq!(captured.len(), 2);
    let body_clamped: Value =
        serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
    assert_eq!(body_clamped["duration_ms"], json!(50));
    let body_passthrough: Value =
        serde_json::from_str(captured[1].split("\r\n\r\n").nth(1).unwrap_or("")).expect("json");
    assert_eq!(body_passthrough["duration_ms"], json!(75));

    // 2. Native iOS trait default (`swipe`) also clamps < 50 ms to 50 ms.
    let swipes = Arc::new(Mutex::new(Vec::new()));
    let mut mock = GuardedIosMock {
        swipes: Arc::clone(&swipes),
        screen_err: false,
    };
    let native_clamped = crate::ios_native::IosNativeBackend::tap_with_hold(
        &mut mock,
        None,
        Point { x: 90, y: 180 },
        45,
    )
    .expect("native tap_with_hold 45ms");
    assert_eq!(native_clamped, Some(50));
    let recorded = swipes.lock().expect("lock swipes");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].2, 50);
}
