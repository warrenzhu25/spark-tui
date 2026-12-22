//! Canonical IR (`AppSnapshot`) shared across all ingestion sources, diff passes,
//! causal attribution rules, and renderers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::metric::MetricId;

/// Bounded-memory distribution sketch for task-level metrics.
///
/// Keeps exact samples up to `MAX_SAMPLES` (covering almost all stages exactly),
/// then switches to deterministic stride-based downsampling while maintaining exact
/// `count`, `min`, `max`, and `sum` in O(1) extra memory per task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistSketch {
    pub count: u64,
    pub min: f64,
    pub max: f64,
    pub sum: f64,
    samples: Vec<f64>,
    stride: u64,
}

impl Default for DistSketch {
    fn default() -> Self {
        Self::new()
    }
}

impl DistSketch {
    pub const MAX_SAMPLES: usize = 4096;

    pub fn new() -> Self {
        Self {
            count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            sum: 0.0,
            samples: Vec::new(),
            stride: 1,
        }
    }

    pub fn add(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let idx = self.count;
        self.count += 1;
        if value < self.min {
            self.min = value;
        }
        if value > self.max {
            self.max = value;
        }
        self.sum += value;

        if idx.is_multiple_of(self.stride) {
            if self.samples.len() >= Self::MAX_SAMPLES {
                // Halve the reservoir deterministically and double the stride.
                let mut compacted = Vec::with_capacity(Self::MAX_SAMPLES / 2 + 1);
                for (i, &v) in self.samples.iter().enumerate() {
                    if i % 2 == 0 {
                        compacted.push(v);
                    }
                }
                self.samples = compacted;
                self.stride *= 2;
            }
            if idx.is_multiple_of(self.stride) {
                self.samples.push(value);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / (self.count as f64)
        }
    }

    pub fn quantile(&self, q: f64) -> f64 {
        if self.count == 0 || self.samples.is_empty() {
            return 0.0;
        }
        let mut sorted = self.samples.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let q = q.clamp(0.0, 1.0);
        let pos = q * ((sorted.len() - 1) as f64);
        let lo = pos.floor() as usize;
        let hi = pos.ceil() as usize;
        if lo == hi {
            sorted[lo]
        } else {
            let frac = pos - (lo as f64);
            sorted[lo] * (1.0 - frac) + sorted[hi] * frac
        }
    }

    pub fn p50(&self) -> f64 {
        self.quantile(0.50)
    }

    pub fn p95(&self) -> f64 {
        self.quantile(0.95)
    }

    pub fn p99(&self) -> f64 {
        self.quantile(0.99)
    }

    /// Skew ratio (`max / p50`). Returns 1.0 when `p50 <= 0`.
    pub fn skew_ratio(&self) -> f64 {
        let p50 = self.p50();
        if self.count <= 1 || p50 <= f64::EPSILON {
            1.0
        } else {
            self.max / p50
        }
    }
}

/// Capabilities present in an `AppSnapshot` so downstream diff passes degrade gracefully.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Capabilities {
    pub has_config: bool,
    pub has_jobs_and_stages: bool,
    pub has_task_distributions: bool,
    pub has_sql_plans: bool,
    pub has_executor_timeline: bool,
}

/// Detected Spark execution engine (Vanilla Spark vs native vectorized accelerators).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEngine {
    #[default]
    VanillaSpark,
    GlutenVelox,
    GlutenClickHouse,
    GlutenUnknown,
    Comet,
}

impl ExecutionEngine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VanillaSpark => "Vanilla Spark",
            Self::GlutenVelox => "Apache Gluten (Velox)",
            Self::GlutenClickHouse => "Apache Gluten (ClickHouse)",
            Self::GlutenUnknown => "Apache Gluten",
            Self::Comet => "Apache DataFusion Comet",
        }
    }

    pub const fn is_native(self) -> bool {
        !matches!(self, Self::VanillaSpark)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppMeta {
    pub app_id: String,
    pub app_name: String,
    pub spark_version: String,
    #[serde(default)]
    pub engine: ExecutionEngine,
    #[serde(default)]
    pub engine_version: Option<String>,
    pub user: String,
    pub start_time_ms: i64,
    pub end_time_ms: Option<i64>,
    pub wall_time_ms: u64,
    pub source_uri: String,
    pub skipped_lines: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobRecord {
    pub job_id: u64,
    pub stage_ids: Vec<u64>,
    pub submission_time_ms: i64,
    pub completion_time_ms: Option<i64>,
    pub duration_ms: u64,
    pub succeeded: bool,
    pub sql_execution_id: Option<u64>,
}

/// Bounded per-executor/host rollup inside a stage for straggler-node attribution.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HostStageStats {
    pub executor_id: String,
    pub host: String,
    pub tasks: u64,
    pub failed_tasks: u64,
    pub duration_sum_ms: f64,
    pub duration_max_ms: f64,
    pub fetch_wait_sum_ms: f64,
    pub disk_spill_bytes: f64,
}

impl HostStageStats {
    pub fn mean_duration_ms(&self) -> f64 {
        if self.tasks == 0 {
            0.0
        } else {
            self.duration_sum_ms / (self.tasks as f64)
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StageRecord {
    pub stage_id: u64,
    pub attempt_id: u64,
    pub name: String,
    pub details: String,
    pub parent_ids: Vec<u64>,
    pub rdd_names: Vec<String>,
    pub num_tasks: u64,
    pub completed_tasks: u64,
    pub failed_tasks: u64,
    pub submission_time_ms: Option<i64>,
    pub completion_time_ms: Option<i64>,
    pub wall_time_ms: u64,
    pub failed: bool,
    pub failure_reason: Option<String>,
    pub sql_execution_id: Option<u64>,
    pub metrics: BTreeMap<MetricId, DistSketch>,
    #[serde(default)]
    pub host_stats: BTreeMap<String, HostStageStats>,
}

impl StageRecord {
    pub fn metric_sum(&self, id: MetricId) -> f64 {
        self.metrics.get(&id).map(|s| s.sum).unwrap_or(0.0)
    }

    pub fn metric_sketch(&self, id: MetricId) -> Option<&DistSketch> {
        self.metrics.get(&id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SqlExecutionRecord {
    pub execution_id: u64,
    pub description: String,
    pub physical_plan_description: String,
    pub start_time_ms: i64,
    pub end_time_ms: Option<i64>,
    pub duration_ms: u64,
    /// Ordered sequence of canonical physical operator names (e.g. `BroadcastHashJoin`, `Exchange`).
    pub operators: Vec<String>,
    /// Canonical join operators extracted in order (Gluten/Comet transformers normalized).
    pub join_strategies: Vec<String>,
    /// Number of Exchange (shuffle/broadcast/columnar) operators in the final physical plan.
    pub exchange_count: usize,
    /// Whether AQE (`AdaptiveSparkPlan`) was observed in the plan.
    pub aqe_enabled: bool,
    /// Count of native vectorized operators (Gluten `*ExecTransformer` / Comet `Comet*`).
    #[serde(default)]
    pub native_operators: usize,
    /// Count of fallback nodes reported by `GlutenPlanFallbackEvent` (when present).
    #[serde(default)]
    pub fallback_nodes: usize,
    /// Count of native-boundary columnar/row transitions (`VeloxColumnarToRow`, `CometColumnarToRow`, etc.).
    #[serde(default)]
    pub native_transitions: usize,
    /// Deduplicated fallback reasons extracted from `GlutenPlanFallbackEvent` or Comet explain info.
    #[serde(default)]
    pub fallback_reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorTimelineSummary {
    pub total_added: u64,
    pub total_removed: u64,
    pub max_concurrent_executors: u64,
    pub total_cores: u64,
    pub removed_reasons: Vec<String>,
}

/// Canonical, source-agnostic representation of a single Spark application run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AppSnapshot {
    pub schema_version: u32,
    pub meta: AppMeta,
    pub capabilities: Capabilities,
    pub config: BTreeMap<String, String>,
    pub jobs: Vec<JobRecord>,
    pub stages: Vec<StageRecord>,
    pub sql_executions: Vec<SqlExecutionRecord>,
    pub executors: ExecutorTimelineSummary,
}

impl AppSnapshot {
    pub const CURRENT_SCHEMA_VERSION: u32 = 1;

    pub fn total_input_bytes(&self) -> f64 {
        self.stages
            .iter()
            .map(|s| s.metric_sum(MetricId::InputBytes))
            .sum()
    }

    pub fn total_input_records(&self) -> f64 {
        self.stages
            .iter()
            .map(|s| s.metric_sum(MetricId::InputRecords))
            .sum()
    }

    pub fn total_metric_sum(&self, id: MetricId) -> f64 {
        match id {
            MetricId::WallTimeMs => self.meta.wall_time_ms as f64,
            MetricId::TaskFailureCount => self.stages.iter().map(|s| s.failed_tasks as f64).sum(),
            _ => self.stages.iter().map(|s| s.metric_sum(id)).sum(),
        }
    }
}
