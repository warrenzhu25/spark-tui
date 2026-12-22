use std::collections::HashMap;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use clap::Parser;
use spark_core::diff::diff_snapshots;
use spark_core::ingest::load_source;
use spark_core::metric::MetricId;
use spark_core::model::AppSnapshot;

mod app;
mod events;
mod models;
mod ui;

use app::App;
use models::*;

#[derive(Parser)]
#[command(
    name = "spark-tui",
    version,
    about = "Terminal UI for Apache Spark event log analysis and multi-dimensional diffing"
)]
struct Args {
    /// Baseline run (event log, rolling v2 dir, .snap.zst, or shs://host:port/app_id)
    baseline_pos: Option<String>,

    /// Optional candidate run to diff against baseline
    candidate_pos: Option<String>,

    /// Legacy flag alias for baseline
    #[arg(short = 'l', long = "log-file", hide = true)]
    log_file: Option<String>,

    /// Legacy flag alias for candidate
    #[arg(short = 'c', long = "compare", hide = true)]
    compare: Option<String>,

    /// Non-interactive smoke test mode (hidden from public help)
    #[arg(short, long, hide = true)]
    test: bool,
}

fn ts_to_dt(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now)
}

/// Convert canonical `AppSnapshot` into the TUI's display view-model in a single bounded-memory pass.
fn snapshot_to_event_log(snap: &AppSnapshot) -> SparkEventLog {
    let application_info = ApplicationInfo {
        app_id: snap.meta.app_id.clone(),
        app_name: snap.meta.app_name.clone(),
        app_attempt_id: None,
        start_time: ts_to_dt(snap.meta.start_time_ms),
        end_time: snap.meta.end_time_ms.map(ts_to_dt),
        user: snap.meta.user.clone(),
        spark_version: snap.meta.spark_version.clone(),
    };

    let jobs: HashMap<u64, Job> = snap
        .jobs
        .iter()
        .map(|j| {
            (
                j.job_id,
                Job {
                    job_id: j.job_id,
                    name: format!("Job {}", j.job_id),
                    description: None,
                    submission_time: ts_to_dt(j.submission_time_ms),
                    completion_time: j.completion_time_ms.map(ts_to_dt),
                    stage_ids: j.stage_ids.clone(),
                    status: if j.completion_time_ms.is_none() {
                        JobStatus::Running
                    } else if j.succeeded {
                        JobStatus::Succeeded
                    } else {
                        JobStatus::Failed
                    },
                    num_tasks: 0,
                    num_active_tasks: 0,
                    num_completed_tasks: 0,
                    num_skipped_tasks: 0,
                    num_failed_tasks: 0,
                },
            )
        })
        .collect();

    let stages: HashMap<u64, Stage> = snap
        .stages
        .iter()
        .map(|s| {
            let tm = TaskMetrics {
                execution_time: s.metric_sum(MetricId::ExecutorRunTimeMs) as u64,
                cpu_time: s.metric_sum(MetricId::ExecutorCpuTimeMs) as u64,
                gc_time: s.metric_sum(MetricId::JvmGcTimeMs) as u64,
                result_size: 0,
                jvm_gc_time: s.metric_sum(MetricId::JvmGcTimeMs) as u64,
                result_serialization_time: 0,
                memory_bytes_spilled: s.metric_sum(MetricId::MemorySpillBytes) as u64,
                disk_bytes_spilled: s.metric_sum(MetricId::DiskSpillBytes) as u64,
                peak_execution_memory: s.metric_sum(MetricId::PeakExecutionMemoryBytes) as u64,
                input_metrics: Some(InputMetrics {
                    bytes_read: s.metric_sum(MetricId::InputBytes) as u64,
                    records_read: s.metric_sum(MetricId::InputRecords) as u64,
                }),
                output_metrics: Some(OutputMetrics {
                    bytes_written: s.metric_sum(MetricId::OutputBytes) as u64,
                    records_written: 0,
                }),
                shuffle_read_metrics: Some(ShuffleReadMetrics {
                    remote_blocks_fetched: 0,
                    local_blocks_fetched: 0,
                    fetch_wait_time: s.metric_sum(MetricId::ShuffleFetchWaitMs) as u64,
                    remote_bytes_read: s.metric_sum(MetricId::ShuffleReadBytes) as u64,
                    local_bytes_read: 0,
                    records_read: 0,
                }),
                shuffle_write_metrics: Some(ShuffleWriteMetrics {
                    bytes_written: s.metric_sum(MetricId::ShuffleWriteBytes) as u64,
                    write_time: 0,
                    records_written: 0,
                }),
            };
            (
                s.stage_id,
                Stage {
                    stage_id: s.stage_id,
                    stage_attempt_id: s.attempt_id,
                    name: s.name.clone(),
                    num_tasks: s.num_tasks,
                    parent_ids: s.parent_ids.clone(),
                    rdd_info: s
                        .rdd_names
                        .iter()
                        .enumerate()
                        .map(|(idx, name)| RddInfo {
                            rdd_id: idx as u64,
                            name: name.clone(),
                            num_partitions: 0,
                            storage_level: String::new(),
                            num_cached_partitions: 0,
                            memory_size: 0,
                            disk_size: 0,
                        })
                        .collect(),
                    submission_time: s.submission_time_ms.map(ts_to_dt),
                    completion_time: s.completion_time_ms.map(ts_to_dt),
                    status: if s.failed {
                        StageStatus::Failed
                    } else if s.completion_time_ms.is_some() {
                        StageStatus::Complete
                    } else {
                        StageStatus::Active
                    },
                    task_metrics: Some(tm),
                },
            )
        })
        .collect();

    let sql_executions: HashMap<u64, SqlExecution> = snap
        .sql_executions
        .iter()
        .map(|q| {
            (
                q.execution_id,
                SqlExecution {
                    execution_id: q.execution_id,
                    description: q.description.clone(),
                    details: q.description.clone(),
                    physical_plan_description: q.physical_plan_description.clone(),
                    submission_time: ts_to_dt(q.start_time_ms),
                    completion_time: q.end_time_ms.map(ts_to_dt),
                    status: if q.end_time_ms.is_some() {
                        SqlExecutionStatus::Completed
                    } else {
                        SqlExecutionStatus::Running
                    },
                    jobs: Vec::new(),
                    stages: Vec::new(),
                    metrics: Vec::new(),
                },
            )
        })
        .collect();

    let spark_properties: HashMap<String, String> = snap
        .config
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    SparkEventLog {
        application_info,
        jobs,
        stages,
        tasks: HashMap::new(),
        executors: HashMap::new(),
        environment: Environment {
            spark_properties,
            hadoop_properties: HashMap::new(),
            system_properties: HashMap::new(),
            classpath_entries: HashMap::new(),
        },
        sql_executions,
        streaming_queries: HashMap::new(),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let Some(baseline_uri) = args.baseline_pos.or(args.log_file) else {
        bail!("Usage: spark-tui <baseline> [candidate]");
    };
    let candidate_uri = args.candidate_pos.or(args.compare);

    // Single-pass bounded-memory load via `spark-core` (supports .snap.zst, .zstd, .gz, .lz4, rolling v2, shs://)
    let base_snap = load_source(&baseline_uri)?;
    let event_log = snapshot_to_event_log(&base_snap);
    let diff_report = if let Some(ref candidate) = candidate_uri {
        let cand_snap = load_source(candidate)?;
        Some(diff_snapshots(&base_snap, &cand_snap))
    } else {
        None
    };

    if args.test {
        println!("Loaded source: {baseline_uri}");
        println!(
            "Application: {} ({}) [{}]",
            base_snap.meta.app_name,
            base_snap.meta.app_id,
            base_snap.meta.engine.as_str()
        );
        println!(
            "Jobs: {} | Stages: {} | SQL: {} | Configs: {}",
            base_snap.jobs.len(),
            base_snap.stages.len(),
            base_snap.sql_executions.len(),
            base_snap.config.len()
        );
        if let Some(ref report) = diff_report {
            println!(
                "Diff Verdict: {:?} ({} findings, {} matched stages)",
                report.summary.verdict,
                report.findings.len(),
                report.summary.matched_stages
            );
        }
        return Ok(());
    }

    let mut app = App::new(event_log, diff_report);
    app.run()?;
    Ok(())
}
