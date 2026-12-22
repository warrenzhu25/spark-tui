use std::process::Command;

fn spark_diff_bin() -> &'static str {
    env!("CARGO_BIN_EXE_spark-diff")
}

#[test]
fn gate_exit_codes_json_validity_and_fail_closed_policy() {
    let tmp = std::env::temp_dir().join("spark_cli_gate_tests");
    let _ = std::fs::create_dir_all(&tmp);

    let base_log = tmp.join("base.json");
    let cand_log = tmp.join("cand.json");
    std::fs::write(
        &base_log,
        concat!(
            r#"{"Event":"SparkListenerApplicationStart","App Name":"job","App ID":"app-1","Timestamp":1000,"User":"u"}"#, "\n",
            r#"{"Event":"SparkListenerApplicationEnd","Timestamp":11000}"#, "\n",
        ),
    )
    .unwrap();
    std::fs::write(
        &cand_log,
        concat!(
            r#"{"Event":"SparkListenerApplicationStart","App Name":"job","App ID":"app-2","Timestamp":1000,"User":"u"}"#, "\n",
            r#"{"Event":"SparkListenerApplicationEnd","Timestamp":21000}"#, "\n",
        ),
    )
    .unwrap();

    // 1. Self-diff gate passes with exit code 0 and valid JSON
    let ok_out = Command::new(spark_diff_bin())
        .args([
            "gate",
            "--baseline",
            base_log.to_str().unwrap(),
            "--candidate",
            base_log.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(ok_out.status.code(), Some(0));
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(ok_json["gate"]["pass"], serde_json::json!(true));

    // 2. 100% wall-time regression breaches default 15% budget -> exit code 3 and valid JSON
    let fail_out = Command::new(spark_diff_bin())
        .args([
            "gate",
            "--baseline",
            base_log.to_str().unwrap(),
            "--candidate",
            cand_log.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_out.status.code(), Some(3));
    let fail_json: serde_json::Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    assert_eq!(fail_json["gate"]["pass"], serde_json::json!(false));

    // 3. Typo in policy TOML fails closed (non-zero, not silent fallback)
    let bad_policy = tmp.join("bad_policy.toml");
    std::fs::write(
        &bad_policy,
        "[thresholds]\nmax_wall_time_regresion_pct = 5.0\n",
    )
    .unwrap();
    let bad_out = Command::new(spark_diff_bin())
        .args([
            "gate",
            "--baseline",
            base_log.to_str().unwrap(),
            "--candidate",
            base_log.to_str().unwrap(),
            "--policy",
            bad_policy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(1));

    // 4. Clap CLI usage error returns exit code 2 (distinct from gate breach 3)
    let usage_out = Command::new(spark_diff_bin())
        .args(["gate", "--unknown-flag"])
        .output()
        .unwrap();
    assert_eq!(usage_out.status.code(), Some(2));

    // 5. Positional `gate <base> <cand>` + `--format html -o` produces valid self-contained HTML
    let html_path = tmp.join("report.html");
    let html_out = Command::new(spark_diff_bin())
        .args([
            "diff",
            base_log.to_str().unwrap(),
            cand_log.to_str().unwrap(),
            "--format",
            "html",
            "-o",
            html_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(html_out.status.code(), Some(0));
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains("\"schema_version\":1"));
    assert!(!html.contains("__DIFF_REPORT_JSON__"));

    // 6. `--format md` produces real GFM tables (distinct from `--format compact`)
    let md_out = Command::new(spark_diff_bin())
        .args([
            "diff",
            base_log.to_str().unwrap(),
            cand_log.to_str().unwrap(),
            "--format",
            "md",
        ])
        .output()
        .unwrap();
    assert_eq!(md_out.status.code(), Some(0));
    let md_str = String::from_utf8(md_out.stdout).unwrap();
    assert!(md_str.contains("| Metric | Baseline | Candidate | Delta |"));

    let _ = std::fs::remove_dir_all(&tmp);
}
