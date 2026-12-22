use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::Span,
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};

use crate::models::{SparkEventLog, StreamingQueryStatus};

pub struct StreamingTab;

impl StreamingTab {
    pub fn draw(
        f: &mut Frame,
        area: ratatui::layout::Rect,
        event_log: &SparkEventLog,
        table_state: &TableState,
    ) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(6), Constraint::Min(0)])
            .split(area);

        // Summary section
        let total_queries = event_log.streaming_queries.len();
        let active_queries = event_log
            .streaming_queries
            .values()
            .filter(|q| matches!(q.status, StreamingQueryStatus::Active))
            .count();
        let terminated_queries = event_log
            .streaming_queries
            .values()
            .filter(|q| matches!(q.status, StreamingQueryStatus::Terminated))
            .count();

        // Calculate aggregate metrics
        let total_input_rows: u64 = event_log
            .streaming_queries
            .values()
            .flat_map(|q| &q.sources)
            .map(|s| s.numInputRows)
            .sum();

        let total_output_rows: u64 = event_log
            .streaming_queries
            .values()
            .map(|q| q.sink.numOutputRows)
            .sum();

        let avg_batch_duration: f64 = if total_queries > 0 {
            event_log
                .streaming_queries
                .values()
                .map(|q| q.batch_duration as f64)
                .sum::<f64>()
                / total_queries as f64
        } else {
            0.0
        };

        let summary_text = if total_queries > 0 {
            format!(
                "Streaming Queries: {} | Active: {} | Terminated: {}\nTotal Input Rows: {} | Total Output Rows: {} | Avg Batch Duration: {:.1}ms",
                total_queries,
                active_queries,
                terminated_queries,
                format_number(total_input_rows),
                format_number(total_output_rows),
                avg_batch_duration
            )
        } else {
            "No Structured Streaming queries found in this application".to_string()
        };

        let summary = Paragraph::new(summary_text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Streaming Summary"),
            )
            .style(Style::default().fg(Color::White));

        f.render_widget(summary, chunks[0]);

        if total_queries == 0 {
            // Show a message when no streaming queries are found
            let no_streaming_message = Paragraph::new(
                "This application did not run any Structured Streaming queries.\n\n\
                The Streaming tab shows information about Structured Streaming queries including:\n\
                • Query progress and batch processing metrics\n\
                • Input/output rates and row counts\n\
                • Event time progress and watermarks\n\
                • State operator statistics\n\
                • Source and sink progress information",
            )
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Structured Streaming"),
            )
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: true });

            f.render_widget(no_streaming_message, chunks[1]);
            return;
        }

        // Streaming queries table
        let header_cells = [
            "Query ID",
            "Name",
            "Status",
            "Batch ID",
            "Batch Duration",
            "Input Rows",
            "Output Rows",
            "Input Rate",
            "Process Rate",
            "Sources",
            "Watermark",
        ]
        .iter()
        .map(|h| {
            Cell::from(*h).style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        });

        let header = Row::new(header_cells).height(1).bottom_margin(1);

        let mut queries: Vec<_> = event_log.streaming_queries.values().collect();
        queries.sort_by(|a, b| a.id.cmp(&b.id));

        let rows = queries.iter().map(|query| {
            let status_style = match query.status {
                StreamingQueryStatus::Active => Style::default().fg(Color::Green),
                StreamingQueryStatus::Terminated => Style::default().fg(Color::Red),
            };

            let status_text = match query.status {
                StreamingQueryStatus::Active => "ACTIVE",
                StreamingQueryStatus::Terminated => "TERMINATED",
            };

            // Calculate aggregated metrics from sources
            let total_input_rows: u64 = query.sources.iter().map(|s| s.numInputRows).sum();
            let avg_input_rate: f64 = if !query.sources.is_empty() {
                query
                    .sources
                    .iter()
                    .map(|s| s.inputRowsPerSecond)
                    .sum::<f64>()
                    / query.sources.len() as f64
            } else {
                0.0
            };
            let avg_process_rate: f64 = if !query.sources.is_empty() {
                query
                    .sources
                    .iter()
                    .map(|s| s.processedRowsPerSecond)
                    .sum::<f64>()
                    / query.sources.len() as f64
            } else {
                0.0
            };

            // Truncate name for display
            let display_name = if query.name.len() > 20 {
                format!("{}...", &query.name[..17])
            } else {
                query.name.clone()
            };

            // Get watermark from event time
            let watermark = query
                .eventTime
                .watermark
                .as_ref()
                .map(|w| {
                    if w.len() > 10 {
                        format!("{}...", &w[..7])
                    } else {
                        w.clone()
                    }
                })
                .unwrap_or_else(|| "N/A".to_string());

            Row::new(vec![
                Cell::from(query.id.clone()),
                Cell::from(display_name),
                Cell::from(Span::styled(status_text, status_style)),
                Cell::from(query.batch_id.to_string()),
                Cell::from(format!("{}ms", query.batch_duration)),
                Cell::from(format_number(total_input_rows)),
                Cell::from(format_number(query.sink.numOutputRows)),
                Cell::from(format!("{:.1}/s", avg_input_rate)),
                Cell::from(format!("{:.1}/s", avg_process_rate)),
                Cell::from(query.sources.len().to_string()),
                Cell::from(watermark),
            ])
        });

        let table = Table::new(
            rows,
            [
                Constraint::Length(10), // Query ID
                Constraint::Min(15),    // Name
                Constraint::Length(11), // Status
                Constraint::Length(9),  // Batch ID
                Constraint::Length(13), // Batch Duration
                Constraint::Length(12), // Input Rows
                Constraint::Length(12), // Output Rows
                Constraint::Length(12), // Input Rate
                Constraint::Length(12), // Process Rate
                Constraint::Length(8),  // Sources
                Constraint::Length(12), // Watermark
            ],
        )
        .header(header)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Streaming Queries"),
        )
        .column_spacing(1)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");

        f.render_stateful_widget(table, chunks[1], &mut table_state.clone());
    }
}

fn format_number(num: u64) -> String {
    if num >= 1_000_000_000 {
        format!("{:.1}B", num as f64 / 1_000_000_000.0)
    } else if num >= 1_000_000 {
        format!("{:.1}M", num as f64 / 1_000_000.0)
    } else if num >= 1_000 {
        format!("{:.1}K", num as f64 / 1_000.0)
    } else {
        num.to_string()
    }
}
