//! `spark-diff` — Agent-native CLI and CI regression gate for Apache Spark.

mod policy;
mod render;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use spark_core::diff::{analyze_snapshot, diff_snapshots};
use spark_core::ingest::{load_snapshot, save_snapshot};

use crate::policy::GatePolicy;
use crate::render::{render_diff, render_findings_list, OutputFormat};

#[derive(Parser)]
#[command(
    name = "spark-diff",
    version,
    about = "Multi-dimensional regression diff, causal attribution, and CI gate for Apache Spark"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Compare two Spark runs (event logs, rolling v2 dirs, or .snap.zst snapshots).
    Diff {
        baseline: PathBuf,
        candidate: PathBuf,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Compact)]
        format: OutputFormat,
        /// Maximum number of top findings to display in compact/md mode.
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// Print the full config diff section (including non-performance keys).
        #[arg(long)]
        show_all_config: bool,
    },
    /// Drill down into a specific finding ID (e.g. F1) from a diff.
    Inspect {
        finding_id: String,
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Compact)]
        format: OutputFormat,
    },
    /// Evaluate a diff against a declarative TOML CI regression policy (exits 3 on breach).
    Gate {
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Md)]
        format: OutputFormat,
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// Fold a Spark event log into a compact `.snap.zst` baseline snapshot.
    Snapshot {
        source: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Run single-application health diagnostics (skew, spill, GC, failures).
    Analyze {
        source: PathBuf,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Compact)]
        format: OutputFormat,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Diff {
            baseline,
            candidate,
            format,
            top,
            show_all_config,
        } => {
            let a = load_snapshot(&baseline)?;
            let b = load_snapshot(&candidate)?;
            let report = diff_snapshots(&a, &b);
            print!("{}", render_diff(&report, format, top, show_all_config)?);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Inspect {
            finding_id,
            baseline,
            candidate,
            format,
        } => {
            let a = load_snapshot(&baseline)?;
            let b = load_snapshot(&candidate)?;
            let report = diff_snapshots(&a, &b);
            let target = finding_id.to_ascii_uppercase();
            let Some(finding) = report.findings.into_iter().find(|f| f.id == target) else {
                bail!("Finding '{finding_id}' not found in diff report");
            };
            print!("{}", render_findings_list(&[finding], format)?);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Gate {
            baseline,
            candidate,
            policy,
            format,
            top,
        } => {
            let a = load_snapshot(&baseline)?;
            let b = load_snapshot(&candidate)?;
            let report = diff_snapshots(&a, &b);
            let gate = match policy {
                Some(p) => GatePolicy::from_file(&p)?,
                None => GatePolicy::default(),
            };
            let violations = gate.evaluate(&report);
            let pass = violations.is_empty();
            match format {
                OutputFormat::Json => {
                    let payload = serde_json::json!({
                        "report": report,
                        "gate": {
                            "pass": pass,
                            "violations": violations,
                        }
                    });
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                }
                OutputFormat::Compact | OutputFormat::Md => {
                    print!("{}", render_diff(&report, format, top, false)?);
                    if pass {
                        println!("\n## Gate Result: PASS");
                    } else {
                        println!("\n## Gate Result: FAIL");
                        for v in &violations {
                            println!("- {v}");
                        }
                    }
                }
            }
            if pass {
                Ok(ExitCode::SUCCESS)
            } else {
                // Exit code 3 distinguishes policy breach from clap's exit code 2 (usage error).
                Ok(ExitCode::from(3))
            }
        }
        Commands::Snapshot { source, output } => {
            let snap = load_snapshot(&source)?;
            save_snapshot(&snap, &output)?;
            println!(
                "Saved snapshot {} ({} stages, {} jobs)",
                output.display(),
                snap.stages.len(),
                snap.jobs.len()
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::Analyze { source, format } => {
            let snap = load_snapshot(&source)?;
            let findings = analyze_snapshot(&snap);
            print!("{}", render_findings_list(&findings, format)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}
