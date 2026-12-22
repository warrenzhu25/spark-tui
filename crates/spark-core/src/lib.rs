//! Core library for Apache Spark event-log ingestion, canonical IR, structural alignment,
//! and multi-dimensional regression diffing.

pub mod align;
pub mod critical_path;
pub mod diff;
pub mod ingest;
pub mod lz4block;
pub mod metric;
pub mod model;
pub mod shs;

// Legacy TUI models & parser retained for backward compatibility with `spark-tui`.
pub mod models;
pub mod parser;
