use std::process::Command;

#[test]
fn probe_output_stays_human_readable() {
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
        "`zerocap --probe` without --json must remain human-readable text"
    );
}

#[test]
fn probe_json_output_is_machine_readable() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap"))
        .args(["--probe", "--json"])
        .output()
        .expect("run zerocap --probe --json");
    assert!(
        out.status.success(),
        "zerocap --probe --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: serde_json::Value =
        serde_json::from_str(&stdout).expect("zerocap --probe --json must emit valid JSON");
    assert_eq!(v["schema_version"], 1);
    assert!(v["devices"].is_array());
    for d in v["devices"].as_array().unwrap() {
        assert!(d["name"].is_string());
        assert!(d["vaapi"]["status"].is_string());
        assert!(d["vaapi"]["h264_encode"].is_boolean());
        assert!(d["vaapi"]["h264_encode_profiles"].is_array());
    }
    assert!(v["plan"]["strategy_slug"].is_string());
    assert!(v["plan"]["encoder"].is_string());
    assert!(v["plan"]["encode"]["kind"].is_string());
    assert!(v["plan"]["fallback"].is_array());
    assert!(v["plan"]["notes"].is_array());
}

#[test]
fn probe_binary_json_flag_matches_probe_schema() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap-probe"))
        .arg("--json")
        .output()
        .expect("run zerocap-probe --json");
    assert!(
        out.status.success(),
        "zerocap-probe --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: serde_json::Value =
        serde_json::from_str(&stdout).expect("zerocap-probe --json must emit valid JSON");
    assert_eq!(v["schema_version"], 1);
    assert!(v["devices"].is_array());
    assert!(v["plan"]["strategy_slug"].is_string());
    assert!(v["plan"]["encoder"].is_string());
}

#[test]
fn probe_binary_format_json_still_emits_the_plan() {
    let out = Command::new(env!("CARGO_BIN_EXE_zerocap-probe"))
        .args(["--format", "json"])
        .output()
        .expect("run zerocap-probe --format json");
    assert!(
        out.status.success(),
        "zerocap-probe --format json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: serde_json::Value = serde_json::from_str(&stdout)
        .expect("zerocap-probe --format json must emit valid JSON");
    assert!(v["strategy_slug"].is_string());
    assert!(v["encoder"].is_string());
    assert!(v["fallback"].is_array());
}
