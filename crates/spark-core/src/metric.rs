//! Declarative metric registry — single source of truth for units, direction, noise floors,
//! and formatting across diffing, causal rules, and all renderers.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricId {
    WallTimeMs,
    TaskDurationMs,
    ExecutorRunTimeMs,
    ExecutorCpuTimeMs,
    JvmGcTimeMs,
    ShuffleReadBytes,
    ShuffleWriteBytes,
    ShuffleFetchWaitMs,
    InputBytes,
    InputRecords,
    OutputBytes,
    MemorySpillBytes,
    DiskSpillBytes,
    PeakExecutionMemoryBytes,
    TaskFailureCount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    DurationMs,
    Bytes,
    Count,
    Ratio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    LowerIsBetter,
    HigherIsBetter,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricSpec {
    pub id: MetricId,
    pub label: &'static str,
    pub unit: Unit,
    pub direction: Direction,
    /// Minimum relative delta (e.g. 0.05 = 5%) to be considered significant.
    pub noise_rel: f64,
    /// Minimum absolute delta to avoid flagging tiny baselines.
    pub noise_abs: f64,
}

pub const ALL_STAGE_METRICS: &[MetricId] = &[
    MetricId::TaskDurationMs,
    MetricId::ExecutorRunTimeMs,
    MetricId::ExecutorCpuTimeMs,
    MetricId::JvmGcTimeMs,
    MetricId::ShuffleReadBytes,
    MetricId::ShuffleWriteBytes,
    MetricId::ShuffleFetchWaitMs,
    MetricId::InputBytes,
    MetricId::InputRecords,
    MetricId::OutputBytes,
    MetricId::MemorySpillBytes,
    MetricId::DiskSpillBytes,
    MetricId::PeakExecutionMemoryBytes,
];

impl MetricId {
    pub const fn spec(self) -> MetricSpec {
        match self {
            MetricId::WallTimeMs => MetricSpec {
                id: self,
                label: "wall_time",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 500.0,
            },
            MetricId::TaskDurationMs => MetricSpec {
                id: self,
                label: "task_duration",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 200.0,
            },
            MetricId::ExecutorRunTimeMs => MetricSpec {
                id: self,
                label: "executor_run_time",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 200.0,
            },
            MetricId::ExecutorCpuTimeMs => MetricSpec {
                id: self,
                label: "executor_cpu_time",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 200.0,
            },
            MetricId::JvmGcTimeMs => MetricSpec {
                id: self,
                label: "jvm_gc_time",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.10,
                noise_abs: 100.0,
            },
            MetricId::ShuffleReadBytes => MetricSpec {
                id: self,
                label: "shuffle_read",
                unit: Unit::Bytes,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 1_048_576.0, // 1 MiB
            },
            MetricId::ShuffleWriteBytes => MetricSpec {
                id: self,
                label: "shuffle_write",
                unit: Unit::Bytes,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 1_048_576.0,
            },
            MetricId::ShuffleFetchWaitMs => MetricSpec {
                id: self,
                label: "shuffle_fetch_wait",
                unit: Unit::DurationMs,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.10,
                noise_abs: 100.0,
            },
            MetricId::InputBytes => MetricSpec {
                id: self,
                label: "input_bytes",
                unit: Unit::Bytes,
                direction: Direction::Neutral,
                noise_rel: 0.05,
                noise_abs: 1_048_576.0,
            },
            MetricId::InputRecords => MetricSpec {
                id: self,
                label: "input_records",
                unit: Unit::Count,
                direction: Direction::Neutral,
                noise_rel: 0.05,
                noise_abs: 1_000.0,
            },
            MetricId::OutputBytes => MetricSpec {
                id: self,
                label: "output_bytes",
                unit: Unit::Bytes,
                direction: Direction::Neutral,
                noise_rel: 0.05,
                noise_abs: 1_048_576.0,
            },
            MetricId::MemorySpillBytes => MetricSpec {
                id: self,
                label: "memory_spill",
                unit: Unit::Bytes,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.05,
                noise_abs: 1_048_576.0,
            },
            MetricId::DiskSpillBytes => MetricSpec {
                id: self,
                label: "disk_spill",
                unit: Unit::Bytes,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.01,
                noise_abs: 1.0, // Any newly appearing disk spill is worth noticing
            },
            MetricId::PeakExecutionMemoryBytes => MetricSpec {
                id: self,
                label: "peak_exec_mem",
                unit: Unit::Bytes,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.10,
                noise_abs: 16_777_216.0, // 16 MiB
            },
            MetricId::TaskFailureCount => MetricSpec {
                id: self,
                label: "task_failures",
                unit: Unit::Count,
                direction: Direction::LowerIsBetter,
                noise_rel: 0.0,
                noise_abs: 1.0,
            },
        }
    }

    pub fn is_significant(self, before: f64, after: f64) -> bool {
        let spec = self.spec();
        let abs_diff = (after - before).abs();
        if abs_diff < spec.noise_abs {
            return false;
        }
        if before.abs() < f64::EPSILON {
            return after.abs() >= spec.noise_abs;
        }
        let rel_diff = abs_diff / before.abs();
        rel_diff >= spec.noise_rel
    }

    pub fn is_regression(self, before: f64, after: f64) -> bool {
        if !self.is_significant(before, after) {
            return false;
        }
        match self.spec().direction {
            Direction::LowerIsBetter => after > before,
            Direction::HigherIsBetter => after < before,
            Direction::Neutral => false,
        }
    }
}

pub fn format_value(unit: Unit, val: f64) -> String {
    match unit {
        Unit::DurationMs => format_duration_ms(val),
        Unit::Bytes => format_bytes(val),
        Unit::Count => format_count(val),
        Unit::Ratio => format!("{val:.2}x"),
    }
}

pub fn format_signed_delta(unit: Unit, delta: f64) -> String {
    let sign = if delta > 0.0 {
        "+"
    } else if delta < 0.0 {
        "-"
    } else {
        ""
    };
    format!("{sign}{}", format_value(unit, delta.abs()))
}

pub fn format_duration_ms(ms: f64) -> String {
    let abs = ms.abs();
    if abs < 1_000.0 {
        format!("{:.0}ms", ms)
    } else if abs < 60_000.0 {
        format!("{:.2}s", ms / 1_000.0)
    } else if abs < 3_600_000.0 {
        let total_s = (abs / 1_000.0).round() as u64;
        let m = total_s / 60;
        let s = total_s % 60;
        let prefix = if ms < 0.0 { "-" } else { "" };
        format!("{prefix}{m}m {s}s")
    } else {
        let total_s = (abs / 1_000.0).round() as u64;
        let h = total_s / 3600;
        let m = (total_s % 3600) / 60;
        let prefix = if ms < 0.0 { "-" } else { "" };
        format!("{prefix}{h}h {m}m")
    }
}

pub fn format_bytes(bytes: f64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes.abs();
    let mut idx = 0;
    while v >= 1024.0 && idx + 1 < UNITS.len() {
        v /= 1024.0;
        idx += 1;
    }
    let prefix = if bytes < 0.0 { "-" } else { "" };
    if idx == 0 {
        format!("{prefix}{:.0} B", v)
    } else {
        format!("{prefix}{:.2} {}", v, UNITS[idx])
    }
}

pub fn format_count(val: f64) -> String {
    let abs = val.abs();
    let prefix = if val < 0.0 { "-" } else { "" };
    if abs >= 1_000_000_000.0 {
        format!("{prefix}{:.2}B", abs / 1_000_000_000.0)
    } else if abs >= 1_000_000.0 {
        format!("{prefix}{:.2}M", abs / 1_000_000.0)
    } else if abs >= 1_000.0 {
        format!("{prefix}{:.1}K", abs / 1_000.0)
    } else {
        format!("{prefix}{:.0}", abs)
    }
}
