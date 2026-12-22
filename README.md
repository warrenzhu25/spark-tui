# spark-tui & spark-diff

Fast Rust **Terminal UI**, **Multi-Dimensional Regression Diff Engine**, **CI Gate**, and **Agent Skill** for Apache Spark event logs and Spark History Server.

## Why This Exists

Debugging why a Spark job got slower between Run A and Run B usually means clicking through dozens of Spark UI tabs while stage IDs shift under AQE or retries. `spark-tui` unifies three interfaces over one strongly-typed Rust core (`spark-core`):

1. **`spark-diff` CLI (Agent-Native & Human-Friendly)**: Token-budgeted `--format compact`, versioned `--format json`, Markdown reports, progressive drill-down (`inspect F1`), single-run health checks (`analyze`), and `.snap.zst` baseline snapshots.
2. **Agent Skill (`skills/spark-tui/SKILL.md`)**: Progressive-disclosure instructions for coding agents (Claude Code, Cursor, Gemini CLI, etc.) — ~100 tokens upfront instead of 30+ heavy MCP tool schemas.
3. **CI Regression Gate (`spark-diff gate`)**: Deterministic policy checks (`spark-diff.toml`) with exit code `0` (pass) / `3` (policy breach) for PR/nightly performance regression gating.
4. **Interactive Terminal UI (`spark-tui`)**: 8-tab `ratatui` TUI (Jobs, Stages, Tasks, Executors, SQL, Streaming, Environment, plus interactive **Diff** tab via `--compare`).

## Key Capabilities

- **Streaming, Bounded-Memory Event Log Ingestion**: Single-pass NDJSON folding into `O(stages)` bounded `DistSketch` quantiles (supports plain, `.zstd`/`.zst`, multi-member `.gz`, Spark's `LZ4Block` `.lz4`, and Rolling Event Log v2 `.compact` directories).
- **Spark History Server REST Adapter**: Seamlessly compare local event logs or live SHS apps via `shs://host:18080/app_id` (and `shs+https://...`) with strict `app_id` validation.
- **ID-Independent Structural Alignment**: Aligns stages and SQL executions across runs using normalized fingerprints + multi-signal bipartite matching, invariant to stage-ID renumbering.
- **Critical-Path DAG Attribution & Volume Normalization**: Identifies the longest weighted stage path over `parent_ids`, computes per-stage critical-path share, and separates real regressions from proportional `VolumeGrowth`.
- **Cross-Dimension Causal Linking**: Connects Stage skew/spill/GC regressions to SQL physical plan changes (`BroadcastHashJoin -> SortMergeJoin / BroadcastNestedLoopJoin`, extra `Exchange`s, AQE disabled) and performance-relevant `SparkConf` diffs (with ephemeral noise keys filtered out).

## Workspace Layout

```text
spark-tui/
├── crates/
│   ├── spark-core/    # Streaming ingest (EventLog + SHS), AppSnapshot IR, alignment, critical-path diff engine
│   ├── spark-cli/     # `spark-diff` binary: diff, inspect, gate, snapshot, analyze
│   └── spark-tui/     # `spark-tui` binary: 8-tab ratatui TUI with `--compare` Diff tab
├── skills/spark-tui/  # Progressive-disclosure Agent Skill (SKILL.md)
├── eval/              # Real Spark regression evaluation corpus & parse throughput benchmark
└── test-logs/         # Synthetic Spark failure scenarios (skew, OOM, slow tasks, SQL, streaming)
```

## Quick Start

```bash
# Build both release binaries
cargo build --release

# Compare two Spark runs (event logs, rolling v2 dirs, .snap.zst, or shs://host:18080/app-id)
./target/release/spark-diff diff baseline.zstd candidate.zstd --format compact --top 5

# Drill down into a specific finding
./target/release/spark-diff inspect F1 --baseline baseline.zstd --candidate candidate.zstd

# Run CI regression gate (exits 3 on policy breach)
./target/release/spark-diff gate --baseline baseline.zstd --candidate candidate.zstd --format md

# Save a compact baseline snapshot (.snap.zst)
./target/release/spark-diff snapshot baseline.zstd -o baseline.snap.zst

# Single-run health check
./target/release/spark-diff analyze test-logs/data-skew-scenario.json

# Launch interactive TUI (single run or side-by-side Diff tab)
./target/release/spark-tui -l test-logs/slow-tasks-scenario.json --compare test-logs/data-skew-scenario.json
```

## Verification & Benchmarks

- **Unit & Property Tests** (`cargo test --workspace`): 11/11 passing, including `proptest` mathematical invariants (`diff(A, A) == Unchanged`, stage-ID renumbering invariance, wall-time antisymmetry), `LZ4Block` / `zstd` / rolling `.compact` round-trips, and SQL-scoped causal linking.
- **Real Spark 5.0 Regression Eval** (`eval/run_eval.py`): 4/4 scenarios passed on zstd-compressed Spark 5.0 event logs (`bhj_to_smj`, `aqe_disabled`, `shuffle_partitions_change`, `identical_control` with 0 false positives).
- **Streaming Parse Throughput**: **122.7 MiB/s** (100,000 `TaskEnd` events / 31.4 MiB parsed and folded into bounded `DistSketch` in 0.256s, single core).

## License

Dual-licensed under MIT OR Apache-2.0.
