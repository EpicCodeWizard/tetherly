//! The measurement client and the `metrics` message groups (the phone app's format). The
//! server half is in the engine: every session answers P2PE with P2PF, counts P2PM and answers
//! P2PS with P2PR.

use crate::engine::{ClientMsg, Engine, Link, LinkTx};
use crate::methods::{MethodId, Set};
use crate::wire;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Echo phase: one P2PE every 10 ms for 1 s.
pub const ECHO_INTERVAL: Duration = Duration::from_millis(10);
pub const ECHO_PHASE: Duration = Duration::from_secs(1);
/// Unreliable load pacing: 5000 frames/s (~48 Mbit/s), bursts of 10 every 2 ms.
pub const PACE_BURST: u64 = 10;
pub const PACE_TICK: Duration = Duration::from_millis(2);

/// The client's upload as the other side counted it (`out` group).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutGroup {
    pub sent: Option<u64>,
    pub sent_bytes: Option<u64>,
    pub received: Option<u64>,
    pub reordered: Option<u64>,
    pub duplicated: Option<u64>,
    pub loss_pct: Option<f64>,
    pub throughput_mbps: Option<f64>,
    /// Longest pause while sending (backpressure).
    pub stall_max_ms: Option<f64>,
    /// Longest gap between arrivals at the receiver (retransmits on reliable transports).
    pub peer_stall_max_ms: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RttGroup {
    pub samples: Option<u64>,
    pub p50_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    /// Lost echoes or probes, 0..1 (PC addition; the phone leaves it out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss: Option<f64>,
}

/// What this side received while the other side was the client (`in` group).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InGroup {
    pub received: Option<u64>,
    pub reordered: Option<u64>,
    pub duplicated: Option<u64>,
    pub bytes: Option<u64>,
    pub stall_max_ms: Option<f64>,
}

/// One side's measurement of one method, as in the `metrics` message.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub reliable: bool,
    #[serde(default)]
    pub secs: f64,
    #[serde(default)]
    pub out: Option<OutGroup>,
    #[serde(default)]
    pub rtt: Option<RttGroup>,
    #[serde(rename = "in", default)]
    pub in_: Option<InGroup>,
    /// Matched-load round data of one direction (measurement v2); absent from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<RoundData>,
}

/// Methods measured by repeating the probe only (RTT and failed probes, no throughput).
pub fn ping_only(id: &MethodId) -> bool {
    id.set == Set::Same && matches!(id.name.as_str(), "http" | "https" | "icmp")
}

pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    Some(sorted[i.min(sorted.len() - 1)])
}

pub fn rtt_group(rtts_ms: &[f64], tries: u64) -> RttGroup {
    let mut s = rtts_ms.to_vec();
    let jitter = (s.len() > 1).then(|| s.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (s.len() - 1) as f64);
    s.sort_by(|a, b| a.total_cmp(b));
    RttGroup {
        samples: Some(s.len() as u64),
        p50_ms: percentile(&s, 0.5),
        p99_ms: percentile(&s, 0.99),
        jitter_ms: jitter,
        loss: (tries > 0).then(|| 1.0 - (s.len() as f64 / tries as f64).min(1.0)),
    }
}

fn unix_ms() -> u64 {
    crate::coord::unix_ms()
}

async fn wait_buffer(tx: &LinkTx) {
    if let LinkTx::Rtc(dc) = tx {
        while dc.buffered_amount().await > 4 << 20 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// Echoes, load and summary over `link` for `secs`.
pub async fn run_client(eng: &Arc<Engine>, id: &MethodId, link: &Link, secs: f64) -> Measured {
    let reliable = id.info().map(|i| i.reliable).unwrap_or(false);
    let name = id.name.as_str();
    let mut route = eng.client_route(id);
    let start = Instant::now();
    let mut sent_at: HashMap<u64, Instant> = HashMap::new();
    let mut rtts = Vec::new();
    let mut seq_e = 0u64;
    let mut next = start;
    let echo_end = start + ECHO_PHASE;
    let grace = echo_end + Duration::from_millis(300);
    loop {
        let now = Instant::now();
        if now >= grace || (now >= echo_end && sent_at.is_empty()) {
            break;
        }
        tokio::select! {
            r = route.recv() => {
                if let Some(ClientMsg::Echo(seq)) = r {
                    if let Some(t) = sent_at.remove(&seq) {
                        rtts.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                }
            }
            _ = tokio::time::sleep_until(next), if next < echo_end => {
                sent_at.insert(seq_e, Instant::now());
                let _ = link.tx.send(wire::echo(name, seq_e, unix_ms())).await;
                seq_e += 1;
                next += ECHO_INTERVAL;
            }
            _ = tokio::time::sleep_until(grace) => {}
        }
    }
    let load_start = Instant::now();
    let deadline = start + Duration::from_secs_f64(secs.max(1.5));
    let (mut seq, mut bytes) = (0u64, 0u64);
    let mut stall = Duration::ZERO;
    let mut last = Instant::now();
    if reliable {
        while Instant::now() < deadline && !eng.cancel.is_cancelled() {
            wait_buffer(&link.tx).await;
            let f = wire::load(name, seq, unix_ms());
            bytes += f.len() as u64;
            if link.tx.send(f).await.is_err() {
                break;
            }
            let now = Instant::now();
            stall = stall.max(now - last);
            last = now;
            seq += 1;
            if seq % 64 == 0 {
                tokio::task::yield_now().await;
            }
        }
    } else {
        let mut tick = Instant::now();
        while tick < deadline && !eng.cancel.is_cancelled() {
            for _ in 0..PACE_BURST {
                let f = wire::load(name, seq, unix_ms());
                bytes += f.len() as u64;
                let _ = link.tx.send(f).await;
                seq += 1;
            }
            let now = Instant::now();
            stall = stall.max(now - last);
            last = now;
            tick += PACE_TICK;
            tokio::time::sleep_until(tick).await;
        }
    }
    let load_secs = load_start.elapsed().as_secs_f64();
    let mut report = None;
    for _ in 0..if reliable { 1 } else { 4 } {
        let _ = link.tx.send(wire::summary(name, seq, bytes)).await;
        let end = Instant::now() + Duration::from_millis(if reliable { 3000 } else { 600 });
        while let Ok(Some(m)) = tokio::time::timeout_at(end, route.recv()).await {
            if let ClientMsg::Report { .. } = m {
                report = Some(m);
                break;
            }
        }
        if report.is_some() {
            break;
        }
    }
    eng.client_unroute(id);
    let out = match report {
        Some(ClientMsg::Report { received, reordered, duplicated, bytes: rb, stall_ms }) => OutGroup {
            sent: Some(seq),
            sent_bytes: Some(bytes),
            received: Some(received),
            reordered: Some(reordered),
            duplicated: Some(duplicated),
            loss_pct: (seq > 0).then(|| (seq.saturating_sub(received) as f64 / seq as f64 * 100.0).max(0.0)),
            throughput_mbps: (load_secs > 0.0).then(|| rb as f64 * 8.0 / load_secs / 1e6),
            stall_max_ms: Some(stall.as_secs_f64() * 1000.0),
            peer_stall_max_ms: Some(stall_ms),
        },
        _ => OutGroup { sent: Some(seq), sent_bytes: Some(bytes), stall_max_ms: Some(stall.as_secs_f64() * 1000.0), ..OutGroup::default() },
    };
    let got_report = out.received.is_some();
    Measured {
        ok: got_report || !rtts.is_empty(),
        detail: if got_report { format!("over {}", link.addr) } else { "no P2PR report".into() },
        reliable,
        secs: start.elapsed().as_secs_f64(),
        out: Some(out),
        rtt: Some(rtt_group(&rtts, seq_e)),
        in_: Some(eng.rx_in(id)),
        round: None,
    }
}

/// http and https: the probe repeated (each PING one request), RTT only.
pub async fn run_pings(eng: &Arc<Engine>, id: &MethodId, link: &Link, count: u64) -> Measured {
    let mut rtts = Vec::new();
    for _ in 0..count {
        let t = Instant::now();
        if eng.ping(id.set, &id.name, &link.tx, Duration::from_secs(2), Duration::from_secs(2)).await.is_some() {
            rtts.push(t.elapsed().as_secs_f64() * 1000.0);
        }
    }
    Measured {
        ok: !rtts.is_empty(),
        detail: format!("{} of {count} probes answered", rtts.len()),
        reliable: true,
        secs: 0.0,
        out: None,
        rtt: Some(rtt_group(&rtts, count)),
        in_: None,
        round: None,
    }
}

/// ICMP: echoes only; the phone's kernel answers.
pub async fn run_icmp(src: std::net::Ipv4Addr, dst: std::net::Ipv4Addr, count: u32) -> Measured {
    let mut rtts = Vec::new();
    for i in 0..count {
        let payload = wire::echo("icmp", i as u64, unix_ms());
        let r = tokio::task::spawn_blocking(move || crate::icmp::echo(src, dst, payload.as_bytes(), Duration::from_secs(1))).await;
        if let Ok(Ok(r)) = r {
            if r.payload_echoed {
                rtts.push(r.rtt.as_secs_f64() * 1000.0);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Measured {
        ok: !rtts.is_empty(),
        detail: format!("{} of {count} echoes", rtts.len()),
        reliable: false,
        secs: 0.0,
        out: None,
        rtt: Some(rtt_group(&rtts, count as u64)),
        in_: None,
        round: None,
    }
}

/// What a side runs for `measure`, with its link (None: nothing to send on).
pub async fn run_side(eng: &Arc<Engine>, id: &MethodId, link: Option<Link>, secs: u64, icmp_src: Option<std::net::Ipv4Addr>) -> Measured {
    let Some(l) = link else {
        return Measured { ok: false, detail: "no open channel for this method".into(), reliable: id.info().is_some_and(|i| i.reliable), in_: Some(eng.rx_in(id)), ..Default::default() };
    };
    if id.name == "icmp" {
        return match (icmp_src, l.addr.parse()) {
            (Some(src), Ok(dst)) => run_icmp(src, dst, 50).await,
            _ => Measured { detail: "no ICMP source address".into(), ..Default::default() },
        };
    }
    if ping_only(id) {
        return run_pings(eng, id, &l, 20).await;
    }
    run_client(eng, id, &l, secs as f64).await
}

// ------------------------------------------------------------------------------------------------
// Matched-load rounds (measurement v2)
//
// One round of one method, in this order, every method treated alike (TCP included):
//   1. idle: an echo every 10 ms for 1 s (sparse small messages: the Message and Interactive point)
//   2. audio: 320-byte frames at 50/s (0.128 Mbit/s) with an echo every 20 ms (the audio point)
//   3. saturation: a datagram path climbs the rate sweep (2, 5, 10, 20, 40, 80, 160 Mbit/s, 0.3 s per
//      step, adaptive); a reliable path sends as fast as it can for 1 s. The receiver reports each
//      step (P2PW / P2PQ / P2PG): loss, loss runs, reorder depth, one-way delay, longest gap, goodput.
//   4. video: a reliable path carries the camera bitrate paced for 1 s with echoes (a datagram path
//      takes the RTT of the sweep step nearest the camera bitrate).
// Rounds are interleaved across methods by the caller, so Wi-Fi conditions that change over time
// touch every method alike, and the variation between rounds is the noise estimate.

use linkxfer::measured::Ext;
use linkxfer::model::Rtt;
use linkxfer::stats;
use linkxfer::sweep::{self, SweepStep};

#[derive(Clone, Copy, Debug)]
pub struct RoundCfg {
    pub idle: Duration,
    pub audio: Duration,
    pub sat: Duration,
    pub video: Duration,
    pub step: Duration,
    pub video_mbps: f64,
    pub max_rate_mbps: f64,
}

impl RoundCfg {
    pub fn standard() -> RoundCfg {
        RoundCfg { idle: Duration::from_millis(600), audio: Duration::from_millis(600), sat: Duration::from_millis(800), video: Duration::from_millis(800), step: Duration::from_millis(300), video_mbps: 50.0, max_rate_mbps: 160.0 }
    }

    /// Phase lengths for a mode given as the message's `secs`: 1 s is the quick revalidation round,
    /// 4 the standard one, 8 the thorough one (twice as long, so more samples per round).
    pub fn scaled(mut self, secs: u64) -> RoundCfg {
        let f = match secs {
            0..=2 => 0.5,
            3..=5 => 1.0,
            _ => 2.0,
        };
        for d in [&mut self.idle, &mut self.audio, &mut self.sat, &mut self.video] {
            *d = d.mul_f64(f);
        }
        self.step = self.step.mul_f64(f.max(0.67));
        self
    }
}

/// Raw numbers of one round, in one direction. Samples are RTTs in ms.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoundData {
    pub idle: Vec<f64>,
    pub audio: Vec<f64>,
    pub video: Vec<f64>,
    pub sat: Vec<f64>,
    /// Reliable paths: receiver-side goodput at saturation, Mbit/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goodput_mbps: Option<f64>,
    /// Longest receive gap at saturation, ms (reliable paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_ms: Option<f64>,
    #[serde(default)]
    pub steps: Vec<SweepStep>,
    /// First echo RTT of the round (connection warm-up shows here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_echo_ms: Option<f64>,
    #[serde(default)]
    pub secs: f64,
    /// Our sender could not offer the rate asked for.
    #[serde(default)]
    pub capped: bool,
}

struct Runner<'a> {
    name: &'a str,
    tx: &'a LinkTx,
    route: tokio::sync::mpsc::UnboundedReceiver<ClientMsg>,
    sent_at: HashMap<u64, (Instant, usize)>,
    buckets: Vec<Vec<f64>>,
    reports: HashMap<u64, wire::SweepStats>,
    seq_e: u64,
    seq: u64,
    first_echo: Option<f64>,
    cancel: tokio_util::sync::CancellationToken,
}

struct PhaseOut {
    frames: u64,
    secs: f64,
}

impl Runner<'_> {
    fn handle(&mut self, m: ClientMsg) {
        match m {
            ClientMsg::Echo(seq) => {
                if let Some((t, b)) = self.sent_at.remove(&seq) {
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    self.first_echo.get_or_insert(ms);
                    if self.buckets.len() <= b {
                        self.buckets.resize(b + 1, vec![]);
                    }
                    self.buckets[b].push(ms);
                }
            }
            ClientMsg::Sweep { step, g } => {
                self.reports.insert(step, g);
            }
            ClientMsg::Report { .. } => {}
        }
    }

    fn drain(&mut self) {
        while let Ok(m) = self.route.try_recv() {
            self.handle(m);
        }
    }

    async fn drain_for(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while let Ok(Some(m)) = tokio::time::timeout_at(end, self.route.recv()).await {
            self.handle(m);
        }
    }

    async fn send_marker(&mut self, f: String, copies: usize) {
        for _ in 0..copies {
            let _ = self.tx.send(f.clone()).await;
            if copies > 1 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }

    /// Echoes every `echo_every` into `bucket`, and load at `rate_bps` (0: none, infinite: as fast
    /// as the link takes it) in `frame`-byte frames, for `dur` or until `max_frames`.
    async fn phase(&mut self, bucket: usize, dur: Duration, rate_bps: f64, frame: usize, echo_every: Duration, max_frames: Option<u64>) -> PhaseOut {
        let start = Instant::now();
        let end = start + dur;
        let mut next_echo = start;
        let (mut sent, mut bytes) = (0u64, 0usize);
        let infinite = rate_bps.is_infinite();
        loop {
            let now = Instant::now();
            if now >= end || self.cancel.is_cancelled() || max_frames.is_some_and(|m| sent >= m) {
                break;
            }
            if now >= next_echo && !echo_every.is_zero() {
                self.sent_at.insert(self.seq_e, (now, bucket));
                let _ = self.tx.send(wire::echo(self.name, self.seq_e, unix_ms())).await;
                self.seq_e += 1;
                next_echo += echo_every;
            }
            if rate_bps > 0.0 && max_frames.is_none_or(|m| sent < m) {
                if infinite {
                    wait_buffer(self.tx).await;
                    let f = wire::load_at(self.name, self.seq, crate::coord::unix_ms_f64(), frame);
                    bytes += f.len();
                    if self.tx.send(f).await.is_err() {
                        break;
                    }
                    self.seq += 1;
                    sent += 1;
                    if sent % 64 == 0 {
                        self.drain();
                        tokio::task::yield_now().await;
                    }
                    continue;
                }
                let due = (rate_bps / 8.0 * (now - start).as_secs_f64()) as usize;
                let mut burst = 0;
                while bytes + frame <= due && burst < 256 && max_frames.is_none_or(|m| sent < m) {
                    let f = wire::load_at(self.name, self.seq, crate::coord::unix_ms_f64(), frame);
                    bytes += f.len();
                    let _ = self.tx.send(f).await;
                    self.seq += 1;
                    sent += 1;
                    burst += 1;
                }
            }
            self.drain();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        PhaseOut { frames: sent, secs: start.elapsed().as_secs_f64() }
    }

    async fn query(&mut self, step: u64, tries: usize) -> Option<wire::SweepStats> {
        for _ in 0..tries {
            let _ = self.tx.send(wire::sweep_query(self.name, step)).await;
            let end = Instant::now() + Duration::from_millis(if tries > 1 { 250 } else { 3000 });
            while !self.reports.contains_key(&step) {
                match tokio::time::timeout_at(end, self.route.recv()).await {
                    Ok(Some(m)) => self.handle(m),
                    _ => break,
                }
            }
            if let Some(g) = self.reports.get(&step) {
                return Some(*g);
            }
        }
        None
    }
}

/// One round over `link`. `reliable` decides the saturation scheme.
pub async fn run_round(eng: &Arc<Engine>, id: &MethodId, link: &Link, reliable: bool, cfg: &RoundCfg) -> RoundData {
    let t0 = Instant::now();
    let name = id.name.as_str();
    let mut r = Runner { name, tx: &link.tx, route: eng.client_route(id), sent_at: HashMap::new(), buckets: vec![vec![]; 4], reports: HashMap::new(), seq_e: 0, seq: 0, first_echo: None, cancel: eng.cancel.clone() };
    let mut out = RoundData::default();
    let mut step_id = 0u64;
    // a new round: the receiver forgets the previous one
    r.send_marker(wire::sweep_start(name, 0, 0, 0, 0), if reliable { 1 } else { 3 }).await;
    // 1. idle
    r.phase(0, cfg.idle, 0.0, 0, Duration::from_millis(10), None).await;
    r.drain_for(Duration::from_millis(150)).await;
    // 2. audio
    r.phase(1, cfg.audio, 0.128e6, 320, Duration::from_millis(20), None).await;
    r.drain_for(Duration::from_millis(150)).await;
    // 3. saturation
    if reliable {
        step_id += 1;
        let seq0 = r.seq;
        r.send_marker(wire::sweep_start(name, step_id, 0, seq0, 1 << 48), 1).await;
        r.phase(3, cfg.sat, f64::INFINITY, wire::LOAD_FRAME, Duration::from_millis(20), None).await;
        if let Some(g) = r.query(step_id, 1).await {
            if g.span_ms > 50.0 {
                out.goodput_mbps = Some(g.bytes as f64 * 8.0 / (g.span_ms / 1000.0) / 1e6);
            }
            out.gap_ms = Some(g.gap_ms);
        }
        r.drain_for(Duration::from_millis(100)).await;
        // 4. video
        let target = cfg.video_mbps.min(out.goodput_mbps.map_or(cfg.video_mbps, |g| g * 0.85)) * 1e6;
        step_id += 1;
        let seq0 = r.seq;
        r.send_marker(wire::sweep_start(name, step_id, 0, seq0, 1 << 48), 1).await;
        r.phase(2, cfg.video, target, wire::LOAD_FRAME, Duration::from_millis(20), None).await;
        let _ = r.query(step_id, 1).await;
        r.drain_for(Duration::from_millis(100)).await;
    } else {
        let mut steps: Vec<SweepStep> = Vec::new();
        let mut ids: Vec<usize> = Vec::new();
        while let Some(rate) = sweep::next_rate(&steps, cfg.max_rate_mbps) {
            step_id += 1;
            let count = ((rate * 1e6 / 8.0 * cfg.step.as_secs_f64()) / wire::LOAD_FRAME as f64).ceil().max(8.0) as u64;
            let seq0 = r.seq;
            r.send_marker(wire::sweep_start(name, step_id, (rate * 1000.0) as u64, seq0, count), 3).await;
            let bucket = 3 + step_id as usize;
            let p = r.phase(bucket, cfg.step * 3, rate * 1e6, wire::LOAD_FRAME, Duration::from_millis(20), Some(count)).await;
            let achieved = p.frames as f64 * wire::LOAD_FRAME as f64 * 8.0 / p.secs.max(1e-3) / 1e6;
            let Some(g) = r.query(step_id, 4).await else { break };
            let owd0 = g.owd_p50;
            steps.push(SweepStep {
                rate_mbps: rate,
                sent: p.frames,
                received: g.received.min(p.frames),
                owd_p50: owd0,
                owd_p90: g.owd_p90,
                gap_ms: g.gap_ms,
                reorder_depth: g.reorder as u32,
                loss_runs: g.runs,
                sender_ok: achieved >= 0.9 * rate,
            });
            ids.push(bucket);
            if steps.last().is_some_and(|s| !s.sender_ok) {
                out.capped = true;
            }
        }
        r.drain_for(Duration::from_millis(100)).await;
        // the camera point and the saturated point come from the sweep steps' echoes
        let fit = sweep::fit(&steps);
        let knee = fit.as_ref().map_or(f64::MAX, |f| f.knee_mbps);
        let want = cfg.video_mbps.min(knee);
        if let Some((i, _)) = steps.iter().enumerate().rfind(|(_, s)| s.rate_mbps <= want * 1.001).or_else(|| steps.iter().enumerate().next()) {
            out.video = r.buckets.get(ids[i]).cloned().unwrap_or_default();
        }
        if let Some(i) = steps.len().checked_sub(1) {
            r.buckets[3] = r.buckets.get(ids[i]).cloned().unwrap_or_default();
        }
        out.steps = steps;
    }
    r.drain_for(Duration::from_millis(100)).await;
    eng.client_unroute(id);
    out.idle = std::mem::take(&mut r.buckets[0]);
    out.audio = std::mem::take(&mut r.buckets[1]);
    if reliable {
        out.video = std::mem::take(&mut r.buckets[2]);
    }
    out.sat = std::mem::take(&mut r.buckets[3]);
    out.first_echo_ms = r.first_echo;
    out.secs = t0.elapsed().as_secs_f64();
    out
}

pub fn rtt_of(samples: &[f64], ordered: &[f64]) -> Option<Rtt> {
    if samples.len() < 5 {
        return None;
    }
    let q = |p: f64| stats::percentile(samples, p).unwrap_or(0.0);
    Some(Rtt {
        n: samples.len() as u32,
        p50: q(0.5),
        p90: q(0.9),
        p99: q(0.99),
        p999: q(0.999),
        max: samples.iter().copied().fold(0.0, f64::max),
        jitter: stats::rfc3550_jitter(ordered),
        ci99: stats::bootstrap_ci(samples, 0.99),
    })
}

/// Rounds of one direction pooled: RTT distributions over all samples, the sweep over all steps,
/// and how much the rounds disagreed.
#[derive(Clone, Debug, Default)]
pub struct Agg {
    pub rounds: Vec<RoundData>,
}

impl Agg {
    pub fn add(&mut self, r: RoundData) {
        self.rounds.push(r);
    }

    fn pool(&self, f: impl Fn(&RoundData) -> &Vec<f64>) -> (Vec<f64>, Vec<f64>) {
        let all: Vec<f64> = self.rounds.iter().flat_map(|r| f(r).iter().copied()).collect();
        let first = self.rounds.first().map(|r| f(r).clone()).unwrap_or_default();
        (all, first)
    }

    pub fn ext(&self, reliable: bool) -> Option<Ext> {
        if self.rounds.is_empty() {
            return None;
        }
        let rtt = |f: fn(&RoundData) -> &Vec<f64>| {
            let (all, first) = self.pool(f);
            rtt_of(&all, &first)
        };
        let idle = rtt(|r| &r.idle);
        let per_round_p50: Vec<f64> = self.rounds.iter().filter_map(|r| stats::percentile(&r.idle, 0.5)).collect();
        let mut caps: Vec<f64> = self.rounds.iter().filter_map(|r| r.goodput_mbps).collect();
        // merge sweep steps of equal rate across rounds
        let mut merged: Vec<SweepStep> = Vec::new();
        for r in &self.rounds {
            for s in &r.steps {
                match merged.iter_mut().find(|m| (m.rate_mbps - s.rate_mbps).abs() < 0.05 * s.rate_mbps) {
                    Some(m) => {
                        let (a, b) = (m.sent as f64, s.sent as f64);
                        m.owd_p50 = (m.owd_p50 * a + s.owd_p50 * b) / (a + b).max(1.0);
                        m.owd_p90 = m.owd_p90.max(s.owd_p90);
                        m.sent += s.sent;
                        m.received += s.received;
                        m.gap_ms = m.gap_ms.max(s.gap_ms);
                        m.reorder_depth = m.reorder_depth.max(s.reorder_depth);
                        m.loss_runs += s.loss_runs;
                        m.sender_ok &= s.sender_ok;
                    }
                    None => merged.push(s.clone()),
                }
            }
        }
        merged.sort_by(|a, b| a.rate_mbps.total_cmp(&b.rate_mbps));
        let fit = sweep::fit(&merged);
        if !reliable {
            caps = self.rounds.iter().filter_map(|r| sweep::fit(&r.steps).map(|f| f.knee_mbps)).collect();
        }
        let goodput = if reliable { stats::percentile(&caps, 0.5) } else { None };
        let inst = stats::cv(&per_round_p50).max(stats::cv(&caps));
        let warm: Vec<f64> = self.rounds.iter().filter_map(|r| Some(r.first_echo_ms? - stats::percentile(&r.idle, 0.5)?)).collect();
        Some(Ext {
            idle,
            audio: rtt(|r| &r.audio),
            video: rtt(|r| &r.video),
            sat: rtt(|r| &r.sat),
            fit,
            sweep: merged,
            goodput_mbps: goodput,
            capped: self.rounds.iter().any(|r| r.capped),
            setup_ms: None,
            warmup_ms: stats::percentile(&warm, 0.5).map(|w| w.max(0.0)),
            rounds: self.rounds.len() as u32,
            instability: inst,
            probe_s: self.rounds.iter().map(|r| r.secs).sum(),
        })
    }

    /// The legacy summary of these rounds, in the shape `Metrics::from_sides` expects.
    pub fn legacy(&self, reliable: bool, ext: &Ext) -> Measured {
        let delivered = ext.fit.as_ref().map(|f| f.knee_mbps);
        let mbps = if reliable { ext.goodput_mbps } else { delivered };
        let loss_pct = ext.fit.as_ref().filter(|_| !reliable).map(|f| f.residual_loss * 100.0);
        let idle = ext.idle.unwrap_or_default();
        let gap = self.rounds.iter().map(|r| r.gap_ms.unwrap_or_else(|| r.steps.iter().map(|s| s.gap_ms).fold(0.0, f64::max))).fold(0.0, f64::max);
        Measured {
            ok: !self.rounds.iter().all(|r| r.idle.is_empty()),
            detail: format!("{} rounds", self.rounds.len()),
            reliable,
            secs: ext.probe_s,
            out: Some(OutGroup { throughput_mbps: mbps, loss_pct: loss_pct.or(Some(0.0)), peer_stall_max_ms: Some(gap), ..Default::default() }),
            rtt: Some(RttGroup { samples: Some(idle.n as u64), p50_ms: Some(idle.p50), p99_ms: Some(idle.p99), jitter_ms: Some(idle.jitter), loss: None }),
            in_: None,
            round: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats() {
        let g = rtt_group(&[1.0, 3.0, 2.0, 10.0], 5);
        assert_eq!((g.p50_ms, g.p99_ms, g.samples), (Some(3.0), Some(10.0), Some(4)));
        assert!((g.jitter_ms.unwrap() - (2.0 + 1.0 + 8.0) / 3.0).abs() < 1e-9);
        assert!((g.loss.unwrap() - 0.2).abs() < 1e-9);
        assert_eq!(rtt_group(&[], 0).p50_ms, None);
    }

    #[test]
    fn metrics_groups_parse_the_phone_reply() {
        let j = r#"{"ok":true,"detail":"x","side":"phone","reliable":true,"secs":5,
            "out":{"sent":100,"sent_bytes":120000,"received":100,"reordered":0,"duplicated":0,"loss_pct":0,"throughput_mbps":80.5,"stall_max_ms":3,"peer_stall_max_ms":null},
            "rtt":{"samples":95,"p50_ms":4.1,"p99_ms":12,"jitter_ms":0.8},"in":null}"#;
        let m: Measured = serde_json::from_str(j).unwrap();
        assert_eq!(m.out.unwrap().throughput_mbps, Some(80.5));
        assert_eq!(m.rtt.unwrap().p99_ms, Some(12.0));
        assert!(m.in_.is_none());
    }
}
