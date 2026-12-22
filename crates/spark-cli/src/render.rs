//! Dumb renderers over `DiffReport` and `Finding` — compact, GFM Markdown, JSON, and offline HTML.

use std::fmt::Write;

use anyhow::Result;
use spark_core::diff::{DiffReport, Dimension, Finding, Severity};
use spark_core::metric::{format_bytes, format_duration_ms, format_signed_delta, Unit};

const HTML_TEMPLATE: &str = include_str!("report.html");

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OutputFormat {
    Compact,
    Json,
    Md,
    Html,
}

fn severity_tag(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "CRITICAL",
        Severity::High => "HIGH",
        Severity::Warn => "WARN",
        Severity::Info => "INFO",
    }
}

fn spark_ver(ver: &str) -> &str {
    if ver.is_empty() {
        "unknown"
    } else {
        ver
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
        OutputFormat::Compact => Ok(render_compact(report, top, show_all_config)),
        OutputFormat::Md => Ok(render_markdown(report, top, show_all_config)),
        OutputFormat::Html => render_html(report),
    }
}

pub fn render_html(report: &DiffReport) -> Result<String> {
    let raw_json = serde_json::to_string(report)?;
    // Prevent `</script>` breakout and JS line-separator issues when embedding JSON in `<script>`.
    let safe_json = raw_json
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(HTML_TEMPLATE.replace("__DIFF_REPORT_JSON__", &safe_json))
}

fn render_compact(report: &DiffReport, top: usize, show_all_config: bool) -> String {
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

/// Real GitHub Flavored Markdown renderer (tables + collapsible `<details>` blocks) for PR comments.
fn render_markdown(report: &DiffReport, top: usize, show_all_config: bool) -> String {
    let mut out = String::new();
    let s = &report.summary;
    let wall_pct = s
        .wall_time
        .rel_delta
        .map(|r| format!("{:+.1}%", r * 100.0))
        .unwrap_or_else(|| "n/a".to_string());

    let _ = writeln!(out, "### Spark Diff Report — **{:?}**\n", s.verdict);
    let _ = writeln!(out, "| Metric | Baseline | Candidate | Delta |");
    let _ = writeln!(out, "| :--- | ---: | ---: | ---: |");
    let _ = writeln!(
        out,
        "| **App** | `{}` ({}) | `{}` ({}) | {} |",
        report.baseline.app_id,
        report.baseline.engine.as_str(),
        report.candidate.app_id,
        report.candidate.engine.as_str(),
        if s.cross_engine {
            "Cross-Engine"
        } else {
            "Same Engine"
        }
    );
    let _ = writeln!(
        out,
        "| **Wall Time** | {} | {} | {} ({}) |",
        format_duration_ms(s.wall_time.before),
        format_duration_ms(s.wall_time.after),
        format_signed_delta(Unit::DurationMs, s.wall_time.abs_delta),
        wall_pct
    );
    if let Some(ref cost) = s.total_executor_run_time {
        if cost.before > 0.0 || cost.after > 0.0 {
            let cost_pct = cost
                .rel_delta
                .map(|r| format!("{:+.1}%", r * 100.0))
                .unwrap_or_else(|| "n/a".to_string());
            let _ = writeln!(
                out,
                "| **Core-Time Cost** | {} | {} | {} ({}) |",
                format_duration_ms(cost.before),
                format_duration_ms(cost.after),
                format_signed_delta(Unit::DurationMs, cost.abs_delta),
                cost_pct
            );
        }
    }
    let _ = writeln!(
        out,
        "| **Disk Spill** | {} | {} | {} |",
        format_bytes(s.total_disk_spill.before),
        format_bytes(s.total_disk_spill.after),
        format_signed_delta(Unit::Bytes, s.total_disk_spill.abs_delta)
    );
    let _ = writeln!(
        out,
        "| **Shuffle Write** | {} | {} | {} |",
        format_bytes(s.total_shuffle_write.before),
        format_bytes(s.total_shuffle_write.after),
        format_signed_delta(Unit::Bytes, s.total_shuffle_write.abs_delta)
    );
    let _ = writeln!(
        out,
        "| **Stages** | {} matched, {} only-base | {} only-cand | — |\n",
        s.matched_stages, s.only_baseline_stages, s.only_candidate_stages
    );

    let _ = writeln!(
        out,
        "#### Top Findings (showing up to {top} of {})\n",
        report.findings.len()
    );
    if report.findings.is_empty() {
        let _ = writeln!(
            out,
            "_No significant regressions or performance findings detected._"
        );
    } else {
        let _ = writeln!(out, "| ID | Severity | Category | Impact | Summary |");
        let _ = writeln!(out, "| :--- | :--- | :--- | ---: | :--- |");
        for f in report.findings.iter().take(top) {
            let impact = f
                .impact_ms
                .map(|ms| format_signed_delta(Unit::DurationMs, ms as f64))
                .unwrap_or_else(|| "—".to_string());
            let links = if f.linked_to.is_empty() {
                String::new()
            } else {
                format!(" _(links: {})_", f.linked_to.join(", "))
            };
            let _ = writeln!(
                out,
                "| **{}** | `{}` | `{:?}/{:?}` | {} | {}{} |",
                f.id,
                severity_tag(f.severity),
                f.dimension,
                f.category,
                impact,
                f.summary.replace('|', "\\|"),
                links
            );
        }
        let _ = writeln!(out, "\n<details><summary>Finding details</summary>\n");
        for f in report.findings.iter().take(top) {
            let _ = writeln!(out, "- **{}** ({}):", f.id, f.summary);
            for d in &f.details {
                let _ = writeln!(out, "  - `{d}`");
            }
        }
        let _ = writeln!(out, "\n</details>");
    }

    if show_all_config && !report.config_diffs.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>Config Diffs ({} shown, {} ephemeral hidden)</summary>\n",
            report.config_diffs.len(),
            s.noise_config_changes_hidden
        );
        let _ = writeln!(out, "| Key | Perf | Before | After |");
        let _ = writeln!(out, "| :--- | :---: | :--- | :--- |");
        for c in &report.config_diffs {
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | `{}` |",
                c.key,
                if c.performance_relevant { "yes" } else { "" },
                c.before.as_deref().unwrap_or("<unset>"),
                c.after.as_deref().unwrap_or("<unset>")
            );
        }
        let _ = writeln!(out, "\n</details>");
    }

    out
}

/// Deep drill-down renderer for `spark-diff inspect <finding-id>`.
pub fn render_inspect(
    report: &DiffReport,
    finding: &Finding,
    format: OutputFormat,
) -> Result<String> {
    if matches!(format, OutputFormat::Json) {
        let payload = serde_json::json!({
            "finding": finding,
            "linked_findings": report.findings.iter().filter(|f| finding.linked_to.contains(&f.id)).collect::<Vec<_>>(),
            "stage_deltas": report.stage_diffs.iter().filter(|s| finding.summary.contains(&format!("-> {} ", s.candidate_stage_id))).collect::<Vec<_>>(),
            "sql_plan_deltas": if finding.dimension == Dimension::SqlPlan { report.sql_plan_diffs.clone() } else { Vec::new() },
            "config_diffs": if finding.dimension == Dimension::Config { report.config_diffs.clone() } else { Vec::new() },
        });
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = String::new();
    render_finding(&mut out, finding);

    // Expand linked findings
    if !finding.linked_to.is_empty() {
        let _ = writeln!(out, "\n### Linked Causal Findings");
        for lid in &finding.linked_to {
            if let Some(lf) = report.findings.iter().find(|f| f.id == *lid) {
                render_finding(&mut out, lf);
            }
        }
    }

    // Expand underlying StageDelta quantiles if this is a Stage finding
    if finding.dimension == Dimension::Stage {
        for st in &report.stage_diffs {
            let needle = format!(
                "Stage {} -> {} ",
                st.baseline_stage_id, st.candidate_stage_id
            );
            if finding.summary.contains(&needle) {
                let _ = writeln!(
                    out,
                    "\n### Stage {} -> {} Metric Distributions (match {:.2}, {:?})",
                    st.baseline_stage_id,
                    st.candidate_stage_id,
                    st.match_confidence,
                    st.match_basis
                );
                for m in &st.metrics {
                    let spec = m.metric.spec();
                    let _ = writeln!(
                        out,
                        "  - {:20} sum: {} -> {} | p50: {} -> {} | p95: {} -> {} | p99: {} -> {} | skew: {:.1}x -> {:.1}x",
                        spec.label,
                        spark_core::metric::format_value(spec.unit, m.sum.before),
                        spark_core::metric::format_value(spec.unit, m.sum.after),
                        spark_core::metric::format_value(spec.unit, m.p50.before),
                        spark_core::metric::format_value(spec.unit, m.p50.after),
                        spark_core::metric::format_value(spec.unit, m.p95.before),
                        spark_core::metric::format_value(spec.unit, m.p95.after),
                        spark_core::metric::format_value(spec.unit, m.p99.before),
                        spark_core::metric::format_value(spec.unit, m.p99.after),
                        m.skew_before,
                        m.skew_after
                    );
                }
            }
        }
    }

    // Expand Config diffs if this is a Config finding
    if finding.dimension == Dimension::Config && !report.config_diffs.is_empty() {
        let _ = writeln!(
            out,
            "\n### All Config Changes ({})",
            report.config_diffs.len()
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

    Ok(out)
}

pub fn render_findings_list(findings: &[Finding], format: OutputFormat) -> Result<String> {
    match format {
        OutputFormat::Json => Ok(serde_json::to_string_pretty(findings)?),
        OutputFormat::Compact | OutputFormat::Md | OutputFormat::Html => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use spark_core::diff::diff_snapshots;
    use spark_core::model::AppSnapshot;

    #[test]
    fn render_html_escapes_script_breakout_and_has_no_inline_handlers() {
        let mut base = AppSnapshot::default();
        base.meta.app_id = "app-1".into();
        base.meta.app_name = "evil</script><script>alert(1)</script>".into();
        base.meta.wall_time_ms = 1000;

        let mut cand = base.clone();
        cand.meta.app_id = "app-2".into();
        cand.meta.wall_time_ms = 2000;

        let report = diff_snapshots(&base, &cand);
        let html = render_html(&report).expect("render_html");
        assert!(
            !html.contains("evil</script>"),
            "raw </script> must be escaped as \\u003c"
        );
        assert!(html.contains("\\u003c/script>"));
        assert_eq!(
            HTML_TEMPLATE.matches("__DIFF_REPORT_JSON__").count(),
            1,
            "HTML template must contain the JSON placeholder exactly once"
        );
        for attr in ["onclick=", "onchange=", "oninput=", "onerror=", "onload="] {
            assert!(
                !HTML_TEMPLATE.contains(attr),
                "template must use delegated data-* listeners, not inline {attr}"
            );
        }
    }
}
