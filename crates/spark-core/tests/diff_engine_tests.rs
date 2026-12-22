use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::path::PathBuf;

use proptest::prelude::*;
use spark_core::align::{align_stages, MatchBasis};
use spark_core::critical_path::compute_critical_path;
use spark_core::diff::{analyze_snapshot, diff_snapshots, Dimension, FindingCategory, Verdict};
use spark_core::ingest::{load_snapshot, parse_event_log_reader, save_snapshot};
use spark_core::lz4block::{encode_lz4_block, encode_lz4_raw_block, Lz4BlockReader};
use spark_core::metric::MetricId;
use spark_core::model::{
    AppMeta, AppSnapshot, Capabilities, DistSketch, ExecutionEngine, ExecutorTimelineSummary,
    HostStageStats, SqlExecutionRecord, StageRecord,
};
use spark_core::shs::{parse_shs_uri, redact_uri, snapshot_from_shs_json, validate_app_id};

fn make_stage(
    id: u64,
    name: &str,
    rdds: &[&str],
    wall_ms: u64,
    task_durs: &[f64],
    disk_spill: f64,
    input_bytes: f64,
) -> StageRecord {
    let mut metrics = BTreeMap::new();
    let mut dur_sketch = DistSketch::new();
    for &d in task_durs {
        dur_sketch.add(d);
    }
    if !dur_sketch.is_empty() {
        metrics.insert(MetricId::TaskDurationMs, dur_sketch);
    }
    if disk_spill > 0.0 {
        let mut s = DistSketch::new();
        s.add(disk_spill);
        metrics.insert(MetricId::DiskSpillBytes, s);
    }
    if input_bytes > 0.0 {
        let mut s = DistSketch::new();
        s.add(input_bytes);
        metrics.insert(MetricId::InputBytes, s);
    }
    StageRecord {
        stage_id: id,
        attempt_id: 0,
        name: name.to_string(),
        details: String::new(),
        parent_ids: Vec::new(),
        rdd_names: rdds.iter().map(|s| s.to_string()).collect(),
        num_tasks: task_durs.len() as u64,
        completed_tasks: task_durs.len() as u64,
        failed_tasks: 0,
        submission_time_ms: Some(1000),
        completion_time_ms: Some(1000 + wall_ms as i64),
        wall_time_ms: wall_ms,
        failed: false,
        failure_reason: None,
        sql_execution_id: Some(1),
        metrics,
        host_stats: BTreeMap::new(),
    }
}

fn make_snapshot(app_id: &str, wall_ms: u64, stages: Vec<StageRecord>) -> AppSnapshot {
    AppSnapshot {
        schema_version: AppSnapshot::CURRENT_SCHEMA_VERSION,
        meta: AppMeta {
            app_id: app_id.to_string(),
            app_name: "tpcds-q64".to_string(),
            spark_version: "4.0.0".to_string(),
            engine: ExecutionEngine::VanillaSpark,
            engine_version: None,
            user: "warren".to_string(),
            start_time_ms: 1000,
            end_time_ms: Some(1000 + wall_ms as i64),
            wall_time_ms: wall_ms,
            source_uri: "test".to_string(),
            skipped_lines: 0,
        },
        capabilities: Capabilities {
            has_config: true,
            has_jobs_and_stages: true,
            has_task_distributions: true,
            has_sql_plans: true,
            has_executor_timeline: true,
        },
        config: BTreeMap::new(),
        jobs: Vec::new(),
        stages,
        sql_executions: Vec::new(),
        executors: ExecutorTimelineSummary::default(),
    }
}

#[test]
fn dist_sketch_bounded_memory_and_accuracy() {
    let mut sketch = DistSketch::new();
    for i in 1..=20_000 {
        sketch.add(i as f64);
    }
    assert_eq!(sketch.count, 20_000);
    assert_eq!(sketch.min, 1.0);
    assert_eq!(sketch.max, 20_000.0);
    assert!((sketch.p50() - 10_000.0).abs() < 200.0);
    assert!((sketch.p99() - 19_800.0).abs() < 300.0);
}

#[test]
fn bhj_to_smj_regression_with_renumbered_stages_and_causal_links() {
    let mut base = make_snapshot(
        "app-base",
        60_000,
        vec![make_stage(
            14,
            "collect at Query.scala:42",
            &["MapPartitionsRDD", "ShuffledRowRDD"],
            40_000,
            &[1000.0, 1050.0, 1100.0, 1200.0],
            0.0,
            1_000_000_000.0,
        )],
    );
    base.config.insert(
        "spark.sql.autoBroadcastJoinThreshold".to_string(),
        "10485760".to_string(),
    );
    base.config
        .insert("spark.app.id".to_string(), "app-base".to_string());
    base.sql_executions.push(SqlExecutionRecord {
        execution_id: 1,
        description: "q64".to_string(),
        physical_plan_description:
            "== Physical Plan ==\n+- BroadcastHashJoin\n   +- BroadcastExchange".to_string(),
        start_time_ms: 1000,
        end_time_ms: Some(50_000),
        duration_ms: 49_000,
        operators: vec!["BroadcastHashJoin".into(), "BroadcastExchange".into()],
        join_strategies: vec!["BroadcastHashJoin".into()],
        exchange_count: 1,
        aqe_enabled: true,
        ..SqlExecutionRecord::default()
    });

    // Candidate has shifted stage_id (14 -> 18) and shifted line number (:42 -> :49)
    let mut cand_stage = make_stage(
        18,
        "collect at Query.scala:49",
        &["MapPartitionsRDD", "ShuffledRowRDD"],
        100_000,
        &[1100.0, 1150.0, 1200.0, 12_000.0], // 10x skew
        256.0 * 1024.0 * 1024.0,             // 256 MiB disk spill
        1_010_000_000.0,
    );
    cand_stage.sql_execution_id = Some(3);
    let mut cand = make_snapshot("app-cand", 120_000, vec![cand_stage]);
    cand.config.insert(
        "spark.sql.autoBroadcastJoinThreshold".to_string(),
        "-1".to_string(),
    );
    cand.config
        .insert("spark.app.id".to_string(), "app-cand".to_string());
    cand.sql_executions.push(SqlExecutionRecord {
        execution_id: 3,
        description: "q64".to_string(),
        physical_plan_description:
            "== Physical Plan ==\n+- SortMergeJoin\n   +- Exchange\n   +- Exchange".to_string(),
        start_time_ms: 1000,
        end_time_ms: Some(115_000),
        duration_ms: 114_000,
        operators: vec!["SortMergeJoin".into(), "Exchange".into(), "Exchange".into()],
        join_strategies: vec!["SortMergeJoin".into()],
        exchange_count: 2,
        aqe_enabled: true,
        ..SqlExecutionRecord::default()
    });

    let report = diff_snapshots(&base, &cand);
    assert_eq!(report.summary.verdict, Verdict::Regression);
    assert_eq!(report.summary.matched_stages, 1);
    assert_eq!(report.summary.noise_config_changes_hidden, 1);
    assert_eq!(report.summary.perf_config_changes, 1);
    assert_eq!(report.stage_diffs[0].baseline_stage_id, 14);
    assert_eq!(report.stage_diffs[0].candidate_stage_id, 18);
    assert_eq!(
        report.stage_diffs[0].match_basis,
        MatchBasis::StructuralExact
    );

    // Stage finding must be causally linked to SQL Plan and Config findings.
    let stage_finding = report
        .findings
        .iter()
        .find(|f| f.dimension == Dimension::Stage)
        .expect("expected stage finding");
    assert_eq!(stage_finding.category, FindingCategory::Skew);
    assert!(
        !stage_finding.linked_to.is_empty(),
        "expected causal links to plan/config"
    );
    assert!(report
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::PlanRegression));
    assert!(report
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::ConfigChange));
}

#[test]
fn volume_growth_does_not_trigger_false_regression() {
    let base = make_snapshot(
        "app-base",
        100_000,
        vec![make_stage(
            0,
            "scan",
            &["FileScanRDD"],
            100_000,
            &[1000.0, 1000.0],
            0.0,
            1_000_000_000.0,
        )],
    );
    // Input grew +50%, wall time grew +48% -> per-byte cost improved slightly
    let cand = make_snapshot(
        "app-cand",
        148_000,
        vec![make_stage(
            0,
            "scan",
            &["FileScanRDD"],
            100_000, // per-stage wall unchanged (more parallelism/tasks)
            &[1000.0, 1000.0],
            0.0,
            1_500_000_000.0,
        )],
    );
    let report = diff_snapshots(&base, &cand);
    assert_eq!(report.summary.verdict, Verdict::VolumeGrowth);
}

#[test]
fn zstd_eventlog_and_snapshot_roundtrip() {
    let ndjson = concat!(
        r#"{"Event":"SparkListenerLogStart","Spark Version":"4.0.0"}"#,
        "\n",
        r#"{"Event":"SparkListenerApplicationStart","App Name":"demo","App ID":"app-1","Timestamp":1000,"User":"warren"}"#,
        "\n",
        r#"{"Event":"SparkListenerEnvironmentUpdate","Spark Properties":{"spark.sql.shuffle.partitions":"200"}}"#,
        "\n",
        r#"{"Event":"SparkListenerStageSubmitted","Stage Info":{"Stage ID":0,"Stage Attempt ID":0,"Stage Name":"count at Demo.scala:10","Number of Tasks":2,"Parent IDs":[],"RDD Info":[{"Name":"FileScanRDD"}],"Submission Time":1000}}"#,
        "\n",
        r#"{"Event":"SparkListenerTaskEnd","Stage ID":0,"Stage Attempt ID":0,"Task Info":{"Task ID":0,"Launch Time":1000,"Finish Time":2000,"Failed":false},"Task End Reason":{"Reason":"Success"},"Task Metrics":{"Executor Run Time":950,"JVM GC Time":50,"Disk Bytes Spilled":0,"Input Metrics":{"Bytes Read":1048576,"Records Read":1000}}}"#,
        "\n",
        r#"{"Event":"SparkListenerStageCompleted","Stage Info":{"Stage ID":0,"Stage Attempt ID":0,"Stage Name":"count at Demo.scala:10","Submission Time":1000,"Completion Time":2000}}"#,
        "\n",
        r#"{"Event":"SparkListenerApplicationEnd","Timestamp":2500}"#,
        "\n",
    );

    // Parse from reader
    let from_reader = parse_event_log_reader(BufReader::new(ndjson.as_bytes()), "mem").unwrap();
    assert_eq!(from_reader.meta.app_id, "app-1");
    assert_eq!(from_reader.meta.wall_time_ms, 1500);
    assert_eq!(from_reader.stages.len(), 1);

    // Compress as .zst and load via load_snapshot
    let tmp_dir = std::env::temp_dir().join("spark_core_test_zst");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let zst_path = tmp_dir.join("eventlog.zst");
    {
        let f = std::fs::File::create(&zst_path).unwrap();
        let mut enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
        enc.write_all(ndjson.as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    let from_zst = load_snapshot(&zst_path).unwrap();
    assert_eq!(from_zst.meta.app_id, from_reader.meta.app_id);
    assert_eq!(from_zst.stages.len(), 1);

    // Save & load `.snap.zst`
    let snap_path = tmp_dir.join("base.snap.zst");
    save_snapshot(&from_zst, &snap_path).unwrap();
    let loaded = load_snapshot(&snap_path).unwrap();
    assert_eq!(loaded, from_zst);

    // Non-.snap.zst path must be rejected by save_snapshot
    assert!(save_snapshot(&from_zst, &tmp_dir.join("bad.zst")).is_err());

    // Real Spark LZ4Block codec (.lz4) must decode cleanly
    let lz4_path = tmp_dir.join("eventlog.lz4");
    std::fs::write(&lz4_path, encode_lz4_block(ndjson.as_bytes())).unwrap();
    let from_lz4 = load_snapshot(&lz4_path).unwrap();
    assert_eq!(from_lz4.meta.app_id, "app-1");
    assert_eq!(from_lz4.stages.len(), 1);

    // Unsupported .snappy codec must fail fast with a clear error
    let snappy_path = tmp_dir.join("eventlog.snappy");
    std::fs::write(&snappy_path, b"snappy-bytes").unwrap();
    assert!(load_snapshot(&snappy_path).is_err());

    // Compacted rolling v2 directory (`events_2_app.zstd.compact`) must decompress and skip old files
    let roll_dir = tmp_dir.join("eventlog_v2_app-1");
    let _ = std::fs::create_dir_all(&roll_dir);
    std::fs::write(
        roll_dir.join("events_1_app-1"),
        "not-valid-should-be-skipped\n",
    )
    .unwrap();
    {
        let f = std::fs::File::create(roll_dir.join("events_2_app-1.zstd.compact")).unwrap();
        let mut enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
        enc.write_all(ndjson.as_bytes()).unwrap();
        enc.finish().unwrap();
    }
    let from_compact = load_snapshot(&roll_dir).unwrap();
    assert_eq!(from_compact.meta.app_id, "app-1");
    assert_eq!(from_compact.meta.skipped_lines, 0);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn causal_linking_is_scoped_to_matching_sql_execution() {
    let mut base = make_snapshot(
        "app-base",
        60_000,
        vec![make_stage(
            0,
            "stage_a",
            &["RDD"],
            20_000,
            &[100.0, 100.0],
            0.0,
            1e6,
        )],
    );
    base.sql_executions.push(SqlExecutionRecord {
        execution_id: 1,
        description: "q1".into(),
        join_strategies: vec!["BroadcastHashJoin".into()],
        exchange_count: 1,
        ..SqlExecutionRecord::default()
    });
    base.sql_executions.push(SqlExecutionRecord {
        execution_id: 2,
        description: "q2".into(),
        join_strategies: vec!["BroadcastHashJoin".into()],
        exchange_count: 1,
        ..SqlExecutionRecord::default()
    });

    let mut cand_stage = make_stage(
        0,
        "stage_a",
        &["RDD"],
        50_000,
        &[100.0, 1_000.0],
        200.0 * 1024.0 * 1024.0,
        1e6,
    );
    cand_stage.sql_execution_id = Some(1);
    let mut cand = make_snapshot("app-cand", 90_000, vec![cand_stage]);
    cand.sql_executions.push(SqlExecutionRecord {
        execution_id: 1,
        description: "q1".into(),
        join_strategies: vec!["BroadcastNestedLoopJoin".into()], // BHJ -> BNLJ downgrade!
        exchange_count: 1,
        ..SqlExecutionRecord::default()
    });
    cand.sql_executions.push(SqlExecutionRecord {
        execution_id: 2,
        description: "q2".into(),
        join_strategies: vec!["SortMergeJoin".into()],
        exchange_count: 2,
        ..SqlExecutionRecord::default()
    });

    let report = diff_snapshots(&base, &cand);
    let stage_f = report
        .findings
        .iter()
        .find(|f| f.dimension == Dimension::Stage)
        .unwrap();
    let q1_plan_f = report
        .findings
        .iter()
        .find(|f| f.dimension == Dimension::SqlPlan && f.summary.contains("q1"))
        .unwrap();
    let q2_plan_f = report
        .findings
        .iter()
        .find(|f| f.dimension == Dimension::SqlPlan && f.summary.contains("q2"))
        .unwrap();
    assert!(stage_f.linked_to.contains(&q1_plan_f.id));
    assert!(!stage_f.linked_to.contains(&q2_plan_f.id));
}

#[test]
fn critical_path_identifies_longest_stage_chain() {
    // Stage 0 (10s) -> Stage 2 (30s) is 40s critical path; parallel Stage 1 (5s) -> Stage 2 is shorter.
    let s0 = make_stage(0, "scan_big", &["FileScanRDD"], 10_000, &[100.0], 0.0, 1e6);
    let s1 = make_stage(1, "scan_small", &["FileScanRDD"], 5_000, &[50.0], 0.0, 1e5);
    let mut s2 = make_stage(
        2,
        "join_agg",
        &["ShuffledRowRDD"],
        30_000,
        &[300.0],
        0.0,
        0.0,
    );
    s2.parent_ids = vec![0, 1];

    let cp = compute_critical_path(&[s0, s1, s2]);
    assert_eq!(cp.total_wall_ms, 40_000);
    assert!(cp.stage_ids.contains(&0));
    assert!(cp.stage_ids.contains(&2));
    assert!(!cp.stage_ids.contains(&1));
}

#[test]
fn shs_uri_parsing_and_path_traversal_guard() {
    let (base, app) = parse_shs_uri("shs://localhost:18080/app-20261222-001").unwrap();
    assert_eq!(base, "http://localhost:18080");
    assert_eq!(app, "app-20261222-001");

    let (base_tls, app_tls) = parse_shs_uri("shs+https://shs.corp:443/application_1_0001").unwrap();
    assert_eq!(base_tls, "https://shs.corp:443");
    assert_eq!(app_tls, "application_1_0001");

    assert!(validate_app_id("../../etc/passwd").is_err());
    assert!(validate_app_id("app-1?foo=bar").is_err());
    assert!(validate_app_id(".").is_err());
    assert!(validate_app_id(".hidden").is_err());
    assert!(validate_app_id("").is_err());
    assert_eq!(
        redact_uri("shs://alice:secret@shs.corp:18080/app-1"),
        "shs://shs.corp:18080/app-1"
    );
}

#[test]
fn lz4block_edge_cases_and_concatenated_streams() {
    use std::io::Read;

    // Concatenated LZ4 + raw blocks separated by an empty EOF block (Spark stopOnEmptyBlock=false)
    let mut stream = encode_lz4_block(b"line1\n");
    stream.extend_from_slice(&encode_lz4_raw_block(b"line2\n"));
    let mut decoded = String::new();
    Lz4BlockReader::new(stream.as_slice())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, "line1\nline2\n");

    // Bad magic
    let mut buf = Vec::new();
    assert!(Lz4BlockReader::new(&b"BADMAGIC0123456789012"[..])
        .read_to_end(&mut buf)
        .is_err());

    // Truncated header
    assert!(Lz4BlockReader::new(&b"LZ4Block\x20"[..])
        .read_to_end(&mut buf)
        .is_err());

    // Oversize block (> 64 MiB safety cap)
    let mut oversize = Vec::new();
    oversize.extend_from_slice(b"LZ4Block");
    oversize.push(0x20);
    oversize.extend_from_slice(&(100_000_000u32).to_le_bytes());
    oversize.extend_from_slice(&(100_000_000u32).to_le_bytes());
    oversize.extend_from_slice(&0u32.to_le_bytes());
    assert!(Lz4BlockReader::new(oversize.as_slice())
        .read_to_end(&mut buf)
        .is_err());
}

#[test]
fn critical_path_handles_cycles_missing_parents_attempts_and_deep_chains() {
    // Cycle + missing parent + multiple attempts
    let mut a = make_stage(0, "s0", &[], 1000, &[], 0.0, 0.0);
    a.parent_ids = vec![1, 999]; // cycle to 1 + missing parent 999
    let mut b_old = make_stage(1, "s1", &[], 5000, &[], 0.0, 0.0);
    b_old.attempt_id = 0;
    let mut b_new = make_stage(1, "s1", &[], 2000, &[], 0.0, 0.0);
    b_new.attempt_id = 1;
    b_new.parent_ids = vec![0];
    let cp = compute_critical_path(&[a, b_old, b_new]);
    assert!(cp.total_wall_ms >= 2000 && cp.total_wall_ms <= 3000);

    // 2,000-stage deep linear chain must not overflow the stack
    let mut chain = Vec::with_capacity(2000);
    for i in 0..2000u64 {
        let mut s = make_stage(i, "step", &[], 10, &[], 0.0, 0.0);
        if i > 0 {
            s.parent_ids = vec![i - 1];
        }
        chain.push(s);
    }
    let deep_cp = compute_critical_path(&chain);
    assert_eq!(deep_cp.total_wall_ms, 20_000);
    assert_eq!(deep_cp.stage_ids.len(), 2000);

    // Verify diff_snapshots populates on_critical_path and critical_path_share_pct
    let base_s0 = make_stage(0, "scan", &["FileScanRDD"], 10_000, &[100.0], 0.0, 1e6);
    let mut base_s1 = make_stage(1, "agg", &["ShuffledRowRDD"], 10_000, &[100.0], 0.0, 0.0);
    base_s1.parent_ids = vec![0];
    let cand_s0 = make_stage(0, "scan", &["FileScanRDD"], 12_000, &[120.0], 0.0, 1e6);
    let mut cand_s1 = make_stage(1, "agg", &["ShuffledRowRDD"], 18_000, &[180.0], 0.0, 0.0);
    cand_s1.parent_ids = vec![0];
    let report = diff_snapshots(
        &make_snapshot("b", 20_000, vec![base_s0, base_s1]),
        &make_snapshot("c", 30_000, vec![cand_s0, cand_s1]),
    );
    let agg_delta = report
        .stage_diffs
        .iter()
        .find(|s| s.candidate_stage_id == 1)
        .unwrap();
    assert!(agg_delta.on_critical_path);
    assert!((agg_delta.critical_path_share_pct.unwrap() - 80.0).abs() < 1e-6);
}

#[test]
fn shs_json_normalization_skips_pending_maps_sql_and_sets_capabilities() {
    let app_json = serde_json::json!({
        "id": "app-shs-1",
        "name": "nightly-etl",
        "attempts": [
            {"attemptId": "1", "startTimeEpoch": 1000, "endTimeEpoch": 5000, "duration": 4000, "appSparkVersion": "3.5.0", "sparkUser": "warren"},
            {"attemptId": "2", "startTimeEpoch": 6000, "endTimeEpoch": 16000, "duration": 10000, "appSparkVersion": "3.5.5", "sparkUser": "warren"}
        ]
    });
    let env_json = serde_json::json!({
        "sparkProperties": [["spark.sql.shuffle.partitions", "200"]]
    });
    let jobs_json = serde_json::json!([
        {"jobId": 10, "stageIds": [0, 1], "status": "SUCCEEDED", "submissionTime": "2026-12-22T10:00:00.000GMT", "completionTime": "2026-12-22T10:00:10.000GMT"}
    ]);
    let stages_json = serde_json::json!([
        {"stageId": 0, "attemptId": 0, "status": "COMPLETE", "name": "scan", "numTasks": 4, "numCompleteTasks": 4, "numFailedTasks": 0, "executorRunTime": 8000, "submissionTime": "2026-12-22T10:00:00.000GMT", "completionTime": "2026-12-22T10:00:08.000GMT"},
        {"stageId": 1, "attemptId": 0, "status": "SKIPPED", "name": "skipped_stage", "numTasks": 4}
    ]);
    let sql_items = vec![serde_json::json!({
        "id": 7,
        "description": "etl_query",
        "duration": 9000,
        "successJobIds": [10],
        "planDescription": "== Physical Plan ==\n+- BroadcastHashJoin"
    })];

    let snap = snapshot_from_shs_json(
        "shs://host:18080/app-shs-1",
        "app-shs-1",
        &app_json,
        Some(&env_json),
        &jobs_json,
        &stages_json,
        None,
        Some(&sql_items),
    );
    assert_eq!(snap.meta.spark_version, "3.5.5"); // picked latest attempt #2
    assert_eq!(snap.meta.wall_time_ms, 10_000);
    assert!(!snap.capabilities.has_task_distributions);
    assert_eq!(snap.stages.len(), 1); // SKIPPED stage filtered out
    assert_eq!(snap.stages[0].sql_execution_id, Some(7)); // mapped via successJobIds -> job 10 -> stage 0
    assert_eq!(
        snap.sql_executions[0].join_strategies,
        vec!["BroadcastHashJoin"]
    );
}

#[test]
fn straggler_host_cost_regression_new_stage_and_dag_disambiguation() {
    // 1. Straggler host detection (healthy hosts 500ms vs sick host worker-bad 4000ms + fetch wait)
    let mut base_s = make_stage(
        0,
        "shuffle_join",
        &["ShuffledRowRDD"],
        10_000,
        &[500.0, 500.0, 500.0],
        0.0,
        1e8,
    );
    let mut cand_s = make_stage(
        0,
        "shuffle_join",
        &["ShuffledRowRDD"],
        10_000,
        &[500.0, 500.0, 4000.0],
        0.0,
        1e8,
    );
    for (id, host) in [("1", "w1"), ("2", "w2"), ("3", "w3")] {
        let hs = HostStageStats {
            executor_id: id.into(),
            host: host.into(),
            tasks: 10,
            failed_tasks: 0,
            duration_sum_ms: 5_000.0,
            duration_max_ms: 600.0,
            fetch_wait_sum_ms: 100.0,
            disk_spill_bytes: 0.0,
        };
        base_s.host_stats.insert(format!("{id}@{host}"), hs.clone());
        cand_s.host_stats.insert(format!("{id}@{host}"), hs);
    }
    // Inject sick node 4@worker-bad in candidate
    cand_s.host_stats.insert(
        "4@worker-bad".into(),
        HostStageStats {
            executor_id: "4".into(),
            host: "worker-bad".into(),
            tasks: 4,
            failed_tasks: 0,
            duration_sum_ms: 16_000.0, // 4000ms mean vs 500ms median (8x)
            duration_max_ms: 5_000.0,
            fetch_wait_sum_ms: 5_000.0, // >50% of fetch wait on <35% of tasks
            disk_spill_bytes: 0.0,
        },
    );

    // 2. Flat wall-time (60s -> 60s) but 2x compute cost (ExecutorRunTimeMs 120s -> 240s)
    let mut base_exec = DistSketch::new();
    base_exec.add(120_000.0);
    base_s
        .metrics
        .insert(MetricId::ExecutorRunTimeMs, base_exec);
    let mut cand_exec = DistSketch::new();
    cand_exec.add(240_000.0);
    cand_s
        .metrics
        .insert(MetricId::ExecutorRunTimeMs, cand_exec);

    // 3. New unmatched expensive candidate stage (15s)
    let new_stage = make_stage(
        99,
        "extra_sort_stage",
        &["MapPartitionsRDD"],
        15_000,
        &[1500.0, 1600.0],
        0.0,
        0.0,
    );

    let base_snap = make_snapshot("base", 60_000, vec![base_s]);
    let cand_snap = make_snapshot("cand", 60_000, vec![cand_s, new_stage]);
    let report = diff_snapshots(&base_snap, &cand_snap);

    assert_eq!(report.summary.verdict, Verdict::Regression);
    assert!(report.findings.iter().any(
        |f| f.category == FindingCategory::StragglerNode && f.summary.contains("4@worker-bad")
    ));
    assert!(report
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::CostRegression));
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.category == FindingCategory::NewStage
                && f.summary.contains("extra_sort_stage"))
    );

    // Single-run analyze must also surface the straggler node
    let single = analyze_snapshot(&cand_snap);
    assert!(single
        .iter()
        .any(|f| f.category == FindingCategory::StragglerNode));

    // 4. DAG topological depth disambiguates identical-named stages even when reversed
    let a0 = make_stage(0, "run at Job.scala:10", &["RDD"], 1000, &[100.0], 0.0, 0.0);
    let mut a1 = make_stage(1, "run at Job.scala:10", &["RDD"], 2000, &[200.0], 0.0, 0.0);
    a1.parent_ids = vec![0];
    let mut b_deep = make_stage(
        10,
        "run at Job.scala:10",
        &["RDD"],
        2000,
        &[200.0],
        0.0,
        0.0,
    );
    b_deep.parent_ids = vec![11];
    let b_root = make_stage(
        11,
        "run at Job.scala:10",
        &["RDD"],
        1000,
        &[100.0],
        0.0,
        0.0,
    );
    let align = align_stages(&[a0, a1], &[b_deep, b_root]);
    assert_eq!(align.matched.len(), 2);
    // a0 (root, idx 0) must match b_root (idx 1); a1 (depth 1, idx 1) must match b_deep (idx 0)
    assert!(align
        .matched
        .iter()
        .any(|m| m.baseline_idx == 0 && m.candidate_idx == 1));
    assert!(align
        .matched
        .iter()
        .any(|m| m.baseline_idx == 1 && m.candidate_idx == 0));
}

#[test]
fn inprogress_truncated_and_corrupted_logs_do_not_panic() {
    let partial_ndjson = concat!(
        r#"{"Event":"SparkListenerApplicationStart","App Name":"crashed-job","App ID":"app-oom-1","Timestamp":1000,"User":"warren"}"#,
        "\n",
        r#"{"Event":"SparkListenerStageSubmitted","Stage Info":{"Stage ID":0,"Stage Attempt ID":0,"Stage Name":"agg","Number of Tasks":4,"Parent IDs":[],"RDD Info":[{"Name":"ShuffledRowRDD"}],"Submission Time":1000}}"#,
        "\n",
        r#"{"Event":"SparkListenerTaskEnd","Stage ID":0,"Stage Attempt ID":0,"Task Info":{"Task ID":0,"Executor ID":"1","Host":"w1","Launch Time":1000,"Finish Time":3500,"Failed":false},"Task End Reason":{"Reason":"Success"},"Task Metrics":{"Executor Run Time":2400,"JVM GC Time":100,"Disk Bytes Spilled":0}}"#,
        "\n",
        r#"{"Event":"SparkListenerTaskEnd","Stage ID":0,"TRUNCATED_MID_LINE"#, // truncated tail, no ApplicationEnd
    );

    let tmp_dir = std::env::temp_dir().join("spark_core_test_inprogress");
    let _ = std::fs::create_dir_all(&tmp_dir);

    // 1. Plain `.inprogress` with truncated JSON tail and no ApplicationEnd
    let plain_inprog = tmp_dir.join("app-oom-1.inprogress");
    std::fs::write(&plain_inprog, partial_ndjson).unwrap();
    let snap = load_snapshot(&plain_inprog).unwrap();
    assert_eq!(snap.meta.app_id, "app-oom-1");
    assert_eq!(snap.meta.skipped_lines, 1);
    assert_eq!(snap.stages.len(), 1);
    assert_eq!(snap.meta.wall_time_ms, 2500); // derived from max observed task finish ts

    // 2. Truncated `.zst.inprogress` stream: one complete flushed zstd frame followed by a truncated second frame
    let zst_inprog = tmp_dir.join("app-oom-1.zst.inprogress");
    {
        let mut combined = Vec::new();
        {
            let mut enc = zstd::stream::write::Encoder::new(&mut combined, 3).unwrap();
            enc.write_all(partial_ndjson.as_bytes()).unwrap();
            enc.finish().unwrap();
        }
        // Append a second truncated zstd frame simulating an unflushed/crashed live tail
        let mut frame2 = Vec::new();
        {
            let mut enc = zstd::stream::write::Encoder::new(&mut frame2, 3).unwrap();
            enc.write_all(b"{\"Event\":\"SparkListenerTaskEnd\",\"Stage ID\":0}\n")
                .unwrap();
            enc.finish().unwrap();
        }
        frame2.truncate(frame2.len().saturating_sub(6));
        combined.extend_from_slice(&frame2);
        std::fs::write(&zst_inprog, &combined).unwrap();
    }
    let snap_zst = load_snapshot(&zst_inprog).unwrap();
    assert_eq!(snap_zst.meta.app_id, "app-oom-1");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn gluten_canonicalization_prevents_false_plan_regression_and_captures_fallback_event() {
    let vanilla_log = concat!(
        r#"{"Event":"SparkListenerApplicationStart","App Name":"q78","App ID":"app-vanilla","Timestamp":1000,"User":"u"}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionStart","executionId":1,"description":"q78","time":1000,"physicalPlanDescription":"== Physical Plan ==\n+- BroadcastHashJoin\n   :- Exchange\n   +- BroadcastExchange\n"}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionEnd","executionId":1,"time":11000}"#,
        "\n",
        r#"{"Event":"SparkListenerApplicationEnd","Timestamp":11000}"#,
        "\n",
    );
    let gluten_log = concat!(
        r#"{"Event":"SparkListenerApplicationStart","App Name":"q78","App ID":"app-gluten","Timestamp":1000,"User":"u"}"#,
        "\n",
        r#"{"Event":"org.apache.gluten.events.GlutenBuildInfoEvent","info":{"Backend":"velox","Version":"1.3.0"}}"#,
        "\n",
        r#"{"Event":"SparkListenerEnvironmentUpdate","Spark Properties":{"spark.plugins":"org.apache.gluten.GlutenPlugin","spark.gluten.enabled":"true"}}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionStart","executionId":1,"description":"q78","time":1000,"physicalPlanDescription":"== Physical Plan ==\n+- VeloxColumnarToRow\n   +- BroadcastHashJoinExecTransformer\n      :- ColumnarExchange\n      +- ColumnarBroadcastExchange\n"}"#,
        "\n",
        r#"{"Event":"io.glutenproject.events.GlutenPlanFallbackEvent","executionId":1,"numGlutenNodes":5,"numFallbackNodes":1,"fallbackNodeToReason":{"HashAggregate":"stale-pre-aqe"}}"#,
        "\n",
        r#"{"Event":"org.apache.gluten.events.GlutenPlanFallbackEvent","executionId":1,"numGlutenNodes":8,"numFallbackNodes":2,"fallbackNodeToReason":{"CustomUdf":"Unsupported ScalaUDF in Velox"}}"#,
        "\n",
        r#"{"Event":"SparkListenerExecutorRemoved","Executor ID":"3","Removed Reason":"Container killed by YARN for exceeding memory limits (ExitCode 137)"}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionEnd","executionId":1,"time":15000}"#,
        "\n",
        r#"{"Event":"SparkListenerApplicationEnd","Timestamp":15000}"#,
        "\n",
    );

    let base = parse_event_log_reader(BufReader::new(vanilla_log.as_bytes()), "vanilla").unwrap();
    let cand = parse_event_log_reader(BufReader::new(gluten_log.as_bytes()), "gluten").unwrap();

    assert_eq!(base.meta.engine, ExecutionEngine::VanillaSpark);
    assert_eq!(cand.meta.engine, ExecutionEngine::GlutenVelox);
    assert_eq!(cand.meta.engine_version.as_deref(), Some("1.3.0"));
    assert_eq!(
        cand.sql_executions[0].join_strategies,
        vec!["BroadcastHashJoin"]
    );
    assert_eq!(cand.sql_executions[0].exchange_count, 2);
    assert_eq!(cand.sql_executions[0].fallback_nodes, 2);
    assert_eq!(cand.sql_executions[0].native_transitions, 1);
    assert!(cand.sql_executions[0]
        .fallback_reasons
        .iter()
        .any(|r| r.contains("Unsupported ScalaUDF in Velox")));

    let report = diff_snapshots(&base, &cand);
    assert!(report.summary.cross_engine);
    // Canonicalization prevents a false PlanRegression when comparing Vanilla BHJ vs Gluten BHJExecTransformer!
    assert!(!report
        .findings
        .iter()
        .any(|f| f.category == FindingCategory::PlanRegression));
    // Real fallback and ExitCode 137 native OOM are surfaced!
    let fb = report
        .findings
        .iter()
        .find(|f| f.category == FindingCategory::NativeFallback)
        .expect("expected NativeFallback finding");
    assert!(fb
        .details
        .iter()
        .any(|d| d.contains("Unsupported ScalaUDF in Velox")));
    let oom = report
        .findings
        .iter()
        .find(|f| f.category == FindingCategory::ExecutorLoss)
        .expect("expected native OOM ExecutorLoss finding");
    assert!(oom.summary.contains("Native off-heap OOM"));
}

#[test]
fn comet_native_detection_and_transition_semantics() {
    let comet_log = concat!(
        r#"{"Event":"SparkListenerApplicationStart","App Name":"q1","App ID":"app-comet","Timestamp":1000,"User":"u"}"#,
        "\n",
        r#"{"Event":"SparkListenerEnvironmentUpdate","Spark Properties":{"spark.plugins":"org.apache.spark.CometPlugin","spark.comet.enabled":"true"}}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionStart","executionId":1,"description":"q1","time":1000,"physicalPlanDescription":"== Physical Plan ==\n+- CometColumnarToRow\n   +- CometBroadcastHashJoin\n      :- CometExchange\n      +- CometSparkToColumnar\n"}"#,
        "\n",
        r#"{"Event":"SparkListenerSQLExecutionEnd","executionId":1,"time":5000}"#,
        "\n",
        r#"{"Event":"SparkListenerApplicationEnd","Timestamp":5000}"#,
        "\n",
    );
    let snap = parse_event_log_reader(BufReader::new(comet_log.as_bytes()), "comet").unwrap();
    assert_eq!(snap.meta.engine, ExecutionEngine::Comet);
    assert_eq!(
        snap.sql_executions[0].join_strategies,
        vec!["BroadcastHashJoin"]
    );
    assert_eq!(snap.sql_executions[0].exchange_count, 1);
    // Only CometColumnarToRow counts as a fallback transition; opt-in CometSparkToColumnar does not.
    assert_eq!(snap.sql_executions[0].native_transitions, 1);
}

#[test]
fn existing_test_logs_parse_and_analyze() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let skew_log = manifest_dir.join("../../test-logs/data-skew-scenario.json");
    if skew_log.exists() {
        let snap = load_snapshot(&skew_log).unwrap();
        assert!(!snap.stages.is_empty());
        let findings = analyze_snapshot(&snap);
        assert!(
            findings.iter().any(|f| f.category == FindingCategory::Skew),
            "expected skew finding on data-skew-scenario.json, got: {findings:?}"
        );
    }
}

proptest! {
    #[test]
    fn diff_self_is_always_unchanged(
        wall_ms in 1_000u64..1_000_000u64,
        stage_offset in 0u64..1000u64,
        t1 in 100.0f64..10_000.0f64,
        t2 in 100.0f64..10_000.0f64,
    ) {
        let snap = make_snapshot(
            "app-self",
            wall_ms,
            vec![
                make_stage(stage_offset, "agg at Job.scala:10", &["ShuffledRowRDD"], wall_ms / 2, &[t1, t2], 0.0, 1e6),
                make_stage(stage_offset + 1, "join at Job.scala:20", &["MapPartitionsRDD"], wall_ms / 2, &[t2, t1], 0.0, 2e6),
            ],
        );
        let report = diff_snapshots(&snap, &snap);
        prop_assert_eq!(report.summary.verdict, Verdict::Unchanged);
        prop_assert!(report.findings.is_empty());
        prop_assert!(report.config_diffs.is_empty());
        prop_assert_eq!(report.summary.matched_stages, 2);
    }

    #[test]
    fn stage_alignment_is_invariant_to_id_renumbering(
        offset_a in 0u64..500u64,
        offset_b in 500u64..1000u64,
    ) {
        let a = vec![
            make_stage(offset_a, "scan at ETL.scala:11", &["FileScanRDD"], 1000, &[100.0], 0.0, 1e6),
            make_stage(offset_a + 1, "join at ETL.scala:22", &["ShuffledRowRDD"], 2000, &[200.0], 0.0, 2e6),
            make_stage(offset_a + 2, "write at ETL.scala:33", &["MapPartitionsRDD"], 1500, &[150.0], 0.0, 1e6),
        ];
        // Reverse order AND completely different stage IDs
        let b = vec![
            make_stage(offset_b + 9, "write at ETL.scala:99", &["MapPartitionsRDD"], 1500, &[150.0], 0.0, 1e6),
            make_stage(offset_b + 3, "scan at ETL.scala:44", &["FileScanRDD"], 1000, &[100.0], 0.0, 1e6),
            make_stage(offset_b + 7, "join at ETL.scala:55", &["ShuffledRowRDD"], 2000, &[200.0], 0.0, 2e6),
        ];
        let align = align_stages(&a, &b);
        prop_assert_eq!(align.matched.len(), 3);
        prop_assert!(align.only_baseline.is_empty());
        prop_assert!(align.only_candidate.is_empty());
        for m in align.matched {
            prop_assert_eq!(m.basis, MatchBasis::StructuralExact);
            prop_assert_eq!(m.confidence, 1.0);
        }
    }

    #[test]
    fn wall_time_delta_is_antisymmetric(
        wall_a in 1_000u64..500_000u64,
        wall_b in 1_000u64..500_000u64,
    ) {
        let a = make_snapshot("a", wall_a, vec![]);
        let b = make_snapshot("b", wall_b, vec![]);
        let ab = diff_snapshots(&a, &b);
        let ba = diff_snapshots(&b, &a);
        prop_assert!((ab.summary.wall_time.abs_delta + ba.summary.wall_time.abs_delta).abs() < 1e-6);
    }
}
