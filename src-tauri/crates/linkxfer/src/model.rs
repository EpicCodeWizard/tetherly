//! The path model and the per-class expected-utility functions.
//!
//! A [`PathModel`] is what the probe learned about one method (capacity at the operating point,
//! residual loss and burstiness, the RTT distribution at the idle, audio, video and saturated
//! operating points, stalls, setup cost, confidence). [`evaluate`] turns it into an expected utility
//! in 0..1 for one traffic [`Class`], after choosing the best recovery scheme for that class
//! (FEC ratio, copies, NACK, adaptive bitrate). Everything is smooth: logistics, exponentials,
//! binomial tails and interpolated delay distributions. The only hard rule is physical: a method
//! that did not connect is not a path (the caller never builds a model for it).
//!
//! The Swift twin is `RouteModel.swift` in LinkProbeCore; both must give the same numbers
//! (shared vectors in tetherly-ios' `protocol/test-vectors/linkplan`).

use serde::{Deserialize, Serialize};

pub const PRIOR_UTILITY: f64 = 0.30;
pub const PAYLOAD: f64 = 1160.0;
const HDR_OVERHEAD: f64 = 1.04;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    LiveVideo,
    LiveAudio,
    Interactive,
    Message,
    Bulk,
}

pub const CLASSES: [Class; 5] = [Class::LiveVideo, Class::LiveAudio, Class::Interactive, Class::Message, Class::Bulk];

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::LiveVideo => "live_video",
            Class::LiveAudio => "live_audio",
            Class::Interactive => "interactive",
            Class::Message => "message",
            Class::Bulk => "bulk",
        }
    }
}

/// What a feature declares about its stream. Every field has a per-class default ([`Spec::default_for`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub class: Class,
    /// Source bitrate wanted, Mbit/s (live classes; Bulk: unused).
    pub bitrate_mbps: f64,
    /// Playout deadline, ms (live and interactive).
    pub deadline_ms: f64,
    /// Typical message or frame rate, per second.
    pub rate_hz: f64,
    /// Typical message size, bytes (Message, Interactive); Bulk: reference transfer size.
    pub msg_bytes: f64,
    /// Fraction of the time a bulk transfer shares the path with this class.
    pub coexist_bulk: f64,
}

impl Spec {
    pub fn default_for(class: Class) -> Spec {
        let (bitrate_mbps, deadline_ms, rate_hz, msg_bytes) = match class {
            Class::LiveVideo => (50.0, 60.0, 60.0, 0.0),
            Class::LiveAudio => (0.128, 40.0, 50.0, 320.0),
            Class::Interactive => (0.02, 100.0, 120.0, 48.0),
            Class::Message => (0.05, 300.0, 2.0, 65536.0),
            Class::Bulk => (0.0, 0.0, 0.0, 256.0 * 1048576.0),
        };
        Spec { class, bitrate_mbps, deadline_ms, rate_hz, msg_bytes, coexist_bulk: 0.15 }
    }
}

/// RTT distribution, ms. 0 means "not measured" and is filled by [`Rtt::filled`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rtt {
    pub n: u32,
    pub p50: f64,
    pub p90: f64,
    pub p99: f64,
    pub p999: f64,
    pub max: f64,
    pub jitter: f64,
    /// 95 % interval of p99 (bootstrap), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci99: Option<(f64, f64)>,
}

impl Rtt {
    /// Missing upper quantiles extrapolated from the ones present, monotone.
    pub fn filled(mut self) -> Rtt {
        self.p50 = self.p50.max(0.05);
        self.p99 = self.p99.max(self.p50);
        if self.p90 <= 0.0 {
            self.p90 = self.p50 + 0.6 * (self.p99 - self.p50);
        }
        self.p90 = self.p90.clamp(self.p50, self.p99);
        if self.p999 <= 0.0 {
            self.p999 = self.p99 + 0.35 * (self.p99 - self.p50);
        }
        self.p999 = self.p999.max(self.p99);
        if self.max <= 0.0 {
            self.max = self.p999 * 1.2;
        }
        self.max = self.max.max(self.p999);
        self.jitter = if self.jitter > 0.0 { self.jitter } else { 0.15 * (self.p90 - self.p50) + 0.3 };
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathModel {
    pub reliable: bool,
    pub measured: bool,
    /// Usable capacity at the operating point, Mbit/s: goodput for a reliable path, the knee
    /// (delivered rate where loss and delay start to climb) for a datagram path.
    pub cap_mbps: f64,
    /// The figure was limited by our own sender or pacing: a lower bound, the real capacity is
    /// expected to be higher.
    pub capped: bool,
    /// Residual random loss below the knee (0 for reliable paths).
    pub loss: f64,
    /// Mean loss burst length in packets (1 = independent).
    pub burst: f64,
    pub reorder: f64,
    /// Idle and sparse RTT: the Message and Interactive operating point.
    pub idle: Rtt,
    /// RTT while carrying audio-rate traffic.
    pub audio: Option<Rtt>,
    /// RTT while carrying the video bitrate.
    pub video: Option<Rtt>,
    /// RTT under saturation (bufferbloat is saturated minus idle).
    pub sat: Option<Rtt>,
    /// The RTTs were taken at matched load per class (false: one legacy RTT for everything).
    pub matched: bool,
    /// Longest receive gap, ms, and the measurement window it came from.
    pub gap_ms: f64,
    pub window_s: f64,
    /// How much of `gap_ms` to believe at the operating point (1 measured there, ~0.5 saturated).
    pub gap_weight: f64,
    pub setup_ms: f64,
    pub warmup_ms: f64,
    /// 0..1, how far to trust the numbers (samples, duration, identifiability, stability).
    pub conf: f64,
}

impl PathModel {
    pub fn new(reliable: bool, cap_mbps: f64, rtt: Rtt) -> PathModel {
        PathModel {
            reliable,
            measured: true,
            cap_mbps,
            capped: false,
            loss: 0.0,
            burst: 1.0,
            reorder: 0.0,
            idle: rtt.filled(),
            audio: None,
            video: None,
            sat: None,
            matched: false,
            gap_ms: 0.0,
            window_s: 5.0,
            gap_weight: 0.5,
            setup_ms: 0.0,
            warmup_ms: 0.0,
            conf: 0.8,
        }
    }

    /// Delay a concurrent bulk transfer adds at the median, ms.
    pub fn bloat_ms(&self) -> f64 {
        match &self.sat {
            Some(s) => (s.p50 - self.idle.p50).max(0.0),
            None => 0.5 * (self.idle.p99 - self.idle.p50),
        }
    }

    /// RTT distribution at the class's own operating point.
    pub fn rtt_for(&self, class: Class, util: f64) -> Rtt {
        match class {
            Class::Interactive | Class::Message | Class::Bulk => self.idle,
            Class::LiveAudio => self.audio.unwrap_or(self.idle),
            Class::LiveVideo => match (self.video, &self.sat) {
                (Some(v), _) => v,
                (None, Some(s)) => {
                    let w = util.clamp(0.0, 1.0).powi(2);
                    lerp_rtt(&self.idle, s, w)
                }
                _ => self.idle,
            },
        }
    }

    /// Same RTT plus the delay a concurrent bulk transfer would add (tail only).
    fn rtt_shared(&self, class: Class, util: f64, coexist: f64) -> Rtt {
        let mut r = self.rtt_for(class, util);
        let add = coexist.clamp(0.0, 1.0) * self.bloat_ms();
        r.p90 += 0.5 * add;
        r.p99 += add;
        r.p999 += add;
        r.max += add;
        r
    }
}

fn lerp_rtt(a: &Rtt, b: &Rtt, w: f64) -> Rtt {
    let l = |x: f64, y: f64| x + (y - x) * w;
    Rtt { n: a.n.min(b.n), p50: l(a.p50, b.p50), p90: l(a.p90, b.p90), p99: l(a.p99, b.p99), p999: l(a.p999, b.p999), max: l(a.max, b.max), jitter: l(a.jitter, b.jitter), ci99: None }
}

/// The recommended way to carry a class on the chosen path.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Recovery {
    /// "stream" (TCP, QUIC streams, WebSocket) or "datagram".
    pub mode: String,
    /// Repair symbols per source symbol (datagram), 0 for none.
    pub fec_ratio: f64,
    /// Copies of each packet (audio and input redundancy), 1 for none.
    pub copies: u32,
    pub nack: bool,
    pub fast_retransmit: bool,
    pub nodelay: bool,
    pub stale_drop: bool,
    /// FEC block / bulk chunk, KiB.
    pub chunk_kib: u32,
    /// Window (datagram: packets in flight; stream: send buffer KiB).
    pub window: u32,
    /// Interleave depth for burst loss.
    pub interleave: u32,
    /// Source bitrate to feed the encoder, Mbit/s (live classes).
    pub bitrate_mbps: f64,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Eval {
    /// Expected utility after the confidence shrink.
    pub score: f64,
    /// The same before the shrink.
    pub raw: f64,
    /// Probability that an item arrives intact and in time (live), 1 for lossless classes.
    pub p_ok: f64,
    /// Quality factor from the bitrate actually carried (live video).
    pub quality: f64,
    /// Expected goodput (Bulk) or carried bitrate (live), Mbit/s.
    pub mbps: f64,
    /// Latency figure the utility used, ms (class-specific, see the docs).
    pub latency_ms: f64,
    pub recovery: Recovery,
    pub reason: String,
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// P(X > k) for X ~ Binomial(n, p).
pub fn binom_tail_gt(n: usize, p: f64, k: usize) -> f64 {
    if p <= 0.0 || k >= n {
        return 0.0;
    }
    if p >= 1.0 {
        return 1.0;
    }
    let q = 1.0 - p;
    let mut pmf = (n as f64 * q.ln()).exp();
    let mut cdf = pmf;
    for i in 0..k {
        pmf *= (n - i) as f64 / (i + 1) as f64 * p / q;
        cdf += pmf;
    }
    (1.0 - cdf).clamp(0.0, 1.0)
}

/// Conditional loss probability right after a loss, for mean burst length `b` (Gilbert-Elliott).
pub fn cond_loss(p: f64, b: f64) -> f64 {
    (1.0 - (1.0 - p) / b.max(1.0)).max(p).min(0.995_f64.max(p))
}

/// Retransmission rounds needed at quantile `q` of the delivery time: P(rounds >= n) = p * pc^(n-1).
fn rounds_at(q: f64, p: f64, pc: f64) -> f64 {
    if p <= 1e-12 {
        return 0.0;
    }
    (((1.0 - q) / p).ln() / pc.clamp(1e-9, 0.999).ln()).max(0.0)
}

/// P(one-way delay <= t) from the RTT quantiles (one way = RTT / 2), interpolated in ln(survival).
pub fn delay_cdf(r: &Rtt, t_ms: f64) -> f64 {
    let pts = [
        (0.0, 0.0),
        (0.4 * r.p50 / 2.0, 0.97f64.ln()),
        (r.p50 / 2.0, 0.5f64.ln()),
        (r.p90 / 2.0, 0.1f64.ln()),
        (r.p99 / 2.0, 0.01f64.ln()),
        (r.p999 / 2.0, 0.001f64.ln()),
        (r.max / 2.0, 0.0002f64.ln()),
    ];
    if t_ms <= 0.0 {
        return 0.0;
    }
    let mut prev = pts[0];
    for &(t, ls) in &pts[1..] {
        if t <= prev.0 + 1e-9 {
            continue;
        }
        if t_ms <= t {
            let f = (t_ms - prev.0) / (t - prev.0);
            return 1.0 - (prev.1 + (ls - prev.1) * f).exp();
        }
        prev = (t, ls);
    }
    // past the largest observation: the tail keeps decaying at the last slope
    let tail_scale = (r.max / 2.0 - r.p99 / 2.0).max(1.0) / 2.0;
    1.0 - (prev.1 - (t_ms - prev.0) / tail_scale).exp()
}

/// Fraction of time lost to stalls that matter at this deadline, 0..0.9.
fn outage(p: &PathModel, deadline_ms: f64) -> f64 {
    let g = p.gap_ms / (p.window_s.max(0.5) * 1000.0);
    let gate = sigmoid((p.gap_ms - deadline_ms) / (0.5 * deadline_ms + 1.0));
    (g * gate * p.gap_weight).clamp(0.0, 0.9)
}

/// Loss at a send rate: residual below the knee, rising smoothly above it.
fn loss_at(p: &PathModel, rate: f64) -> f64 {
    let x = rate / p.cap_mbps.max(1e-6);
    let over = if x > 1.0 { 1.0 - 1.0 / x } else { 0.0 };
    (p.loss + (1.0 - p.loss) * over).clamp(0.0, 1.0)
}

fn shrink(raw: f64, conf: f64) -> f64 {
    let c = conf.clamp(0.0, 1.0);
    c * raw + (1.0 - c) * PRIOR_UTILITY
}

/// Concave quality of carrying a fraction `x` of the wanted bitrate.
pub fn quality(x: f64) -> f64 {
    let k = 3.0;
    ((1.0 - (-k * x.clamp(0.0, 1.0)).exp()) / (1.0 - (-k).exp())).clamp(0.0, 1.0)
}

/// Expected utility of `p` for `spec`, with the best recovery for it.
pub fn evaluate(p: &PathModel, spec: &Spec) -> Eval {
    let mut e = match spec.class {
        Class::LiveVideo => eval_video(p, spec),
        Class::LiveAudio => eval_audio(p, spec),
        Class::Interactive => eval_interactive(p, spec),
        Class::Message => eval_message(p, spec),
        Class::Bulk => eval_bulk(p, spec),
    };
    e.score = shrink(e.raw, p.conf);
    e
}

fn base_recovery(p: &PathModel) -> Recovery {
    Recovery { mode: if p.reliable { "stream".into() } else { "datagram".into() }, copies: 1, nodelay: p.reliable, ..Default::default() }
}

fn eval_video(p: &PathModel, s: &Spec) -> Eval {
    let d = s.deadline_ms;
    let cap_use = p.cap_mbps * if p.capped { 1.5 } else { 1.0 } * if p.reliable { 0.9 } else { 0.95 };
    let fecs: &[f64] = if p.reliable { &[0.0] } else { &[0.0, 0.03, 0.06, 0.1, 0.15, 0.25, 0.4, 0.6] };
    let mut best: Option<(f64, f64, f64, f64, f64, Recovery, f64)> = None;
    for &frac in &[1.0, 0.75, 0.5, 0.35, 0.25, 0.15, 0.1, 0.05, 0.03, 0.02, 0.01] {
        let b = s.bitrate_mbps * frac;
        for &rho in fecs {
            let sent = b * (1.0 + rho) * HDR_OVERHEAD;
            let util = (sent / cap_use.max(1e-6)).min(1.5);
            let r = p.rtt_shared(Class::LiveVideo, util, s.coexist_bulk);
            let frame_bytes = b * 1e6 / 8.0 / s.rate_hz.max(1.0);
            let ser = frame_bytes * 8.0 / (cap_use.max(1e-6) * 1e3);
            let k = (frame_bytes / PAYLOAD).ceil().max(1.0) as usize;
            let queue = p.bloat_ms() * util.min(1.0).powi(2);
            let t_budget = d - ser - queue;
            let on_time = delay_cdf(&r, t_budget);
            let (p_ok, nack) = if p.reliable {
                (on_time, false)
            } else {
                let pl = loss_at(p, sent);
                let rr = (rho * k as f64).ceil() as usize;
                let n = k + rr;
                let burst = (p.burst).max(1.0);
                let clusters_ok = ((rr as f64) / burst).floor() as usize;
                let pf = binom_tail_gt(n, pl / burst, clusters_ok);
                let t1 = r.p50 / 2.0 + ser + queue;
                let rtt_back = r.p90 + r.jitter + 1.0;
                let fnack = sigmoid((d - t1 - rtt_back) / (r.jitter + 2.0));
                ((1.0 - pf + pf * fnack * (1.0 - pl)) * on_time, fnack > 0.2)
            };
            let over = if b > cap_use { (-(b / cap_use - 1.0) * 4.0).exp() } else { 1.0 };
            let om = 1.0 - outage(p, d);
            let q = quality(frac);
            let u = q * p_ok * om * over * (1.0 - 0.3 * rho * rho * util.min(1.0));
            if best.as_ref().is_none_or(|x| u > x.0) {
                let rec = Recovery {
                    fec_ratio: rho,
                    nack,
                    stale_drop: true,
                    chunk_kib: (frame_bytes / 1024.0).ceil() as u32,
                    window: if p.reliable { ((b * 1e6 / 8.0 * 2.0 / s.rate_hz.max(1.0)) / 1024.0).ceil().max(64.0) as u32 } else { 0 },
                    interleave: 1,
                    bitrate_mbps: b,
                    note: if p.capped { "capacity is a lower bound".into() } else { String::new() },
                    ..base_recovery(p)
                };
                best = Some((u, p_ok * om * over, q, b, r.p99 / 2.0 + ser + queue, rec, util));
            }
        }
    }
    let (u, p_ok, q, b, lat, rec, util) = best.expect("grid is not empty");
    let reason = format!(
        "{:.0}% of frames on time by {:.0} ms at {:.1} of {:.0} Mbit/s (quality {:.2}); one-way p99 {:.0} ms, utilisation {:.0}%, {}",
        p_ok * 100.0, d, b, s.bitrate_mbps, q, lat, util * 100.0,
        if p.reliable { "stream with stale-frame drop".to_string() } else { format!("fec {:.0}%{}", rec.fec_ratio * 100.0, if rec.nack { " + nack" } else { "" }) }
    );
    Eval { score: 0.0, raw: u, p_ok, quality: q, mbps: b, latency_ms: lat, recovery: rec, reason }
}

fn eval_audio(p: &PathModel, s: &Spec) -> Eval {
    let d = s.deadline_ms;
    let r = p.rtt_shared(Class::LiveAudio, 0.1, s.coexist_bulk);
    let ser = s.msg_bytes * 8.0 / (p.cap_mbps.max(1e-6) * 1e3);
    let copies_grid: &[u32] = if p.reliable { &[1] } else { &[1, 2, 3] };
    let mut best: Option<(f64, f64, u32)> = None;
    for &m in copies_grid {
        let sent = s.bitrate_mbps * m as f64 * HDR_OVERHEAD;
        let pl = loss_at(p, sent);
        let pc = cond_loss(pl, p.burst);
        let lost_all = if p.reliable { 0.0 } else { pl * pc.powi(m as i32 - 1) };
        let late1 = 1.0 - delay_cdf(&r, d - ser);
        let late = late1.powf(1.0 + (m as f64 - 1.0) * 0.5);
        let jit_pen = (-(r.p99 / 2.0 + 2.0 * r.jitter) / 250.0).exp();
        let u = (1.0 - lost_all) * (1.0 - late) * (1.0 - outage(p, d)) * jit_pen;
        if best.as_ref().is_none_or(|x| u > x.0) {
            best = Some((u, (1.0 - lost_all) * (1.0 - late) * (1.0 - outage(p, d)), m));
        }
    }
    let (u, p_ok, m) = best.expect("grid is not empty");
    let rec = Recovery { copies: m, fec_ratio: 0.0, nack: false, stale_drop: true, bitrate_mbps: s.bitrate_mbps, chunk_kib: 1, ..base_recovery(p) };
    let lat = r.p99 / 2.0;
    let reason = format!(
        "{:.1}% of audio frames on time by {:.0} ms at the audio operating point{}; one-way p99 {:.1} ms, jitter {:.1} ms, longest gap {:.0} ms, {} cop{}",
        p_ok * 100.0, d, if p.matched { " (matched load)" } else { " (unmatched RTT)" }, lat, r.jitter, p.gap_ms, m, if m == 1 { "y" } else { "ies" }
    );
    Eval { score: 0.0, raw: u, p_ok, quality: 1.0, mbps: s.bitrate_mbps * m as f64, latency_ms: lat, recovery: rec, reason }
}

fn eval_interactive(p: &PathModel, s: &Spec) -> Eval {
    let r = p.rtt_shared(Class::Interactive, 0.0, s.coexist_bulk);
    let (t50, t99, tmax) = (r.p50 / 2.0, r.p99 / 2.0, r.p999.max(r.max * 0.7) / 2.0);
    let (mut a50, mut a99, mut amax) = (t50, t99, tmax);
    let mut copies = 1;
    if !p.reliable {
        copies = 2;
        let pl = loss_at(p, s.bitrate_mbps * 2.0);
        let pc = cond_loss(pl, p.burst);
        let pe = pl * pc;
        let rto = r.p50 + 2.0 * r.jitter + 1.0;
        a50 += rounds_at(0.5, pe, pc) * rto;
        a99 += rounds_at(0.99, pe, pc) * rto;
        amax += rounds_at(0.9999, pe, pc) * rto;
    }
    let t = 0.25 * a50 + 0.45 * a99 + 0.30 * amax;
    let w = 1.0 - (-1.5 * outage(p, s.deadline_ms)).exp();
    let u = (-t / 100.0).exp() * (1.0 - w);
    let rec = Recovery { copies, fast_retransmit: true, stale_drop: false, chunk_kib: 1, bitrate_mbps: s.bitrate_mbps, ..base_recovery(p) };
    let reason = format!(
        "tail latency at sparse load: one-way p50 {:.1} / p99 {:.1} / p99.9 {:.1} ms{}, longest gap {:.0} ms, {}",
        a50, a99, amax, if p.matched { "" } else { " (unmatched RTT)" }, p.gap_ms,
        if p.reliable { "stream, no delay on write".to_string() } else { format!("{copies} copies + fast retransmit") }
    );
    Eval { score: 0.0, raw: u, p_ok: 1.0, quality: 1.0, mbps: s.bitrate_mbps, latency_ms: a99, recovery: rec, reason }
}

fn eval_message(p: &PathModel, s: &Spec) -> Eval {
    let r = p.rtt_shared(Class::Message, 0.0, s.coexist_bulk);
    let cap = p.cap_mbps.max(1e-6) * if p.capped { 1.5 } else { 1.0 };
    let ser = s.msg_bytes * 8.0 / (cap * 1e3);
    let (mut a50, mut a90, mut a99) = (r.p50 / 2.0 + ser, r.p90 / 2.0 + ser, r.p99 / 2.0 + ser);
    if !p.reliable {
        let n = (s.msg_bytes / PAYLOAD).ceil().max(1.0);
        let pl = loss_at(p, s.bitrate_mbps);
        let pm = 1.0 - (1.0 - pl).powf(n);
        let pc = cond_loss(pl, p.burst);
        let rto = r.p50 + 4.0 * r.jitter + 2.0;
        a50 += rounds_at(0.5, pm, pc) * rto;
        a90 += rounds_at(0.9, pm, pc) * rto;
        a99 += rounds_at(0.99, pm, pc) * rto;
    }
    let e = 0.5 * a50 + 0.3 * a90 + 0.2 * a99;
    let u = (-e / 80.0).exp() * (1.0 - outage(p, s.deadline_ms));
    let rec = Recovery { nack: !p.reliable, chunk_kib: 64, window: 64, ..base_recovery(p) };
    let reason = format!(
        "expected delivery {:.1} ms for a {:.0} KiB message (p50 {:.1}, p99 {:.1}), {:.0} Mbit/s{}",
        e, s.msg_bytes / 1024.0, a50, a99, cap, if p.reliable { ", stream" } else { ", datagram with selective repeat" }
    );
    Eval { score: 0.0, raw: u, p_ok: 1.0, quality: 1.0, mbps: cap, latency_ms: e, recovery: rec, reason }
}

fn eval_bulk(p: &PathModel, s: &Spec) -> Eval {
    let cap = p.cap_mbps * if p.capped { 1.3 } else { 1.0 };
    let (g, rec) = if p.reliable {
        (cap * 0.97, Recovery { chunk_kib: 256, window: ((cap * 1e6 / 8.0 * p.idle.p50 / 1000.0 * 2.0) / 1024.0).ceil().max(256.0) as u32, ..base_recovery(p) })
    } else {
        // the sender holds the rate at 92% of the knee (delay-based control), so loss stays at the
        // residual; every lost symbol is replaced by a fresh repair symbol, so goodput is the
        // delivered share of what is sent
        let eff = 0.92 * (1.0 - p.loss) * (PAYLOAD / (PAYLOAD + 40.0)) * (1.0 - 16.0 / 65536.0);
        let proactive = (p.loss * (1.0 + 0.5 * p.burst.max(1.0)) / (1.0 - p.loss)).clamp(0.0, 0.5) + 0.01;
        let bdp_pkts = (cap * 1e6 / 8.0 * (p.idle.p50 + p.bloat_ms() * 0.5) / 1000.0 / PAYLOAD * 2.0).ceil().max(32.0) as u32;
        (cap * eff, Recovery { fec_ratio: proactive, nack: true, chunk_kib: 72, window: bdp_pkts, interleave: p.burst.ceil().max(1.0) as u32, ..base_recovery(p) })
    };
    let om = 1.0 - 0.5 * outage(p, 1000.0);
    let g = g * om;
    let t_s = p.setup_ms / 1000.0 + p.warmup_ms / 1000.0 + s.msg_bytes * 8.0 / (g.max(1e-6) * 1e6) + 2.0 * p.idle.p50 / 1000.0;
    let u = ((1.0 + g).ln() / 1001f64.ln()).min(1.0);
    let reason = format!(
        "{:.1} Mbit/s expected goodput{} after {}; {:.0} MiB takes {:.1} s",
        g, if p.capped { " (capacity is a lower bound)" } else { "" },
        if p.reliable { "stream transfer with chunk hashes".to_string() } else { format!("fec {:.0}% + selective repair at loss {:.1}%", rec.fec_ratio * 100.0, p.loss * 100.0) },
        s.msg_bytes / 1048576.0, t_s
    );
    Eval { score: 0.0, raw: u, p_ok: 1.0, quality: 1.0, mbps: g, latency_ms: t_s * 1000.0, recovery: rec, reason }
}
