//! Dumb renderers over `DiffReport` and `Finding` — zero business logic.

use std::fmt::Write;

use anyhow::Result;
use spark_core::diff::{DiffReport, Finding, Severity};
use spark_core::metric::{format_bytes, format_duration_ms, format_signed_delta, Unit};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OutputFormat {
    Compact,
    Json,
    Md,
}

fn severity_tag(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "CRITICAL",
        Severity::High => "HIGH",
        Severity::Warn => "WARN",
        Severity::Info => "INFO",
    }
}

pub fn render_diff(
    report: &DiffReport,
    format: OutputFormat,
    top: usize,
    show_all_config: bool,
) -> Result<String> {
    match format {
        OutputFormat::Json => Ok(serde_json::to_string_pretty(report)?),
        OutputFormat::Compact | OutputFormat::Md => {
            Ok(render_compact_or_md(report, top, show_all_config))
        }
    }
}

fn spark_ver(ver: &str) -> &str {
    if ver.is_empty() {
        "unknown"
    } else {
        ver
    }
}

fn render_compact_or_md(report: &DiffReport, top: usize, show_all_config: bool) -> String {
    let mut out = String::new();
    let s = &report.summary;
    let _ = writeln!(
        out,
        "# Spark Diff Report (schema v{})",
        report.schema_version
    );
    let _ = writeln!(
        out,
        "Baseline : {} ({}, Spark {}, {}, {})",
        report.baseline.app_id,
        report.baseline.app_name,
        spark_ver(&report.baseline.spark_version),
        report.baseline.engine.as_str(),
        format_duration_ms(report.baseline.wall_time_ms as f64)
    );
    let _ = writeln!(
        out,
        "Candidate: {} ({}, Spark {}, {}, {})",
        report.candidate.app_id,
        report.candidate.app_name,
        spark_ver(&report.candidate.spark_version),
        report.candidate.engine.as_str(),
        format_duration_ms(report.candidate.wall_time_ms as f64)
    );
    if s.cross_engine {
        let _ = writeln!(
            out,
            "Mode     : Cross-Engine Diff ({} -> {}; JVM-only GC/exchange noise suppressed)",
            report.baseline.engine.as_str(),
            report.candidate.engine.as_str()
        );
    }

    let wall_pct = s
        .wall_time
        .rel_delta
        .map(|r| format!("{:+.1}%", r * 100.0))
        .unwrap_or_else(|| "n/a".to_string());
    let norm_str = s
        .volume_normalized_wall_rel
        .map(|r| format!(" | Volume-Normalized {:+.1}%", r * 100.0))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "Verdict  : {:?} | Wall Time {} ({}){}",
        s.verdict,
        wall_pct,
        format_signed_delta(Unit::DurationMs, s.wall_time.abs_delta),
        norm_str
    );
    if let Some(ref cost) = s.total_executor_run_time {
        if cost.before > 0.0 || cost.after > 0.0 {
            let cost_pct = cost
                .rel_delta
                .map(|r| format!("{:+.1}%", r * 100.0))
                .unwrap_or_else(|| "n/a".to_string());
            let norm_cost = s
                .volume_normalized_cost_rel
                .map(|r| format!(" | Norm-Cost {:+.1}%", r * 100.0))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "Cost     : Core-Time {} -> {} ({}){}",
                format_duration_ms(cost.before),
                format_duration_ms(cost.after),
                cost_pct,
                norm_cost
            );
        }
    }
    let _ = writeln!(
        out,
        "Stages   : {} matched, {} only-baseline, {} only-candidate | Disk Spill {} -> {} | Shuffle Write {} -> {}",
        s.matched_stages,
        s.only_baseline_stages,
        s.only_candidate_stages,
        format_bytes(s.total_disk_spill.before),
        format_bytes(s.total_disk_spill.after),
        format_bytes(s.total_shuffle_write.before),
        format_bytes(s.total_shuffle_write.after),
    );

    let _ = writeln!(
        out,
        "\n## Top Findings (showing up to {top} of {})",
        report.findings.len()
    );
    if report.findings.is_empty() {
        let _ = writeln!(
            out,
            "No significant regressions or performance findings detected."
        );
    } else {
        for f in report.findings.iter().take(top) {
            render_finding(&mut out, f);
        }
    }

    if show_all_config && !report.config_diffs.is_empty() {
        let _ = writeln!(
            out,
            "\n## Config Diffs ({} shown, {} ephemeral hidden)",
            report.config_diffs.len(),
            s.noise_config_changes_hidden
        );
        for c in &report.config_diffs {
            let tag = if c.performance_relevant {
                "[PERF]"
            } else {
                "      "
            };
            let _ = writeln!(
                out,
                "  {tag} {}: {} -> {}",
                c.key,
                c.before.as_deref().unwrap_or("<unset>"),
                c.after.as_deref().unwrap_or("<unset>")
            );
        }
    }

    out
}

pub fn render_findings_list(findings: &[Finding], format: OutputFormat) -> Result<String> {
    match format {
        OutputFormat::Json => Ok(serde_json::to_string_pretty(findings)?),
        OutputFormat::Compact | OutputFormat::Md => {
            let mut out = String::new();
            if findings.is_empty() {
                let _ = writeln!(out, "No findings detected.");
            } else {
                for f in findings {
                    render_finding(&mut out, f);
                }
            }
            Ok(out)
        }
    }
}

fn render_finding(out: &mut String, f: &Finding) {
    let impact = f
        .impact_ms
        .map(|ms| {
            format!(
                " | impact {}",
                format_signed_delta(Unit::DurationMs, ms as f64)
            )
        })
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "[{}] {:8} | {:?}/{:?}{} | {}",
        f.id,
        severity_tag(f.severity),
        f.dimension,
        f.category,
        impact,
        f.summary
    );
    for d in &f.details {
        let _ = writeln!(out, "     - {d}");
    }
    if !f.linked_to.is_empty() {
        let _ = writeln!(out, "     - linked_to: [{}]", f.linked_to.join(", "));
    }
}
