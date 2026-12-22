//! Spark History Server (SHS) REST API adapter (`shs://host:18080/app-id`).
//!
//! Normalizes SHS REST responses into the canonical `AppSnapshot` IR with strict `app_id`
//! validation, `/sql` pagination, fail-closed error handling, and credential redaction.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime};
use serde_json::Value;

use crate::ingest::parse_physical_plan_summary;
use crate::metric::MetricId;
use crate::model::{
    AppMeta, AppSnapshot, Capabilities, DistSketch, ExecutorTimelineSummary, JobRecord,
    SqlExecutionRecord, StageRecord,
};

const SQL_PAGE_SIZE: usize = 100;

/// Parse a URI of the form `shs://host:port/app-id` or `shs+https://host:port/app-id`.
pub fn parse_shs_uri(uri: &str) -> Result<(String, String)> {
    let (scheme, rest) = if let Some(r) = uri.strip_prefix("shs+https://") {
        ("https", r)
    } else if let Some(r) = uri.strip_prefix("shs://") {
        ("http", r)
    } else {
        bail!("Invalid SHS URI '{uri}': expected 'shs://host:port/app_id' or 'shs+https://...'");
    };
    let (authority, app_id) = rest
        .rsplit_once('/')
        .with_context(|| format!("Missing app_id in SHS URI '{uri}'"))?;
    validate_app_id(app_id)?;
    let base_url = format!("{scheme}://{}", authority.trim_end_matches('/'));
    Ok((base_url, app_id.to_string()))
}

/// Validate a Spark `app_id` or `attempt_id` to prevent URL path traversal (including `"."` / `".."`).
pub fn validate_app_id(app_id: &str) -> Result<()> {
    let first_ok = app_id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if !first_ok
        || app_id.contains("..")
        || !app_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!(
            "Invalid Spark app_id '{app_id}': must start with [A-Za-z0-9] and contain only [A-Za-z0-9._-] without '..'"
        );
    }
    Ok(())
}

/// Strip `user:pass@` credentials from a URI before storing in `meta.source_uri` or logs.
pub fn redact_uri(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_string();
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    let clean_authority = match authority.rsplit_once('@') {
        Some((_, host)) => host,
        None => authority,
    };
    format!("{scheme}://{clean_authority}{path}")
}

/// Fetch a Spark application from a History Server REST API and normalize into `AppSnapshot`.
pub fn load_from_shs(uri: &str) -> Result<AppSnapshot> {
    let (base_url, app_id) = parse_shs_uri(uri)?;
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build();

    let app_json = get_json_required(&agent, &format!("{base_url}/api/v1/applications/{app_id}"))?;
    let attempt_id = select_latest_attempt(&app_json)
        .and_then(|a| a.get("attemptId"))
        .and_then(|v| v.as_str())
        .map(String::from);
    if let Some(ref att) = attempt_id {
        validate_app_id(att)?;
    }

    let prefix = match &attempt_id {
        Some(att) => format!("{base_url}/api/v1/applications/{app_id}/{att}"),
        None => format!("{base_url}/api/v1/applications/{app_id}"),
    };

    // Required endpoints: propagate all transport/auth/5xx errors.
    let jobs_json = get_json_required(&agent, &format!("{prefix}/jobs"))?;
    let stages_json = get_json_required(&agent, &format!("{prefix}/stages?details=false"))?;

    // Optional endpoints: tolerate HTTP 404 only; propagate all other errors.
    let env_json = get_json_optional(&agent, &format!("{prefix}/environment"))?;
    let executors_json = get_json_optional(&agent, &format!("{prefix}/allexecutors"))?;

    // Paginate `/sql` (SHS defaults to `length=20`).
    let mut sql_items: Vec<Value> = Vec::new();
    let mut has_sql_endpoint = false;
    let mut offset = 0usize;
    loop {
        let url = format!(
            "{prefix}/sql?details=true&planDescription=true&offset={offset}&length={SQL_PAGE_SIZE}"
        );
        match get_json_optional(&agent, &url)? {
            Some(Value::Array(page)) => {
                has_sql_endpoint = true;
                let count = page.len();
                sql_items.extend(page);
                if count < SQL_PAGE_SIZE {
                    break;
                }
                offset += count;
            }
            Some(_) | None => break,
        }
    }

    Ok(snapshot_from_shs_json(
        &redact_uri(uri),
        &app_id,
        &app_json,
        env_json.as_ref(),
        &jobs_json,
        &stages_json,
        executors_json.as_ref(),
        if has_sql_endpoint {
            Some(&sql_items)
        } else {
            None
        },
    ))
}

fn select_latest_attempt(app_json: &Value) -> Option<&Value> {
    app_json
        .get("attempts")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().max_by_key(|a| {
                a.get("startTimeEpoch")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            })
        })
}

/// Pure normalization from SHS JSON payloads into `AppSnapshot` (unit-testable without network).
#[allow(clippy::too_many_arguments)]
pub fn snapshot_from_shs_json(
    source_uri: &str,
    fallback_app_id: &str,
    app_json: &Value,
    env_json: Option<&Value>,
    jobs_json: &Value,
    stages_json: &Value,
    executors_json: Option<&Value>,
    sql_items: Option<&[Value]>,
) -> AppSnapshot {
    let latest = select_latest_attempt(app_json);
    let start_ms = latest
        .and_then(|a| a.get("startTimeEpoch").and_then(|v| v.as_i64()))
        .unwrap_or(0);
    let end_ms = latest.and_then(|a| a.get("endTimeEpoch").and_then(|v| v.as_i64()));
    let wall_ms = latest
        .and_then(|a| a.get("duration").and_then(|v| v.as_u64()))
        .unwrap_or_else(|| {
            end_ms
                .map(|e| e.saturating_sub(start_ms).max(0) as u64)
                .unwrap_or(0)
        });

    let meta = AppMeta {
        app_id: app_json
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(fallback_app_id)
            .to_string(),
        app_name: app_json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        spark_version: latest
            .and_then(|a| a.get("appSparkVersion").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string(),
        engine: crate::model::ExecutionEngine::VanillaSpark,
        engine_version: None,
        user: latest
            .and_then(|a| a.get("sparkUser").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string(),
        start_time_ms: start_ms,
        end_time_ms: end_ms,
        wall_time_ms: wall_ms,
        source_uri: source_uri.to_string(),
        skipped_lines: 0,
    };

    let mut capabilities = Capabilities {
        has_task_distributions: false, // SHS summary endpoint provides stage totals, not per-task quantiles.
        ..Capabilities::default()
    };

    // Environment
    let mut config = BTreeMap::new();
    if let Some(env) = env_json {
        capabilities.has_config = true;
        for section in ["sparkProperties", "hadoopProperties"] {
            if let Some(arr) = env.get(section).and_then(|v| v.as_array()) {
                for pair in arr {
                    if let Some(kv) = pair.as_array() {
                        if kv.len() == 2 {
                            if let (Some(k), Some(v)) = (kv[0].as_str(), kv[1].as_str()) {
                                config.insert(k.to_string(), v.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    // SQL executions (also build job_id -> sql_execution_id mapping)
    let mut sql_executions = Vec::new();
    let mut job_to_sql: HashMap<u64, u64> = HashMap::new();
    if let Some(items) = sql_items {
        capabilities.has_sql_plans = true;
        for q in items {
            let execution_id = q.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            for field in ["successJobIds", "failedJobIds", "runningJobIds"] {
                if let Some(arr) = q.get(field).and_then(|v| v.as_array()) {
                    for jid in arr.iter().filter_map(|x| x.as_u64()) {
                        job_to_sql.insert(jid, execution_id);
                    }
                }
            }
            let plan = q
                .get("planDescription")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let summary = parse_physical_plan_summary(&plan);
            sql_executions.push(SqlExecutionRecord {
                execution_id,
                description: q
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                physical_plan_description: plan,
                start_time_ms: parse_iso_ms(q.get("submissionTime")).unwrap_or(0),
                end_time_ms: None,
                duration_ms: q.get("duration").and_then(|v| v.as_u64()).unwrap_or(0),
                operators: summary.operators,
                join_strategies: summary.join_strategies,
                exchange_count: summary.exchange_count,
                aqe_enabled: summary.aqe_enabled,
                native_operators: summary.native_operators,
                fallback_nodes: 0,
                native_transitions: summary.native_transitions,
                fallback_reasons: summary.fallback_reasons,
            });
        }
    }

    // Jobs (also propagate sql_execution_id to stages)
    let mut jobs = Vec::new();
    let mut stage_to_sql: HashMap<u64, u64> = HashMap::new();
    if let Some(arr) = jobs_json.as_array() {
        capabilities.has_jobs_and_stages = true;
        for j in arr {
            let job_id = j.get("jobId").and_then(|v| v.as_u64()).unwrap_or(0);
            let stage_ids: Vec<u64> = j
                .get("stageIds")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_u64()).collect())
                .unwrap_or_default();
            let sql_id = job_to_sql.get(&job_id).copied();
            if let Some(sid_sql) = sql_id {
                for &sid in &stage_ids {
                    stage_to_sql.insert(sid, sid_sql);
                }
            }
            let sub_ms = parse_iso_ms(j.get("submissionTime")).unwrap_or(0);
            let comp_ms = parse_iso_ms(j.get("completionTime"));
            let duration_ms = comp_ms
                .map(|c| c.saturating_sub(sub_ms).max(0) as u64)
                .unwrap_or(0);
            let succeeded = j
                .get("status")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s == "SUCCEEDED");
            jobs.push(JobRecord {
                job_id,
                stage_ids,
                submission_time_ms: sub_ms,
                completion_time_ms: comp_ms,
                duration_ms,
                succeeded,
                sql_execution_id: sql_id,
            });
        }
    }

    // Stages (skip SKIPPED / PENDING stages to match EventLog semantics)
    let mut stages = Vec::new();
    if let Some(arr) = stages_json.as_array() {
        capabilities.has_jobs_and_stages = true;
        for s in arr {
            let status = s.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(status, "SKIPPED" | "PENDING") {
                continue;
            }
            let stage_id = s.get("stageId").and_then(|v| v.as_u64()).unwrap_or(0);
            let attempt_id = s.get("attemptId").and_then(|v| v.as_u64()).unwrap_or(0);
            let sub_ms = parse_iso_ms(s.get("submissionTime"));
            let comp_ms = parse_iso_ms(s.get("completionTime"));
            let wall_time_ms = match (sub_ms, comp_ms) {
                (Some(a), Some(b)) => b.saturating_sub(a).max(0) as u64,
                _ => 0,
            };
            let mut metrics = BTreeMap::new();
            for (field, mid) in [
                ("executorRunTime", MetricId::ExecutorRunTimeMs),
                ("jvmGcTime", MetricId::JvmGcTimeMs),
                ("inputBytes", MetricId::InputBytes),
                ("inputRecords", MetricId::InputRecords),
                ("outputBytes", MetricId::OutputBytes),
                ("shuffleReadBytes", MetricId::ShuffleReadBytes),
                ("shuffleWriteBytes", MetricId::ShuffleWriteBytes),
                ("memoryBytesSpilled", MetricId::MemorySpillBytes),
                ("diskBytesSpilled", MetricId::DiskSpillBytes),
            ] {
                if let Some(v) = s.get(field).and_then(|x| x.as_f64()) {
                    if v > 0.0 {
                        let mut sk = DistSketch::new();
                        sk.add(v);
                        metrics.insert(mid, sk);
                    }
                }
            }
            stages.push(StageRecord {
                stage_id,
                attempt_id,
                name: s
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                details: s
                    .get("details")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                parent_ids: Vec::new(),
                rdd_names: Vec::new(),
                num_tasks: s.get("numTasks").and_then(|v| v.as_u64()).unwrap_or(0),
                completed_tasks: s
                    .get("numCompleteTasks")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                failed_tasks: s
                    .get("numFailedTasks")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                submission_time_ms: sub_ms,
                completion_time_ms: comp_ms,
                wall_time_ms,
                failed: status == "FAILED",
                failure_reason: s
                    .get("failureReason")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                sql_execution_id: stage_to_sql.get(&stage_id).copied(),
                metrics,
                host_stats: BTreeMap::new(),
            });
        }
    }

    // Executors
    let mut executors = ExecutorTimelineSummary::default();
    if let Some(arr) = executors_json.and_then(|v| v.as_array()) {
        capabilities.has_executor_timeline = true;
        for ex in arr {
            if ex.get("id").and_then(|v| v.as_str()) == Some("driver") {
                continue;
            }
            executors.total_added += 1;
            executors.total_cores += ex.get("totalCores").and_then(|v| v.as_u64()).unwrap_or(0);
            if ex.get("isActive").and_then(|v| v.as_bool()) == Some(false) {
                executors.total_removed += 1;
                if let Some(reason) = ex.get("removeReason").and_then(|v| v.as_str()) {
                    if !reason.is_empty() {
                        executors.removed_reasons.push(reason.to_string());
                    }
                }
            }
        }
    }

    AppSnapshot {
        schema_version: AppSnapshot::CURRENT_SCHEMA_VERSION,
        meta,
        capabilities,
        config,
        jobs,
        stages,
        sql_executions,
        executors,
    }
}

fn get_json_required(agent: &ureq::Agent, url: &str) -> Result<Value> {
    let safe_url = redact_uri(url);
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| anyhow::anyhow!("SHS GET failed ({safe_url}): {e}"))?;
    resp.into_json()
        .with_context(|| format!("SHS response was not valid JSON: {safe_url}"))
}

fn get_json_optional(agent: &ureq::Agent, url: &str) -> Result<Option<Value>> {
    let safe_url = redact_uri(url);
    match agent.get(url).call() {
        Ok(resp) => {
            let val: Value = resp
                .into_json()
                .with_context(|| format!("SHS response was not valid JSON: {safe_url}"))?;
            Ok(Some(val))
        }
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => bail!("SHS GET failed ({safe_url}): {e}"),
    }
}

fn parse_iso_ms(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.3fGMT") {
        return Some(dt.and_utc().timestamp_millis());
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}
