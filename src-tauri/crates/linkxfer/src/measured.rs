//! From what the probe measured to a [`PathModel`].
//!
//! Two inputs: the legacy single-load figures every older run has (throughput, loss, one RTT
//! distribution, longest gap) and the matched-load extension (`Ext`: RTT at the idle, audio, video
//! and saturated operating points, the rate sweep, repeated rounds). The legacy reading is
//! deliberately modest: its confidence is lower, and a datagram blast with heavy loss cannot say
//! whether the loss is congestion or the path, so it lowers confidence instead of guessing.

use crate::model::{PathModel, Rtt};
use crate::sweep::{SweepFit, SweepStep};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ext {
    pub idle: Option<Rtt>,
    pub audio: Option<Rtt>,
    pub video: Option<Rtt>,
    pub sat: Option<Rtt>,
    pub fit: Option<SweepFit>,
    pub sweep: Vec<SweepStep>,
    /// Reliable paths: goodput under saturation with large writes, Mbit/s.
    pub goodput_mbps: Option<f64>,
    /// Our sender limited the figure (a lower bound).
    #[serde(default)]
    pub capped: bool,
    pub setup_ms: Option<f64>,
    pub warmup_ms: Option<f64>,
    /// Number of interleaved rounds behind the estimate.
    pub rounds: u32,
    /// Variation between rounds (coefficient of variation of p50 and goodput), 0 = stable.
    pub instability: f64,
    /// Measurement time spent on this path, s.
    pub probe_s: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    pub reliable: bool,
    pub mbps: Option<f64>,
    pub loss: Option<f64>,
    pub rtt_p50: Option<f64>,
    pub rtt_p99: Option<f64>,
    pub jitter: Option<f64>,
    /// Longest receive gap, ms.
    pub stall_ms: Option<f64>,
    pub rtt_samples: u32,
    pub secs: f64,
    /// The offered rate of our own legacy blast, when it limits the result (WebRTC data channels).
    pub pace_cap_mbps: Option<f64>,
    pub ext: Option<Ext>,
}

fn saturate(x: f64, scale: f64) -> f64 {
    1.0 - (-x / scale).exp()
}

pub fn from_measured(m: &Measured) -> PathModel {
    let legacy_rtt = Rtt {
        n: m.rtt_samples,
        p50: m.rtt_p50.unwrap_or(10.0),
        p99: m.rtt_p99.unwrap_or(m.rtt_p50.unwrap_or(10.0) * 3.0),
        jitter: m.jitter.unwrap_or(0.0),
        ..Default::default()
    };
    let ext = m.ext.as_ref();
    let idle = ext.and_then(|e| e.idle).unwrap_or(legacy_rtt);
    let mbps = m.mbps.unwrap_or(0.0).max(0.0);
    let loss = m.loss.unwrap_or(0.0).clamp(0.0, 1.0);
    let mut p = PathModel::new(m.reliable, mbps, idle);
    p.window_s = if m.secs > 0.0 { m.secs } else { 5.0 };
    p.gap_ms = m.stall_ms.unwrap_or(0.0);
    p.gap_weight = 0.5;
    let mut structural = 1.0;

    if m.reliable {
        let pace_capped = m.pace_cap_mbps.is_some_and(|c| mbps >= 0.8 * c);
        p.capped = pace_capped;
    } else {
        // a single blast: the knee is somewhere below what was delivered, and the loss is
        // mostly congestion unless proven otherwise
        let sent_rate = if loss < 0.999 { mbps / (1.0 - loss) } else { mbps };
        p.capped = m.pace_cap_mbps.is_some_and(|c| sent_rate >= 0.85 * c);
        p.cap_mbps = mbps * if p.capped { 1.0 } else { 0.85 };
        p.loss = (0.005 + 0.25 * loss).min(0.3);
        structural = 1.0 - 0.6 * saturate(loss, 0.03);
    }

    let mut inst = 0.0;
    let mut matched_bonus = 1.0;
    if let Some(e) = ext {
        p.audio = e.audio.map(Rtt::filled);
        p.video = e.video.map(Rtt::filled);
        p.sat = e.sat.map(Rtt::filled);
        p.matched = e.idle.is_some() && (e.audio.is_some() || e.video.is_some() || e.sat.is_some());
        if let Some(g) = e.goodput_mbps {
            if m.reliable {
                p.cap_mbps = g;
            }
        }
        if m.reliable {
            p.capped = e.capped;
        }
        if let Some(f) = &e.fit {
            if !m.reliable {
                p.cap_mbps = f.knee_mbps;
                p.capped = f.sender_capped || (f.censored && e.capped);
                p.loss = f.residual_loss;
                p.burst = f.burst.max(1.0);
                p.reorder = f.reorder_depth as f64;
                p.gap_ms = f.gap_ms;
                p.gap_weight = 1.0;
                // the sweep identified the loss: the blast ambiguity is gone, and a short sweep
                // is trusted by its packet count
                structural = saturate(f.n as f64, 800.0).max(0.4);
            }
        }
        p.setup_ms = e.setup_ms.unwrap_or(0.0);
        p.warmup_ms = e.warmup_ms.unwrap_or(0.0);
        inst = e.instability;
        if e.rounds >= 3 {
            matched_bonus = 1.05;
        }
        if p.matched && m.reliable {
            p.gap_weight = 0.8;
        }
    }

    // a path that loses nearly everything is still a number the model can score
    p.loss = p.loss.min(0.95);
    let n = (idle.n.max(1)) as f64;
    let c_n = saturate(n, 80.0);
    let ci_w = idle.ci99.map_or(1.0, |(lo, hi)| 1.0 / (1.0 + ((hi - lo) / idle.p99.max(1.0)).max(0.0)));
    let c_dur = saturate(m.secs.max(ext.map_or(0.0, |e| e.probe_s)), 2.0);
    let c_match = if p.matched { 1.0 } else { 0.9 };
    let c_cap = if p.capped { 0.85 } else { 1.0 };
    let conf = 0.15 + 0.85 * (c_n * c_dur).sqrt() * structural * c_match * c_cap * ci_w.sqrt() / (1.0 + 2.0 * inst) * matched_bonus;
    p.conf = conf.clamp(0.05, 0.98);
    p
}
