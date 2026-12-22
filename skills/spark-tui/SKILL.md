---
name: spark-diff
description: Diagnose Apache Spark performance regressions across two runs (event logs, rolling v2 dirs, or .snap.zst snapshots) using the `spark-diff` CLI with progressive disclosure.
---

# Spark Regression Diagnosis (`spark-diff`)

Use `spark-diff` whenever a user asks why an Apache Spark job became slower, spilled more, suffered data skew, or regressed after a code/config/Spark-version change.

## Progressive Disclosure Workflow

1. **Start with a token-bounded summary** (never dump raw event logs into context):
   ```bash
   spark-diff diff <baseline> <candidate> --format compact --top 5
   ```
2. **Check the Verdict and Volume Normalization first**:
   - If `Verdict: VolumeGrowth`, input data grew proportionally and per-byte cost did not regress — tell the user before tuning Spark configs.
   - If `Verdict: Regression`, focus on `CRITICAL` and `HIGH` findings (`F1`, `F2`, ...).
3. **Drill down only on the top 1-2 findings**:
   ```bash
   spark-diff inspect F1 --baseline <baseline> --candidate <candidate>
   ```
   Follow `linked_to` edges (e.g., a `Stage` spill finding linked to a `SqlPlan` join-strategy downgrade and a `Config` change like `spark.sql.autoBroadcastJoinThreshold`).
4. **For single-run health checks** (no baseline):
   ```bash
   spark-diff analyze <event-log> --format compact
   ```
5. **For CI/CD regression gates**:
   ```bash
   spark-diff gate --baseline <baseline> --candidate <candidate> --policy spark-diff.toml
   ```
   Exit code `0` = pass, `3` = policy breach (`2` = CLI usage error).

## Common Remediation Mapping
- **Join strategy downgrade (`BroadcastHashJoin -> SortMergeJoin`)**: Check `spark.sql.autoBroadcastJoinThreshold`, table stats (`ANALYZE TABLE`), or broadcast timeout.
- **Task skew (`max / p50 >= 3x`)**: Enable `spark.sql.adaptive.skewJoin.enabled=true` or salt skewed join keys.
- **New disk spill**: Increase `spark.sql.shuffle.partitions`, `spark.executor.memory`, or `spark.memory.fraction`.
- **GC pressure (`> 10%` of executor run time)**: Inspect memory overhead, switch to G1GC, or reduce partition size.
