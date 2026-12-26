//! Logging, telemetry and latency events, one implementation per job for every feature.
//!
//! - [`console`]: a feature's console text (host `Ctx`, buffer or stdio), quit and verbose flags
//! - [`file`]: log files (daily rolling, change-only, process-wide timestamped), [`crash`] dumps
//! - [`latency`]: the `latency` event format; [`stats`]: per-second stage windows for it
//! - [`telemetry`], [`percentile`], [`histogram`], [`timeline`]: tables and summaries
//! - [`hot`], [`spsc`], [`ring`], [`qpc`]: hot-path event rings and their building blocks
//! - [`frame`]: the screen mirror's per-frame records and event codes (the GPU crates fill them)
//! - [`hr`], [`sysinfo`], [`timestamp`]: text helpers

pub mod console;
pub mod crash;
pub mod file;
pub mod frame;
pub mod histogram;
pub mod hot;
pub mod hr;
pub mod latency;
pub mod notiflog;
pub mod percentile;
pub mod qpc;
pub mod ring;
pub mod spsc;
pub mod stats;
pub mod sysinfo;
pub mod telemetry;
pub mod timeline;
pub mod timestamp;
