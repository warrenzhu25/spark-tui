//! Streaming, bounded-memory Event Log ingestion (plain, zstd, lz4, gzip, rolling v2)
//! and `.snap.zst` snapshot serialization.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::lz4block::Lz4BlockReader;
use crate::metric::MetricId;
use crate::model::{
    AppMeta, AppSnapshot, Capabilities, DistSketch, ExecutionEngine, ExecutorTimelineSummary,
    HostStageStats, JobRecord, SqlExecutionRecord, StageRecord,
};
use crate::shs::load_from_shs;

/// Load an `AppSnapshot` from either a Spark History Server URI (`shs://host:18080/app_id`)
/// or a local path (event log file, compressed `.zstd`/`.gz`/`.lz4`, rolling v2 dir, or `.snap.zst`).
pub fn load_source(uri: &str) -> Result<AppSnapshot> {
    if uri.starts_with("shs://") || uri.starts_with("shs+https://") {
        return load_from_shs(uri);
    }
    load_snapshot(Path::new(uri))
}

/// Load an `AppSnapshot` from a local event log file, compressed event log (`.zstd`/`.zst`/`.gz`/`.lz4`),
/// rolling event log v2 directory, or saved `.snap.zst` snapshot.
pub fn load_snapshot(path: &Path) -> Result<AppSnapshot> {
    if is_snapshot_file(path) {
        return load_saved_snapshot(path);
    }
    if path.is_dir() {
        return parse_rolling_event_log_dir(path);
    }
    parse_event_log_file(path)
}

/// Atomically persist an `AppSnapshot` as a zstd-compressed JSON snapshot (`.snap.zst`).
pub fn save_snapshot(snapshot: &AppSnapshot, path: &Path) -> Result<()> {
    if !is_snapshot_file(path) {
        anyhow::bail!(
            "Snapshot path '{}' must end with '.snap.zst'",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp_path = PathBuf::from(format!("{}.tmp", path.display()));
    {
        let file = File::create(&tmp_path)
            .with_context(|| format!("Failed to create temp snapshot {}", tmp_path.display()))?;
        let mut encoder = zstd::stream::write::Encoder::new(file, 3)?;
        serde_json::to_writer(&mut encoder, snapshot)?;
        let mut inner = encoder.finish()?;
        inner.flush()?;
        inner.sync_all()?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("Failed to finalize snapshot {}", path.display()))?;
    Ok(())
}

fn load_saved_snapshot(path: &Path) -> Result<AppSnapshot> {
    let file =
        File::open(path).with_context(|| format!("Failed to open snapshot {}", path.display()))?;
    let decoder = zstd::stream::read::Decoder::new(file)?;
    let snapshot: AppSnapshot = serde_json::from_reader(BufReader::new(decoder))
        .with_context(|| format!("Failed to deserialize snapshot {}", path.display()))?;
    Ok(snapshot)
}

fn is_snapshot_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.ends_with(".snap.zst"))
        .unwrap_or(false)
}

fn parse_rolling_event_log_dir(dir: &Path) -> Result<AppSnapshot> {
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dir)
        .with_context(|| format!("Failed to read rolling event log dir {}", dir.display()))?
    {
        let entry = entry?;
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.starts_with("appstatus_") {
            continue;
        }
        files.push(p);
    }
    // Sort numerically by rolling index `events_<N>_...` when present, falling back to lexicographic.
    files.sort_by_key(|p| {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let idx = name
            .strip_prefix("events_")
            .and_then(|rest| rest.split('_').next())
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        (idx, name)
    });

    // If Spark compacted earlier rolling files into `*.compact`, start from the newest compacted file.
    if let Some(last_compact_pos) = files.iter().rposition(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".compact") || n.ends_with(".compact.inprogress"))
    }) {
        files.drain(0..last_compact_pos);
    }

    let mut acc = EventLogAccumulator::new(dir.display().to_string());
    for file_path in files {
        let tolerate_truncation = is_inprogress_path(&file_path);
        let reader = open_maybe_compressed(&file_path)?;
        acc.consume_reader(reader, tolerate_truncation)?;
    }
    Ok(acc.finish())
}

pub fn parse_event_log_file(path: &Path) -> Result<AppSnapshot> {
    let tolerate_truncation = is_inprogress_path(path);
    let reader = open_maybe_compressed(path)?;
    let mut acc = EventLogAccumulator::new(path.display().to_string());
    acc.consume_reader(reader, tolerate_truncation)?;
    Ok(acc.finish())
}

/// Parse an event log directly from any `BufRead` (useful for tests and streaming sources).
pub fn parse_event_log_reader<R: BufRead>(
    reader: R,
    source_uri: impl Into<String>,
) -> Result<AppSnapshot> {
    let mut acc = EventLogAccumulator::new(source_uri.into());
    acc.consume_reader(reader, false)?;
    Ok(acc.finish())
}

fn is_inprogress_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".inprogress"))
}

pub fn open_maybe_compressed(path: &Path) -> Result<Box<dyn BufRead>> {
    let file =
        File::open(path).with_context(|| format!("Failed to open event log {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = name.strip_suffix(".inprogress").unwrap_or(&name);
    let base = base.strip_suffix(".compact").unwrap_or(base);

    let reader: Box<dyn Read> = if base.ends_with(".zstd") || base.ends_with(".zst") {
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else if base.ends_with(".gz") || base.ends_with(".gzip") {
        Box::new(flate2::read::MultiGzDecoder::new(file))
    } else if base.ends_with(".lz4") {
        Box::new(Lz4BlockReader::new(file))
    } else if base.ends_with(".snappy") || base.ends_with(".lzf") {
        anyhow::bail!(
            "Unsupported Spark event log compression codec for '{}': \
             only uncompressed, .zstd/.zst, .gz/.gzip, and .lz4 (LZ4Block) are supported",
            path.display()
        );
    } else {
        Box::new(file)
    };
    Ok(Box::new(BufReader::with_capacity(64 * 1024, reader)))
}

struct EventLogAccumulator {
    meta: AppMeta,
    capabilities: Capabilities,
    config: BTreeMap<String, String>,
    jobs: BTreeMap<u64, JobRecord>,
    /// Keyed by `(stage_id, attempt_id)`.
    stages: BTreeMap<(u64, u64), StageRecord>,
    /// Maps `stage_id -> sql_execution_id` propagated from `JobStart`.
    stage_to_sql: HashMap<u64, u64>,
    /// Active task launch times keyed by `task_id`, removed on `TaskEnd` to keep memory bounded.
    active_task_launch_ms: HashMap<u64, i64>,
    sql_executions: BTreeMap<u64, SqlExecutionRecord>,
    /// Latest `GlutenPlanFallbackEvent` per `execution_id` (AQE may emit multiple per execution).
    gluten_fallbacks: BTreeMap<u64, (usize, usize, Vec<String>)>,
    executors: ExecutorTimelineSummary,
    active_executors: u64,
    min_ts_ms: Option<i64>,
    max_ts_ms: Option<i64>,
}

impl EventLogAccumulator {
    fn new(source_uri: String) -> Self {
        Self {
            meta: AppMeta {
                source_uri,
                ..AppMeta::default()
            },
            capabilities: Capabilities::default(),
            config: BTreeMap::new(),
            jobs: BTreeMap::new(),
            stages: BTreeMap::new(),
            stage_to_sql: HashMap::new(),
            active_task_launch_ms: HashMap::new(),
            sql_executions: BTreeMap::new(),
            gluten_fallbacks: BTreeMap::new(),
            executors: ExecutorTimelineSummary::default(),
            active_executors: 0,
            min_ts_ms: None,
            max_ts_ms: None,
        }
    }

    fn record_ts(&mut self, ts: i64) {
        if ts <= 0 {
            return;
        }
        self.min_ts_ms = Some(self.min_ts_ms.map_or(ts, |m| m.min(ts)));
        self.max_ts_ms = Some(self.max_ts_ms.map_or(ts, |m| m.max(ts)));
    }

    fn consume_reader<R: BufRead>(
        &mut self,
        mut reader: R,
        tolerate_truncation: bool,
    ) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = match reader.read_line(&mut line) {
                Ok(n) => n,
                Err(e) if tolerate_truncation => {
                    // Live `.inprogress` compressed streams (e.g. zstd/lz4/gzip) frequently end
                    // mid-frame before Spark flushes EOF; retain all complete events parsed so far.
                    self.meta.skipped_lines += 1;
                    let _ = e;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let event: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => {
                    self.meta.skipped_lines += 1;
                    continue;
                }
            };
            self.handle_event(&event);
        }
        Ok(())
    }

    fn handle_event(&mut self, event: &Value) {
        let Some(event_type) = event.get("Event").and_then(|v| v.as_str()) else {
            return;
        };

        match event_type {
            "SparkListenerLogStart" => {
                if let Some(ver) = event.get("Spark Version").and_then(|v| v.as_str()) {
                    self.meta.spark_version = ver.to_string();
                }
            }
            "SparkListenerApplicationStart" => {
                if let Some(id) = event.get("App ID").and_then(|v| v.as_str()) {
                    self.meta.app_id = id.to_string();
                }
                if let Some(name) = event.get("App Name").and_then(|v| v.as_str()) {
                    self.meta.app_name = name.to_string();
                }
                if let Some(user) = event.get("User").and_then(|v| v.as_str()) {
                    self.meta.user = user.to_string();
                }
                if let Some(ts) = get_i64(event, "Timestamp") {
                    self.meta.start_time_ms = ts;
                    self.record_ts(ts);
                }
            }
            "SparkListenerApplicationEnd" => {
                if let Some(ts) = get_i64(event, "Timestamp") {
                    self.meta.end_time_ms = Some(ts);
                    self.record_ts(ts);
                }
            }
            "SparkListenerEnvironmentUpdate" => {
                self.capabilities.has_config = true;
                for section in ["Spark Properties", "Hadoop Properties"] {
                    if let Some(obj) = event.get(section).and_then(|v| v.as_object()) {
                        for (k, v) in obj {
                            if let Some(s) = v.as_str() {
                                self.config.insert(k.clone(), s.to_string());
                            } else {
                                self.config.insert(k.clone(), v.to_string());
                            }
                        }
                    }
                }
            }
            "SparkListenerJobStart" => {
                self.capabilities.has_jobs_and_stages = true;
                let Some(job_id) = get_u64(event, "Job ID") else {
                    return;
                };
                let submission_time_ms = get_i64(event, "Submission Time").unwrap_or(0);
                self.record_ts(submission_time_ms);
                let stage_ids: Vec<u64> = event
                    .get("Stage IDs")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect())
                    .unwrap_or_default();
                let sql_execution_id = event
                    .get("Properties")
                    .and_then(|p| p.get("spark.sql.execution.id"))
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok());
                if let Some(sql_id) = sql_execution_id {
                    for &sid in &stage_ids {
                        self.stage_to_sql.insert(sid, sql_id);
                    }
                }
                self.jobs.insert(
                    job_id,
                    JobRecord {
                        job_id,
                        stage_ids,
                        submission_time_ms,
                        completion_time_ms: None,
                        duration_ms: 0,
                        succeeded: true,
                        sql_execution_id,
                    },
                );
            }
            "SparkListenerJobEnd" => {
                if let Some(job_id) = get_u64(event, "Job ID") {
                    let completion_time_ms = get_i64(event, "Completion Time");
                    if let Some(ts) = completion_time_ms {
                        self.record_ts(ts);
                    }
                    let succeeded = event
                        .get("Job Result")
                        .and_then(|r| r.get("Result"))
                        .and_then(|v| v.as_str())
                        .map(|s| s == "JobSucceeded")
                        .unwrap_or(false);
                    if let Some(job) = self.jobs.get_mut(&job_id) {
                        job.completion_time_ms = completion_time_ms;
                        if let Some(end) = completion_time_ms {
                            job.duration_ms =
                                end.saturating_sub(job.submission_time_ms).max(0) as u64;
                        }
                        job.succeeded = succeeded;
                    }
                }
            }
            "SparkListenerStageSubmitted" => {
                self.capabilities.has_jobs_and_stages = true;
                let Some(info) = event.get("Stage Info") else {
                    return;
                };
                let Some(stage_id) = get_u64(info, "Stage ID") else {
                    return;
                };
                let attempt_id = get_u64(info, "Stage Attempt ID").unwrap_or(0);
                let submission_time_ms = get_i64(info, "Submission Time");
                if let Some(ts) = submission_time_ms {
                    self.record_ts(ts);
                }
                let parent_ids = info
                    .get("Parent IDs")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_u64()).collect())
                    .unwrap_or_default();
                let rdd_names = info
                    .get("RDD Info")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|r| {
                                r.get("Name").and_then(|n| n.as_str()).map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let entry = self
                    .stages
                    .entry((stage_id, attempt_id))
                    .or_insert_with(|| StageRecord {
                        stage_id,
                        attempt_id,
                        ..StageRecord::default()
                    });
                entry.name = info
                    .get("Stage Name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                entry.details = info
                    .get("Details")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                entry.num_tasks = get_u64(info, "Number of Tasks").unwrap_or(0);
                entry.parent_ids = parent_ids;
                entry.rdd_names = rdd_names;
                entry.submission_time_ms = submission_time_ms;
                entry.sql_execution_id = self.stage_to_sql.get(&stage_id).copied();
            }
            "SparkListenerStageCompleted" => {
                let Some(info) = event.get("Stage Info") else {
                    return;
                };
                let Some(stage_id) = get_u64(info, "Stage ID") else {
                    return;
                };
                let attempt_id = get_u64(info, "Stage Attempt ID").unwrap_or(0);
                let completion_time_ms = get_i64(info, "Completion Time");
                if let Some(ts) = completion_time_ms {
                    self.record_ts(ts);
                }
                let entry = self
                    .stages
                    .entry((stage_id, attempt_id))
                    .or_insert_with(|| StageRecord {
                        stage_id,
                        attempt_id,
                        ..StageRecord::default()
                    });
                if entry.name.is_empty() {
                    entry.name = info
                        .get("Stage Name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
                if entry.submission_time_ms.is_none() {
                    entry.submission_time_ms = get_i64(info, "Submission Time");
                }
                entry.completion_time_ms = completion_time_ms;
                if let (Some(start), Some(end)) =
                    (entry.submission_time_ms, entry.completion_time_ms)
                {
                    entry.wall_time_ms = end.saturating_sub(start).max(0) as u64;
                }
                if let Some(reason) = info.get("Failure Reason").and_then(|v| v.as_str()) {
                    entry.failed = true;
                    entry.failure_reason = Some(reason.to_string());
                }
            }
            "SparkListenerTaskStart" => {
                if let Some(info) = event.get("Task Info") {
                    if let (Some(tid), Some(launch)) =
                        (get_u64(info, "Task ID"), get_i64(info, "Launch Time"))
                    {
                        self.active_task_launch_ms.insert(tid, launch);
                    }
                }
            }
            "SparkListenerTaskEnd" => {
                self.capabilities.has_task_distributions = true;
                let Some(stage_id) = get_u64(event, "Stage ID") else {
                    return;
                };
                let attempt_id = get_u64(event, "Stage Attempt ID").unwrap_or(0);
                let entry = self
                    .stages
                    .entry((stage_id, attempt_id))
                    .or_insert_with(|| StageRecord {
                        stage_id,
                        attempt_id,
                        ..StageRecord::default()
                    });

                let failed = event
                    .get("Task Info")
                    .and_then(|ti| ti.get("Failed"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || event
                        .get("Task End Reason")
                        .and_then(|r| r.get("Reason"))
                        .and_then(|v| v.as_str())
                        .map(|r| r != "Success")
                        .unwrap_or(false);

                if failed {
                    entry.failed_tasks += 1;
                } else {
                    entry.completed_tasks += 1;
                }

                let mut finish_ts_to_record = None;
                let mut task_dur_ms: Option<f64> = None;
                let mut task_exec_id: Option<String> = None;
                let mut task_host: Option<String> = None;
                if let Some(ti) = event.get("Task Info") {
                    task_exec_id = ti
                        .get("Executor ID")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    task_host = ti.get("Host").and_then(|v| v.as_str()).map(String::from);
                    let task_id = get_u64(ti, "Task ID");
                    let launch = get_i64(ti, "Launch Time").or_else(|| {
                        task_id.and_then(|tid| self.active_task_launch_ms.remove(&tid))
                    });
                    if let Some(tid) = task_id {
                        self.active_task_launch_ms.remove(&tid);
                    }
                    if let (Some(start), Some(finish)) = (launch, get_i64(ti, "Finish Time")) {
                        let dur = finish.saturating_sub(start).max(0) as f64;
                        add_metric(&mut entry.metrics, MetricId::TaskDurationMs, dur);
                        task_dur_ms = Some(dur);
                        finish_ts_to_record = Some(finish);
                    }
                }

                let mut task_disk_spill = 0.0;
                let mut task_fetch_wait = 0.0;
                if let Some(tm) = event.get("Task Metrics") {
                    if let Some(v) = get_f64(tm, "Executor Run Time") {
                        add_metric(&mut entry.metrics, MetricId::ExecutorRunTimeMs, v);
                    }
                    if let Some(v) = get_f64(tm, "Executor CPU Time") {
                        // Spark logs Executor CPU Time in nanoseconds; normalize to milliseconds.
                        add_metric(
                            &mut entry.metrics,
                            MetricId::ExecutorCpuTimeMs,
                            v / 1_000_000.0,
                        );
                    }
                    if let Some(v) = get_f64(tm, "JVM GC Time") {
                        add_metric(&mut entry.metrics, MetricId::JvmGcTimeMs, v);
                    }
                    if let Some(v) = get_f64(tm, "Memory Bytes Spilled") {
                        add_metric(&mut entry.metrics, MetricId::MemorySpillBytes, v);
                    }
                    if let Some(v) = get_f64(tm, "Disk Bytes Spilled") {
                        add_metric(&mut entry.metrics, MetricId::DiskSpillBytes, v);
                        task_disk_spill = v;
                    }
                    if let Some(v) = get_f64(tm, "Peak Execution Memory") {
                        add_metric(&mut entry.metrics, MetricId::PeakExecutionMemoryBytes, v);
                    }
                    if let Some(im) = tm.get("Input Metrics") {
                        if let Some(v) = get_f64(im, "Bytes Read") {
                            add_metric(&mut entry.metrics, MetricId::InputBytes, v);
                        }
                        if let Some(v) = get_f64(im, "Records Read") {
                            add_metric(&mut entry.metrics, MetricId::InputRecords, v);
                        }
                    }
                    if let Some(om) = tm.get("Output Metrics") {
                        if let Some(v) = get_f64(om, "Bytes Written") {
                            add_metric(&mut entry.metrics, MetricId::OutputBytes, v);
                        }
                    }
                    if let Some(sr) = tm.get("Shuffle Read Metrics") {
                        let remote = get_f64(sr, "Remote Bytes Read").unwrap_or(0.0);
                        let local = get_f64(sr, "Local Bytes Read").unwrap_or(0.0);
                        add_metric(
                            &mut entry.metrics,
                            MetricId::ShuffleReadBytes,
                            remote + local,
                        );
                        if let Some(v) = get_f64(sr, "Fetch Wait Time") {
                            add_metric(&mut entry.metrics, MetricId::ShuffleFetchWaitMs, v);
                            task_fetch_wait = v;
                        }
                    }
                    if let Some(sw) = tm.get("Shuffle Write Metrics") {
                        if let Some(v) = get_f64(sw, "Shuffle Bytes Written") {
                            add_metric(&mut entry.metrics, MetricId::ShuffleWriteBytes, v);
                        }
                    }
                }
                if task_exec_id.is_some() || task_host.is_some() {
                    let exec_id = task_exec_id.unwrap_or_else(|| "unknown".to_string());
                    let host = task_host.unwrap_or_else(|| "unknown".to_string());
                    let key = format!("{exec_id}@{host}");
                    let hs = entry
                        .host_stats
                        .entry(key)
                        .or_insert_with(|| HostStageStats {
                            executor_id: exec_id,
                            host,
                            ..HostStageStats::default()
                        });
                    hs.tasks += 1;
                    if failed {
                        hs.failed_tasks += 1;
                    }
                    if let Some(dur) = task_dur_ms {
                        hs.duration_sum_ms += dur;
                        if dur > hs.duration_max_ms {
                            hs.duration_max_ms = dur;
                        }
                    }
                    hs.fetch_wait_sum_ms += task_fetch_wait;
                    hs.disk_spill_bytes += task_disk_spill;
                }
                if let Some(ts) = finish_ts_to_record {
                    self.record_ts(ts);
                }
            }
            "SparkListenerExecutorAdded" => {
                self.capabilities.has_executor_timeline = true;
                self.executors.total_added += 1;
                self.active_executors += 1;
                if self.active_executors > self.executors.max_concurrent_executors {
                    self.executors.max_concurrent_executors = self.active_executors;
                }
                if let Some(cores) = event
                    .get("Executor Info")
                    .and_then(|i| get_u64(i, "Total Cores"))
                {
                    self.executors.total_cores += cores;
                }
            }
            "SparkListenerExecutorRemoved" => {
                self.capabilities.has_executor_timeline = true;
                self.executors.total_removed += 1;
                self.active_executors = self.active_executors.saturating_sub(1);
                if let Some(reason) = event.get("Removed Reason").and_then(|v| v.as_str()) {
                    if !reason.is_empty() {
                        self.executors.removed_reasons.push(reason.to_string());
                    }
                }
            }
            "SparkListenerSQLExecutionStart"
            | "org.apache.spark.sql.execution.ui.SparkListenerSQLExecutionStart" => {
                self.capabilities.has_sql_plans = true;
                let Some(exec_id) = get_u64(event, "executionId") else {
                    return;
                };
                let start_time_ms = get_i64(event, "time").unwrap_or(0);
                self.record_ts(start_time_ms);
                let plan_text = event
                    .get("physicalPlanDescription")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let summary = parse_physical_plan_summary(&plan_text);
                self.sql_executions.insert(
                    exec_id,
                    SqlExecutionRecord {
                        execution_id: exec_id,
                        description: event
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        physical_plan_description: plan_text,
                        start_time_ms,
                        end_time_ms: None,
                        duration_ms: 0,
                        operators: summary.operators,
                        join_strategies: summary.join_strategies,
                        exchange_count: summary.exchange_count,
                        aqe_enabled: summary.aqe_enabled,
                        native_operators: summary.native_operators,
                        fallback_nodes: 0,
                        native_transitions: summary.native_transitions,
                        fallback_reasons: summary.fallback_reasons,
                    },
                );
            }
            "SparkListenerSQLAdaptiveExecutionUpdate"
            | "org.apache.spark.sql.execution.ui.SparkListenerSQLAdaptiveExecutionUpdate" => {
                if let Some(exec_id) = get_u64(event, "executionId") {
                    if let Some(plan_text) = event
                        .get("physicalPlanDescription")
                        .and_then(|v| v.as_str())
                    {
                        if let Some(sql) = self.sql_executions.get_mut(&exec_id) {
                            let summary = parse_physical_plan_summary(plan_text);
                            sql.physical_plan_description = plan_text.to_string();
                            sql.operators = summary.operators;
                            sql.join_strategies = summary.join_strategies;
                            sql.exchange_count = summary.exchange_count;
                            sql.aqe_enabled = true;
                            sql.native_operators = summary.native_operators;
                            sql.native_transitions = summary.native_transitions;
                            if !summary.fallback_reasons.is_empty() {
                                sql.fallback_reasons = summary.fallback_reasons;
                            }
                        }
                    }
                }
            }
            "SparkListenerSQLExecutionEnd"
            | "org.apache.spark.sql.execution.ui.SparkListenerSQLExecutionEnd" => {
                if let Some(exec_id) = get_u64(event, "executionId") {
                    let end_ts = get_i64(event, "time");
                    if let Some(ts) = end_ts {
                        self.record_ts(ts);
                    }
                    if let Some(sql) = self.sql_executions.get_mut(&exec_id) {
                        sql.end_time_ms = end_ts;
                        if let Some(end) = end_ts {
                            sql.duration_ms = end.saturating_sub(sql.start_time_ms).max(0) as u64;
                        }
                    }
                }
            }
            other if other.ends_with("GlutenBuildInfoEvent") => {
                // Handles both `io.glutenproject.events.GlutenBuildInfoEvent` and `org.apache.gluten.events.GlutenBuildInfoEvent`.
                let info = event.get("info").unwrap_or(event);
                if let Some(obj) = info.as_object() {
                    let mut backend_str = String::new();
                    let mut version_str: Option<String> = None;
                    for (k, v) in obj {
                        let kl = k.to_ascii_lowercase();
                        if let Some(s) = v.as_str() {
                            if kl.contains("backend") {
                                backend_str = s.to_ascii_lowercase();
                            } else if kl.contains("version") && version_str.is_none() {
                                version_str = Some(s.to_string());
                            }
                        }
                    }
                    self.meta.engine = if backend_str.contains("velox") {
                        ExecutionEngine::GlutenVelox
                    } else if backend_str.contains("ch") || backend_str.contains("clickhouse") {
                        ExecutionEngine::GlutenClickHouse
                    } else {
                        ExecutionEngine::GlutenUnknown
                    };
                    if let Some(v) = version_str {
                        self.meta.engine_version = Some(v);
                    }
                }
            }
            other if other.ends_with("GlutenPlanFallbackEvent") => {
                // Deduped by `executionId` (AQE may post multiple events; keep latest).
                if let Some(exec_id) = get_u64(event, "executionId") {
                    let num_gluten = get_u64(event, "numGlutenNodes").unwrap_or(0) as usize;
                    let num_fallback = get_u64(event, "numFallbackNodes").unwrap_or(0) as usize;
                    let mut reasons = Vec::new();
                    if let Some(map) = event
                        .get("fallbackNodeToReason")
                        .and_then(|v| v.as_object())
                    {
                        for (node, reason) in map {
                            if let Some(r) = reason.as_str() {
                                let entry = format!("{node}: {r}");
                                if !reasons.contains(&entry) {
                                    reasons.push(entry);
                                }
                            }
                        }
                    }
                    self.gluten_fallbacks
                        .insert(exec_id, (num_gluten, num_fallback, reasons));
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> AppSnapshot {
        if self.meta.start_time_ms == 0 {
            if let Some(min_ts) = self.min_ts_ms {
                self.meta.start_time_ms = min_ts;
            }
        }
        let end_ms = self.meta.end_time_ms.or(self.max_ts_ms);
        self.meta.end_time_ms = end_ms;
        if let Some(end) = end_ms {
            self.meta.wall_time_ms = end.saturating_sub(self.meta.start_time_ms).max(0) as u64;
        }
        // Populate sql_execution_id on stages that appeared before JobStart if any.
        for stage in self.stages.values_mut() {
            if stage.sql_execution_id.is_none() {
                stage.sql_execution_id = self.stage_to_sql.get(&stage.stage_id).copied();
            }
            // If stage wall_time_ms wasn't recorded via StageCompleted, approximate from task sum.
            if stage.wall_time_ms == 0 {
                if let Some(dur) = stage.metrics.get(&MetricId::TaskDurationMs) {
                    if dur.max.is_finite() && dur.max > 0.0 {
                        stage.wall_time_ms = dur.max.round() as u64;
                    }
                }
            }
        }
        // Merge latest GlutenPlanFallbackEvent data into matching SqlExecutionRecords.
        for (exec_id, (num_gluten, num_fallback, reasons)) in &self.gluten_fallbacks {
            if let Some(sql) = self.sql_executions.get_mut(exec_id) {
                if *num_gluten > 0 {
                    sql.native_operators = sql.native_operators.max(*num_gluten);
                }
                sql.fallback_nodes = *num_fallback;
                if !reasons.is_empty() {
                    sql.fallback_reasons = reasons.clone();
                }
            }
        }
        // Detect execution engine from config intent + observed plan operators if not already set by BuildInfo.
        if self.meta.engine == ExecutionEngine::VanillaSpark {
            self.meta.engine = detect_engine(&self.config, self.sql_executions.values());
        }
        AppSnapshot {
            schema_version: AppSnapshot::CURRENT_SCHEMA_VERSION,
            meta: self.meta,
            capabilities: self.capabilities,
            config: self.config,
            jobs: self.jobs.into_values().collect(),
            stages: self.stages.into_values().collect(),
            sql_executions: self.sql_executions.into_values().collect(),
            executors: self.executors,
        }
    }
}

fn add_metric(map: &mut BTreeMap<MetricId, DistSketch>, id: MetricId, val: f64) {
    map.entry(id).or_default().add(val);
}

fn get_u64(obj: &Value, key: &str) -> Option<u64> {
    obj.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    })
}

fn get_i64(obj: &Value, key: &str) -> Option<i64> {
    obj.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    })
}

fn get_f64(obj: &Value, key: &str) -> Option<f64> {
    obj.get(key).and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_i64().map(|i| i as f64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
}

/// Parsed summary of a Spark/Gluten/Comet physical plan string.
#[derive(Debug, Clone, Default)]
pub struct PhysicalPlanSummary {
    pub operators: Vec<String>,
    pub join_strategies: Vec<String>,
    pub exchange_count: usize,
    pub aqe_enabled: bool,
    pub native_operators: usize,
    pub native_transitions: usize,
    pub fallback_reasons: Vec<String>,
}

/// Canonicalize a physical operator across Vanilla Spark, Apache Gluten (Velox/CH), and DataFusion Comet.
/// Returns `(canonical_name, is_native_operator, is_native_fallback_transition)`.
pub fn canonicalize_operator(op: &str) -> (&str, bool, bool) {
    // Native-boundary transitions (excludes vanilla Parquet `ColumnarToRow` and opt-in `CometSparkToColumnar`).
    if matches!(
        op,
        "VeloxColumnarToRow"
            | "RowToVeloxColumnar"
            | "CHColumnarToRow"
            | "RowToCHColumnar"
            | "CometColumnarToRow"
    ) {
        return (op, false, true);
    }
    if op == "CometSparkToColumnar" {
        return (op, false, false);
    }

    // Gluten transformers & columnar operators
    match op {
        "BroadcastHashJoinExecTransformer" => return ("BroadcastHashJoin", true, false),
        "SortMergeJoinExecTransformer" => return ("SortMergeJoin", true, false),
        "ShuffledHashJoinExecTransformer" => return ("ShuffledHashJoin", true, false),
        "BroadcastNestedLoopJoinExecTransformer" => {
            return ("BroadcastNestedLoopJoin", true, false)
        }
        "CartesianProductExecTransformer" => return ("CartesianProduct", true, false),
        "ColumnarExchange" | "ColumnarBroadcastExchange" => return ("Exchange", true, false),
        // Comet operators
        "CometBroadcastHashJoin" => return ("BroadcastHashJoin", true, false),
        "CometSortMergeJoin" => return ("SortMergeJoin", true, false),
        "CometHashJoin" => return ("ShuffledHashJoin", true, false),
        "CometExchange" | "CometColumnarExchange" | "CometBroadcastExchange" => {
            return ("Exchange", true, false)
        }
        _ => {}
    }

    let is_native = op.ends_with("ExecTransformer")
        || op == "WholeStageTransformer"
        || op.starts_with("Comet")
        || op.starts_with("Velox")
        || op.starts_with("CHNative");
    (op, is_native, false)
}

fn detect_engine<'a>(
    config: &BTreeMap<String, String>,
    sqls: impl Iterator<Item = &'a SqlExecutionRecord>,
) -> ExecutionEngine {
    let plugins = config
        .get("spark.plugins")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let gluten_enabled = config
        .get("spark.gluten.enabled")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(true);
    let comet_enabled = config
        .get("spark.comet.enabled")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if plugins.contains("gluten") && gluten_enabled {
        let lib = config
            .get("spark.gluten.sql.columnar.backend.lib")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        return if lib.contains("ch") || lib.contains("clickhouse") {
            ExecutionEngine::GlutenClickHouse
        } else if lib.contains("velox") || lib.is_empty() {
            ExecutionEngine::GlutenVelox
        } else {
            ExecutionEngine::GlutenUnknown
        };
    }
    if plugins.contains("comet") || comet_enabled {
        return ExecutionEngine::Comet;
    }

    for sql in sqls {
        for op in &sql.operators {
            if op.starts_with("Comet") {
                return ExecutionEngine::Comet;
            }
            if op.ends_with("ExecTransformer") || op == "WholeStageTransformer" {
                return ExecutionEngine::GlutenVelox;
            }
        }
    }
    ExecutionEngine::VanillaSpark
}

/// Extract canonical physical operators, join strategies, exchange count, AQE flag,
/// and Gluten/Comet native execution metrics from Spark's `physicalPlanDescription` string.
pub fn parse_physical_plan_summary(plan: &str) -> PhysicalPlanSummary {
    let mut out = PhysicalPlanSummary::default();
    let mut in_comet_extended = false;

    for raw_line in plan.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("COMET") && trimmed.starts_with("==") {
            in_comet_extended = true;
            continue;
        }
        if in_comet_extended {
            if trimmed.starts_with("==") {
                in_comet_extended = false;
            } else if trimmed.starts_with('-') || trimmed.contains("Comet") {
                let reason = trimmed.trim_start_matches('-').trim().to_string();
                if !reason.is_empty() && !out.fallback_reasons.contains(&reason) {
                    out.fallback_reasons.push(reason);
                }
            }
            continue;
        }
        if trimmed.starts_with("==") || trimmed.starts_with('(') {
            continue;
        }
        // Strip Spark tree-drawing prefixes: `+- `, `:- `, `:  `, `* `, `*(2) `
        let cleaned = trimmed.trim_start_matches(['+', '-', ':', '|', ' ', '*']);
        let cleaned = if let Some(rest) = cleaned.strip_prefix('(') {
            rest.split_once(')')
                .map(|(_, r)| r.trim_start())
                .unwrap_or(cleaned)
        } else {
            cleaned
        };
        let raw_op = cleaned
            .split(|c: char| c.is_whitespace() || c == '(' || c == '[' || c == ',')
            .next()
            .unwrap_or("");
        if raw_op.is_empty()
            || !raw_op
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
        {
            continue;
        }
        // Skip Spark formatted-mode detail keys like `Output [2]:`, `Input [3]:`, `Arguments:`, `Location:`
        if matches!(
            raw_op,
            "Output"
                | "Input"
                | "Arguments"
                | "Location"
                | "Batched"
                | "DataFilters"
                | "PushedFilters"
                | "ReadSchema"
                | "PartitionFilters"
        ) {
            continue;
        }
        let (op, is_native, is_transition) = canonicalize_operator(raw_op);
        if op == "AdaptiveSparkPlan" || op == "AQEShuffleRead" {
            out.aqe_enabled = true;
        }
        if op == "Exchange" || op == "BroadcastExchange" {
            out.exchange_count += 1;
        }
        if matches!(
            op,
            "BroadcastHashJoin"
                | "SortMergeJoin"
                | "ShuffledHashJoin"
                | "BroadcastNestedLoopJoin"
                | "CartesianProduct"
        ) {
            out.join_strategies.push(op.to_string());
        }
        if is_native {
            out.native_operators += 1;
        }
        if is_transition {
            out.native_transitions += 1;
        }
        out.operators.push(op.to_string());
    }
    out
}
