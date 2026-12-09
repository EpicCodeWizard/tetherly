//! notifications, phone side: the ANCS protocol and state machine, the
//! notification model, filters, app names, the resolved settings and the
//! output event taxonomy with its human and NDJSON sinks.

pub mod ancs;
pub mod app_names;
pub mod cli;
pub mod config;
pub mod console;
pub mod engine;
pub mod filter;
pub mod model;
pub mod output;
pub mod util_time;

mod engine_link;

/// Error types and exit codes; they live with the Bluetooth layer that raises most of them.
pub use bluetooth::ancs::error;
pub(crate) use logging::timeline as notify_latency;
