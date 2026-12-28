use std::process::Command;

#[test]
fn diagnose_text_output_is_human_readable() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap"))
        .arg("diagnose")
        .output()
        .expect("run zerocap diagnose");
    assert!(
        out.status.success(),
        "zerocap diagnose failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(!stdout.trim().is_empty());
    assert!(
        serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
        "plain `zerocap diagnose` should stay human-readable text, not JSON"
    );
    assert!(
        stdout.contains("no render nodes found under /sys/class/drm") || stdout.contains("Plan:"),
        "unexpected human-readable diagnose output: {stdout}"
    );
}

#[test]
fn diagnose_json_output_is_machine_readable() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap"))
        .args(["diagnose", "--json"])
        .output()
        .expect("run zerocap diagnose --json");
    assert!(
        out.status.success(),
        "zerocap diagnose --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: serde_json::Value =
        serde_json::from_str(&stdout).expect("zerocap diagnose --json must emit valid JSON");
    assert_eq!(v["schema_version"], 1);
    assert!(v["devices"].is_array());
    assert!(v["plan"]["strategy_slug"].is_string());
    assert!(v["plan"]["rejected"].is_array());
    assert!(v["zerocopy_binary"]["candidates"].is_array());
    assert!(v["zerocopy_binary"]["can_run_zerocopy"].is_boolean());
}

#[test]
fn probe_flag_remains_human_readable() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap"))
        .arg("--probe")
        .output()
        .expect("run zerocap --probe");
    assert!(
        out.status.success(),
        "zerocap --probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
        "`zerocap --probe` must remain human-readable text"
    );
}
