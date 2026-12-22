//! Core library for Apache Spark event-log ingestion, canonical IR, structural alignment,
//! and multi-dimensional regression diffing.

pub mod align;
pub mod diff;
pub mod ingest;
pub mod metric;
pub mod model;

// Legacy TUI models & parser retained for backward compatibility with `spark-tui`.
pub mod models;
pub mod parser;
