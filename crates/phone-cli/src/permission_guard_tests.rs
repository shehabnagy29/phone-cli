#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lusor_drivers::adb::{
    android_permission_prompt_type_error, AdbClient, ANDROID_FOREGROUND_COMMAND,
    ANDROID_PERMISSION_PROMPT_PACKAGES,
};
use lusor_drivers::interact::{InteractEngine, Selector, Target};
use serde_json::{json, Value};
use tempfile::tempdir;

use crate::android_dex::{AndroidDexClient, AndroidDexError, DexLineTransport};
use crate::backend::{
    execute_engine_type, phone_permission_prompt_type_error, BoxedLocalBackend, LocalAdbBackend,
    LocalEngineBackend,
};
use crate::cli::TypeSpec;
use crate::daemon::BoxedWarmBackend;
use crate::direct_adb::test_support::mock_shell_session;
use crate::live::{execute_live_action_on_engine, LiveAction};

const TEST_UI_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?><hierarchy rotation="0"><node index="0" text="Search" resource-id="com.termux:id/input" class="android.widget.EditText" package="com.termux" content-desc="Search box" checkable="false" checked="false" clickable="true" enabled="true" focusable="true" focused="false" scrollable="false" long-clickable="false" password="false" selected="false" bounds="[40,120][680,220]" /></hierarchy>"#;

#[cfg(unix)]
fn write_stub_adb(
    dir: &Path,
    log_path: &Path,
    foreground_stdout: &str,
    foreground_stderr: &str,
    foreground_exit: i32,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let script_path = dir.join("adb-stub");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--probe" ]; then
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
case "$*" in
  *"exec-out uiautomator dump --windows /dev/tty"*)
    printf '%s' '{xml}'
    exit 0
    ;;
  *"shell wm size"*)
    printf 'Physical size: 1080x2400\n'
    exit 0
    ;;
  *"dumpsys activity activities"*)
    printf '%s' '{fg_out}'
    printf '%s' '{fg_err}' >&2
    exit {fg_exit}
    ;;
  *)
    exit 0
    ;;
esac
"#,
        log = log_path.display(),
        xml = TEST_UI_XML,
        fg_out = foreground_stdout,
        fg_err = foreground_stderr,
        fg_exit = foreground_exit,
    );
    fs::write(&script_path, script).expect("write stub adb");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).expect("chmod stub");
    // INVARIANT: probe once until any concurrent test-thread fork() releases the script inode.
    for _ in 0..50 {
        match std::process::Command::new(&script_path)
            .arg("--probe")
            .status()
        {
            Ok(st) if st.success() => break,
            Err(err) if err.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            other => panic!("probe stub adb failed: {other:?}"),
        }
    }
    script_path
}

fn bare_type_spec(text: &str, clear: bool, submit: bool) -> TypeSpec {
    TypeSpec {
        text: text.to_string(),
        target: None,
        clear,
        submit,
    }
}

fn targeted_type_spec(target: Target, text: &str) -> TypeSpec {
    TypeSpec {
        text: text.to_string(),
        target: Some(target),
        clear: false,
        submit: false,
    }
}

struct RecordingDexTransport {
    ops: Arc<Mutex<Vec<String>>>,
}

impl DexLineTransport for RecordingDexTransport {
    fn roundtrip(&mut self, request_line: &str) -> Result<String, AndroidDexError> {
        let req: Value = serde_json::from_str(request_line)
            .map_err(|err| AndroidDexError::Protocol(err.to_string()))?;
        let id = req.get("id").and_then(Value::as_u64).unwrap_or(1);
        let op = req
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        self.ops.lock().unwrap().push(op.clone());

        let data = match op.as_str() {
            "snapshot" => json!({
                "seq": 1,
                "took_ms": 1,
                "capture": {
                    "screen_dimensions": { "width": 1080, "height": 2400 },
                    "nodes": [{
                        "stable_id": "node_001",
                        "class_name": "android.widget.EditText",
                        "resource_id": "com.termux:id/input",
                        "text": "Search",
                        "content_desc": "Search box",
                        "bounds": { "left": 40, "top": 120, "right": 680, "bottom": 220 },
                        "flags": { "clickable": true, "focusable": true }
                    }]
                }
            }),
            "type" => json!({ "injected": 5, "expected": 5 }),
            _ => json!({}),
        };
        Ok(json!({ "id": id, "ok": true, "seq": 1, "data": data }).to_string())
    }

    fn transport_label(&self) -> &'static str {
        "mock-dex"
    }

    fn is_alive(&mut self) -> bool {
        true
    }
}

fn assert_permission_refusal_message(msg: &str, pkg: &str) {
    assert!(
        msg.contains(&android_permission_prompt_type_error(pkg)),
        "expected shared refusal prefix for {pkg}, got: {msg}"
    );
    assert!(
        msg.contains("phone snapshot") && msg.contains("--ref"),
        "expected actionable `phone snapshot` and `--ref` guidance, got: {msg}"
    );
    assert_eq!(msg, phone_permission_prompt_type_error(pkg));
}

#[cfg(unix)]
#[test]
fn local_adb_backend_bare_type_refuses_all_permission_prompts_and_preserves_snapshot() {
    let mut cases: Vec<(&str, &str)> = ANDROID_PERMISSION_PROMPT_PACKAGES
        .iter()
        .map(|&pkg| (pkg, ".permission.ui.GrantPermissionsActivity"))
        .collect();
    cases.push((
        "com.android.packageinstaller",
        ".permission.ui.ManagePermissionsActivity",
    ));
    cases.push((
        "com.vendor.security",
        "com.vendor.security.GrantPermissionsActivity",
    ));

    for (pkg, act) in cases {
        let tmp = tempdir().expect("tempdir");
        let log = tmp.path().join("adb.log");
        let fg = format!("  topResumedActivity=ActivityRecord{{abc u0 {pkg}/{act} t42}}\n");
        let stub = write_stub_adb(tmp.path(), &log, &fg, "", 0);
        let client = AdbClient::new("emu-1").with_adb_path(stub.display().to_string());
        let mut engine = InteractEngine::new(LocalAdbBackend::new(client));

        engine.state().expect("initial snapshot");
        let err = execute_engine_type(&mut engine, &bare_type_spec("echo hi", true, true))
            .expect_err("bare untargeted type must refuse on permission prompt");
        assert_permission_refusal_message(&err.message, pkg);
        assert_eq!(engine.seq(), 1);
        assert!(
            engine.active_snapshot().is_some(),
            "refusal must preserve active snapshot for {pkg}"
        );

        let logged = fs::read_to_string(&log).expect("read adb log");
        assert!(
            logged.contains("dumpsys activity activities"),
            "expected foreground check in log for {pkg}: {logged}"
        );
        assert!(
            !logged.contains("input text"),
            "must not send input text for {pkg}: {logged}"
        );
        assert!(
            !logged.contains("input keyevent") && !logged.contains("input keycombination"),
            "must not clear or press Enter on refusal for {pkg}: {logged}"
        );
    }
}

#[cfg(unix)]
#[test]
fn local_adb_backend_bare_type_allows_termux_normal_apps_and_fails_open() {
    let allow_cases = [
        (
            "termux",
            "  mResumedActivity: ActivityRecord{def u0 com.termux/.app.TermuxActivity t12}\n",
            "",
            0,
        ),
        (
            "normal_app",
            "  topResumedActivity=ActivityRecord{999 u0 com.android.settings/.Settings t7}\n",
            "",
            0,
        ),
        ("grep_no_match", "", "", 1),
        ("empty_stdout", "", "", 0),
        ("adb_error_fail_open", "", "error: closed\n", 2),
    ];

    for (label, fg_out, fg_err, fg_exit) in allow_cases {
        let tmp = tempdir().expect("tempdir");
        let log = tmp.path().join("adb.log");
        let stub = write_stub_adb(tmp.path(), &log, fg_out, fg_err, fg_exit);
        let client = AdbClient::new("emu-1").with_adb_path(stub.display().to_string());
        let mut engine = InteractEngine::new(LocalAdbBackend::new(client));

        let out = execute_engine_type(&mut engine, &bare_type_spec("ls -la", false, false))
            .unwrap_or_else(|e| panic!("bare type should succeed for {label}: {}", e.message));
        assert!(out.text.contains("ok: typed text"));

        let logged = fs::read_to_string(&log).expect("read adb log");
        assert!(
            logged.contains("dumpsys activity activities"),
            "expected foreground check for {label}: {logged}"
        );
        assert!(
            logged.contains("input text ls%s\\-la"),
            "expected input text for {label}: {logged}"
        );
    }
}

#[cfg(unix)]
#[test]
fn local_adb_backend_targeted_fill_triggers_zero_foreground_dumpsys_calls() {
    let perm_fg = "  topResumedActivity=ActivityRecord{123 u0 com.google.android.permissioncontroller/com.android.permissioncontroller.permission.ui.GrantPermissionsActivity t42}\n";
    let targets = [
        (
            "ref",
            Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
        ),
        ("text", Target::Selector(Selector::text("Search"))),
        ("desc", Target::Selector(Selector::desc("Search box"))),
        (
            "res",
            Target::Selector(Selector::res("com.termux:id/input")),
        ),
    ];

    for (label, target) in targets {
        let tmp = tempdir().expect("tempdir");
        let log = tmp.path().join("adb.log");
        let stub = write_stub_adb(tmp.path(), &log, perm_fg, "", 0);
        let client = AdbClient::new("emu-1").with_adb_path(stub.display().to_string());
        let mut engine = InteractEngine::new(LocalAdbBackend::new(client));

        engine.state().expect("initial snapshot");
        execute_engine_type(&mut engine, &targeted_type_spec(target, "hello"))
            .unwrap_or_else(|e| panic!("targeted fill ({label}) should succeed: {}", e.message));

        let logged = fs::read_to_string(&log).expect("read adb log");
        assert!(
            !logged.contains("dumpsys"),
            "targeted fill ({label}) must issue zero foreground dumpsys calls: {logged}"
        );
        assert!(logged.contains("input tap 360 170"));
        assert!(logged.contains("input text hello"));
    }
}

#[cfg(unix)]
#[test]
fn local_adb_backend_with_dex_guards_bare_type_before_dex_dispatch_and_skips_on_fill() {
    let tmp = tempdir().expect("tempdir");
    let perm_log = tmp.path().join("perm.log");
    let perm_stub = write_stub_adb(
        tmp.path(),
        &perm_log,
        "  topResumedActivity=ActivityRecord{123 u0 com.android.permissioncontroller/.permission.ui.GrantPermissionsActivity t5}\n",
        "",
        0,
    );
    let perm_ops = Arc::new(Mutex::new(Vec::new()));
    let perm_dex = AndroidDexClient::from_transport(
        "emu-1".to_string(),
        Box::new(RecordingDexTransport {
            ops: Arc::clone(&perm_ops),
        }),
    );
    let mut perm_engine = InteractEngine::new(LocalAdbBackend::with_dex(
        AdbClient::new("emu-1").with_adb_path(perm_stub.display().to_string()),
        perm_dex,
    ));

    perm_engine.state().expect("dex snapshot");
    let err = execute_engine_type(&mut perm_engine, &bare_type_spec("hello", true, false))
        .expect_err("DEX bare type must refuse when permission prompt is in front");
    assert_permission_refusal_message(&err.message, "com.android.permissioncontroller");
    assert_eq!(
        *perm_ops.lock().unwrap(),
        vec!["snapshot".to_string()],
        "DEX type RPC must not be called on refusal"
    );

    execute_engine_type(
        &mut perm_engine,
        &targeted_type_spec(
            Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
            "hello",
        ),
    )
    .expect("targeted fill via DEX should succeed");
    assert_eq!(
        *perm_ops.lock().unwrap(),
        vec![
            "snapshot".to_string(),
            "tap".to_string(),
            "type".to_string()
        ]
    );
    let perm_logged = fs::read_to_string(&perm_log).expect("read perm log");
    assert_eq!(
        perm_logged.matches("dumpsys activity activities").count(),
        1,
        "only the earlier bare type should have queried dumpsys: {perm_logged}"
    );

    let termux_log = tmp.path().join("termux.log");
    let termux_stub = write_stub_adb(
        tmp.path(),
        &termux_log,
        "  mResumedActivity: ActivityRecord{abc u0 com.termux/.app.TermuxActivity t9}\n",
        "",
        0,
    );
    let termux_ops = Arc::new(Mutex::new(Vec::new()));
    let termux_dex = AndroidDexClient::from_transport(
        "emu-1".to_string(),
        Box::new(RecordingDexTransport {
            ops: Arc::clone(&termux_ops),
        }),
    );
    let mut termux_engine = InteractEngine::new(LocalAdbBackend::with_dex(
        AdbClient::new("emu-1").with_adb_path(termux_stub.display().to_string()),
        termux_dex,
    ));
    execute_engine_type(&mut termux_engine, &bare_type_spec("hello", false, false))
        .expect("DEX bare type on Termux should succeed");
    assert_eq!(*termux_ops.lock().unwrap(), vec!["type".to_string()]);
}

#[test]
fn direct_adb_backend_refuses_permission_prompts_and_fails_open() {
    let fg_dest = format!("shell:{ANDROID_FOREGROUND_COMMAND}");

    let perm_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let perm_cmds_srv = Arc::clone(&perm_cmds);
    let fg_dest_perm = fg_dest.clone();
    let (perm_session, perm_srv) = mock_shell_session("DIRECT-1", move |dest| {
        perm_cmds_srv.lock().unwrap().push(dest.to_string());
        if dest == fg_dest_perm {
            Some(
                b"  topResumedActivity=ActivityRecord{123 u0 com.google.android.permissioncontroller/.GrantPermissionsActivity t8}\r\n"
                    .to_vec(),
            )
        } else {
            Some(Vec::new())
        }
    });
    {
        let mut engine = InteractEngine::new(LocalAdbBackend::new_direct_for_test(
            "DIRECT-1".to_string(),
            perm_session,
        ));
        let err = execute_engine_type(&mut engine, &bare_type_spec("echo hi", true, true))
            .expect_err("Direct ADB bare type must refuse permission prompt");
        assert_permission_refusal_message(&err.message, "com.google.android.permissioncontroller");
    }
    perm_srv.join().expect("perm mock server");
    assert_eq!(*perm_cmds.lock().unwrap(), vec![fg_dest.clone()]);

    let failopen_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let failopen_cmds_srv = Arc::clone(&failopen_cmds);
    let fg_dest_failopen = fg_dest;
    let (failopen_session, failopen_srv) = mock_shell_session("DIRECT-3", move |dest| {
        failopen_cmds_srv.lock().unwrap().push(dest.to_string());
        if dest == fg_dest_failopen {
            None
        } else {
            Some(Vec::new())
        }
    });
    {
        let mut engine = InteractEngine::new(LocalAdbBackend::new_direct_for_test(
            "DIRECT-3".to_string(),
            failopen_session,
        ));
        execute_engine_type(&mut engine, &bare_type_spec("ok", false, false))
            .expect("Direct ADB bare type must fail open on foreground stream failure");
    }
    failopen_srv.join().expect("failopen mock server");
    assert!(failopen_cmds
        .lock()
        .unwrap()
        .iter()
        .any(|cmd| cmd.starts_with("shell:input text")));
}

#[test]
fn direct_adb_backend_allows_termux_and_skips_dumpsys_on_targeted_fill() {
    let fg_dest = format!("shell:{ANDROID_FOREGROUND_COMMAND}");
    let termux_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let termux_cmds_srv = Arc::clone(&termux_cmds);
    let (termux_session, termux_srv) = mock_shell_session("DIRECT-2", move |dest| {
        termux_cmds_srv.lock().unwrap().push(dest.to_string());
        if dest == fg_dest {
            Some(
                b"  mResumedActivity: ActivityRecord{abc u0 com.termux/.app.TermuxActivity t3}\r\n"
                    .to_vec(),
            )
        } else if dest == "shell:wm size" {
            Some(b"Physical size: 1080x2400\r\n".to_vec())
        } else if dest.contains("uiautomator dump") {
            Some(TEST_UI_XML.as_bytes().to_vec())
        } else {
            Some(Vec::new())
        }
    });
    {
        let mut engine = InteractEngine::new(LocalAdbBackend::new_direct_for_test(
            "DIRECT-2".to_string(),
            termux_session,
        ));
        execute_engine_type(&mut engine, &bare_type_spec("ls", false, false))
            .expect("Direct ADB bare type on Termux should succeed");

        engine.state().expect("direct snapshot");
        termux_cmds.lock().unwrap().clear();

        execute_engine_type(
            &mut engine,
            &targeted_type_spec(
                Target::Ref {
                    r#ref: "e0".to_string(),
                    seq: Some(1),
                },
                "pwd",
            ),
        )
        .expect("Direct ADB targeted fill should succeed");
    }
    termux_srv.join().expect("termux mock server");
    let fill_recorded = termux_cmds.lock().unwrap();
    assert!(
        !fill_recorded.iter().any(|cmd| cmd.contains("dumpsys")),
        "Direct ADB targeted fill must run 0 dumpsys commands: {fill_recorded:?}"
    );
    assert!(fill_recorded
        .iter()
        .any(|cmd| cmd == "shell:input tap 360 170"));
    assert!(fill_recorded
        .iter()
        .any(|cmd| cmd.starts_with("shell:input text")));
}

#[cfg(unix)]
#[test]
fn wrapper_backends_forward_check_untargeted_type_for_cli_daemon_and_live() {
    let tmp = tempdir().expect("tempdir");
    let perm_fg = "  topResumedActivity=ActivityRecord{abc u0 com.google.android.packageinstaller/.permission.ui.GrantPermissionsActivity t11}\n";

    let live_log = tmp.path().join("live.log");
    let live_stub = write_stub_adb(tmp.path(), &live_log, perm_fg, "", 0);
    let live_adb = LocalAdbBackend::new(
        AdbClient::new("emu-1").with_adb_path(live_stub.display().to_string()),
    );
    let mut live_engine = InteractEngine::new(BoxedLocalBackend::Android(live_adb));
    let live_err = execute_live_action_on_engine(
        &mut live_engine,
        &LiveAction::Type {
            text: "hi".to_string(),
            target: None,
            clear: false,
            submit: false,
        },
    )
    .expect_err("BoxedLocalBackend / phone live must refuse bare untargeted type");
    assert_permission_refusal_message(&live_err.message, "com.google.android.packageinstaller");
    assert!(!fs::read_to_string(&live_log)
        .expect("live log")
        .contains("input text"));

    let cli_log = tmp.path().join("cli.log");
    let cli_stub = write_stub_adb(tmp.path(), &cli_log, perm_fg, "", 0);
    let cli_adb =
        LocalAdbBackend::new(AdbClient::new("emu-1").with_adb_path(cli_stub.display().to_string()));
    let cli_wrapper = LocalEngineBackend::new(
        BoxedLocalBackend::Android(cli_adb),
        false,
        "emu-1".to_string(),
        None,
    );
    let mut cli_engine = InteractEngine::new(cli_wrapper);
    let cli_err = execute_engine_type(&mut cli_engine, &bare_type_spec("hi", false, false))
        .expect_err("LocalEngineBackend must refuse bare untargeted type");
    assert_permission_refusal_message(&cli_err.message, "com.google.android.packageinstaller");
    assert!(!fs::read_to_string(&cli_log)
        .expect("cli log")
        .contains("input text"));

    let daemon_log = tmp.path().join("daemon.log");
    let daemon_stub = write_stub_adb(tmp.path(), &daemon_log, perm_fg, "", 0);
    let daemon_adb = LocalAdbBackend::new(
        AdbClient::new("emu-1").with_adb_path(daemon_stub.display().to_string()),
    );
    let mut daemon_engine = InteractEngine::new(BoxedWarmBackend::new(BoxedLocalBackend::Android(
        daemon_adb,
    )));
    daemon_engine.state().expect("daemon snapshot");
    let daemon_err = execute_engine_type(&mut daemon_engine, &bare_type_spec("hi", false, false))
        .expect_err("BoxedWarmBackend / daemon must refuse bare untargeted type");
    assert_permission_refusal_message(&daemon_err.message, "com.google.android.packageinstaller");
    assert!(!fs::read_to_string(&daemon_log)
        .expect("daemon log")
        .contains("input text"));

    let before_count = fs::read_to_string(&daemon_log)
        .expect("daemon log")
        .matches("dumpsys")
        .count();
    execute_engine_type(
        &mut daemon_engine,
        &targeted_type_spec(
            Target::Ref {
                r#ref: "e0".to_string(),
                seq: Some(1),
            },
            "hello",
        ),
    )
    .expect("daemon targeted fill should succeed");
    let after_log = fs::read_to_string(&daemon_log).expect("daemon log after fill");
    assert_eq!(after_log.matches("dumpsys").count(), before_count);
    assert!(after_log.contains("input text hello"));
}
