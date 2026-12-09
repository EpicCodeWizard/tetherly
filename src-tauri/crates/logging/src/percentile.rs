//! Percentiles of a window of samples, for the telemetry tables. (The latency event's
//! nearest-rank p50/p99 of integer samples is [`crate::latency::Stage::from_samples`].)

/// Mean, nearest-rank percentiles and max; NaN for no samples.
#[derive(Default, Clone, Copy, Debug)]
pub struct Pct {
    pub mean: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub p999: f64,
    pub max: f64,
}

/// Nearest rank: the smallest sample with at least `p` of the samples at or below it. Takes the
/// samples by value (a `Vec`) or copies them (a slice).
pub fn pct(v: impl Into<Vec<f64>>) -> Pct {
    let mut v = v.into();
    if v.is_empty() {
        let n = f64::NAN;
        return Pct {
            mean: n,
            p50: n,
            p90: n,
            p95: n,
            p99: n,
            p999: n,
            max: n,
        };
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    let q = |p: f64| v[(n - 1).min(((p * n as f64).ceil() as usize).saturating_sub(1))];
    Pct {
        mean: v.iter().sum::<f64>() / n as f64,
        p50: q(0.5),
        p90: q(0.9),
        p95: q(0.95),
        p99: q(0.99),
        p999: q(0.999),
        max: v[n - 1],
    }
}

/// The sample at rank `round(p * (n - 1))`, reordering `v` (select, not sort); 0 for no samples.
/// The screen mirror's tables use this one.
pub fn rounded(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let k = (v.len() - 1).min((p * (v.len() - 1) as f64 + 0.5).floor() as usize);
    v.select_nth_unstable_by(k, |a, b| a.total_cmp(b));
    v[k]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank() {
        let v: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        let p = pct(&v[..]);
        assert_eq!((p.p50, p.p90, p.p95, p.p99, p.p999, p.max), (50.0, 90.0, 95.0, 99.0, 100.0, 100.0));
        assert_eq!(p.mean, 50.5);
        assert_eq!(pct(vec![7.0]).p99, 7.0);
        assert!(pct(Vec::new()).p50.is_nan());
    }

    #[test]
    fn rounded_rank() {
        let mut v: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        assert_eq!(rounded(&mut v, 0.5), 51.0);
        assert_eq!(rounded(&mut v, 0.99), 99.0);
        assert_eq!(rounded(&mut [], 0.5), 0.0);
    }
}
