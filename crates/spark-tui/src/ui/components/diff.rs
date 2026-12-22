use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};

use spark_core::diff::{DiffReport, Dimension, Severity, Verdict};
use spark_core::metric::{
    format_bytes, format_duration_ms, format_signed_delta, format_value, Unit,
};

pub struct DiffTab;

impl DiffTab {
    pub fn draw(
        f: &mut Frame,
        area: Rect,
        diff_report: Option<&DiffReport>,
        table_state: &TableState,
    ) {
        let Some(report) = diff_report else {
            let msg = Paragraph::new(
                "No candidate run provided.\n\nLaunch with:\n  spark-tui <baseline> <candidate>",
            )
            .style(Style::default().fg(Color::Yellow))
            .block(Block::default().borders(Borders::ALL).title("Diff View"));
            f.render_widget(msg, area);
            return;
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),      // Executive summary KPIs
                Constraint::Percentage(45), // Ranked findings master list
                Constraint::Percentage(55), // Live detail & causal evidence pane
            ])
            .split(area);

        let s = &report.summary;
        let verdict_color = match s.verdict {
            Verdict::Regression => Color::Red,
            Verdict::Improved => Color::Green,
            Verdict::VolumeGrowth => Color::Yellow,
            Verdict::Unchanged => Color::Cyan,
        };
        let wall_pct = s
            .wall_time
            .rel_delta
            .map(|r| format!("{:+.1}%", r * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        let cost_str = s
            .total_executor_run_time
            .as_ref()
            .map(|c| {
                let pct = c
                    .rel_delta
                    .map(|r| format!("{:+.1}%", r * 100.0))
                    .unwrap_or_else(|| "n/a".to_string());
                format!(
                    " | Core-Time: {} -> {} ({})",
                    format_duration_ms(c.before),
                    format_duration_ms(c.after),
                    pct
                )
            })
            .unwrap_or_default();
        let summary_text = format!(
            "Verdict: {:?} | Wall: {} -> {} ({}, {}){}\n\
             Stages: {} matched ({} only-base, {} only-cand) | Spill: {} -> {} | Shuffle: {} -> {}\n\
             Engines: {} -> {} | Perf Configs: {} | Findings: {}",
            s.verdict,
            format_duration_ms(s.wall_time.before),
            format_duration_ms(s.wall_time.after),
            wall_pct,
            format_signed_delta(Unit::DurationMs, s.wall_time.abs_delta),
            cost_str,
            s.matched_stages,
            s.only_baseline_stages,
            s.only_candidate_stages,
            format_bytes(s.total_disk_spill.before),
            format_bytes(s.total_disk_spill.after),
            format_bytes(s.total_shuffle_write.before),
            format_bytes(s.total_shuffle_write.after),
            report.baseline.engine.as_str(),
            report.candidate.engine.as_str(),
            s.perf_config_changes,
            report.findings.len()
        );
        let summary = Paragraph::new(summary_text)
            .style(Style::default().fg(verdict_color))
            .block(Block::default().borders(Borders::ALL).title(format!(
                "Diff Summary ({} -> {})",
                report.baseline.app_id, report.candidate.app_id
            )));
        f.render_widget(summary, chunks[0]);

        let header = Row::new(vec!["ID", "Severity", "Category", "Impact", "Summary"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );

        let rows: Vec<Row> = report
            .findings
            .iter()
            .map(|finding| {
                let sev_color = match finding.severity {
                    Severity::Critical => Color::Red,
                    Severity::High => Color::LightRed,
                    Severity::Warn => Color::Yellow,
                    Severity::Info => Color::Cyan,
                };
                let impact = finding
                    .impact_ms
                    .map(|ms| format_signed_delta(Unit::DurationMs, ms as f64))
                    .unwrap_or_else(|| "-".to_string());
                Row::new(vec![
                    Cell::from(finding.id.clone()),
                    Cell::from(format!("{:?}", finding.severity))
                        .style(Style::default().fg(sev_color)),
                    Cell::from(format!("{:?}/{:?}", finding.dimension, finding.category)),
                    Cell::from(impact),
                    Cell::from(finding.summary.clone()),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(5),
                Constraint::Length(9),
                Constraint::Length(24),
                Constraint::Length(11),
                Constraint::Min(25),
            ],
        )
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Ranked Findings (↑↓/jk/PgUp/PgDn/g/G)"),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

        let mut state_clone = table_state.clone();
        f.render_stateful_widget(table, chunks[1], &mut state_clone);

        // Master-Detail pane for the currently selected finding
        let detail_text = match table_state.selected().and_then(|i| report.findings.get(i)) {
            Some(sel) => build_detail_text(report, sel),
            None => "No findings to inspect.".to_string(),
        };
        let detail = Paragraph::new(detail_text)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(Color::White))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Selected Finding Details & Causal Evidence"),
            );
        f.render_widget(detail, chunks[2]);
    }
}

fn build_detail_text(report: &DiffReport, sel: &spark_core::diff::Finding) -> String {
    let mut lines = vec![
        format!("[{}] {:?} | {}", sel.id, sel.severity, sel.summary),
        String::new(),
    ];
    if !sel.details.is_empty() {
        lines.push("Evidence:".to_string());
        for d in &sel.details {
            lines.push(format!("  - {d}"));
        }
    }
    if !sel.linked_to.is_empty() {
        lines.push(String::new());
        lines.push("Linked Causal Findings:".to_string());
        for lid in &sel.linked_to {
            if let Some(lf) = report.findings.iter().find(|f| f.id == *lid) {
                lines.push(format!(
                    "  -> [{}] {:?}: {}",
                    lf.id, lf.category, lf.summary
                ));
                for ld in lf.details.iter().take(3) {
                    lines.push(format!("       {ld}"));
                }
            }
        }
    }
    if sel.dimension == Dimension::Stage {
        for st in &report.stage_diffs {
            let needle = format!(
                "Stage {} -> {} ",
                st.baseline_stage_id, st.candidate_stage_id
            );
            if sel.summary.contains(&needle) && !st.metrics.is_empty() {
                lines.push(String::new());
                lines.push("Stage Metric Distributions:".to_string());
                for m in st.metrics.iter().take(5) {
                    let spec = m.metric.spec();
                    lines.push(format!(
                        "  - {:18} sum: {} -> {} | p50: {} -> {} | p99: {} -> {} | skew: {:.1}x -> {:.1}x",
                        spec.label,
                        format_value(spec.unit, m.sum.before),
                        format_value(spec.unit, m.sum.after),
                        format_value(spec.unit, m.p50.before),
                        format_value(spec.unit, m.p50.after),
                        format_value(spec.unit, m.p99.before),
                        format_value(spec.unit, m.p99.after),
                        m.skew_before,
                        m.skew_after
                    ));
                }
            }
        }
    }
    lines.join("\n")
}
