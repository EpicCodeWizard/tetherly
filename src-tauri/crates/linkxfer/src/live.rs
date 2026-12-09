//! Live media over a datagram path: deadline-aware delivery.
//!
//! One frame is one FEC block (systematic Cauchy RS, any k of k+r symbols rebuild it). The receiver
//! NACKs only when a repair can still arrive before the frame's deadline (RTT + jitter fit in the
//! time left), otherwise it relies on the repair symbols already sent, and drops a frame whose
//! deadline passed (stale-frame drop). An unrecoverable frame raises a keyframe request. The
//! receiver also runs a GCC-style delay-gradient and loss estimator and recommends a bitrate and a
//! repair ratio to the sender; the sender exposes them for the encoder to adopt.

use crate::bulk::Endpoint;
use crate::cc::{fec_ratio_for, LossEst, MediaRate, RttEst};
use crate::gf::{decode as rs_decode, encode_repair, REPAIR_BASE};
use crate::wire::{self, Ctrl, LiveHdr, Packet, Sym, F_KEY};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub stream: u32,
    pub deadline_ms: u16,
    pub sym_len: usize,
    /// Repair symbols per source symbol to start with (the receiver's feedback adjusts it).
    pub fec_ratio: f64,
    /// Receiver: allow NACK when a repair can still make the deadline.
    pub nack: bool,
    /// Sender: spread one frame's packets over this long, seconds.
    pub pace_span: f64,
    pub start_bps: f64,
    pub min_bps: f64,
    pub max_bps: f64,
    /// Sender: follow the receiver's repair ratio recommendation.
    pub adapt_fec: bool,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig { stream: 1, deadline_ms: 60, sym_len: 1100, fec_ratio: 0.1, nack: true, pace_span: 0.006, start_bps: 20e6, min_bps: 0.5e6, max_bps: 100e6, adapt_fec: true }
    }
}

struct SentFrame {
    key: bool,
    ts_ms: u32,
    t: f64,
    syms: Vec<Vec<u8>>,
    frame_len: u32,
    next_rep: u8,
}

pub struct LiveSender {
    cfg: LiveConfig,
    next_frame: u32,
    next_pn: u32,
    queue: VecDeque<(f64, Vec<u8>)>,
    recent: BTreeMap<u32, SentFrame>,
    fec: f64,
    bitrate: f64,
    keyframe_wanted: bool,
    pub nack_repairs: u64,
    pub frames: u64,
}

impl LiveSender {
    pub fn new(cfg: LiveConfig) -> LiveSender {
        let fec = cfg.fec_ratio;
        let bitrate = cfg.start_bps;
        LiveSender { cfg, next_frame: 0, next_pn: 0, queue: VecDeque::new(), recent: BTreeMap::new(), fec, bitrate, keyframe_wanted: false, nack_repairs: 0, frames: 0 }
    }

    /// Bitrate the encoder should target, bit/s (from the receiver's estimate).
    pub fn recommended_bitrate(&self) -> f64 {
        self.bitrate
    }

    pub fn fec_ratio(&self) -> f64 {
        self.fec
    }

    /// True once after the receiver asked for a keyframe.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    #[allow(clippy::too_many_arguments)]
    fn sym_packet(&mut self, frame: u32, k: usize, idx: u8, key: bool, ts: u32, len: u32, payload: Vec<u8>) -> Vec<u8> {
        let pn = self.next_pn;
        self.next_pn += 1;
        wire::encode(&Packet::Sym(Sym {
            flags: if key { F_KEY } else { 0 },
            xfer: self.cfg.stream,
            pn,
            block: frame,
            k: k as u8,
            idx,
            live: Some(LiveHdr { frame_len: len, ts_ms: ts, deadline_ms: self.cfg.deadline_ms }),
            payload,
        }))
    }

    /// Queues one frame (at most 128 symbols). Returns its number.
    pub fn send_frame(&mut self, now: f64, data: &[u8], key: bool) -> u32 {
        let t = self.cfg.sym_len;
        let k = data.len().div_ceil(t).clamp(1, 128);
        let mut syms: Vec<Vec<u8>> = (0..k).map(|i| { let mut s = data[(i * t).min(data.len())..((i + 1) * t).min(data.len())].to_vec(); s.resize(t, 0); s }).collect();
        syms.truncate(k);
        let frame = self.next_frame;
        self.next_frame += 1;
        self.frames += 1;
        let ts = (now * 1000.0) as u64 as u32;
        let r = ((k as f64 * self.fec).ceil() as usize).min(127);
        let refs: Vec<&[u8]> = syms.iter().map(|v| &v[..]).collect();
        let reps: Vec<Vec<u8>> = (0..r).map(|j| encode_repair(&refs, j as u8)).collect();
        let n = (k + r) as f64;
        let mut order: Vec<(u8, Vec<u8>)> = syms.iter().cloned().enumerate().map(|(i, s)| (i as u8, s)).collect();
        order.extend(reps.into_iter().enumerate().map(|(j, s)| (REPAIR_BASE + j as u8, s)));
        for (i, (idx, p)) in order.into_iter().enumerate() {
            let pkt = self.sym_packet(frame, k, idx, key, ts, data.len() as u32, p);
            self.queue.push_back((now + self.cfg.pace_span * i as f64 / n, pkt));
        }
        self.recent.insert(frame, SentFrame { key, ts_ms: ts, t: now, syms, frame_len: data.len() as u32, next_rep: r as u8 });
        let horizon = 3.0 * self.cfg.deadline_ms as f64 / 1000.0 + 0.1;
        self.recent.retain(|_, f| now - f.t < horizon);
        frame
    }
}

impl Endpoint for LiveSender {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>> {
        let i = self.queue.iter().position(|(t, _)| *t <= now)?;
        self.queue.remove(i).map(|x| x.1)
    }

    fn on_datagram(&mut self, now: f64, d: &[u8]) {
        let Some(Packet::Ctrl(c)) = wire::decode(d) else { return };
        match c {
            Ctrl::Nack { frame, need, .. } => {
                let Some(f) = self.recent.get(&frame) else { return };
                if now - f.t > self.cfg.deadline_ms as f64 / 1000.0 {
                    return;
                }
                let (key, ts, len, k) = (f.key, f.ts_ms, f.frame_len, f.syms.len());
                let refs: Vec<Vec<u8>> = f.syms.clone();
                let mut j = f.next_rep;
                let mut pkts = Vec::new();
                for _ in 0..need.min(64) {
                    let r: Vec<&[u8]> = refs.iter().map(|v| &v[..]).collect();
                    pkts.push((REPAIR_BASE + (j % 128), encode_repair(&r, j % 128)));
                    j = j.wrapping_add(1);
                }
                if let Some(f) = self.recent.get_mut(&frame) {
                    f.next_rep = j;
                }
                for (idx, p) in pkts {
                    let pkt = self.sym_packet(frame, k, idx, key, ts, len, p);
                    self.queue.push_front((now, pkt));
                    self.nack_repairs += 1;
                }
            }
            Ctrl::KeyReq { .. } => self.keyframe_wanted = true,
            Ctrl::Rate { kbps, fec_permille, .. } => {
                self.bitrate = (kbps as f64 * 1000.0).clamp(self.cfg.min_bps, self.cfg.max_bps);
                if self.cfg.adapt_fec {
                    self.fec = (fec_permille as f64 / 1000.0).clamp(0.0, 1.0);
                }
            }
            Ctrl::Ping { stream, ts } => {
                let pkt = wire::encode(&Packet::Ctrl(Ctrl::Pong { stream, ts, peer_ms: (now * 1000.0) as u64 as u32 }));
                self.queue.push_front((now, pkt));
            }
            Ctrl::Pong { .. } => {}
        }
    }

    fn next_wakeup(&self, _now: f64) -> Option<f64> {
        self.queue.iter().map(|x| x.0).reduce(f64::min)
    }

    fn on_timeout(&mut self, _now: f64) {}
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    Frame { frame: u32, data: Vec<u8>, key: bool, latency_ms: f64 },
    /// The frame was not delivered (deadline passed or unrecoverable).
    Dropped { frame: u32, late: bool },
}

struct RxFrame {
    k: usize,
    key: bool,
    len: usize,
    first: f64,
    deadline_at: f64,
    syms: Vec<(u8, Vec<u8>)>,
    nacks: u8,
    next_nack: f64,
    phantom: bool,
}

#[derive(Clone, Debug, Default)]
pub struct LiveStats {
    pub delivered: u64,
    pub dropped_late: u64,
    pub dropped_lost: u64,
    pub nacks_sent: u64,
    pub keyreqs: u64,
    pub symbols: u64,
    pub repairs_used: u64,
}

pub struct LiveReceiver {
    cfg: LiveConfig,
    frames: BTreeMap<u32, RxFrame>,
    resolved: BTreeMap<u32, ()>,
    highest: Option<u32>,
    events: VecDeque<LiveEvent>,
    out: VecDeque<Vec<u8>>,
    rtt: RttEst,
    ref_rx: Option<f64>,
    ref_peer: u32,
    best_rtt: f64,
    next_ping: f64,
    next_rate: f64,
    last_keyreq: f64,
    media: MediaRate,
    loss: LossEst,
    hi_pn: Option<u32>,
    seen_pn: u64,
    expected_pn: u64,
    avg_k: f64,
    jitter: f64,
    last_arr: Option<f64>,
    prev_total: u64,
    prev_bad: u64,
    spread: f64,
    pub stats: LiveStats,
}

impl LiveReceiver {
    pub fn new(cfg: LiveConfig) -> LiveReceiver {
        let media = MediaRate::new(cfg.start_bps * (1.0 + cfg.fec_ratio), cfg.min_bps, cfg.max_bps * 1.5);
        LiveReceiver {
            cfg, frames: BTreeMap::new(), resolved: BTreeMap::new(), highest: None, events: VecDeque::new(), out: VecDeque::new(), rtt: RttEst::default(), ref_rx: None, ref_peer: 0,
            best_rtt: f64::INFINITY, next_ping: 0.0, next_rate: 0.1, last_keyreq: -10.0, media, loss: LossEst::default(), hi_pn: None, seen_pn: 0, expected_pn: 0, avg_k: 16.0,
            jitter: 0.0, last_arr: None, prev_total: 0, prev_bad: 0, spread: 0.0, stats: LiveStats::default(),
        }
    }

    pub fn pop_events(&mut self) -> Vec<LiveEvent> {
        self.events.drain(..).collect()
    }

    pub fn recommended_bitrate(&self) -> f64 {
        self.media.target_bps
    }

    /// Time of a sender timestamp on this side's clock, or None before the first RTT sample.
    fn send_time(&self, ts: u32) -> Option<f64> {
        self.ref_rx.map(|r| r + (ts.wrapping_sub(self.ref_peer) as i32) as f64 / 1000.0)
    }

    fn resolve(&mut self, frame: u32) {
        self.resolved.insert(frame, ());
        while self.resolved.len() > 512 {
            let first = *self.resolved.keys().next().expect("non-empty");
            self.resolved.remove(&first);
        }
    }

    fn keyreq(&mut self, now: f64, frame: u32) {
        if now - self.last_keyreq >= 0.5 {
            self.last_keyreq = now;
            self.stats.keyreqs += 1;
            self.out.push_back(wire::encode(&Packet::Ctrl(Ctrl::KeyReq { stream: self.cfg.stream, frame })));
        }
    }

    fn drop_frame(&mut self, now: f64, frame: u32, late: bool) {
        self.frames.remove(&frame);
        self.resolve(frame);
        if late {
            self.stats.dropped_late += 1;
        } else {
            self.stats.dropped_lost += 1;
        }
        self.events.push_back(LiveEvent::Dropped { frame, late });
        self.keyreq(now, frame);
    }
}

impl Endpoint for LiveReceiver {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>> {
        if now >= self.next_ping {
            self.next_ping = now + if self.ref_rx.is_none() { 0.05 } else { 0.25 };
            self.out.push_back(wire::encode(&Packet::Ctrl(Ctrl::Ping { stream: self.cfg.stream, ts: (now * 1000.0) as u64 as u32 })));
        }
        if now >= self.next_rate && self.expected_pn > 20 {
            self.next_rate = now + 0.1;
            let p = (1.0 - self.seen_pn as f64 / self.expected_pn as f64).clamp(0.0, 1.0);
            let k = self.avg_k.round().max(1.0) as usize;
            let fec = fec_ratio_for(k, p.max(self.loss.p), self.loss.burst_len(), 0.01).max(0.02);
            let total = self.stats.delivered + self.stats.dropped_late + self.stats.dropped_lost;
            let bad = self.stats.dropped_late + self.stats.dropped_lost;
            let (dt, db) = (total - self.prev_total, bad - self.prev_bad);
            (self.prev_total, self.prev_bad) = (total, bad);
            self.media.on_loss(now, if dt > 0 { db as f64 / dt as f64 } else { 0.0 });
            self.out.push_back(wire::encode(&Packet::Ctrl(Ctrl::Rate {
                stream: self.cfg.stream,
                // the estimate is for everything on the wire; the encoder gets its share without the repair symbols
                kbps: (self.media.target_bps / (1.0 + fec) / 1000.0) as u32,
                fec_permille: (fec * 1000.0).min(1000.0) as u16,
                loss_ppm: (p * 1e6) as u32,
            })));
            self.seen_pn = 0;
            self.expected_pn = 0;
        }
        self.out.pop_front()
    }

    fn on_datagram(&mut self, now: f64, d: &[u8]) {
        match wire::decode(d) {
            Some(Packet::Ctrl(Ctrl::Pong { ts, peer_ms, .. })) => {
                let t1 = ts as f64 / 1000.0;
                let rtt = (now - t1).max(1e-4);
                self.rtt.on_sample(rtt);
                if rtt <= self.best_rtt * 1.2 || self.ref_rx.is_none() {
                    self.best_rtt = self.best_rtt.min(rtt);
                    self.ref_rx = Some(t1 + rtt / 2.0);
                    self.ref_peer = peer_ms;
                }
            }
            Some(Packet::Sym(s)) => {
                let Some(l) = s.live.clone() else { return };
                if s.xfer != self.cfg.stream {
                    return;
                }
                self.stats.symbols += 1;
                self.media.on_arrival(now, d.len() + 28);
                // packet number gaps give the raw symbol loss
                if let Some(h) = self.hi_pn {
                    if s.pn > h {
                        for _ in h + 1..s.pn {
                            self.loss.on_outcome(true);
                        }
                        self.loss.on_outcome(false);
                        self.expected_pn += (s.pn - h) as u64;
                        self.hi_pn = Some(s.pn);
                    }
                } else {
                    self.hi_pn = Some(s.pn);
                    self.expected_pn += 1;
                }
                self.seen_pn += 1;
                if let Some(la) = self.last_arr {
                    self.jitter += ((now - la).abs() - self.jitter) / 16.0;
                }
                self.last_arr = Some(now);
                let f = s.block;
                if self.resolved.contains_key(&f) {
                    return;
                }
                if let Some(h) = self.highest {
                    if f > h + 1 && f - h < 64 {
                        // frames that never showed up: give them a short life, then count them lost
                        for m in h + 1..f {
                            self.frames.entry(m).or_insert(RxFrame { k: 0, key: false, len: 0, first: now, deadline_at: now + 0.3 * l.deadline_ms as f64 / 1000.0, syms: vec![], nacks: 0, next_nack: f64::INFINITY, phantom: true });
                        }
                    }
                }
                if self.highest.is_none_or(|h| f > h) {
                    self.highest = Some(f);
                }
                let k = s.k as usize;
                let deadline_at = match self.send_time(l.ts_ms) {
                    Some(t) => t + l.deadline_ms as f64 / 1000.0,
                    None => now + l.deadline_ms as f64 / 1000.0 - 0.003,
                };
                let wait = self.spread.max(self.cfg.pace_span) * 1.25 + (2.0 * self.jitter).max(0.002);
                let e = self.frames.entry(f).or_insert(RxFrame { k, key: false, len: 0, first: now, deadline_at, syms: vec![], nacks: 0, next_nack: now + wait, phantom: false });
                if e.phantom {
                    *e = RxFrame { k, key: false, len: 0, first: now, deadline_at, syms: vec![], nacks: 0, next_nack: now + wait, phantom: false };
                }
                e.k = k;
                e.key = s.flags & F_KEY != 0;
                e.len = l.frame_len as usize;
                if !e.syms.iter().any(|(i, _)| *i == s.idx) {
                    e.syms.push((s.idx, s.payload));
                }
                if e.syms.len() >= k {
                    let rx: Vec<(u8, &[u8])> = e.syms.iter().map(|(i, p)| (*i, &p[..])).collect();
                    let used_rep = e.syms.iter().filter(|(i, _)| *i >= REPAIR_BASE).count() as u64;
                    if let Some(src) = rs_decode(k, &rx) {
                        let mut data: Vec<u8> = src.concat();
                        data.truncate(e.len);
                        let (key, first, dl) = (e.key, e.first, e.deadline_at);
                        self.avg_k = 0.9 * self.avg_k + 0.1 * k as f64;
                        self.spread = 0.8 * self.spread + 0.2 * (now - first).max(0.0);
                        self.frames.remove(&f);
                        self.resolve(f);
                        if now <= dl {
                            self.stats.delivered += 1;
                            self.stats.repairs_used += used_rep;
                            let sent_at = self.send_time(l.ts_ms).unwrap_or(first);
                            self.media.on_frame(l.ts_ms as f64 / 1000.0, now, data.len() + 28 * k);
                            self.events.push_back(LiveEvent::Frame { frame: f, data, key, latency_ms: (now - sent_at) * 1000.0 });
                        } else {
                            self.stats.dropped_late += 1;
                            self.events.push_back(LiveEvent::Dropped { frame: f, late: true });
                            self.keyreq(now, f);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn next_wakeup(&self, now: f64) -> Option<f64> {
        let mut t = Some(self.next_ping.max(now));
        let mut upd = |x: f64| t = Some(t.map_or(x, |y| y.min(x)));
        if self.expected_pn > 20 {
            upd(self.next_rate);
        }
        for f in self.frames.values() {
            upd(f.deadline_at);
            if f.next_nack.is_finite() {
                upd(f.next_nack);
            }
        }
        t
    }

    fn on_timeout(&mut self, now: f64) {
        let nums: Vec<u32> = self.frames.keys().copied().collect();
        for n in nums {
            let Some(f) = self.frames.get(&n) else { continue };
            if now >= f.deadline_at {
                let phantom = f.phantom;
                let _ = phantom;
                self.drop_frame(now, n, false);
                continue;
            }
            if f.phantom || !self.cfg.nack || now < f.next_nack || f.nacks >= 3 {
                continue;
            }
            // a repair is worth asking for only if it can come back before the deadline
            let need_back = self.rtt.srtt.max(self.best_rtt.min(1.0)) + 2.0 * self.jitter + self.rtt.rttvar + 0.001;
            if self.rtt.has_sample() && now + need_back <= f.deadline_at {
                let need = (f.k - f.syms.len().min(f.k)) as u8;
                if need > 0 {
                    self.out.push_back(wire::encode(&Packet::Ctrl(Ctrl::Nack { stream: self.cfg.stream, frame: n, need: need.saturating_add(u8::from(f.nacks > 0)) })));
                    self.stats.nacks_sent += 1;
                }
                let f = self.frames.get_mut(&n).expect("present");
                f.nacks += 1;
                f.next_nack = now + need_back;
            } else if let Some(f) = self.frames.get_mut(&n) {
                f.next_nack = f64::INFINITY;
            }
        }
    }
}
