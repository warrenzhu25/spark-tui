use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

mod app;
mod events;
use spark_core::diff::diff_snapshots;
use spark_core::ingest::{load_snapshot, load_source};
mod models;
mod parser;
mod ui;

use app::App;

#[derive(Parser)]
#[command(name = "spark-tui")]
#[command(about = "Terminal UI for Apache Spark event log analysis and diffing")]
struct Args {
    /// Path to the Spark event log file (baseline when --compare is used)
    #[arg(short, long)]
    log_file: PathBuf,

    /// Optional candidate event log or shs:// URI to diff against --log-file
    #[arg(short, long)]
    compare: Option<String>,

    /// Test mode - just parse (and optionally diff) and print summary without starting TUI
    #[arg(short, long)]
    test: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();

    // Parse the event log
    let event_log = parser::parse_event_log(&args.log_file)?;
    let diff_report = if let Some(ref candidate) = args.compare {
        let base_snap = load_snapshot(&args.log_file)?;
        let cand_snap = load_source(candidate)?;
        Some(diff_snapshots(&base_snap, &cand_snap))
    } else {
        None
    };

    if args.test {
        // Test mode - print summary
        println!("Successfully parsed event log: {}", args.log_file.display());
        println!(
            "Application: {} ({})",
            event_log.application_info.app_name, event_log.application_info.app_id
        );
        println!(
            "User: {}, Spark Version: {}",
            event_log.application_info.user, event_log.application_info.spark_version
        );
        println!("Jobs: {}", event_log.jobs.len());
        println!("Stages: {}", event_log.stages.len());
        println!("Tasks: {}", event_log.tasks.len());
        println!("Executors: {}", event_log.executors.len());
        println!("SQL Executions: {}", event_log.sql_executions.len());
        println!("Streaming Queries: {}", event_log.streaming_queries.len());
        println!(
            "Spark Properties: {}",
            event_log.environment.spark_properties.len()
        );
        if let Some(ref report) = diff_report {
            println!(
                "Diff Verdict: {:?} ({} findings, {} matched stages)",
                report.summary.verdict,
                report.findings.len(),
                report.summary.matched_stages
            );
        }
        return Ok(());
    }

    // Create and run the TUI app
    let mut app = App::new(event_log, diff_report);
    app.run()?;

    Ok(())
}
