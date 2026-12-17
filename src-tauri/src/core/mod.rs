//! Rust ports of the Python `authorleads` core modules.
//!
//! Rust desktop application core. Python remains available for the standalone
//! CLI and golden-reference tests; the Tauri app runs this code in-process.

pub mod config;
pub mod control;
pub mod directory;
pub mod dual_llm;
pub mod events;
pub mod exporter;
pub mod fetch;
pub mod fetcher;
pub mod filters;
pub mod llm;
pub mod parser;
pub mod phonemail;
pub mod pipeline;
pub mod robots;
pub mod runner;
pub mod schema;
pub mod web_search;
pub mod website_search;

/// A record as it flows through the pipeline.
///
/// Python passes plain `dict`s between modules; the port keeps the same shape
/// (`serde_json::Map`) so the golden fixtures and the `record_to_spreadsheet_row`
/// mapping transfer without a lossy translation layer.
pub type Record = serde_json::Map<String, serde_json::Value>;
