//! Rate sweep of a datagram path: the planner picks the next offered rate, the fit learns the
//! knee, the residual loss below it, loss burstiness and delay growth from the steps.

use serde::{Deserialize, Serialize};

pub const RATES_MBPS: [f64; 7] = [2.0, 5.0, 10.0, 20.0, 40.0, 80.0, 160.0];

/// What the receiver measured for one step (the `P2PG` report) joined with what the sender offered.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SweepStep {
    pub rate_mbps: f64,
    pub sent: u64,
    pub received: u64,
    /// Median and p90 one-way delay in ms. The clocks are not synchronised exactly, so only
    /// differences between steps mean anything (queueing delay).
    pub owd_p50: f64,
    pub owd_p90: f64,
    /// Longest silence between arrivals in the step, ms.
    pub gap_ms: f64,
    /// Largest displacement of a late packet, in packets.
    pub reorder_depth: u32,
    /// Number of separate loss runs (consecutive missing sequence numbers).
    pub loss_runs: u64,
    /// The sender kept the offered rate (false: the sender or pacing limited it).
    pub sender_ok: bool,
}

impl SweepStep {
    pub fn loss(&self) -> f64 {
        if self.sent == 0 {
            0.0
        } else {
            (1.0 - self.received as f64 / self.sent as f64).clamp(0.0, 1.0)
        }
    }
    pub fn delivered(&self) -> f64 {
        self.rate_mbps * (1.0 - self.loss())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SweepFit {
    /// Rate where loss and delay start to climb, Mbit/s.
    pub knee_mbps: f64,
    /// No step showed a knee: the knee is at least the highest rate tried.
    pub censored: bool,
    /// The sender could not offer more (capped by our own pacing).
    pub sender_capped: bool,
    /// Loss below the knee, 0..1.
    pub residual_loss: f64,
    /// Mean loss run length, packets.
    pub burst: f64,
    pub reorder_depth: u32,
    /// Queueing delay growth from the lowest step to the saturated one, ms.
    pub bloat_ms: f64,
    /// Longest gap at the step at or below the knee, ms.
    pub gap_ms: f64,
    /// Packets behind the estimate (a short sweep is trusted less).
    pub n: u64,
}

fn climbing(s: &SweepStep, first: &SweepStep) -> bool {
    s.loss() > 0.04 || s.owd_p50 - first.owd_p50 > 15.0
}

/// The next offered rate, or None when the sweep is done. `max_rate` is what the sender can reach.
pub fn next_rate(done: &[SweepStep], max_rate: f64) -> Option<f64> {
    let Some(first) = done.first() else { return Some(RATES_MBPS[0]) };
    // one overloaded step ends the climb, after one refinement between the last good and the bad
    if let Some(i) = done.iter().position(|s| climbing(s, first)) {
        if i > 0 && done.len() == i + 1 {
            let (g, b) = (done[i - 1].rate_mbps, done[i].rate_mbps);
            if b / g > 1.6 {
                return Some((g * b).sqrt());
            }
        }
        return None;
    }
    let l = done.last()?;
    if !l.sender_ok {
        return None;
    }
    let next = RATES_MBPS.iter().copied().find(|r| *r > l.rate_mbps * 1.01)?;
    (next <= max_rate * 1.001).then_some(next)
}

pub fn fit(steps: &[SweepStep]) -> Option<SweepFit> {
    let mut st: Vec<&SweepStep> = steps.iter().filter(|s| s.sent > 0).collect();
    if st.is_empty() {
        return None;
    }
    st.sort_by(|a, b| a.rate_mbps.total_cmp(&b.rate_mbps));
    let base_owd = st.iter().map(|s| s.owd_p50).fold(f64::INFINITY, f64::min);
    let n: u64 = st.iter().map(|s| s.sent).sum();
    let mut cands: Vec<f64> = Vec::new();
    for s in &st {
        cands.push(s.rate_mbps);
        cands.push(s.delivered());
    }
    cands.sort_by(|a, b| a.total_cmp(b));
    cands.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    let sse = |k: f64| -> (f64, f64) {
        let (mut ws, mut wl) = (0.0, 0.0);
        for s in st.iter().filter(|s| s.rate_mbps <= k * 1.0001) {
            ws += s.sent as f64;
            wl += s.sent as f64 * s.loss();
        }
        let p0 = if ws > 0.0 { wl / ws } else { st[0].loss() };
        let mut e = 0.0;
        for s in &st {
            let over = if s.rate_mbps > k { 1.0 - k / s.rate_mbps } else { 0.0 };
            let m = p0 + (1.0 - p0) * over;
            e += (s.loss() - m).powi(2) * s.sent as f64;
            if s.rate_mbps <= k {
                e += 0.02 * ((s.owd_p50 - base_owd) / 10.0).max(0.0).powi(2) * s.sent as f64;
            }
        }
        (e / n as f64, p0)
    };
    let hi = st.last().expect("non-empty").rate_mbps;
    let (mut best_k, mut best_e, mut best_p) = (f64::INFINITY, f64::INFINITY, 0.0);
    for &k in cands.iter().chain(std::iter::once(&(hi * 4.0))) {
        // a small complexity charge keeps the fit from inventing a knee for noise
        let (e, p0) = sse(k);
        let e = e + if k < hi { 2e-4 } else { 0.0 };
        if e < best_e - 1e-12 {
            (best_k, best_e, best_p) = (k, e, p0);
        }
    }
    let censored = best_k >= hi;
    let knee = if censored { st.iter().map(|s| s.delivered()).fold(0.0, f64::max).max(hi * (1.0 - best_p)) } else { best_k };
    let below: Vec<&&SweepStep> = st.iter().filter(|s| s.rate_mbps <= knee * 1.0001).collect();
    let (mut lost, mut runs) = (0.0, 0.0);
    for s in &below {
        lost += (s.sent - s.received.min(s.sent)) as f64;
        runs += s.loss_runs as f64;
    }
    let burst = if runs > 0.0 { (lost / runs).max(1.0) } else { 1.0 };
    let top = st.last().expect("non-empty");
    let at = below.last().map(|s| (***s).clone()).unwrap_or_else(|| st[0].clone());
    Some(SweepFit {
        knee_mbps: knee,
        censored,
        sender_capped: st.iter().any(|s| !s.sender_ok),
        residual_loss: best_p.clamp(0.0, 1.0),
        burst,
        reorder_depth: st.iter().map(|s| s.reorder_depth).max().unwrap_or(0),
        bloat_ms: (top.owd_p50 - base_owd).max(0.0),
        gap_ms: at.gap_ms,
        n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic path: capacity `cap`, random loss `p`, queue grows above the knee.
    fn step(rate: f64, cap: f64, p: f64) -> SweepStep {
        let sent = (rate * 1e6 / 8.0 * 0.4 / 1200.0) as u64;
        let over = if rate > cap { 1.0 - cap / rate } else { 0.0 };
        let loss = p + (1.0 - p) * over;
        SweepStep {
            rate_mbps: rate,
            sent,
            received: (sent as f64 * (1.0 - loss)) as u64,
            owd_p50: 3.0 + if rate > cap { 25.0 } else { 0.0 },
            owd_p90: 5.0,
            gap_ms: 8.0,
            reorder_depth: 0,
            loss_runs: ((sent as f64 * p) / 1.5) as u64,
            sender_ok: true,
        }
    }

    fn run(cap: f64, p: f64) -> (Vec<SweepStep>, SweepFit) {
        let mut v = vec![];
        while let Some(r) = next_rate(&v, 160.0) {
            v.push(step(r, cap, p));
        }
        let f = fit(&v).unwrap();
        (v, f)
    }

    #[test]
    fn finds_the_knee_and_the_residual_loss() {
        let (v, f) = run(30.0, 0.02);
        assert!(v.len() <= 8, "{} steps", v.len());
        assert!((f.knee_mbps - 30.0).abs() < 8.0, "knee {}", f.knee_mbps);
        assert!((f.residual_loss - 0.02).abs() < 0.01, "p {}", f.residual_loss);
        assert!(f.burst > 1.2 && f.burst < 2.0, "burst {}", f.burst);
        assert!(!f.censored);
    }

    #[test]
    fn no_knee_is_censored_and_lossless_is_zero() {
        let (_, f) = run(1000.0, 0.0);
        assert!(f.censored && f.residual_loss < 0.002, "{f:?}");
        assert!(f.knee_mbps >= 100.0);
    }

    #[test]
    fn a_capped_sender_stops_the_sweep() {
        let mut v = vec![];
        while let Some(r) = next_rate(&v, 160.0) {
            let mut s = step(r, 1000.0, 0.0);
            if r > 5.0 {
                s.sender_ok = false;
            }
            v.push(s);
        }
        assert_eq!(v.len(), 3);
        assert!(fit(&v).unwrap().sender_capped);
    }
}
