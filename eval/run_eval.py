#!/usr/bin/env python3
"""Generate real Spark 5.0 paired event logs with injected regressions and evaluate `spark-diff`."""
import glob
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pyspark.sql import SparkSession


def run_spark_job(event_log_dir, conf_overrides, query_fn):
    os.makedirs(event_log_dir, exist_ok=True)
    builder = (
        SparkSession.builder
        .master("local[4]")
        .appName("spark-diff-eval")
        .config("spark.eventLog.enabled", "true")
        .config("spark.eventLog.dir", event_log_dir)
        .config("spark.eventLog.compress", "true")
        .config("spark.io.compression.codec", "zstd")
        .config("spark.ui.enabled", "false")
        .config("spark.driver.memory", "4g")
    )
    for k, v in conf_overrides.items():
        builder = builder.config(k, v)
    spark = builder.getOrCreate()
    spark.sparkContext.setLogLevel("ERROR")
    try:
        query_fn(spark)
    finally:
        spark.stop()
    files = sorted(glob.glob(os.path.join(event_log_dir, "*")))
    assert files, f"No event log written to {event_log_dir}"
    return files[-1]


def main():
    spark_diff_bin = sys.argv[1]
    work_dir = tempfile.mkdtemp(prefix="spark_diff_eval_")
    data_dir = os.path.join(work_dir, "data")
    os.makedirs(data_dir, exist_ok=True)

    # Prepare small deterministic Parquet tables (~500K fact rows, ~5K dim rows)
    prep = (
        SparkSession.builder.master("local[4]").appName("prep")
        .config("spark.ui.enabled", "false").getOrCreate()
    )
    prep.sparkContext.setLogLevel("ERROR")
    prep.range(0, 500_000).selectExpr(
        "id", "cast(id % 5000 as int) as k", "cast(id % 100 as double) as v"
    ).write.mode("overwrite").parquet(os.path.join(data_dir, "fact"))
    prep.range(0, 5_000).selectExpr(
        "cast(id as int) as k", "concat('cat_', id % 50) as cat"
    ).write.mode("overwrite").parquet(os.path.join(data_dir, "dim"))
    prep.stop()

    def join_query(spark):
        f = spark.read.parquet(os.path.join(data_dir, "fact"))
        d = spark.read.parquet(os.path.join(data_dir, "dim"))
        f.createOrReplaceTempView("fact")
        d.createOrReplaceTempView("dim")
        spark.sql(
            "SELECT d.cat, count(*), sum(f.v) FROM fact f JOIN dim d ON f.k = d.k GROUP BY d.cat"
        ).collect()

    scenarios = [
        (
            "bhj_to_smj",
            {"spark.sql.autoBroadcastJoinThreshold": "10485760", "spark.sql.shuffle.partitions": "16"},
            {"spark.sql.autoBroadcastJoinThreshold": "-1", "spark.sql.shuffle.partitions": "16"},
            lambda r: any(f["category"] == "plan_regression" for f in r["findings"])
            and any(f["category"] == "config_change" for f in r["findings"]),
        ),
        (
            "aqe_disabled",
            {"spark.sql.adaptive.enabled": "true", "spark.sql.autoBroadcastJoinThreshold": "-1", "spark.sql.shuffle.partitions": "16"},
            {"spark.sql.adaptive.enabled": "false", "spark.sql.autoBroadcastJoinThreshold": "-1", "spark.sql.shuffle.partitions": "16"},
            lambda r: any(f["category"] == "plan_regression" for f in r["findings"])
            and any(f["category"] == "config_change" for f in r["findings"]),
        ),
        (
            "shuffle_partitions_change",
            {"spark.sql.autoBroadcastJoinThreshold": "-1", "spark.sql.shuffle.partitions": "32"},
            {"spark.sql.autoBroadcastJoinThreshold": "-1", "spark.sql.shuffle.partitions": "2"},
            lambda r: any(f["category"] == "config_change" for f in r["findings"]),
        ),
        (
            "identical_control",
            {"spark.sql.autoBroadcastJoinThreshold": "10485760", "spark.sql.shuffle.partitions": "16"},
            {"spark.sql.autoBroadcastJoinThreshold": "10485760", "spark.sql.shuffle.partitions": "16"},
            lambda r: not any(f["category"] in ("plan_regression", "config_change") for f in r["findings"]),
        ),
    ]

    passed = 0
    for name, base_conf, cand_conf, check in scenarios:
        base_log = run_spark_job(os.path.join(work_dir, f"{name}_base"), base_conf, join_query)
        cand_log = run_spark_job(os.path.join(work_dir, f"{name}_cand"), cand_conf, join_query)
        out = subprocess.check_output(
            [spark_diff_bin, "diff", base_log, cand_log, "--format", "json"], text=True
        )
        report = json.loads(out)
        ok = check(report)
        passed += int(ok)
        cats = [f"{f['id']}:{f['category']}" for f in report["findings"]]
        print(
            f"[{ 'PASS' if ok else 'FAIL' }] {name:26s} | verdict={report['summary']['verdict']:12s} "
            f"| matched_stages={report['summary']['matched_stages']} | findings={cats}",
            flush=True,
        )

    # Throughput benchmark: 100,000 TaskEnd events (~40 MB NDJSON)
    big_log = os.path.join(work_dir, "bench_100k_tasks.json")
    with open(big_log, "w") as fh:
        fh.write('{"Event":"SparkListenerApplicationStart","App Name":"bench","App ID":"app-b","Timestamp":1000,"User":"u"}\n')
        fh.write('{"Event":"SparkListenerStageSubmitted","Stage Info":{"Stage ID":0,"Stage Attempt ID":0,"Stage Name":"bench","Number of Tasks":100000,"Parent IDs":[],"RDD Info":[{"Name":"FileScanRDD"}],"Submission Time":1000}}\n')
        for tid in range(100_000):
            fh.write(
                f'{{"Event":"SparkListenerTaskEnd","Stage ID":0,"Stage Attempt ID":0,'
                f'"Task Info":{{"Task ID":{tid},"Launch Time":1000,"Finish Time":{1500 + (tid % 500)},"Failed":false}},'
                f'"Task End Reason":{{"Reason":"Success"}},'
                f'"Task Metrics":{{"Executor Run Time":{400 + (tid % 400)},"JVM GC Time":10,"Disk Bytes Spilled":0,'
                f'"Input Metrics":{{"Bytes Read":1048576,"Records Read":1000}}}}}}\n'
            )
        fh.write('{"Event":"SparkListenerApplicationEnd","Timestamp":60000}\n')

    size_mb = os.path.getsize(big_log) / (1024 * 1024)
    t0 = time.perf_counter()
    subprocess.check_call([spark_diff_bin, "analyze", big_log], stdout=subprocess.DEVNULL)
    dt = time.perf_counter() - t0
    print(f"THROUGHPUT: {size_mb:.1f} MiB (100K tasks) parsed in {dt:.3f}s = {size_mb / dt:.1f} MiB/s", flush=True)
    print(f"EVAL SCORE: {passed}/{len(scenarios)} passed", flush=True)

    shutil.rmtree(work_dir, ignore_errors=True)
    sys.exit(0 if passed == len(scenarios) else 1)


if __name__ == "__main__":
    main()
