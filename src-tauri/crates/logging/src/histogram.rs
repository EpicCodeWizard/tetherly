//! The media feature's (AMS) HDR latency histograms: 1 us to 60 s, 3 significant digits.
//! Recording never allocates; out-of-range values saturate.

use hdrhistogram::Histogram;
use serde::Serialize;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// ValueChanged entry → parsed.
    RxToParsed = 0,
    /// ValueChanged entry → snapshot published.
    RxToPublished = 1,
    /// ValueChanged entry → SMTC properties updated.
    RxToSmtc = 2,
    /// SMTC button → GATT write handed to the OS.
    BtnToWriteSubmitted = 3,
    /// SMTC button → GATT write completed.
    BtnToWriteCompleted = 4,
    /// TogglePlayPause → PlaybackInfo with the flipped state (bench).
    EchoRtt = 5,
}

impl Metric {
    pub const ALL: [Metric; 6] = [
        Metric::RxToParsed,
        Metric::RxToPublished,
        Metric::RxToSmtc,
        Metric::BtnToWriteSubmitted,
        Metric::BtnToWriteCompleted,
        Metric::EchoRtt,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Metric::RxToParsed => "rx_to_parsed",
            Metric::RxToPublished => "rx_to_published",
            Metric::RxToSmtc => "rx_to_smtc_updated",
            Metric::BtnToWriteSubmitted => "btn_to_write_submitted",
            Metric::BtnToWriteCompleted => "btn_to_write_completed",
            Metric::EchoRtt => "echo_rtt",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MetricReport {
    pub name: &'static str,
    pub count: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

pub struct Latency {
    hists: [Mutex<Histogram<u64>>; 6],
}

impl Default for Latency {
    fn default() -> Self {
        Self::new()
    }
}

impl Latency {
    pub fn new() -> Self {
        let mk = || {
            Mutex::new(
                Histogram::new_with_bounds(1, 60_000_000, 3).expect("static histogram bounds"),
            )
        };
        Latency {
            hists: [mk(), mk(), mk(), mk(), mk(), mk()],
        }
    }

    pub fn record(&self, m: Metric, d: Duration) {
        let us = (d.as_micros() as u64).max(1);
        if let Ok(mut h) = self.hists[m as usize].lock() {
            h.saturating_record(us);
        }
    }

    pub fn reset(&self, m: Metric) {
        if let Ok(mut h) = self.hists[m as usize].lock() {
            h.reset();
        }
    }

    pub fn report(&self) -> Vec<MetricReport> {
        Metric::ALL
            .iter()
            .map(|m| {
                let h = self.hists[*m as usize].lock().map(|h| h.clone());
                match h {
                    Ok(h) if !h.is_empty() => MetricReport {
                        name: m.name(),
                        count: h.len(),
                        p50_us: h.value_at_quantile(0.50),
                        p90_us: h.value_at_quantile(0.90),
                        p99_us: h.value_at_quantile(0.99),
                        max_us: h.max(),
                    },
                    _ => MetricReport {
                        name: m.name(),
                        count: 0,
                        p50_us: 0,
                        p90_us: 0,
                        p99_us: 0,
                        max_us: 0,
                    },
                }
            })
            .collect()
    }

    /// Fixed-width text table for `--latency-report` and the bench.
    pub fn format_report(&self) -> String {
        let mut out = String::from(
            "metric                       count      p50(us)    p90(us)    p99(us)    max(us)\n",
        );
        for r in self.report() {
            out.push_str(&format!(
                "{:<26} {:>8} {:>12} {:>10} {:>10} {:>10}\n",
                r.name, r.count, r.p50_us, r.p90_us, r.p99_us, r.max_us
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_reports() {
        let l = Latency::new();
        for us in 1..=100u64 {
            l.record(Metric::RxToParsed, Duration::from_micros(us));
        }
        l.record(Metric::EchoRtt, Duration::from_secs(1000)); // saturates
        let r = l.report();
        assert_eq!(r[0].count, 100);
        assert_eq!(r[0].p50_us, 50);
        assert_eq!(r[0].max_us, 100);
        assert!(r[0].p99_us >= 99);
        assert_eq!(r[5].count, 1);
        assert_eq!(r[1].count, 0);
        assert!(l.format_report().contains("rx_to_parsed"));
        l.reset(Metric::RxToParsed);
        assert_eq!(l.report()[0].count, 0);
    }
}
