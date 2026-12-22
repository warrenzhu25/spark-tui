use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;

use crate::models::*;

pub fn parse_event_log(log_path: &Path) -> Result<SparkEventLog> {
    let reader = spark_core::ingest::open_maybe_compressed(log_path)?;

    let mut application_info = None;
    let mut jobs = HashMap::new();
    let mut stages = HashMap::new();
    let mut tasks = HashMap::new();
    let mut executors = HashMap::new();
    let mut environment = Environment {
        spark_properties: HashMap::new(),
        hadoop_properties: HashMap::new(),
        system_properties: HashMap::new(),
        classpath_entries: HashMap::new(),
    };
    let mut sql_executions = HashMap::new();
    let mut streaming_queries = HashMap::new();

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event): Result<Value, _> = serde_json::from_str(trimmed) else {
            continue;
        };

        if let Some(event_type) = event.get("Event").and_then(|v| v.as_str()) {
            match event_type {
                "SparkListenerApplicationStart" => {
                    application_info = Some(parse_application_start(&event)?);
                }
                "SparkListenerApplicationEnd" => {
                    if let Some(ref mut app_info) = application_info {
                        app_info.end_time = parse_timestamp(&event, "Timestamp");
                    }
                }
                "SparkListenerJobStart" => {
                    let job = parse_job_start(&event)?;
                    jobs.insert(job.job_id, job);
                }
                "SparkListenerJobEnd" => {
                    if let Some(job_id) = event.get("Job ID").and_then(|v| v.as_u64()) {
                        if let Some(job) = jobs.get_mut(&job_id) {
                            job.completion_time = parse_timestamp(&event, "Completion Time");
                            job.status = parse_job_result(&event);
                        }
                    }
                }
                "SparkListenerStageSubmitted" => {
                    let stage = parse_stage_submitted(&event)?;
                    stages.insert(stage.stage_id, stage);
                }
                "SparkListenerStageCompleted" => {
                    if let Some(stage_info) = event.get("Stage Info") {
                        if let Some(stage_id) = stage_info.get("Stage ID").and_then(|v| v.as_u64())
                        {
                            if let Some(stage) = stages.get_mut(&stage_id) {
                                stage.completion_time =
                                    parse_timestamp(stage_info, "Completion Time");
                                stage.status = if stage_info.get("Failure Reason").is_some() {
                                    StageStatus::Failed
                                } else {
                                    StageStatus::Complete
                                };
                            }
                        }
                    }
                }
                "SparkListenerTaskStart" => {
                    let task = parse_task_start(&event)?;
                    tasks.insert(task.task_id, task);
                }
                "SparkListenerTaskEnd" => {
                    if let Some(task_info) = event.get("Task Info") {
                        if let Some(task_id) = task_info.get("Task ID").and_then(|v| v.as_u64()) {
                            if let Some(task) = tasks.get_mut(&task_id) {
                                task.finish_time = parse_timestamp(task_info, "Finish Time");
                                task.status = parse_task_status(task_info);
                                task.metrics = parse_task_metrics(&event);
                            }
                        }
                    }
                }
                "SparkListenerExecutorAdded" => {
                    let executor = parse_executor_added(&event)?;
                    executors.insert(executor.executor_id.clone(), executor);
                }
                "SparkListenerExecutorRemoved" => {
                    if let Some(executor_id) = event.get("Executor ID").and_then(|v| v.as_str()) {
                        if let Some(executor) = executors.get_mut(executor_id) {
                            executor.is_active = false;
                        }
                    }
                }
                "SparkListenerEnvironmentUpdate" => {
                    environment = parse_environment_update(&event)?;
                }
                "SparkListenerSQLExecutionStart" => {
                    let sql_execution = parse_sql_execution_start(&event)?;
                    sql_executions.insert(sql_execution.execution_id, sql_execution);
                }
                "SparkListenerSQLExecutionEnd" => {
                    if let Some(execution_id) = event.get("executionId").and_then(|v| v.as_u64()) {
                        if let Some(sql_execution) = sql_executions.get_mut(&execution_id) {
                            sql_execution.completion_time = parse_timestamp(&event, "time");
                            sql_execution.status = crate::models::SqlExecutionStatus::Completed;
                        }
                    }
                }
                "org.apache.spark.sql.streaming.StreamingQueryListener$QueryProgressEvent" => {
                    let streaming_query = parse_streaming_query_progress(&event)?;
                    streaming_queries.insert(streaming_query.id.clone(), streaming_query);
                }
                "org.apache.spark.sql.streaming.StreamingQueryListener$QueryStartedEvent" => {
                    let streaming_query = parse_streaming_query_started(&event)?;
                    streaming_queries.insert(streaming_query.id.clone(), streaming_query);
                }
                "org.apache.spark.sql.streaming.StreamingQueryListener$QueryTerminatedEvent" => {
                    if let Some(query_id) = event.get("id").and_then(|v| v.as_str()) {
                        if let Some(query) = streaming_queries.get_mut(query_id) {
                            query.status = crate::models::StreamingQueryStatus::Terminated;
                        }
                    }
                }
                _ => {
                    // Ignore other event types for now
                }
            }
        }
    }

    let application_info =
        application_info.context("No application start event found in event log")?;

    Ok(SparkEventLog {
        application_info,
        jobs,
        stages,
        tasks,
        executors,
        environment,
        sql_executions,
        streaming_queries,
    })
}

fn parse_application_start(event: &Value) -> Result<ApplicationInfo> {
    let app_name = event
        .get("App Name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();

    let app_id = event
        .get("App ID")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();

    let start_time = parse_timestamp(event, "Timestamp").unwrap_or_else(Utc::now);

    let user = event
        .get("User")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();

    let spark_version = event
        .get("Spark Version")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();

    Ok(ApplicationInfo {
        app_id,
        app_name,
        app_attempt_id: event
            .get("App Attempt ID")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        start_time,
        end_time: None,
        user,
        spark_version,
    })
}

fn parse_job_start(event: &Value) -> Result<Job> {
    let job_id = event
        .get("Job ID")
        .and_then(|v| v.as_u64())
        .context("Missing Job ID")?;

    let submission_time = parse_timestamp(event, "Submission Time").unwrap_or_else(Utc::now);

    let stage_ids = event
        .get("Stage IDs")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_u64()).collect())
        .unwrap_or_default();

    Ok(Job {
        job_id,
        name: format!("Job {}", job_id),
        description: None,
        submission_time,
        completion_time: None,
        stage_ids,
        status: JobStatus::Running,
        num_tasks: 0,
        num_active_tasks: 0,
        num_completed_tasks: 0,
        num_skipped_tasks: 0,
        num_failed_tasks: 0,
    })
}

fn parse_stage_submitted(event: &Value) -> Result<Stage> {
    let stage_info = event.get("Stage Info").context("Missing Stage Info")?;

    let stage_id = stage_info
        .get("Stage ID")
        .and_then(|v| v.as_u64())
        .context("Missing Stage ID")?;

    let stage_attempt_id = stage_info
        .get("Stage Attempt ID")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let name = stage_info
        .get("Stage Name")
        .and_then(|v| v.as_str())
        .unwrap_or(&format!("Stage {}", stage_id))
        .to_string();

    let num_tasks = stage_info
        .get("Number of Tasks")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let submission_time = parse_timestamp(stage_info, "Submission Time");

    let parent_ids = stage_info
        .get("Parent IDs")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_u64()).collect())
        .unwrap_or_default();

    let rdd_info = stage_info
        .get("RDD Info")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| parse_rdd_info(v).ok()).collect())
        .unwrap_or_default();

    Ok(Stage {
        stage_id,
        stage_attempt_id,
        name,
        num_tasks,
        parent_ids,
        rdd_info,
        submission_time,
        completion_time: None,
        status: StageStatus::Active,
        task_metrics: None,
    })
}

fn parse_task_start(event: &Value) -> Result<Task> {
    let task_info = event.get("Task Info").context("Missing Task Info")?;

    let task_id = task_info
        .get("Task ID")
        .and_then(|v| v.as_u64())
        .context("Missing Task ID")?;

    let stage_id = task_info
        .get("Stage ID")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let stage_attempt_id = task_info
        .get("Stage Attempt ID")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let partition_id = task_info
        .get("Partition ID")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let executor_id = task_info
        .get("Executor ID")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let host = task_info
        .get("Host")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let launch_time = parse_timestamp(task_info, "Launch Time").unwrap_or_else(Utc::now);

    Ok(Task {
        task_id,
        stage_id,
        stage_attempt_id,
        partition_id,
        executor_id,
        host,
        launch_time,
        finish_time: None,
        status: TaskStatus::Running,
        metrics: None,
    })
}

fn parse_executor_added(event: &Value) -> Result<Executor> {
    let executor_id = event
        .get("Executor ID")
        .and_then(|v| v.as_str())
        .context("Missing Executor ID")?
        .to_string();

    let executor_info = event
        .get("Executor Info")
        .context("Missing Executor Info")?;

    let host = executor_info
        .get("Host")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    let total_cores = executor_info
        .get("Total Cores")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u32;

    let max_memory = executor_info
        .get("Maximum Memory")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    Ok(Executor {
        executor_id,
        host,
        port: 0,
        is_active: true,
        total_cores,
        max_tasks: total_cores,
        active_tasks: 0,
        failed_tasks: 0,
        completed_tasks: 0,
        total_tasks: 0,
        total_duration: 0,
        total_gc_time: 0,
        total_input_bytes: 0,
        total_shuffle_read: 0,
        total_shuffle_write: 0,
        max_memory,
        max_on_heap_memory: 0,
        max_off_heap_memory: 0,
        memory_used: 0,
        disk_used: 0,
    })
}

fn parse_environment_update(event: &Value) -> Result<Environment> {
    let spark_properties = parse_properties(event, "Spark Properties");
    let hadoop_properties = parse_properties(event, "Hadoop Properties");
    let system_properties = parse_properties(event, "System Properties");
    let classpath_entries = parse_properties(event, "Classpath Entries");

    Ok(Environment {
        spark_properties,
        hadoop_properties,
        system_properties,
        classpath_entries,
    })
}

fn parse_properties(event: &Value, key: &str) -> HashMap<String, String> {
    event
        .get(key)
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_rdd_info(value: &Value) -> Result<RddInfo> {
    let rdd_id = value
        .get("RDD ID")
        .and_then(|v| v.as_u64())
        .context("Missing RDD ID")?;

    let name = value
        .get("Name")
        .and_then(|v| v.as_str())
        .unwrap_or(&format!("RDD {}", rdd_id))
        .to_string();

    Ok(RddInfo {
        rdd_id,
        name,
        num_partitions: value
            .get("Number of Partitions")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        storage_level: value
            .get("Storage Level")
            .and_then(|v| v.as_str())
            .unwrap_or("NONE")
            .to_string(),
        num_cached_partitions: value
            .get("Number of Cached Partitions")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        memory_size: value
            .get("Memory Size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        disk_size: value.get("Disk Size").and_then(|v| v.as_u64()).unwrap_or(0),
    })
}

fn parse_task_metrics(event: &Value) -> Option<TaskMetrics> {
    let metrics = event.get("Task Metrics")?;

    Some(TaskMetrics {
        execution_time: metrics
            .get("Executor Run Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cpu_time: metrics
            .get("Executor CPU Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        gc_time: metrics
            .get("JVM GC Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        result_size: metrics
            .get("Result Size")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        jvm_gc_time: metrics
            .get("JVM GC Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        result_serialization_time: metrics
            .get("Result Serialization Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        memory_bytes_spilled: metrics
            .get("Memory Bytes Spilled")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        disk_bytes_spilled: metrics
            .get("Disk Bytes Spilled")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        peak_execution_memory: metrics
            .get("Peak Execution Memory")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        input_metrics: parse_input_metrics(metrics),
        output_metrics: parse_output_metrics(metrics),
        shuffle_read_metrics: parse_shuffle_read_metrics(metrics),
        shuffle_write_metrics: parse_shuffle_write_metrics(metrics),
    })
}

fn parse_input_metrics(metrics: &Value) -> Option<InputMetrics> {
    let input = metrics.get("Input Metrics")?;
    Some(InputMetrics {
        bytes_read: input
            .get("Bytes Read")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        records_read: input
            .get("Records Read")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    })
}

fn parse_output_metrics(metrics: &Value) -> Option<OutputMetrics> {
    let output = metrics.get("Output Metrics")?;
    Some(OutputMetrics {
        bytes_written: output
            .get("Bytes Written")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        records_written: output
            .get("Records Written")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    })
}

fn parse_shuffle_read_metrics(metrics: &Value) -> Option<ShuffleReadMetrics> {
    let shuffle_read = metrics.get("Shuffle Read Metrics")?;
    Some(ShuffleReadMetrics {
        remote_blocks_fetched: shuffle_read
            .get("Remote Blocks Fetched")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        local_blocks_fetched: shuffle_read
            .get("Local Blocks Fetched")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        fetch_wait_time: shuffle_read
            .get("Fetch Wait Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        remote_bytes_read: shuffle_read
            .get("Remote Bytes Read")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        local_bytes_read: shuffle_read
            .get("Local Bytes Read")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        records_read: shuffle_read
            .get("Records Read")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    })
}

fn parse_shuffle_write_metrics(metrics: &Value) -> Option<ShuffleWriteMetrics> {
    let shuffle_write = metrics.get("Shuffle Write Metrics")?;
    Some(ShuffleWriteMetrics {
        bytes_written: shuffle_write
            .get("Bytes Written")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        write_time: shuffle_write
            .get("Write Time")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        records_written: shuffle_write
            .get("Records Written")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    })
}

fn parse_timestamp(event: &Value, key: &str) -> Option<DateTime<Utc>> {
    event
        .get(key)
        .and_then(|v| v.as_u64())
        .and_then(|timestamp| {
            DateTime::from_timestamp(
                timestamp as i64 / 1000,
                ((timestamp % 1000) * 1_000_000) as u32,
            )
        })
}

fn parse_job_result(event: &Value) -> JobStatus {
    match event
        .get("Job Result")
        .and_then(|v| v.get("Result"))
        .and_then(|v| v.as_str())
    {
        Some("JobSucceeded") => JobStatus::Succeeded,
        Some("JobFailed") => JobStatus::Failed,
        _ => JobStatus::Unknown,
    }
}

fn parse_task_status(task_info: &Value) -> TaskStatus {
    if task_info
        .get("Failed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        TaskStatus::Failed
    } else if task_info
        .get("Killed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        TaskStatus::Killed
    } else if task_info
        .get("Finished")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        TaskStatus::Success
    } else {
        TaskStatus::Running
    }
}

fn parse_sql_execution_start(event: &Value) -> Result<crate::models::SqlExecution> {
    let execution_id = event
        .get("executionId")
        .and_then(|v| v.as_u64())
        .context("Missing execution ID")?;

    let description = event
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("SQL Execution")
        .to_string();

    let details = event
        .get("details")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let physical_plan = event
        .get("physicalPlanDescription")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let submission_time = parse_timestamp(event, "time").unwrap_or_else(Utc::now);

    Ok(crate::models::SqlExecution {
        execution_id,
        description,
        details,
        physical_plan_description: physical_plan,
        submission_time,
        completion_time: None,
        status: crate::models::SqlExecutionStatus::Running,
        jobs: Vec::new(),
        stages: Vec::new(),
        metrics: Vec::new(),
    })
}

fn parse_streaming_query_progress(event: &Value) -> Result<crate::models::StreamingQuery> {
    let progress = event
        .get("progress")
        .context("Missing progress in streaming query event")?;

    let id = progress
        .get("id")
        .and_then(|v| v.as_str())
        .context("Missing query ID")?
        .to_string();

    let run_id = progress
        .get("runId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let name = progress
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Streaming Query")
        .to_string();

    let timestamp = parse_timestamp(progress, "timestamp").unwrap_or_else(Utc::now);

    let batch_id = progress
        .get("batchId")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let batch_duration = progress
        .get("batchDuration")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let durations = parse_streaming_durations(progress.get("durationMs"));
    let event_time = parse_streaming_event_time(progress.get("eventTime"));
    let state_operators = parse_state_operators(progress.get("stateOperators"));
    let sources = parse_sources(progress.get("sources"));
    let sink = parse_sink(progress.get("sink"));

    Ok(crate::models::StreamingQuery {
        id,
        run_id,
        name,
        timestamp,
        batch_id,
        batch_duration,
        durationMs: durations,
        eventTime: event_time,
        stateOperators: state_operators,
        sources,
        sink,
        status: crate::models::StreamingQueryStatus::Active,
    })
}

fn parse_streaming_query_started(event: &Value) -> Result<crate::models::StreamingQuery> {
    let id = event
        .get("id")
        .and_then(|v| v.as_str())
        .context("Missing query ID")?
        .to_string();

    let run_id = event
        .get("runId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let name = event
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Streaming Query")
        .to_string();

    let timestamp = parse_timestamp(event, "timestamp").unwrap_or_else(Utc::now);

    Ok(crate::models::StreamingQuery {
        id,
        run_id,
        name,
        timestamp,
        batch_id: 0,
        batch_duration: 0,
        durationMs: crate::models::StreamingDurations {
            addBatch: 0,
            getBatch: 0,
            latestOffset: 0,
            queryPlanning: 0,
            triggerExecution: 0,
            walCommit: 0,
        },
        eventTime: crate::models::StreamingEventTime {
            avg: None,
            max: None,
            min: None,
            watermark: None,
        },
        stateOperators: Vec::new(),
        sources: Vec::new(),
        sink: crate::models::SinkProgress {
            description: "".to_string(),
            numOutputRows: 0,
            metrics: HashMap::new(),
        },
        status: crate::models::StreamingQueryStatus::Active,
    })
}

fn parse_streaming_durations(durations: Option<&Value>) -> crate::models::StreamingDurations {
    let durations = match durations {
        Some(d) => d,
        None => {
            return crate::models::StreamingDurations {
                addBatch: 0,
                getBatch: 0,
                latestOffset: 0,
                queryPlanning: 0,
                triggerExecution: 0,
                walCommit: 0,
            }
        }
    };

    crate::models::StreamingDurations {
        addBatch: durations
            .get("addBatch")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        getBatch: durations
            .get("getBatch")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        latestOffset: durations
            .get("latestOffset")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        queryPlanning: durations
            .get("queryPlanning")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        triggerExecution: durations
            .get("triggerExecution")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        walCommit: durations
            .get("walCommit")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    }
}

fn parse_streaming_event_time(event_time: Option<&Value>) -> crate::models::StreamingEventTime {
    let event_time = match event_time {
        Some(et) => et,
        None => {
            return crate::models::StreamingEventTime {
                avg: None,
                max: None,
                min: None,
                watermark: None,
            }
        }
    };

    crate::models::StreamingEventTime {
        avg: event_time
            .get("avg")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        max: event_time
            .get("max")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        min: event_time
            .get("min")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        watermark: event_time
            .get("watermark")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    }
}

fn parse_state_operators(operators: Option<&Value>) -> Vec<crate::models::StateOperatorProgress> {
    let empty_vec = vec![];
    let operators = match operators {
        Some(ops) => ops.as_array().unwrap_or(&empty_vec),
        None => return Vec::new(),
    };

    operators
        .iter()
        .filter_map(|op| {
            Some(crate::models::StateOperatorProgress {
                operatorName: op.get("operatorName")?.as_str()?.to_string(),
                numRowsTotal: op.get("numRowsTotal").and_then(|v| v.as_u64()).unwrap_or(0),
                numRowsUpdated: op
                    .get("numRowsUpdated")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                memoryUsedBytes: op
                    .get("memoryUsedBytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                customMetrics: HashMap::new(),
            })
        })
        .collect()
}

fn parse_sources(sources: Option<&Value>) -> Vec<crate::models::SourceProgress> {
    let empty_vec = vec![];
    let sources = match sources {
        Some(srcs) => srcs.as_array().unwrap_or(&empty_vec),
        None => return Vec::new(),
    };

    sources
        .iter()
        .filter_map(|src| {
            Some(crate::models::SourceProgress {
                description: src.get("description")?.as_str()?.to_string(),
                startOffset: src
                    .get("startOffset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                endOffset: src
                    .get("endOffset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                latestOffset: src
                    .get("latestOffset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                numInputRows: src
                    .get("numInputRows")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                inputRowsPerSecond: src
                    .get("inputRowsPerSecond")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
                processedRowsPerSecond: src
                    .get("processedRowsPerSecond")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0),
                metrics: HashMap::new(),
            })
        })
        .collect()
}

fn parse_sink(sink: Option<&Value>) -> crate::models::SinkProgress {
    let sink = match sink {
        Some(s) => s,
        None => {
            return crate::models::SinkProgress {
                description: "".to_string(),
                numOutputRows: 0,
                metrics: HashMap::new(),
            }
        }
    };

    crate::models::SinkProgress {
        description: sink
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        numOutputRows: sink
            .get("numOutputRows")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        metrics: HashMap::new(),
    }
}
