//! Unified multi-dimensional Spark diff and causal attribution engine.
//!
//! Covers Config, SQL Physical Plan, Job, Stage, Task Metric Distributions, and Executor
//! dimensions through a single `DiffReport` data model consumed by all renderers and CI gates.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::align::{align_sql_executions, align_stages, MatchBasis};
use crate::critical_path::compute_critical_path;
use crate::metric::{format_bytes, format_duration_ms, MetricId, ALL_STAGE_METRICS};
use crate::model::{AppMeta, AppSnapshot, DistSketch};

pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Ephemeral Spark config keys that change on every run and are excluded by default.
const EPHEMERAL_CONFIG_KEYS: &[&str] = &[
    "spark.app.id",
    "spark.app.startTime",
    "spark.app.submitTime",
    "spark.driver.host",
    "spark.driver.port",
    "spark.driver.appUIAddress",
    "spark.blockManager.port",
    "spark.executor.id",
    "spark.ui.port",
    "spark.repl.class.uri",
    "spark.repl.class.outputDir",
];

/// Config key prefixes known to directly affect execution plans, memory, shuffle, or skew.
const PERF_CONFIG_PREFIXES: &[&str] = &[
    "spark.sql.autoBroadcastJoinThreshold",
    "spark.sql.shuffle.partitions",
    "spark.sql.adaptive",
    "spark.sql.join",
    "spark.sql.optimizer",
    "spark.executor.",
    "spark.driver.memory",
    "spark.memory.",
    "spark.shuffle.",
    "spark.dynamicAllocation.",
    "spark.serializer",
    "spark.default.parallelism",
    "spark.gluten.",
    "spark.comet.",
    "spark.plugins",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Improved,
    Unchanged,
    VolumeGrowth,
    Regression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    Config,
    SqlPlan,
    Job,
    Stage,
    Executor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    Skew,
    Spill,
    PlanRegression,
    NativeFallback,
    ConfigChange,
    GcPressure,
    ExecutorLoss,
    StageRegression,
    NewStage,
    StragglerNode,
    CostRegression,
    TaskFailures,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScalarDelta {
    pub before: f64,
    pub after: f64,
    pub abs_delta: f64,
    pub rel_delta: Option<f64>,
    pub significant: bool,
}

impl ScalarDelta {
    pub fn compute(metric: MetricId, before: f64, after: f64) -> Self {
        let abs_delta = after - before;
        let rel_delta = if before.abs() > f64::EPSILON {
            Some(abs_delta / before)
        } else {
            None
        };
        let significant = metric.is_significant(before, after);
        Self {
            before,
            after,
            abs_delta,
            rel_delta,
            significant,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistDelta {
    pub metric: MetricId,
    pub p50: ScalarDelta,
    pub p95: ScalarDelta,
    pub p99: ScalarDelta,
    pub max: ScalarDelta,
    pub sum: ScalarDelta,
    pub skew_before: f64,
    pub skew_after: f64,
    pub significant: bool,
}

impl DistDelta {
    pub fn compute(metric: MetricId, a: &DistSketch, b: &DistSketch) -> Self {
        let p50 = ScalarDelta::compute(metric, a.p50(), b.p50());
        let p95 = ScalarDelta::compute(metric, a.p95(), b.p95());
        let p99 = ScalarDelta::compute(metric, a.p99(), b.p99());
        let max = ScalarDelta::compute(metric, a.max_or_zero(), b.max_or_zero());
        let sum = ScalarDelta::compute(metric, a.sum, b.sum);
        let skew_before = a.skew_ratio();
        let skew_after = b.skew_ratio();
        let skew_jump =
            (skew_after - skew_before).abs() >= 1.5 && skew_after.max(skew_before) >= 2.5;
        let significant = sum.significant || p99.significant || max.significant || skew_jump;
        Self {
            metric,
            p50,
            p95,
            p99,
            max,
            sum,
            skew_before,
            skew_after,
            significant,
        }
    }
}

trait SketchExt {
    fn max_or_zero(&self) -> f64;
}

impl SketchExt for DistSketch {
    fn max_or_zero(&self) -> f64 {
        if self.is_empty() || !self.max.is_finite() {
            0.0
        } else {
            self.max
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigDelta {
    pub key: String,
    pub kind: ConfigChangeKind,
    pub before: Option<String>,
    pub after: Option<String>,
    pub performance_relevant: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SqlPlanDelta {
    pub baseline_exec_id: u64,
    pub candidate_exec_id: u64,
    pub description: String,
    pub duration_delta: ScalarDelta,
    pub join_strategies_before: Vec<String>,
    pub join_strategies_after: Vec<String>,
    pub join_strategy_downgraded: bool,
    pub exchange_delta: i64,
    pub aqe_before: bool,
    pub aqe_after: bool,
    #[serde(default)]
    pub native_operators_before: usize,
    #[serde(default)]
    pub native_operators_after: usize,
    #[serde(default)]
    pub fallback_nodes_before: usize,
    #[serde(default)]
    pub fallback_nodes_after: usize,
    #[serde(default)]
    pub native_transitions_before: usize,
    #[serde(default)]
    pub native_transitions_after: usize,
    #[serde(default)]
    pub fallback_reasons_after: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StageDelta {
    pub baseline_stage_id: u64,
    pub candidate_stage_id: u64,
    pub candidate_sql_execution_id: Option<u64>,
    pub name: String,
    pub match_confidence: f32,
    pub match_basis: MatchBasis,
    #[serde(default)]
    pub on_critical_path: bool,
    #[serde(default)]
    pub critical_path_share_pct: Option<f64>,
    pub wall_time_delta: ScalarDelta,
    pub failed_tasks_before: u64,
    pub failed_tasks_after: u64,
    pub metrics: Vec<DistDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutorDelta {
    pub added_delta: i64,
    pub removed_delta: i64,
    pub cores_delta: i64,
    pub max_concurrent_delta: i64,
    pub new_removed_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub id: String,
    pub severity: Severity,
    pub dimension: Dimension,
    pub category: FindingCategory,
    pub impact_ms: Option<i64>,
    pub summary: String,
    pub details: Vec<String>,
    pub linked_to: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutiveSummary {
    pub verdict: Verdict,
    #[serde(default)]
    pub cross_engine: bool,
    pub wall_time: ScalarDelta,
    #[serde(default)]
    pub total_executor_run_time: Option<ScalarDelta>,
    pub input_bytes: ScalarDelta,
    pub volume_normalized_wall_rel: Option<f64>,
    #[serde(default)]
    pub volume_normalized_cost_rel: Option<f64>,
    pub total_disk_spill: ScalarDelta,
    pub total_shuffle_write: ScalarDelta,
    pub total_gc_time: ScalarDelta,
    pub total_task_failures_before: u64,
    pub total_task_failures_after: u64,
    pub matched_stages: usize,
    pub only_baseline_stages: usize,
    pub only_candidate_stages: usize,
    pub perf_config_changes: usize,
    pub noise_config_changes_hidden: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UnmatchedStage {
    pub side: String,
    pub stage_id: u64,
    pub name: String,
    pub wall_time_ms: u64,
    pub num_tasks: u64,
    pub failed_tasks: u64,
    pub disk_spill_bytes: f64,
    pub shuffle_write_bytes: f64,
    pub gc_time_ms: f64,
    pub skew: f64,
    #[serde(default)]
    pub on_critical_path: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiffReport {
    pub schema_version: u32,
    pub baseline: AppMeta,
    pub candidate: AppMeta,
    pub summary: ExecutiveSummary,
    pub findings: Vec<Finding>,
    pub config_diffs: Vec<ConfigDelta>,
    pub sql_plan_diffs: Vec<SqlPlanDelta>,
    pub stage_diffs: Vec<StageDelta>,
    #[serde(default)]
    pub unmatched_stages: Vec<UnmatchedStage>,
    pub executor_diff: ExecutorDelta,
}

/// Compare two `AppSnapshot`s across all dimensions and emit a unified, ranked `DiffReport`.
pub fn diff_snapshots(baseline: &AppSnapshot, candidate: &AppSnapshot) -> DiffReport {
    let wall_delta = ScalarDelta::compute(
        MetricId::WallTimeMs,
        baseline.meta.wall_time_ms as f64,
        candidate.meta.wall_time_ms as f64,
    );
    let input_delta = ScalarDelta::compute(
        MetricId::InputBytes,
        baseline.total_input_bytes(),
        candidate.total_input_bytes(),
    );
    let spill_delta = ScalarDelta::compute(
        MetricId::DiskSpillBytes,
        baseline.total_metric_sum(MetricId::DiskSpillBytes),
        candidate.total_metric_sum(MetricId::DiskSpillBytes),
    );
    let shuffle_delta = ScalarDelta::compute(
        MetricId::ShuffleWriteBytes,
        baseline.total_metric_sum(MetricId::ShuffleWriteBytes),
        candidate.total_metric_sum(MetricId::ShuffleWriteBytes),
    );
    let gc_delta = ScalarDelta::compute(
        MetricId::JvmGcTimeMs,
        baseline.total_metric_sum(MetricId::JvmGcTimeMs),
        candidate.total_metric_sum(MetricId::JvmGcTimeMs),
    );
    let exec_run_before = baseline.total_metric_sum(MetricId::ExecutorRunTimeMs);
    let exec_run_after = candidate.total_metric_sum(MetricId::ExecutorRunTimeMs);
    let exec_run_delta =
        ScalarDelta::compute(MetricId::ExecutorRunTimeMs, exec_run_before, exec_run_after);

    // Volume-normalized wall-clock & cost (core-time) ratios
    let volume_normalized_wall_rel = if baseline.meta.wall_time_ms > 0
        && baseline.total_input_bytes() > 0.0
        && candidate.total_input_bytes() > 0.0
    {
        let rate_before = (baseline.meta.wall_time_ms as f64) / baseline.total_input_bytes();
        let rate_after = (candidate.meta.wall_time_ms as f64) / candidate.total_input_bytes();
        Some((rate_after - rate_before) / rate_before)
    } else {
        None
    };
    let volume_normalized_cost_rel = if exec_run_before > 0.0
        && baseline.total_input_bytes() > 0.0
        && candidate.total_input_bytes() > 0.0
    {
        let rate_before = exec_run_before / baseline.total_input_bytes();
        let rate_after = exec_run_after / candidate.total_input_bytes();
        Some((rate_after - rate_before) / rate_before)
    } else {
        None
    };

    // 1. Config diff
    let (config_diffs, noise_hidden) = diff_configs(baseline, candidate);
    let perf_config_changes = config_diffs
        .iter()
        .filter(|c| c.performance_relevant)
        .count();

    // 2. SQL Plan diff
    let sql_plan_diffs = diff_sql_plans(baseline, candidate);

    // 3. Stage & Task Metrics distribution diff + intra-job critical-path DAG attribution
    // Only compute critical path when parent stage links exist (e.g. EventLog; SHS summary lacks parent_ids).
    let has_stage_dag = candidate.stages.iter().any(|s| !s.parent_ids.is_empty());
    let cand_cp = if has_stage_dag {
        Some(compute_critical_path(&candidate.stages))
    } else {
        None
    };
    let compare_quantiles = baseline.capabilities.has_task_distributions
        && candidate.capabilities.has_task_distributions;
    let stage_align = align_stages(&baseline.stages, &candidate.stages);
    let mut stage_diffs = Vec::with_capacity(stage_align.matched.len());
    for m in &stage_align.matched {
        let sa = &baseline.stages[m.baseline_idx];
        let sb = &candidate.stages[m.candidate_idx];
        let st_wall = ScalarDelta::compute(
            MetricId::WallTimeMs,
            sa.wall_time_ms as f64,
            sb.wall_time_ms as f64,
        );
        let empty = DistSketch::new();
        let mut metrics = Vec::new();
        for &mid in ALL_STAGE_METRICS {
            let da = sa.metrics.get(&mid).unwrap_or(&empty);
            let db = sb.metrics.get(&mid).unwrap_or(&empty);
            if da.is_empty() && db.is_empty() {
                continue;
            }
            let mut delta = DistDelta::compute(mid, da, db);
            if !compare_quantiles {
                // When either side lacks per-task distributions (e.g. SHS summary), gate significance on totals only.
                delta.significant = delta.sum.significant;
                delta.skew_before = 1.0;
                delta.skew_after = 1.0;
            }
            if delta.significant {
                metrics.push(delta);
            }
        }
        let on_cp = cand_cp
            .as_ref()
            .is_some_and(|cp| cp.stage_ids.contains(&sb.stage_id));
        stage_diffs.push(StageDelta {
            baseline_stage_id: sa.stage_id,
            candidate_stage_id: sb.stage_id,
            candidate_sql_execution_id: sb.sql_execution_id,
            name: if !sb.name.is_empty() {
                sb.name.clone()
            } else {
                sa.name.clone()
            },
            match_confidence: m.confidence,
            match_basis: m.basis,
            on_critical_path: on_cp,
            critical_path_share_pct: None,
            wall_time_delta: st_wall,
            failed_tasks_before: sa.failed_tasks,
            failed_tasks_after: sb.failed_tasks,
            metrics,
        });
    }
    // Attribute positive wall-clock regression share across critical-path stages.
    let cp_pos_delta_sum: f64 = stage_diffs
        .iter()
        .filter(|s| s.on_critical_path && s.wall_time_delta.abs_delta > 0.0)
        .map(|s| s.wall_time_delta.abs_delta)
        .sum();
    if cp_pos_delta_sum > 0.0 {
        for s in &mut stage_diffs {
            if s.on_critical_path && s.wall_time_delta.abs_delta > 0.0 {
                s.critical_path_share_pct =
                    Some((s.wall_time_delta.abs_delta / cp_pos_delta_sum) * 100.0);
            }
        }
    }

    // 4. Executor diff (set-difference on removed reasons)
    let base_reasons: BTreeSet<&String> = baseline.executors.removed_reasons.iter().collect();
    let new_removed_reasons = candidate
        .executors
        .removed_reasons
        .iter()
        .filter(|r| !base_reasons.contains(r))
        .cloned()
        .collect();
    let executor_diff = ExecutorDelta {
        added_delta: candidate.executors.total_added as i64 - baseline.executors.total_added as i64,
        removed_delta: candidate.executors.total_removed as i64
            - baseline.executors.total_removed as i64,
        cores_delta: candidate.executors.total_cores as i64 - baseline.executors.total_cores as i64,
        max_concurrent_delta: candidate.executors.max_concurrent_executors as i64
            - baseline.executors.max_concurrent_executors as i64,
        new_removed_reasons,
    };

    let total_task_failures_before: u64 = baseline.stages.iter().map(|s| s.failed_tasks).sum();
    let total_task_failures_after: u64 = candidate.stages.iter().map(|s| s.failed_tasks).sum();

    // 5. Cross-dimension findings & causal linking
    let cross_engine = baseline.meta.engine != candidate.meta.engine;
    let only_cand_stages: Vec<&crate::model::StageRecord> = stage_align
        .only_candidate
        .iter()
        .map(|&idx| &candidate.stages[idx])
        .collect();
    let matched_stage_pairs: Vec<(&crate::model::StageRecord, &crate::model::StageRecord)> =
        stage_align
            .matched
            .iter()
            .map(|m| {
                (
                    &baseline.stages[m.baseline_idx],
                    &candidate.stages[m.candidate_idx],
                )
            })
            .collect();
    let findings = build_findings(
        baseline.meta.engine,
        candidate.meta.engine,
        cross_engine,
        &config_diffs,
        &sql_plan_diffs,
        &stage_diffs,
        &matched_stage_pairs,
        &only_cand_stages,
        cand_cp.as_ref(),
        &executor_diff,
        &wall_delta,
        &exec_run_delta,
        volume_normalized_cost_rel,
    );

    // 6. Verdict
    let verdict = determine_verdict(
        &wall_delta,
        &input_delta,
        volume_normalized_wall_rel,
        &findings,
    );

    let summary = ExecutiveSummary {
        verdict,
        cross_engine,
        wall_time: wall_delta,
        total_executor_run_time: Some(exec_run_delta),
        input_bytes: input_delta,
        volume_normalized_wall_rel,
        volume_normalized_cost_rel,
        total_disk_spill: spill_delta,
        total_shuffle_write: shuffle_delta,
        total_gc_time: gc_delta,
        total_task_failures_before,
        total_task_failures_after,
        matched_stages: stage_align.matched.len(),
        only_baseline_stages: stage_align.only_baseline.len(),
        only_candidate_stages: stage_align.only_candidate.len(),
        perf_config_changes,
        noise_config_changes_hidden: noise_hidden,
    };

    let mut unmatched_stages =
        Vec::with_capacity(stage_align.only_baseline.len() + stage_align.only_candidate.len());
    for &idx in &stage_align.only_baseline {
        let s = &baseline.stages[idx];
        let skew = s
            .metric_sketch(MetricId::TaskDurationMs)
            .map(|d| d.skew_ratio())
            .unwrap_or(1.0);
        unmatched_stages.push(UnmatchedStage {
            side: "baseline".to_string(),
            stage_id: s.stage_id,
            name: s.name.clone(),
            wall_time_ms: s.wall_time_ms,
            num_tasks: s.num_tasks,
            failed_tasks: s.failed_tasks,
            disk_spill_bytes: s.metric_sum(MetricId::DiskSpillBytes),
            shuffle_write_bytes: s.metric_sum(MetricId::ShuffleWriteBytes),
            gc_time_ms: s.metric_sum(MetricId::JvmGcTimeMs),
            skew,
            on_critical_path: false,
        });
    }
    for &idx in &stage_align.only_candidate {
        let s = &candidate.stages[idx];
        let skew = s
            .metric_sketch(MetricId::TaskDurationMs)
            .map(|d| d.skew_ratio())
            .unwrap_or(1.0);
        let on_cp = cand_cp
            .as_ref()
            .is_some_and(|cp| cp.stage_ids.contains(&s.stage_id));
        unmatched_stages.push(UnmatchedStage {
            side: "candidate".to_string(),
            stage_id: s.stage_id,
            name: s.name.clone(),
            wall_time_ms: s.wall_time_ms,
            num_tasks: s.num_tasks,
            failed_tasks: s.failed_tasks,
            disk_spill_bytes: s.metric_sum(MetricId::DiskSpillBytes),
            shuffle_write_bytes: s.metric_sum(MetricId::ShuffleWriteBytes),
            gc_time_ms: s.metric_sum(MetricId::JvmGcTimeMs),
            skew,
            on_critical_path: on_cp,
        });
    }

    DiffReport {
        schema_version: REPORT_SCHEMA_VERSION,
        baseline: baseline.meta.clone(),
        candidate: candidate.meta.clone(),
        summary,
        findings,
        config_diffs,
        sql_plan_diffs,
        stage_diffs,
        unmatched_stages,
        executor_diff,
    }
}

/// Single-run health analysis reusing the same `AppSnapshot` IR and thresholds.
pub fn analyze_snapshot(snapshot: &AppSnapshot) -> Vec<Finding> {
    let mut findings = Vec::new();
    for s in &snapshot.stages {
        if let Some(dur) = s.metric_sketch(MetricId::TaskDurationMs) {
            let skew = dur.skew_ratio();
            if skew >= 3.0 && dur.max >= 1_000.0 {
                findings.push(Finding {
                    id: String::new(),
                    severity: if skew >= 10.0 {
                        Severity::Critical
                    } else {
                        Severity::High
                    },
                    dimension: Dimension::Stage,
                    category: FindingCategory::Skew,
                    impact_ms: Some((dur.max - dur.p50()).round() as i64),
                    summary: format!(
                        "Stage {} ({}) has task skew {:.1}x (p50 {}, max {})",
                        s.stage_id,
                        s.name,
                        skew,
                        format_duration_ms(dur.p50()),
                        format_duration_ms(dur.max)
                    ),
                    details: vec![format!("tasks={}", dur.count)],
                    linked_to: Vec::new(),
                });
            }
        }
        let disk_spill = s.metric_sum(MetricId::DiskSpillBytes);
        if disk_spill >= 100.0 * 1024.0 * 1024.0 {
            findings.push(Finding {
                id: String::new(),
                severity: Severity::High,
                dimension: Dimension::Stage,
                category: FindingCategory::Spill,
                impact_ms: Some(s.wall_time_ms as i64),
                summary: format!(
                    "Stage {} ({}) spilled {} to disk",
                    s.stage_id,
                    s.name,
                    format_bytes(disk_spill)
                ),
                details: Vec::new(),
                linked_to: Vec::new(),
            });
        }
        let run_ms = s.metric_sum(MetricId::ExecutorRunTimeMs);
        let gc_ms = s.metric_sum(MetricId::JvmGcTimeMs);
        if run_ms > 1_000.0 && (gc_ms / run_ms) >= 0.10 {
            findings.push(Finding {
                id: String::new(),
                severity: Severity::Warn,
                dimension: Dimension::Stage,
                category: FindingCategory::GcPressure,
                impact_ms: Some(gc_ms.round() as i64),
                summary: format!(
                    "Stage {} ({}) GC pressure {:.1}% ({} / {})",
                    s.stage_id,
                    s.name,
                    (gc_ms / run_ms) * 100.0,
                    format_duration_ms(gc_ms),
                    format_duration_ms(run_ms)
                ),
                details: Vec::new(),
                linked_to: Vec::new(),
            });
        }
        if s.failed_tasks > 0 {
            findings.push(Finding {
                id: String::new(),
                severity: Severity::High,
                dimension: Dimension::Stage,
                category: FindingCategory::TaskFailures,
                impact_ms: None,
                summary: format!(
                    "Stage {} ({}) had {} failed tasks",
                    s.stage_id, s.name, s.failed_tasks
                ),
                details: s.failure_reason.iter().cloned().collect(),
                linked_to: Vec::new(),
            });
        }
        for straggler in detect_straggler_hosts(s) {
            findings.push(straggler);
        }
    }
    if snapshot.executors.total_removed > 0 {
        findings.push(Finding {
            id: String::new(),
            severity: Severity::Warn,
            dimension: Dimension::Executor,
            category: FindingCategory::ExecutorLoss,
            impact_ms: None,
            summary: format!(
                "{} executor(s) removed during run",
                snapshot.executors.total_removed
            ),
            details: snapshot.executors.removed_reasons.clone(),
            linked_to: Vec::new(),
        });
    }
    rank_and_assign_ids(&mut findings);
    findings
}

fn diff_configs(baseline: &AppSnapshot, candidate: &AppSnapshot) -> (Vec<ConfigDelta>, usize) {
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(baseline.config.keys());
    keys.extend(candidate.config.keys());

    let mut diffs = Vec::new();
    let mut noise_hidden = 0usize;
    for key in keys {
        let a = baseline.config.get(key);
        let b = candidate.config.get(key);
        if a == b {
            continue;
        }
        if EPHEMERAL_CONFIG_KEYS.contains(&key.as_str()) {
            noise_hidden += 1;
            continue;
        }
        let kind = match (a, b) {
            (None, Some(_)) => ConfigChangeKind::Added,
            (Some(_), None) => ConfigChangeKind::Removed,
            (Some(_), Some(_)) => ConfigChangeKind::Modified,
            (None, None) => continue,
        };
        let perf = PERF_CONFIG_PREFIXES.iter().any(|p| key.starts_with(p));
        diffs.push(ConfigDelta {
            key: key.clone(),
            kind,
            before: a.cloned(),
            after: b.cloned(),
            performance_relevant: perf,
        });
    }
    (diffs, noise_hidden)
}

fn diff_sql_plans(baseline: &AppSnapshot, candidate: &AppSnapshot) -> Vec<SqlPlanDelta> {
    let align = align_sql_executions(&baseline.sql_executions, &candidate.sql_executions);
    let mut out = Vec::new();
    for m in align.matched {
        let a = &baseline.sql_executions[m.baseline_idx];
        let b = &candidate.sql_executions[m.candidate_idx];
        let duration_delta = ScalarDelta::compute(
            MetricId::WallTimeMs,
            a.duration_ms as f64,
            b.duration_ms as f64,
        );
        let bhj_before = a
            .join_strategies
            .iter()
            .filter(|j| j.as_str() == "BroadcastHashJoin")
            .count();
        let bhj_after = b
            .join_strategies
            .iter()
            .filter(|j| j.as_str() == "BroadcastHashJoin")
            .count();
        let shuffle_join_before = a
            .join_strategies
            .iter()
            .filter(|j| matches!(j.as_str(), "SortMergeJoin" | "ShuffledHashJoin"))
            .count();
        let shuffle_join_after = b
            .join_strategies
            .iter()
            .filter(|j| matches!(j.as_str(), "SortMergeJoin" | "ShuffledHashJoin"))
            .count();
        let bnlj_before = a
            .join_strategies
            .iter()
            .filter(|j| j.as_str() == "BroadcastNestedLoopJoin" || j.as_str() == "CartesianProduct")
            .count();
        let bnlj_after = b
            .join_strategies
            .iter()
            .filter(|j| j.as_str() == "BroadcastNestedLoopJoin" || j.as_str() == "CartesianProduct")
            .count();
        let downgraded = (bhj_after < bhj_before && shuffle_join_after > shuffle_join_before)
            || bnlj_after > bnlj_before;
        let exchange_delta = b.exchange_count as i64 - a.exchange_count as i64;
        let native_changed = a.native_operators != b.native_operators
            || a.fallback_nodes != b.fallback_nodes
            || a.native_transitions != b.native_transitions
            || !b.fallback_reasons.is_empty();
        if downgraded
            || exchange_delta != 0
            || a.aqe_enabled != b.aqe_enabled
            || duration_delta.significant
            || native_changed
        {
            out.push(SqlPlanDelta {
                baseline_exec_id: a.execution_id,
                candidate_exec_id: b.execution_id,
                description: if !b.description.is_empty() {
                    b.description.clone()
                } else {
                    a.description.clone()
                },
                duration_delta,
                join_strategies_before: a.join_strategies.clone(),
                join_strategies_after: b.join_strategies.clone(),
                join_strategy_downgraded: downgraded,
                exchange_delta,
                aqe_before: a.aqe_enabled,
                aqe_after: b.aqe_enabled,
                native_operators_before: a.native_operators,
                native_operators_after: b.native_operators,
                fallback_nodes_before: a.fallback_nodes,
                fallback_nodes_after: b.fallback_nodes,
                native_transitions_before: a.native_transitions,
                native_transitions_after: b.native_transitions,
                fallback_reasons_after: b.fallback_reasons.clone(),
            });
        }
    }
    out
}

/// Detect straggler or unhealthy executors/hosts inside a single stage.
fn detect_straggler_hosts(stage: &crate::model::StageRecord) -> Vec<Finding> {
    if stage.host_stats.len() < 2 {
        return Vec::new();
    }
    let mut means: Vec<f64> = stage
        .host_stats
        .values()
        .filter(|h| h.tasks > 0)
        .map(|h| h.mean_duration_ms())
        .collect();
    if means.len() < 2 {
        return Vec::new();
    }
    means.sort_by(|a, b| a.total_cmp(b));
    let median_mean = means[means.len() / 2];
    let total_tasks: u64 = stage.host_stats.values().map(|h| h.tasks).sum();
    let total_fetch_wait: f64 = stage.host_stats.values().map(|h| h.fetch_wait_sum_ms).sum();
    let total_failed: u64 = stage.host_stats.values().map(|h| h.failed_tasks).sum();

    let mut out = Vec::new();
    for (key, h) in &stage.host_stats {
        let mut reasons = Vec::new();
        let mean_ms = h.mean_duration_ms();
        let slow_node = median_mean > 0.0 && mean_ms >= median_mean * 2.5 && mean_ms >= 1_000.0;
        if slow_node {
            reasons.push(format!(
                "mean task duration {} is {:.1}x cluster median ({})",
                format_duration_ms(mean_ms),
                mean_ms / median_mean,
                format_duration_ms(median_mean)
            ));
        }
        let task_share = if total_tasks > 0 {
            (h.tasks as f64) / (total_tasks as f64)
        } else {
            0.0
        };
        let fetch_share = if total_fetch_wait >= 2_000.0 {
            h.fetch_wait_sum_ms / total_fetch_wait
        } else {
            0.0
        };
        if fetch_share >= 0.50 && task_share <= 0.35 {
            reasons.push(format!(
                "concentrated {:.0}% of shuffle fetch wait ({}) on {:.0}% of tasks",
                fetch_share * 100.0,
                format_duration_ms(h.fetch_wait_sum_ms),
                task_share * 100.0
            ));
        }
        let fail_concentrated = h.failed_tasks >= 2
            && total_failed > 0
            && (h.failed_tasks as f64 / total_failed as f64) >= 0.5;
        if fail_concentrated {
            reasons.push(format!(
                "concentrated {}/{} failed tasks",
                h.failed_tasks, total_failed
            ));
        }
        if !reasons.is_empty() {
            out.push(Finding {
                id: String::new(),
                severity: if fail_concentrated || mean_ms >= median_mean * 5.0 {
                    Severity::Critical
                } else {
                    Severity::High
                },
                dimension: Dimension::Executor,
                category: FindingCategory::StragglerNode,
                impact_ms: Some((h.duration_max_ms - median_mean).max(0.0).round() as i64),
                summary: format!(
                    "Straggler node {} in Stage {} ({})",
                    key, stage.stage_id, stage.name
                ),
                details: reasons,
                linked_to: Vec::new(),
            });
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_findings(
    _baseline_engine: crate::model::ExecutionEngine,
    candidate_engine: crate::model::ExecutionEngine,
    cross_engine: bool,
    config_diffs: &[ConfigDelta],
    sql_plan_diffs: &[SqlPlanDelta],
    stage_diffs: &[StageDelta],
    matched_stage_pairs: &[(&crate::model::StageRecord, &crate::model::StageRecord)],
    only_cand_stages: &[&crate::model::StageRecord],
    cand_cp: Option<&crate::critical_path::CriticalPath>,
    executor_diff: &ExecutorDelta,
    wall_delta: &ScalarDelta,
    exec_run_delta: &ScalarDelta,
    volume_normalized_cost_rel: Option<f64>,
) -> Vec<Finding> {
    let mut tagged: Vec<(Option<u64>, Finding)> = Vec::new();

    // Config finding (grouped if any performance-relevant config changed)
    let perf_configs: Vec<&ConfigDelta> = config_diffs
        .iter()
        .filter(|c| c.performance_relevant)
        .collect();
    if !perf_configs.is_empty() {
        let details = perf_configs
            .iter()
            .map(|c| {
                format!(
                    "{}: {} -> {}",
                    c.key,
                    c.before.as_deref().unwrap_or("<unset>"),
                    c.after.as_deref().unwrap_or("<unset>")
                )
            })
            .collect();
        tagged.push((
            None,
            Finding {
                id: String::new(),
                severity: Severity::Info,
                dimension: Dimension::Config,
                category: FindingCategory::ConfigChange,
                impact_ms: None,
                summary: format!(
                    "{} performance-relevant Spark config change(s)",
                    perf_configs.len()
                ),
                details,
                linked_to: Vec::new(),
            },
        ));
    }

    // SQL plan regressions & Native Accelerator (Gluten / Comet) fallback regressions
    for p in sql_plan_diffs {
        let exchange_reg = !cross_engine && p.exchange_delta > 0;
        if p.join_strategy_downgraded || exchange_reg || (p.aqe_before && !p.aqe_after) {
            let mut details = Vec::new();
            if p.join_strategy_downgraded {
                details.push(format!(
                    "joins: {}",
                    format_join_summary(&p.join_strategies_before, &p.join_strategies_after)
                ));
            }
            if exchange_reg {
                details.push(format!("exchanges delta: {:+}", p.exchange_delta));
            }
            if p.aqe_before && !p.aqe_after {
                details.push("AQE disabled in candidate plan".to_string());
            }
            tagged.push((
                Some(p.candidate_exec_id),
                Finding {
                    id: String::new(),
                    severity: if p.join_strategy_downgraded {
                        Severity::High
                    } else {
                        Severity::Warn
                    },
                    dimension: Dimension::SqlPlan,
                    category: FindingCategory::PlanRegression,
                    impact_ms: Some(p.duration_delta.abs_delta.round() as i64),
                    summary: format!(
                        "SQL #{} -> #{} ({}) physical plan regression",
                        p.baseline_exec_id, p.candidate_exec_id, p.description
                    ),
                    details,
                    linked_to: Vec::new(),
                },
            ));
        }

        if candidate_engine.is_native() {
            let total_fallback = p.native_operators_after == 0
                && (p.fallback_nodes_after > 0 || p.duration_delta.abs_delta >= 0.0);
            let more_fallbacks = p.fallback_nodes_after > p.fallback_nodes_before
                || p.native_transitions_after > p.native_transitions_before;
            let cross_engine_slow_with_fallback = cross_engine
                && p.duration_delta.abs_delta > 0.0
                && (p.fallback_nodes_after > 0 || p.native_transitions_after > 0);

            if total_fallback || more_fallbacks || cross_engine_slow_with_fallback {
                let mut details = vec![format!(
                    "engine: {} | native_ops: {} -> {} | fallback_nodes: {} -> {} | native_transitions: {} -> {}",
                    candidate_engine.as_str(),
                    p.native_operators_before,
                    p.native_operators_after,
                    p.fallback_nodes_before,
                    p.fallback_nodes_after,
                    p.native_transitions_before,
                    p.native_transitions_after
                )];
                if p.fallback_reasons_after.is_empty() {
                    if candidate_engine == crate::model::ExecutionEngine::Comet {
                        details.push(
                            "fallback reasons unavailable in event log (on Spark 4+, enable spark.sql.extendedExplainProviders=org.apache.comet.ExtendedExplainInfo)"
                                .to_string(),
                        );
                    }
                } else {
                    for r in p.fallback_reasons_after.iter().take(5) {
                        details.push(format!("fallback_reason: {r}"));
                    }
                }
                tagged.push((
                    Some(p.candidate_exec_id),
                    Finding {
                        id: String::new(),
                        severity: if total_fallback || p.duration_delta.abs_delta > 0.0 {
                            Severity::High
                        } else {
                            Severity::Warn
                        },
                        dimension: Dimension::SqlPlan,
                        category: FindingCategory::NativeFallback,
                        impact_ms: Some(p.duration_delta.abs_delta.round() as i64),
                        summary: format!(
                            "SQL #{} -> #{} ({}) native fallback on {}",
                            p.baseline_exec_id,
                            p.candidate_exec_id,
                            p.description,
                            candidate_engine.as_str()
                        ),
                        details,
                        linked_to: Vec::new(),
                    },
                ));
            }
        }
    }

    // Stage regressions (skew, spill, GC, task failures, wall-time regression)
    for st in stage_diffs {
        let wall_reg = st.wall_time_delta.significant && st.wall_time_delta.abs_delta > 0.0;
        let spill = st
            .metrics
            .iter()
            .find(|m| m.metric == MetricId::DiskSpillBytes && m.sum.abs_delta > 0.0);
        let dur = st
            .metrics
            .iter()
            .find(|m| m.metric == MetricId::TaskDurationMs);
        // In cross-engine mode (e.g. Vanilla -> Gluten/Comet), suppress misleading JVM-only GC alerts.
        let gc = if cross_engine {
            None
        } else {
            st.metrics
                .iter()
                .find(|m| m.metric == MetricId::JvmGcTimeMs && m.sum.abs_delta > 0.0)
        };
        let skew_reg =
            dur.is_some_and(|d| d.skew_after >= 3.0 && d.skew_after > d.skew_before * 1.5);
        let new_failures = st.failed_tasks_after > st.failed_tasks_before;

        if !(wall_reg || spill.is_some() || skew_reg || gc.is_some() || new_failures) {
            continue;
        }

        let category = if skew_reg {
            FindingCategory::Skew
        } else if spill.is_some() {
            FindingCategory::Spill
        } else if new_failures {
            FindingCategory::TaskFailures
        } else if gc.is_some() {
            FindingCategory::GcPressure
        } else {
            FindingCategory::StageRegression
        };

        let severity = if (wall_reg && st.wall_time_delta.rel_delta.unwrap_or(0.0) >= 0.5)
            || spill.is_some_and(|s| s.sum.after >= 100.0 * 1024.0 * 1024.0)
            || skew_reg
            || new_failures
        {
            Severity::Critical
        } else if wall_reg || spill.is_some() {
            Severity::High
        } else {
            Severity::Warn
        };

        let mut details = Vec::new();
        if st.on_critical_path {
            if let Some(share) = st.critical_path_share_pct {
                details.push(format!(
                    "critical_path: yes ({share:.1}% of critical-path delta)"
                ));
            } else {
                details.push("critical_path: yes".to_string());
            }
        }
        if st.wall_time_delta.significant {
            details.push(format!(
                "wall_time: {} -> {} ({:+.1}%)",
                format_duration_ms(st.wall_time_delta.before),
                format_duration_ms(st.wall_time_delta.after),
                st.wall_time_delta.rel_delta.unwrap_or(0.0) * 100.0
            ));
        }
        if let Some(d) = dur {
            details.push(format!(
                "task_duration: p50 {} -> {}, p99 {} -> {}, skew {:.1}x -> {:.1}x",
                format_duration_ms(d.p50.before),
                format_duration_ms(d.p50.after),
                format_duration_ms(d.p99.before),
                format_duration_ms(d.p99.after),
                d.skew_before,
                d.skew_after
            ));
        }
        if let Some(sp) = spill {
            details.push(format!(
                "disk_spill: {} -> {}",
                format_bytes(sp.sum.before),
                format_bytes(sp.sum.after)
            ));
        }
        if let Some(g) = gc {
            details.push(format!(
                "jvm_gc_time: {} -> {}",
                format_duration_ms(g.sum.before),
                format_duration_ms(g.sum.after)
            ));
        }
        if new_failures {
            details.push(format!(
                "failed_tasks: {} -> {}",
                st.failed_tasks_before, st.failed_tasks_after
            ));
        }

        tagged.push((
            st.candidate_sql_execution_id,
            Finding {
                id: String::new(),
                severity,
                dimension: Dimension::Stage,
                category,
                impact_ms: Some(st.wall_time_delta.abs_delta.round() as i64),
                summary: format!(
                    "Stage {} -> {} \"{}\" (match {:.2})",
                    st.baseline_stage_id, st.candidate_stage_id, st.name, st.match_confidence
                ),
                details,
                linked_to: Vec::new(),
            },
        ));
    }

    // Newly introduced expensive candidate stages (e.g. extra shuffle/join added in candidate)
    for st in only_cand_stages {
        let spill = st.metric_sum(MetricId::DiskSpillBytes);
        if st.wall_time_ms >= 2_000 || st.failed_tasks > 0 || spill >= 50.0 * 1024.0 * 1024.0 {
            let on_cp = cand_cp.is_some_and(|cp| cp.stage_ids.contains(&st.stage_id));
            let mut details = vec![format!(
                "wall_time: {} | tasks: {} (failed: {})",
                format_duration_ms(st.wall_time_ms as f64),
                st.num_tasks,
                st.failed_tasks
            )];
            if on_cp {
                details.push("critical_path: yes".to_string());
            }
            if spill > 0.0 {
                details.push(format!("disk_spill: {}", format_bytes(spill)));
            }
            tagged.push((
                st.sql_execution_id,
                Finding {
                    id: String::new(),
                    severity: if st.failed_tasks > 0 || (on_cp && st.wall_time_ms >= 10_000) {
                        Severity::Critical
                    } else {
                        Severity::High
                    },
                    dimension: Dimension::Stage,
                    category: FindingCategory::NewStage,
                    impact_ms: Some(st.wall_time_ms as i64),
                    summary: format!(
                        "New unmatched Stage {} \"{}\" added in candidate",
                        st.stage_id, st.name
                    ),
                    details,
                    linked_to: Vec::new(),
                },
            ));
        }
    }

    // Per-stage NEW straggler host/executor detection in candidate
    for &(sa, sb) in matched_stage_pairs {
        let base_stragglers: BTreeSet<String> = detect_straggler_hosts(sa)
            .into_iter()
            .map(|f| {
                f.summary
                    .split(" in Stage ")
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        for f in detect_straggler_hosts(sb) {
            let node_prefix = f.summary.split(" in Stage ").next().unwrap_or("");
            if !base_stragglers.contains(node_prefix) {
                tagged.push((sb.sql_execution_id, f));
            }
        }
    }
    for st in only_cand_stages {
        for f in detect_straggler_hosts(st) {
            tagged.push((st.sql_execution_id, f));
        }
    }

    // Application-level Cost (Core-Time) regression (catches runs whose wall time stayed flat via larger clusters)
    let cost_rel = exec_run_delta.rel_delta.unwrap_or(0.0);
    let norm_cost_regressed = volume_normalized_cost_rel.is_none_or(|r| r >= 0.15);
    if exec_run_delta.significant && cost_rel >= 0.15 && norm_cost_regressed {
        let mut details = vec![format!(
            "total_executor_run_time: {} -> {} ({:+.1}%)",
            format_duration_ms(exec_run_delta.before),
            format_duration_ms(exec_run_delta.after),
            cost_rel * 100.0
        )];
        if let Some(nr) = volume_normalized_cost_rel {
            details.push(format!("volume_normalized_cost: {:+.1}%", nr * 100.0));
        }
        tagged.push((
            None,
            Finding {
                id: String::new(),
                severity: if cost_rel >= 0.50 {
                    Severity::Critical
                } else {
                    Severity::High
                },
                dimension: Dimension::Executor,
                category: FindingCategory::CostRegression,
                impact_ms: Some(exec_run_delta.abs_delta.round() as i64),
                summary: format!(
                    "Compute cost (executor core-time) increased by {:+.1}%",
                    cost_rel * 100.0
                ),
                details,
                linked_to: Vec::new(),
            },
        ));
    }

    // Executor loss / resource shrinkage (detect native container-kill OOM ExitCode 137 on Gluten/Comet)
    let container_oom = executor_diff.new_removed_reasons.iter().any(|r| {
        let rl = r.to_ascii_lowercase();
        rl.contains("137") || rl.contains("oomkilled") || rl.contains("exceeding memory")
    });
    let cores_regressed = executor_diff.cores_delta < 0 && wall_delta.abs_delta >= 0.0;
    if executor_diff.removed_delta > 0 || cores_regressed || container_oom {
        let mut details = Vec::new();
        if executor_diff.removed_delta > 0 {
            details.push(format!(
                "removed_executors delta: +{}",
                executor_diff.removed_delta
            ));
        }
        if container_oom && candidate_engine.is_native() {
            details.push(
                "suspected native off-heap OOM (container killed / ExitCode 137): check spark.executor.memoryOverhead and spark.memory.offHeap.size"
                    .to_string(),
            );
        }
        if cores_regressed {
            details.push(format!("total_cores delta: {}", executor_diff.cores_delta));
        }
        tagged.push((
            None,
            Finding {
                id: String::new(),
                severity: if container_oom {
                    Severity::Critical
                } else if executor_diff.removed_delta > 0 {
                    Severity::High
                } else {
                    Severity::Warn
                },
                dimension: Dimension::Executor,
                category: FindingCategory::ExecutorLoss,
                impact_ms: None,
                summary: if container_oom && candidate_engine.is_native() {
                    format!(
                        "Native off-heap OOM / container kill on {}",
                        candidate_engine.as_str()
                    )
                } else {
                    "Executor capacity decreased or executor loss increased".to_string()
                },
                details,
                linked_to: Vec::new(),
            },
        ));
    }

    tagged.sort_by(|(_, a), (_, b)| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| {
                b.impact_ms
                    .unwrap_or(0)
                    .unsigned_abs()
                    .cmp(&a.impact_ms.unwrap_or(0).unsigned_abs())
            })
            .then_with(|| a.summary.cmp(&b.summary))
    });
    for (idx, (_, f)) in tagged.iter_mut().enumerate() {
        f.id = format!("F{}", idx + 1);
    }

    // Precise causal linking: link Stage findings ONLY to SqlPlan findings sharing the same
    // `candidate_sql_execution_id`, plus global performance-relevant ConfigChange findings.
    let plan_by_sql: std::collections::HashMap<u64, Vec<String>> = {
        let mut m: std::collections::HashMap<u64, Vec<String>> = std::collections::HashMap::new();
        for (sql_id, f) in &tagged {
            if f.dimension == Dimension::SqlPlan {
                if let Some(id) = sql_id {
                    m.entry(*id).or_default().push(f.id.clone());
                }
            }
        }
        m
    };
    let cfg_ids: Vec<String> = tagged
        .iter()
        .filter(|(_, f)| f.dimension == Dimension::Config)
        .map(|(_, f)| f.id.clone())
        .collect();

    let mut findings = Vec::with_capacity(tagged.len());
    for (sql_id, mut f) in tagged {
        if f.dimension == Dimension::Stage {
            if let Some(id) = sql_id {
                if let Some(pids) = plan_by_sql.get(&id) {
                    f.linked_to.extend(pids.iter().cloned());
                }
            }
            f.linked_to.extend(cfg_ids.iter().cloned());
        } else if f.dimension == Dimension::SqlPlan {
            f.linked_to.extend(cfg_ids.iter().cloned());
        }
        findings.push(f);
    }

    findings
}

fn format_join_summary(before: &[String], after: &[String]) -> String {
    let mut counts_a: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    let mut counts_b: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for j in before {
        *counts_a.entry(j.as_str()).or_default() += 1;
        keys.insert(j.as_str());
    }
    for j in after {
        *counts_b.entry(j.as_str()).or_default() += 1;
        keys.insert(j.as_str());
    }
    keys.into_iter()
        .filter_map(|k| {
            let a = counts_a.get(k).copied().unwrap_or(0);
            let b = counts_b.get(k).copied().unwrap_or(0);
            (a != b).then(|| format!("{k} {a} -> {b}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn rank_and_assign_ids(findings: &mut [Finding]) {
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| {
                b.impact_ms
                    .unwrap_or(0)
                    .unsigned_abs()
                    .cmp(&a.impact_ms.unwrap_or(0).unsigned_abs())
            })
            .then_with(|| a.summary.cmp(&b.summary))
    });
    for (idx, f) in findings.iter_mut().enumerate() {
        f.id = format!("F{}", idx + 1);
    }
}

fn determine_verdict(
    wall: &ScalarDelta,
    input: &ScalarDelta,
    norm_wall_rel: Option<f64>,
    findings: &[Finding],
) -> Verdict {
    let has_severe = findings
        .iter()
        .any(|f| matches!(f.severity, Severity::Critical | Severity::High));
    if wall.significant && wall.abs_delta > 0.0 {
        if let Some(nr) = norm_wall_rel {
            if input.significant && input.abs_delta > 0.0 && nr < 0.05 && !has_severe {
                return Verdict::VolumeGrowth;
            }
        }
        return Verdict::Regression;
    }
    if has_severe {
        return Verdict::Regression;
    }
    if wall.significant && wall.abs_delta < 0.0 {
        return Verdict::Improved;
    }
    Verdict::Unchanged
}
