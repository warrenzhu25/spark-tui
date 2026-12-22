//! `spark-diff` — Agent-native CLI, HTML report generator, and CI regression gate for Apache Spark.

mod policy;
mod render;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use spark_core::diff::{analyze_snapshot, diff_snapshots, DiffReport};
use spark_core::ingest::{load_source, save_snapshot};

use crate::policy::GatePolicy;
use crate::render::{render_diff, render_findings_list, render_inspect, OutputFormat};

#[derive(Parser)]
#[command(
    name = "spark-diff",
    version,
    about = "Multi-dimensional regression diff, HTML report, causal attribution, and CI gate for Apache Spark"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Compare two Spark runs (event logs, rolling v2 dirs, .snap.zst, or shs://host:port/app_id).
    Diff {
        baseline: String,
        candidate: String,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Compact)]
        format: OutputFormat,
        /// Write output to a file (especially useful with `--format html -o report.html`).
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Maximum number of top findings to display in compact/md mode.
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// Print the full config diff section (including non-performance keys).
        #[arg(long)]
        show_all_config: bool,
    },
    /// Drill down into a specific finding ID (e.g. F1) with linked findings and stage quantiles.
    Inspect {
        finding_id: String,
        /// Baseline run (positional) or pass `--report diff.json` to avoid re-parsing.
        baseline_pos: Option<String>,
        /// Candidate run (positional).
        candidate_pos: Option<String>,
        #[arg(long, hide = true)]
        baseline: Option<String>,
        #[arg(long, hide = true)]
        candidate: Option<String>,
        /// Load a precomputed `--format json` DiffReport file instead of re-parsing both runs.
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Compact)]
        format: OutputFormat,
    },
    /// Evaluate a diff against a declarative TOML CI regression policy (exits 0 pass / 3 breach / 2 usage).
    Gate {
        /// Baseline run (positional; `--baseline` also accepted).
        baseline_pos: Option<String>,
        /// Candidate run (positional; `--candidate` also accepted).
        candidate_pos: Option<String>,
        #[arg(long, hide = true)]
        baseline: Option<String>,
        #[arg(long, hide = true)]
        candidate: Option<String>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Md)]
        format: OutputFormat,
        /// Write rendered report to a file (e.g. `--format html -o gate.html`).
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long, default_value_t = 5)]
        top: usize,
        #[arg(long)]
        show_all_config: bool,
    },
    /// Fold a Spark event log or SHS app into a compact `.snap.zst` baseline snapshot.
    Snapshot {
        source: String,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Run single-application health diagnostics (skew, spill, GC, stragglers, failures).
    Analyze {
        source: String,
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

fn resolve_pair(
    pos_a: Option<String>,
    pos_b: Option<String>,
    flag_a: Option<String>,
    flag_b: Option<String>,
) -> Result<(String, String)> {
    let a = pos_a.or(flag_a);
    let b = pos_b.or(flag_b);
    match (a, b) {
        (Some(a), Some(b)) => Ok((a, b)),
        _ => bail!("Both <baseline> and <candidate> must be provided (positionally or via --baseline/--candidate)"),
    }
}

fn emit_output(content: &str, output: Option<PathBuf>) -> Result<()> {
    if let Some(path) = output {
        fs::write(&path, content)
            .with_context(|| format!("Failed to write report to {}", path.display()))?;
        eprintln!("Wrote report to {}", path.display());
    } else {
        print!("{content}");
    }
    Ok(())
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Diff {
            baseline,
            candidate,
            format,
            output,
            top,
            show_all_config,
        } => {
            let a = load_source(&baseline)?;
            let b = load_source(&candidate)?;
            let report = diff_snapshots(&a, &b);
            let rendered = render_diff(&report, format, top, show_all_config)?;
            emit_output(&rendered, output)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Inspect {
            finding_id,
            baseline_pos,
            candidate_pos,
            baseline,
            candidate,
            report: report_path,
            format,
        } => {
            let report: DiffReport = if let Some(path) = report_path {
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read report JSON {}", path.display()))?;
                serde_json::from_str(&text)
                    .with_context(|| format!("Invalid DiffReport JSON in {}", path.display()))?
            } else {
                let (b, c) = resolve_pair(baseline_pos, candidate_pos, baseline, candidate)?;
                let a = load_source(&b)?;
                let cand = load_source(&c)?;
                diff_snapshots(&a, &cand)
            };
            let target = finding_id.to_ascii_uppercase();
            let Some(finding) = report.findings.iter().find(|f| f.id == target).cloned() else {
                bail!("Finding '{finding_id}' not found in diff report");
            };
            print!("{}", render_inspect(&report, &finding, format)?);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Gate {
            baseline_pos,
            candidate_pos,
            baseline,
            candidate,
            policy,
            format,
            output,
            top,
            show_all_config,
        } => {
            let (b, c) = resolve_pair(baseline_pos, candidate_pos, baseline, candidate)?;
            let a = load_source(&b)?;
            let cand = load_source(&c)?;
            let report = diff_snapshots(&a, &cand);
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
                    emit_output(
                        &format!("{}\n", serde_json::to_string_pretty(&payload)?),
                        output,
                    )?;
                }
                OutputFormat::Html => {
                    let html = render_diff(&report, OutputFormat::Html, top, show_all_config)?;
                    emit_output(&html, output)?;
                    if !pass {
                        eprintln!("Gate Result: FAIL ({} violation(s))", violations.len());
                        for v in &violations {
                            eprintln!("- {v}");
                        }
                    }
                }
                OutputFormat::Compact | OutputFormat::Md => {
                    let mut text = render_diff(&report, format, top, show_all_config)?;
                    if pass {
                        text.push_str("\n## Gate Result: PASS\n");
                    } else {
                        text.push_str("\n## Gate Result: FAIL\n");
                        for v in &violations {
                            text.push_str(&format!("- {v}\n"));
                        }
                    }
                    emit_output(&text, output)?;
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
            let snap = load_source(&source)?;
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
            let snap = load_source(&source)?;
            let findings = analyze_snapshot(&snap);
            print!("{}", render_findings_list(&findings, format)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}
