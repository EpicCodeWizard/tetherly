//! Small statistics helpers shared by the measurement code (deterministic, no RNG crate).

/// Linear-interpolated percentile of unsorted data, `p` in 0..1.
pub fn percentile(data: &[f64], p: f64) -> Option<f64> {
    if data.is_empty() {
        return None;
    }
    let mut s = data.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    Some(sorted_percentile(&s, p))
}

pub fn sorted_percentile(s: &[f64], p: f64) -> f64 {
    let x = (s.len() as f64 - 1.0) * p.clamp(0.0, 1.0);
    let (lo, hi) = (x.floor() as usize, x.ceil() as usize);
    s[lo] + (s[hi] - s[lo]) * (x - lo as f64)
}

/// RFC 3550 interarrival jitter over a delay series: J += (|D| - J) / 16.
pub fn rfc3550_jitter(delays: &[f64]) -> f64 {
    let mut j = 0.0;
    for w in delays.windows(2) {
        j += ((w[1] - w[0]).abs() - j) / 16.0;
    }
    j
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// 95 % bootstrap interval of the `p` percentile (200 resamples, fixed seed so a run is repeatable).
pub fn bootstrap_ci(data: &[f64], p: f64) -> Option<(f64, f64)> {
    if data.len() < 8 {
        return None;
    }
    let mut r = Lcg(0x9E37_79B9_7F4A_7C15 ^ data.len() as u64);
    let mut est: Vec<f64> = (0..200)
        .map(|_| {
            let mut s: Vec<f64> = (0..data.len()).map(|_| data[(r.next() % data.len() as u64) as usize]).collect();
            s.sort_by(|a, b| a.total_cmp(b));
            sorted_percentile(&s, p)
        })
        .collect();
    est.sort_by(|a, b| a.total_cmp(b));
    Some((sorted_percentile(&est, 0.025), sorted_percentile(&est, 0.975)))
}

/// Coefficient of variation (std / mean) of per-round values; 0 for fewer than two.
pub fn cv(v: &[f64]) -> f64 {
    if v.len() < 2 {
        return 0.0;
    }
    let m = v.iter().sum::<f64>() / v.len() as f64;
    if m.abs() < 1e-12 {
        return 0.0;
    }
    let var = v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (v.len() as f64 - 1.0);
    var.sqrt() / m.abs()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percentile_and_ci() {
        let d: Vec<f64> = (1..=100).map(|x| x as f64).collect();
        assert!((percentile(&d, 0.5).unwrap() - 50.5).abs() < 1e-9);
        let (lo, hi) = bootstrap_ci(&d, 0.5).unwrap();
        assert!(lo < 50.5 && hi > 50.5 && hi - lo < 25.0);
        assert!(cv(&[10.0, 10.0, 10.0]) < 1e-9);
        assert!(rfc3550_jitter(&[1.0, 3.0, 1.0, 3.0]) > 0.0);
    }
}
