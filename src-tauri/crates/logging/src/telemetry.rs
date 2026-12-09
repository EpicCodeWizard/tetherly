//! What the telemetry threads share: the per-stage summary row and the phone clock estimate.

use std::sync::atomic::{AtomicI64, AtomicU32};

/// One stage's row in a telemetry table (us).
#[derive(Clone, Debug)]
pub struct StageSummary {
    pub name: &'static str,
    pub mean: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub p999: f64,
    pub max: f64,
    pub count: usize,
    /// The p95 the regression alarm compares against; negative or NaN before there is one.
    pub baseline_p95: f64,
}

/// Clock correlation from a sideband: phone_us - windows_us.
pub struct ClockEstimate {
    pub offset_us: AtomicI64,
    /// -1 = no estimate yet.
    pub rtt_us: AtomicI64,
    pub samples: AtomicU32,
}

impl Default for ClockEstimate {
    fn default() -> Self {
        ClockEstimate {
            offset_us: AtomicI64::new(0),
            rtt_us: AtomicI64::new(-1),
            samples: AtomicU32::new(0),
        }
    }
}
