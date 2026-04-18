# Multi-Interface Architecture Design for Spark-TUI

## Overview

Transform spark-tui from a TUI-only application into a multi-interface platform supporting:
- **CLI** - Command-line output (JSON, table, summary)
- **TUI** - Terminal UI (existing)
- **REST API** - HTTP API for programmatic access
- **Web UI** - Browser-based interface

## Architecture

```
┌─────────────────────────────────────────────────────────────────┐
│                         Interfaces                               │
├──────────┬──────────┬──────────────────┬───────────────────────┤
│   CLI    │   TUI    │    REST API      │       Web UI          │
│  (clap)  │(ratatui) │ (axum/actix)     │  (served by API)      │
└────┬─────┴────┬─────┴────────┬─────────┴───────────┬───────────┘
     │          │              │                     │
     └──────────┴──────────────┴─────────────────────┘
                              │
                    ┌─────────▼─────────┐
                    │   Service Layer   │
                    │  (spark-core)     │
                    │  - SparkService   │
                    │  - Query/Filter   │
                    │  - Aggregations   │
                    └─────────┬─────────┘
                              │
                    ┌─────────▼─────────┐
                    │   Data Layer      │
                    │  - EventLog       │
                    │  - Parser         │
                    │  - Models         │
                    └─────────┬─────────┘
                              │
              ┌───────────────┼───────────────┐
              ▼               ▼               ▼
         ┌────────┐     ┌──────────┐    ┌──────────┐
         │  File  │     │ History  │    │  Live    │
         │ Parser │     │ Server   │    │ Spark    │
         │        │     │ REST API │    │ REST API │
         └────────┘     └──────────┘    └──────────┘
```

## Project Structure

```
spark-tui/
├── Cargo.toml                    # Workspace definition
├── crates/
│   ├── spark-core/               # Core library (no UI dependencies)
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── models.rs         # Domain models (moved)
│   │       ├── parser.rs         # File parser (moved)
│   │       ├── client/           # Data source clients
│   │       │   ├── mod.rs
│   │       │   ├── file.rs       # Local file source
│   │       │   └── history.rs    # History Server REST client
│   │       └── service.rs        # SparkService - query/filter/aggregate
│   │
│   ├── spark-api/                # REST API server
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── main.rs           # API server entry point
│   │       ├── routes/           # API route handlers
│   │       │   ├── mod.rs
│   │       │   ├── applications.rs
│   │       │   ├── jobs.rs
│   │       │   ├── stages.rs
│   │       │   ├── tasks.rs
│   │       │   ├── executors.rs
│   │       │   ├── sql.rs
│   │       │   └── streaming.rs
│   │       └── dto.rs            # API response types
│   │
│   ├── spark-cli/                # CLI binary
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs
│   │       └── output/           # Output formatters
│   │           ├── mod.rs
│   │           ├── json.rs
│   │           ├── table.rs
│   │           └── summary.rs
│   │
│   ├── spark-tui/                # TUI binary (existing, refactored)
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs
│   │       ├── app.rs
│   │       ├── events.rs
│   │       └── ui/               # (existing UI code)
│   │
│   └── spark-web/                # Web UI assets
│       ├── Cargo.toml            # For embedding assets
│       ├── static/
│       │   ├── index.html
│       │   ├── app.js
│       │   └── style.css
│       └── src/
│           └── lib.rs            # Asset embedding (rust-embed)
```

## Core Components

### 1. spark-core: Service Layer

```rust
// src/service.rs
pub struct SparkService {
    event_log: SparkEventLog,
}

impl SparkService {
    // Data source constructors
    pub fn from_file(path: &Path) -> Result<Self>;
    pub async fn from_history_server(url: &str, app_id: &str) -> Result<Self>;

    // Application info
    pub fn application(&self) -> &ApplicationInfo;

    // Jobs
    pub fn jobs(&self) -> Vec<&Job>;
    pub fn job(&self, id: u64) -> Option<&Job>;
    pub fn jobs_by_status(&self, status: JobStatus) -> Vec<&Job>;

    // Stages
    pub fn stages(&self) -> Vec<&Stage>;
    pub fn stage(&self, id: u64) -> Option<&Stage>;
    pub fn stages_for_job(&self, job_id: u64) -> Vec<&Stage>;

    // Tasks
    pub fn tasks(&self) -> Vec<&Task>;
    pub fn tasks_for_stage(&self, stage_id: u64) -> Vec<&Task>;
    pub fn task_summary(&self, stage_id: u64) -> TaskSummary;

    // Executors
    pub fn executors(&self) -> Vec<&Executor>;
    pub fn executor(&self, id: &str) -> Option<&Executor>;

    // SQL
    pub fn sql_executions(&self) -> Vec<&SqlExecution>;
    pub fn sql_execution(&self, id: u64) -> Option<&SqlExecution>;

    // Streaming
    pub fn streaming_queries(&self) -> Vec<&StreamingQuery>;

    // Aggregations
    pub fn summary(&self) -> ApplicationSummary;
}

pub struct ApplicationSummary {
    pub total_jobs: usize,
    pub succeeded_jobs: usize,
    pub failed_jobs: usize,
    pub total_stages: usize,
    pub total_tasks: usize,
    pub total_executors: usize,
    pub duration_ms: Option<i64>,
    // ... more metrics
}
```

### 2. spark-api: REST Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/v1/applications` | List loaded applications |
| GET | `/api/v1/applications/{appId}` | Application details |
| GET | `/api/v1/applications/{appId}/jobs` | List jobs |
| GET | `/api/v1/applications/{appId}/jobs/{jobId}` | Job details |
| GET | `/api/v1/applications/{appId}/stages` | List stages |
| GET | `/api/v1/applications/{appId}/stages/{stageId}` | Stage details |
| GET | `/api/v1/applications/{appId}/stages/{stageId}/tasks` | Tasks for stage |
| GET | `/api/v1/applications/{appId}/executors` | List executors |
| GET | `/api/v1/applications/{appId}/sql` | SQL executions |
| GET | `/api/v1/applications/{appId}/streaming` | Streaming queries |
| GET | `/api/v1/applications/{appId}/environment` | Environment info |
| GET | `/api/v1/applications/{appId}/storage` | RDD storage |
| POST | `/api/v1/load` | Load event log from path/URL |

### 3. spark-cli: Command Interface

```bash
# Summary output (default)
spark-cli --log-file app.log

# JSON output
spark-cli --log-file app.log --format json

# Table output
spark-cli --log-file app.log --format table

# Specific resource
spark-cli --log-file app.log jobs
spark-cli --log-file app.log stages
spark-cli --log-file app.log tasks --stage 5
spark-cli --log-file app.log executors
spark-cli --log-file app.log sql
spark-cli --log-file app.log env

# From History Server
spark-cli --history-server http://localhost:18080 --app-id app-123

# Filter and query
spark-cli --log-file app.log jobs --status failed
spark-cli --log-file app.log stages --job 3
```

### 4. spark-web: Web Interface

Simple SPA served by the API server:
- Dashboard with application overview
- Tabs matching TUI (Jobs, Stages, Tasks, Executors, SQL, Streaming, Storage, Environment)
- Built with vanilla JS or lightweight framework (htmx, Alpine.js)
- Embedded in binary using rust-embed

## Technology Choices

- **REST API**: Axum (modern, async-first, Tower ecosystem)
- **Web UI**: HTMX + Alpine.js (lightweight, server-rendered, minimal JS)

## New Dependencies

```toml
# spark-core
[dependencies]
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
chrono = { version = "0.4", features = ["serde"] }
anyhow = "1.0"
reqwest = { version = "0.12", features = ["json"] }  # HTTP client for History Server
tokio = { version = "1", features = ["rt-multi-thread"] }

# spark-api
[dependencies]
spark-core = { path = "../spark-core" }
axum = "0.7"
tokio = { version = "1", features = ["full"] }
tower = "0.4"
tower-http = { version = "0.5", features = ["cors", "fs"] }
rust-embed = "8"
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"

# spark-cli
[dependencies]
spark-core = { path = "../spark-core" }
clap = { version = "4.0", features = ["derive"] }
comfy-table = "7"  # Table formatting
serde_json = "1.0"

# spark-tui
[dependencies]
spark-core = { path = "../spark-core" }
ratatui = "0.28"
crossterm = "0.28"
clap = { version = "4.0", features = ["derive"] }
tui-input = "0.8"

# spark-web (for asset embedding)
[dependencies]
rust-embed = "8"
```

## Implementation Phases

### Phase 1: Workspace Setup & Core Extraction
1. Convert to Cargo workspace
2. Create `spark-core` crate
3. Move `models.rs` and `parser.rs` to core
4. Create `SparkService` with basic query methods
5. Update `spark-tui` to depend on `spark-core`
6. Verify TUI still works

### Phase 2: CLI Interface
1. Create `spark-cli` crate
2. Implement output formatters (JSON, table, summary)
3. Add subcommands for each resource type
4. Add filtering options

### Phase 3: REST API
1. Create `spark-api` crate
2. Implement route handlers using `SparkService`
3. Add DTO types for JSON responses
4. Implement application loading endpoint
5. Add OpenAPI documentation

### Phase 4: Web UI
1. Create `spark-web` crate
2. Build simple dashboard HTML/JS
3. Embed static assets
4. Serve from API server

### Phase 5: History Server Client
1. Add `reqwest` client to `spark-core`
2. Implement History Server API client
3. Add `--history-server` option to CLI/TUI

## Files to Modify

**Existing files to move/refactor:**
- `src/models.rs` → `crates/spark-core/src/models.rs`
- `src/parser.rs` → `crates/spark-core/src/parser.rs`
- `src/main.rs` → `crates/spark-tui/src/main.rs`
- `src/app.rs` → `crates/spark-tui/src/app.rs`
- `src/events.rs` → `crates/spark-tui/src/events.rs`
- `src/ui/*` → `crates/spark-tui/src/ui/*`

**New files to create:**
- `Cargo.toml` (workspace root)
- `crates/spark-core/Cargo.toml`
- `crates/spark-core/src/lib.rs`
- `crates/spark-core/src/service.rs`
- `crates/spark-cli/Cargo.toml`
- `crates/spark-cli/src/main.rs`
- `crates/spark-api/Cargo.toml`
- `crates/spark-api/src/main.rs`
- `crates/spark-api/src/routes/*.rs`
- `crates/spark-web/Cargo.toml`
- `crates/spark-web/static/*`

## Verification

1. **Core library**: `cargo test -p spark-core`
2. **TUI**: `cargo run -p spark-tui -- -l test-data/event.log`
3. **CLI**: `cargo run -p spark-cli -- -l test-data/event.log jobs`
4. **API**: `cargo run -p spark-api -- -l test-data/event.log` then `curl localhost:8080/api/v1/applications`
5. **Web**: Open `http://localhost:8080` in browser
