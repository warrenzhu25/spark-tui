# spark-tui & spark-diff

[![CI](https://github.com/warrenzhu25/spark-tui/actions/workflows/ci.yml/badge.svg)](https://github.com/warrenzhu25/spark-tui/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

Deterministic Rust **Regression & Fallback Debugger**, **Terminal UI**, **CI Gate**, and **Agent Skill** for **Apache Spark** — including native vectorized accelerators (**Apache Gluten / Velox / ClickHouse** and **Apache DataFusion Comet**).

## 10-Second Demo (No Spark Required)

- **Interactive HTML Diff Report (click to open in browser):** [TPC-DS SF100 Q78 Live Demo](https://htmlpreview.github.io/?https://github.com/warrenzhu25/spark-tui/blob/main/examples/tpcds_q78_diff_report.html)

### Self-Contained Offline HTML Report (Zero External Dependencies)

| Overview (Zero-Scroll Executive Verdict) | Stages (6-Column Diff + Click-to-Inspect Drawer) |
| :---: | :---: |
| ![Overview](docs/images/overview.png) | ![Stages](docs/images/stages.png) |

<details>
<summary>View Alerts Tab Screenshot</summary>

![Alerts](docs/images/alerts.png)

</details>

Try it locally on the checked-in 41-stage TPC-DS SF100 Q78 snapshots:

```bash
cargo build --release

# Terminal compact summary
./target/release/spark-diff diff \
  examples/tpcds_q78_baseline.snap.zst \
  examples/tpcds_q78_regressed.snap.zst \
  --format compact --top 8

# Generate a self-contained offline interactive HTML report
./target/release/spark-diff diff \
  examples/tpcds_q78_baseline.snap.zst \
  examples/tpcds_q78_regressed.snap.zst \
  --format html -o report.html

# Open side-by-side interactive TUI directly on the snapshots
./target/release/spark-tui \
  examples/tpcds_q78_baseline.snap.zst \
  examples/tpcds_q78_regressed.snap.zst
```

Sample output:

```text
# Spark Diff Report (schema v1)
Baseline : local-1797970139936 (tpcds-q78-baseline, Spark 5.0.0-SNAPSHOT, Vanilla Spark, 56.71s)
Candidate: local-1797970196863 (tpcds-q78-regressed, Spark 5.0.0-SNAPSHOT, Vanilla Spark, 49.00s)
Verdict  : Regression | Wall Time -13.6% (-7.71s) | Volume-Normalized -13.6%
Cost     : Core-Time 10m 49s -> 11m 44s (+8.6%) | Norm-Cost +8.6%
Stages   : 38 matched, 0 only-baseline, 3 only-candidate | Disk Spill 0 B -> 74.26 MiB | Shuffle Write 3.88 GiB -> 5.66 GiB

[F4] HIGH | Stage/NewStage         | impact +8.27s | New unmatched Stage 57 (disk_spill: 74.26 MiB) -> linked_to: [F7, F10]
[F7] HIGH | SqlPlan/PlanRegression | joins: BroadcastHashJoin 6 -> 0, SortMergeJoin 10 -> 16 | exchanges delta: +6 -> linked_to: [F10]
[F8] WARN | Stage/GcPressure       | Stage 53 -> 71 (match 1.00, critical_path: yes) -> linked_to: [F7, F10]
```

## Key Capabilities

- **Streaming, Bounded-Memory Ingestion (`O(stages * executors)`)**: Single-pass NDJSON folding into bounded `DistSketch` quantile estimators across uncompressed, `.zstd`/`.zst`, multi-member `.gz`, Spark `LZ4Block` (`.lz4`), Rolling Event Log v2 (`.compact`), and live/truncated `.inprogress` logs, plus a fail-closed Spark History Server REST adapter (`shs://host:18080/app_id`).
- **Apache Gluten & DataFusion Comet Awareness**: Canonicalizes native operators (`*ExecTransformer`, `ColumnarExchange`, `Comet*`) to prevent false plan regressions, ingests `GlutenBuildInfoEvent` / `GlutenPlanFallbackEvent` (AQE-deduped with fallback reasons), detects native-boundary transitions (`VeloxColumnarToRow`, `CometColumnarToRow`), enables Cross-Engine Diff Mode (suppressing misleading JVM-only GC noise), and flags container-kill `ExitCode 137` off-heap OOMs.
- **ID-Independent Structural Alignment**: Two-pass stage/SQL alignment using normalized names, RDD lineage, and DAG topological depth + multi-signal bipartite matching, invariant to stage-ID renumbering under AQE.
- **Causal Attribution & Cost/Straggler Diagnostics**: Iterative cycle-safe critical-path DAG attribution, volume normalization (`VolumeGrowth` vs real regressions), Core-Time `CostRegression`, `NewStage` alerts, and per-stage `StragglerNode` (host/executor) detection.
- **Four Surfaces Over One Core**:
  1. `spark-diff` CLI (`diff`, `inspect`, `gate`, `snapshot`, `analyze`) with `--format compact | md | json | html`
  2. Self-contained offline HTML Diff Report (`--format html -o report.html`) with left-sidebar progressive disclosure (`Overview`, `Alerts`, `Stages`, `SQL Plans`, `Configuration`), sortable stage-mover bars, and a slide-over task quantile drawer (`p50`/`p95`/`p99`/`max`)
  3. Progressive-disclosure Agent Skill ([skills/spark-tui/SKILL.md](skills/spark-tui/SKILL.md)) & CI regression gate (`spark-diff gate <base> <cand>`, exit `0` pass / `3` breach / `2` CLI usage)
  4. Interactive 8-tab `ratatui` TUI (`spark-tui <baseline> [candidate]`) with Master-Detail Diff view

## Workspace Layout

```text
spark-tui/
├── crates/
│   ├── spark-core/    # Streaming ingest (EventLog + SHS), AppSnapshot IR, alignment, critical-path & Gluten/Comet diff engine
│   ├── spark-cli/     # `spark-diff` binary: diff, inspect, gate, snapshot, analyze
│   └── spark-tui/     # `spark-tui` binary: 8-tab ratatui TUI (supports compressed logs & `--compare` Diff tab)
├── examples/          # Sanitized TPC-DS SF100 Q78 `.snap.zst` demo pair
├── skills/spark-tui/  # Progressive-disclosure Agent Skill (SKILL.md)
├── eval/              # Real Spark regression evaluation corpus & parse throughput benchmark
└── test-logs/         # Synthetic Spark failure scenarios (skew, OOM, slow tasks, SQL, streaming)
```

## TUI Navigation

- `Tab` / `Shift+Tab` or `1`–`8`: Switch tabs (Jobs, Stages, Tasks, Executors, SQL, Streaming, Environment, Diff)
- `↑` / `↓` or `k` / `j` / `PgUp` / `PgDn` / `g` / `G`: Navigate & scroll (Diff tab updates live detail pane)
- `q`: Quit

## Verification

- `cargo fmt --all -- --check` & `cargo clippy --workspace --all-targets -- -D warnings`: 0 warnings.
- `cargo test --workspace`: 20/20 passing (unit tests, `proptest` invariants, `LZ4Block`/`.zst`/`.compact`/`.inprogress` resilience, Gluten/Comet fallback & cross-engine mode, SHS normalization, HTML XSS/escaping safety, and CLI gate exit codes).
- `eval/run_eval.py`: 4/4 real Spark 5.0 zstd regression scenarios passing; **122.7 MiB/s** single-core streaming parse throughput (100K `TaskEnd` events in 0.256s).

## License

Dual-licensed under [MIT](LICENSE-MIT) OR Apache-2.0.
