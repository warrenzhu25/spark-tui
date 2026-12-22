//! Policy evaluation for `spark-diff gate` CI/CD regression checks.

use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use spark_core::diff::DiffReport;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatePolicy {
    #[serde(default)]
    pub thresholds: Thresholds,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thresholds {
    #[serde(default = "default_wall_pct")]
    pub max_wall_time_regression_pct: f64,
    #[serde(default = "default_spill_gb")]
    pub max_new_disk_spill_gb: f64,
    #[serde(default = "default_true")]
    pub fail_on_join_strategy_downgrade: bool,
    #[serde(default = "default_true")]
    pub fail_on_new_task_failures: bool,
}

fn default_wall_pct() -> f64 {
    15.0
}
fn default_spill_gb() -> f64 {
    5.0
}
fn default_true() -> bool {
    true
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            max_wall_time_regression_pct: default_wall_pct(),
            max_new_disk_spill_gb: default_spill_gb(),
            fail_on_join_strategy_downgrade: true,
            fail_on_new_task_failures: true,
        }
    }
}

impl GatePolicy {
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("Failed to read policy file {}", path.display()))?;
        let policy: Self = toml::from_str(&text)
            .with_context(|| format!("Failed to parse policy TOML {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        let t = &self.thresholds;
        if !t.max_wall_time_regression_pct.is_finite() || t.max_wall_time_regression_pct < 0.0 {
            bail!("max_wall_time_regression_pct must be a finite non-negative number");
        }
        if !t.max_new_disk_spill_gb.is_finite() || t.max_new_disk_spill_gb < 0.0 {
            bail!("max_new_disk_spill_gb must be a finite non-negative number");
        }
        Ok(())
    }

    pub fn evaluate(&self, report: &DiffReport) -> Vec<String> {
        let mut violations = Vec::new();
        let t = &self.thresholds;

        match report.summary.wall_time.rel_delta {
            Some(rel) => {
                let pct = rel * 100.0;
                if pct > t.max_wall_time_regression_pct {
                    violations.push(format!(
                        "Wall-time regression +{pct:.1}% exceeds budget {:.1}%",
                        t.max_wall_time_regression_pct
                    ));
                }
            }
            None => {
                violations.push(
                    "Baseline wall time is 0 (incomplete or missing timestamps); cannot verify regression budget"
                        .to_string(),
                );
            }
        }

        let new_spill_gb = report.summary.total_disk_spill.abs_delta / (1024.0 * 1024.0 * 1024.0);
        if new_spill_gb > t.max_new_disk_spill_gb {
            violations.push(format!(
                "New disk spill +{new_spill_gb:.2} GiB exceeds budget {:.2} GiB",
                t.max_new_disk_spill_gb
            ));
        }

        if t.fail_on_join_strategy_downgrade {
            for p in &report.sql_plan_diffs {
                if p.join_strategy_downgraded {
                    violations.push(format!(
                        "SQL #{} -> #{} join strategy downgraded ({:?} -> {:?})",
                        p.baseline_exec_id,
                        p.candidate_exec_id,
                        p.join_strategies_before,
                        p.join_strategies_after
                    ));
                }
            }
        }

        if t.fail_on_new_task_failures
            && report.summary.total_task_failures_after > report.summary.total_task_failures_before
        {
            violations.push(format!(
                "Candidate introduced new task failures ({} -> {})",
                report.summary.total_task_failures_before,
                report.summary.total_task_failures_after
            ));
        }

        violations
    }
}
