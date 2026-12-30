//! Subprocess CLI tests for `phone claim` / `phone release` device leases and
//! agent-silent piped / CI / JSON stdout and stderr hygiene.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

use serde_json::Value;

fn phone_bin() -> &'static str {
    env!("CARGO_BIN_EXE_phone")
}

fn run_phone(args: &[&str], leases_file: &Path, home_dir: &Path, ci: bool) -> Output {
    let mut cmd = Command::new(phone_bin());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", home_dir)
        .env("PHONE_CLI_LEASES_FILE", leases_file)
        .env("PHONE_CLI_DAEMON", "0");
    if ci {
        cmd.env("CI", "1")
            .env("NO_UPDATE_NOTIFIER", "1")
            .env("PHONE_CLI_NO_UPDATE_NOTIFIER", "1");
    } else {
        cmd.env_remove("CI")
            .env_remove("NO_UPDATE_NOTIFIER")
            .env_remove("PHONE_CLI_NO_UPDATE_NOTIFIER");
    }
    cmd.output().expect("spawn phone binary")
}

fn assert_no_update_banners(text: &str, stream: &str) {
    let lower = text.to_ascii_lowercase();
    for forbidden in [
        "update available",
        "new version available",
        "a new release of",
        "run npm install -g phone-cli to update",
        "\x1b[",
    ] {
        assert!(
            !lower.contains(forbidden),
            "unexpected interactive banner {forbidden:?} leaked onto {stream}: {text:?}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn concurrent_two_session_claim_blocks_snapshot_and_transfers_on_release() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("create home");
    let leases = tmp.path().join("leases.json");
    let dev = "emulator-5554";

    let claim_a = run_phone(
        &["claim", dev, "--ttl", "60", "--holder", "agent-a", "--json"],
        &leases,
        &home,
        true,
    );
    assert!(
        claim_a.status.success(),
        "session A claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_a.stdout),
        String::from_utf8_lossy(&claim_a.stderr)
    );
    assert!(
        claim_a.stderr.is_empty(),
        "expected empty stderr on JSON claim, got: {}",
        String::from_utf8_lossy(&claim_a.stderr)
    );
    let first_claim_json: Value =
        serde_json::from_slice(&claim_a.stdout).expect("parse session A claim JSON");
    assert_eq!(first_claim_json["ok"], true);
    assert_eq!(first_claim_json["action"], "claim");
    assert_eq!(first_claim_json["fencingToken"], 1);
    let first_token = first_claim_json["token"]
        .as_str()
        .expect("token string")
        .to_string();
    assert!(first_token.starts_with("lease_"));

    let claim_b_json_out = run_phone(
        &["claim", dev, "--holder", "agent-b", "--json"],
        &leases,
        &home,
        true,
    );
    assert!(!claim_b_json_out.status.success());
    assert!(claim_b_json_out.stderr.is_empty());
    let second_claim_err_json: Value =
        serde_json::from_slice(&claim_b_json_out.stdout).expect("parse session B error JSON");
    assert_eq!(second_claim_err_json["ok"], false);
    assert_eq!(second_claim_err_json["code"], "device_leased");
    let err_msg = second_claim_err_json["error"]
        .as_str()
        .expect("error message");
    assert!(
        err_msg.contains("agent-a"),
        "expected holder agent-a in {err_msg:?}"
    );
    assert!(
        err_msg.contains("pid "),
        "expected holder PID in {err_msg:?}"
    );
    assert!(
        err_msg.contains("remaining"),
        "expected remaining TTL in {err_msg:?}"
    );

    let claim_b_text = run_phone(&["claim", dev, "--holder", "agent-b"], &leases, &home, true);
    assert!(!claim_b_text.status.success());
    assert!(claim_b_text.stdout.is_empty());
    let stderr_b = String::from_utf8_lossy(&claim_b_text.stderr);
    assert!(stderr_b.contains("device_leased"));
    assert!(stderr_b.contains("agent-a"));

    let snap_b = run_phone(&["snapshot", "-d", dev, "--json"], &leases, &home, true);
    assert!(!snap_b.status.success());
    assert!(snap_b.stderr.is_empty());
    let snap_b_json: Value =
        serde_json::from_slice(&snap_b.stdout).expect("parse blocked snapshot JSON");
    assert_eq!(snap_b_json["ok"], false);
    assert_eq!(snap_b_json["code"], "device_leased");
    assert!(snap_b_json["error"]
        .as_str()
        .unwrap_or("")
        .contains("agent-a"));

    let status_out = run_phone(&["lease", "status", dev, "--json"], &leases, &home, true);
    assert!(status_out.status.success());
    let status_json: Value =
        serde_json::from_slice(&status_out.stdout).expect("parse lease status JSON");
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["leased"], true);
    assert_eq!(status_json["lease"]["holder"], "agent-a");
    assert!(status_json["lease"].get("token").is_none());

    let rel_a = run_phone(
        &["release", dev, "--token", &first_token, "--json"],
        &leases,
        &home,
        true,
    );
    assert!(
        rel_a.status.success(),
        "session A release failed: stdout={} stderr={}",
        String::from_utf8_lossy(&rel_a.stdout),
        String::from_utf8_lossy(&rel_a.stderr)
    );
    assert!(rel_a.stderr.is_empty());
    let rel_a_json: Value = serde_json::from_slice(&rel_a.stdout).expect("parse release JSON");
    assert_eq!(rel_a_json["ok"], true);
    assert_eq!(rel_a_json["released"], true);
    assert_eq!(rel_a_json["fencingToken"], 1);

    let claim_b_ok = run_phone(
        &["claim", dev, "--ttl", "60", "--holder", "agent-b", "--json"],
        &leases,
        &home,
        true,
    );
    assert!(claim_b_ok.status.success());
    assert!(claim_b_ok.stderr.is_empty());
    let second_claim_ok_json: Value =
        serde_json::from_slice(&claim_b_ok.stdout).expect("parse session B claim JSON");
    assert_eq!(second_claim_ok_json["ok"], true);
    assert_eq!(second_claim_ok_json["fencingToken"], 2);
    let second_token = second_claim_ok_json["token"]
        .as_str()
        .expect("token b")
        .to_string();
    assert_ne!(second_token, first_token);

    let rel_b = run_phone(
        &[
            "--lease",
            &second_token,
            "--format",
            "markdown",
            "release",
            dev,
        ],
        &leases,
        &home,
        true,
    );
    assert!(rel_b.status.success());
    assert!(rel_b.stderr.is_empty());
    let rel_b_stdout = String::from_utf8_lossy(&rel_b.stdout);
    assert!(rel_b_stdout.contains("### Lease released"));

    let leases_1 = leases.clone();
    let home_1 = home.clone();
    let t1 = thread::spawn(move || {
        run_phone(
            &[
                "claim",
                "race-dev-1",
                "--ttl",
                "60",
                "--holder",
                "racer-1",
                "--json",
            ],
            &leases_1,
            &home_1,
            true,
        )
    });
    let leases_2 = leases.clone();
    let home_2 = home.clone();
    let t2 = thread::spawn(move || {
        run_phone(
            &[
                "claim",
                "race-dev-1",
                "--ttl",
                "60",
                "--holder",
                "racer-2",
                "--json",
            ],
            &leases_2,
            &home_2,
            true,
        )
    });

    let o1 = t1.join().expect("join racer 1");
    let o2 = t2.join().expect("join racer 2");
    let j1: Value = serde_json::from_slice(&o1.stdout).expect("racer 1 json");
    let j2: Value = serde_json::from_slice(&o2.stdout).expect("racer 2 json");
    let winners = usize::from(j1["ok"] == true) + usize::from(j2["ok"] == true);
    let leased_errs =
        usize::from(j1["code"] == "device_leased") + usize::from(j2["code"] == "device_leased");
    assert_eq!(winners, 1, "expected exactly 1 winner: j1={j1} j2={j2}");
    assert_eq!(
        leased_errs, 1,
        "expected exactly 1 device_leased loser: j1={j1} j2={j2}"
    );
}

#[test]
fn force_release_requires_explicit_device_for_both_release_and_lease_release() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("create home");
    let leases = tmp.path().join("leases.json");
    let dev = "emulator-force-guard";

    let claim = run_phone(
        &["claim", dev, "--ttl", "60", "--holder", "agent-a", "--json"],
        &leases,
        &home,
        true,
    );
    assert!(
        claim.status.success(),
        "claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim.stdout),
        String::from_utf8_lossy(&claim.stderr)
    );

    for args in [
        &["release", "--force", "--json"][..],
        &["lease", "release", "--force", "--json"][..],
    ] {
        let out = run_phone(args, &leases, &home, true);
        assert!(
            !out.status.success(),
            "expected {args:?} without explicit device to fail, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.stderr.is_empty());
        let err_json: Value = serde_json::from_slice(&out.stdout).expect("parse error json");
        assert_eq!(err_json["ok"], false);
        assert_eq!(err_json["code"], "bad_request");
        assert!(
            err_json["error"]
                .as_str()
                .unwrap_or("")
                .contains("--device"),
            "expected explicit device error for {args:?}, got {err_json}"
        );
    }

    let status = run_phone(&["lease", "status", dev, "--json"], &leases, &home, true);
    assert!(status.status.success());
    let status_json: Value = serde_json::from_slice(&status.stdout).expect("parse status json");
    assert_eq!(status_json["leased"], true);

    let explicit_force = run_phone(&["release", dev, "--force", "--json"], &leases, &home, true);
    assert!(
        explicit_force.status.success(),
        "explicit --force release failed: stdout={} stderr={}",
        String::from_utf8_lossy(&explicit_force.stdout),
        String::from_utf8_lossy(&explicit_force.stderr)
    );
    let explicit_json: Value =
        serde_json::from_slice(&explicit_force.stdout).expect("parse force release json");
    assert_eq!(explicit_json["ok"], true);
    assert_eq!(explicit_json["released"], true);
    assert_eq!(explicit_json["forced"], true);
}

#[test]
fn piped_ci_and_json_cli_runs_emit_zero_update_banners_or_stray_notices() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("create home");
    let leases = tmp.path().join("leases.json");

    for ci in [false, true] {
        let ver = run_phone(&["--version"], &leases, &home, ci);
        assert!(ver.status.success());
        let ver_out = String::from_utf8_lossy(&ver.stdout);
        let ver_err = String::from_utf8_lossy(&ver.stderr);
        assert!(
            ver_err.is_empty(),
            "phone --version leaked stderr (ci={ci}): {ver_err:?}"
        );
        assert_eq!(ver_out.lines().count(), 1);
        assert!(ver_out.starts_with("phone-cli "));
        assert_no_update_banners(&ver_out, "stdout");

        let help = run_phone(&["--help"], &leases, &home, ci);
        assert!(help.status.success());
        let help_out = String::from_utf8_lossy(&help.stdout);
        let help_err = String::from_utf8_lossy(&help.stderr);
        assert!(
            help_err.is_empty(),
            "phone --help leaked stderr (ci={ci}): {help_err:?}"
        );
        assert!(help_out.contains("claim [device]"));
        assert!(help_out.contains("release [device]"));
        assert_no_update_banners(&help_out, "stdout");

        let dev = if ci { "ci-dev" } else { "pipe-dev" };
        let claim = run_phone(
            &[
                "claim",
                dev,
                "--ttl",
                "30",
                "--holder",
                "pipe-test",
                "--json",
            ],
            &leases,
            &home,
            ci,
        );
        assert!(claim.status.success());
        let claim_out = String::from_utf8_lossy(&claim.stdout);
        let claim_err = String::from_utf8_lossy(&claim.stderr);
        assert!(
            claim_err.is_empty(),
            "phone claim --json leaked stderr (ci={ci}): {claim_err:?}"
        );
        assert_no_update_banners(&claim_out, "stdout");
        let claim_json: Value = serde_json::from_str(&claim_out).expect("strict JSON claim");
        let token = claim_json["token"].as_str().expect("token");

        let release = run_phone(
            &["release", dev, "--token", token, "--json"],
            &leases,
            &home,
            ci,
        );
        assert!(release.status.success());
        let rel_out = String::from_utf8_lossy(&release.stdout);
        let rel_err = String::from_utf8_lossy(&release.stderr);
        assert!(
            rel_err.is_empty(),
            "phone release --json leaked stderr (ci={ci}): {rel_err:?}"
        );
        assert_no_update_banners(&rel_out, "stdout");
        let rel_json: Value = serde_json::from_str(&rel_out).expect("strict JSON release");
        assert_eq!(rel_json["released"], true);

        let devices = run_phone(&["devices", "--json"], &leases, &home, ci);
        let dev_out = String::from_utf8_lossy(&devices.stdout);
        let dev_err = String::from_utf8_lossy(&devices.stderr);
        assert!(
            dev_err.is_empty(),
            "phone devices --json leaked stderr (ci={ci}): {dev_err:?}"
        );
        assert_no_update_banners(&dev_out, "stdout");
        let dev_json: Value =
            serde_json::from_str(&dev_out).expect("strict JSON from phone devices --json");
        assert!(dev_json.is_object());
    }
}
