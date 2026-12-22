use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState},
    Frame,
};

use spark_core::diff::{DiffReport, Severity, Verdict};
use spark_core::metric::{format_bytes, format_duration_ms, format_signed_delta, Unit};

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
                "No candidate run provided.\n\nLaunch with:\n  spark-tui -l <baseline> --compare <candidate>",
            )
            .style(Style::default().fg(Color::Yellow))
            .block(Block::default().borders(Borders::ALL).title("Diff View"));
            f.render_widget(msg, area);
            return;
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(0)])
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
        let summary_text = format!(
            "Verdict: {:?} | Wall Time: {} -> {} ({}, {})\n\
             Stages: {} matched ({} only-base, {} only-cand) | Disk Spill: {} -> {} | Shuffle Write: {} -> {}\n\
             Config Changes: {} perf-relevant ({} ephemeral hidden) | Findings: {}",
            s.verdict,
            format_duration_ms(s.wall_time.before),
            format_duration_ms(s.wall_time.after),
            wall_pct,
            format_signed_delta(Unit::DurationMs, s.wall_time.abs_delta),
            s.matched_stages,
            s.only_baseline_stages,
            s.only_candidate_stages,
            format_bytes(s.total_disk_spill.before),
            format_bytes(s.total_disk_spill.after),
            format_bytes(s.total_shuffle_write.before),
            format_bytes(s.total_shuffle_write.after),
            s.perf_config_changes,
            s.noise_config_changes_hidden,
            report.findings.len()
        );
        let summary = Paragraph::new(summary_text)
            .style(Style::default().fg(verdict_color))
            .block(Block::default().borders(Borders::ALL).title(format!(
                "Diff Summary ({} vs {})",
                report.baseline.app_id, report.candidate.app_id
            )));
        f.render_widget(summary, chunks[0]);

        let header = Row::new(vec![
            "ID",
            "Severity",
            "Dimension",
            "Impact",
            "Summary / Links",
        ])
        .style(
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
                let links = if finding.linked_to.is_empty() {
                    String::new()
                } else {
                    format!(" [links: {}]", finding.linked_to.join(","))
                };
                Row::new(vec![
                    Cell::from(finding.id.clone()),
                    Cell::from(format!("{:?}", finding.severity))
                        .style(Style::default().fg(sev_color)),
                    Cell::from(format!("{:?}/{:?}", finding.dimension, finding.category)),
                    Cell::from(impact),
                    Cell::from(format!("{}{}", finding.summary, links)),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(5),
                Constraint::Length(10),
                Constraint::Length(22),
                Constraint::Length(12),
                Constraint::Min(30),
            ],
        )
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Ranked Regression Findings"),
        )
        .highlight_style(Style::default().bg(Color::DarkGray));

        let mut state_clone = table_state.clone();
        f.render_stateful_widget(table, chunks[1], &mut state_clone);
    }
}
