//! Bulk transfer over a datagram path: selective ARQ with SACK ranges, a systematic Cauchy
//! Reed-Solomon repair code per chunk, BBR-style pacing, and BLAKE3 chunk hashes with selective
//! refetch and resume. Sans-IO: the caller moves datagrams and the clock (seconds, f64).
//!
//! A chunk is one FEC block of `k` symbols of `sym_len` bytes holding the chunk bytes and a 16 byte
//! BLAKE3 trailer. Symbols are fungible: any `k` distinct symbols of a chunk rebuild it, so a lost
//! symbol is replaced by a fresh repair symbol, never by the same one. Packet numbers are never
//! reused; the SACK ranges are over packet numbers.

use crate::cc::{fec_ratio_for, Bbr, LossEst, RttEst};
use crate::gf::{decode as rs_decode, encode_repair, REPAIR_BASE};
use crate::wire::{self, Ack, Offer, Packet, Sym, A_COMPLETE, A_OFFER_SEEN, MAX_DONE};
use std::collections::{BTreeMap, VecDeque};

pub const HASH_LEN: usize = 16;
pub const DEFAULT_SYM: usize = 1160;
pub const DEFAULT_K: usize = 64;

/// A sans-IO datagram endpoint: the simulator and the socket drivers both run this.
pub trait Endpoint {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>>;
    fn on_datagram(&mut self, now: f64, d: &[u8]);
    /// The next time something happens without input (pacing, timers), if any.
    fn next_wakeup(&self, now: f64) -> Option<f64>;
    fn on_timeout(&mut self, now: f64);
}

pub fn chunk_hash(data: &[u8]) -> [u8; HASH_LEN] {
    let h = blake3::hash(data);
    h.as_bytes()[..HASH_LEN].try_into().expect("16 bytes")
}

/// BLAKE3 over the concatenated chunk hashes: the transfer's root.
pub fn root_of(hashes: &[[u8; HASH_LEN]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    for x in hashes {
        h.update(x);
    }
    *h.finalize().as_bytes()
}

pub fn n_chunks(total: u64, chunk_bytes: u64) -> usize {
    total.div_ceil(chunk_bytes.max(1)) as usize
}

fn chunk_len(total: u64, chunk_bytes: u64, c: usize) -> usize {
    let start = c as u64 * chunk_bytes;
    (total - start).min(chunk_bytes) as usize
}

fn k_of(len: usize, sym: usize) -> usize {
    (len + HASH_LEN).div_ceil(sym)
}

#[derive(Clone, Debug)]
pub struct Params {
    pub sym_len: usize,
    pub k: usize,
    /// Starting repair ratio; adapts to the measured loss afterwards.
    pub fec_ratio: f64,
    /// Never send faster than this, bytes/s (the plan's knee with a margin).
    pub max_rate: f64,
    /// Adapt the repair ratio to the measured loss and burstiness.
    pub auto_fec: bool,
}

impl Default for Params {
    fn default() -> Self {
        Params { sym_len: DEFAULT_SYM, k: DEFAULT_K, fec_ratio: 0.02, max_rate: f64::INFINITY, auto_fec: true }
    }
}

impl Params {
    pub fn chunk_bytes(&self) -> usize {
        self.k * self.sym_len - HASH_LEN
    }
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub packets_sent: u64,
    pub repair_sent: u64,
    pub bytes_sent: u64,
    pub lost: u64,
    pub timeouts: u64,
    pub bad_chunks: u64,
    pub srtt_ms: f64,
    pub rate_mbps: f64,
    pub loss: f64,
    pub burst: f64,
    pub fec_ratio: f64,
}

#[derive(Clone, Debug, Default)]
struct Chunk {
    k: u8,
    done: bool,
    acked: u16,
    mask: [u64; 4],
    inflight: u16,
    next_src: u8,
    next_rep: u8,
    proactive_left: u8,
    started: bool,
}

#[derive(Clone, Debug)]
struct Sent {
    chunk: u32,
    idx: u8,
    size: usize,
    t: f64,
    delivered: u64,
    delivered_t: f64,
}

pub struct BulkSender {
    pub xfer: u32,
    epoch: u8,
    data: Vec<u8>,
    p: Params,
    chunks: Vec<Chunk>,
    hashes: Vec<[u8; HASH_LEN]>,
    offer: Offer,
    offer_acked: bool,
    offer_sent: Option<f64>,
    next_pn: u32,
    inflight: BTreeMap<u32, Sent>,
    inflight_bytes: usize,
    repair_q: VecDeque<u32>,
    cursor: usize,
    done_chunks: usize,
    rtt: RttEst,
    bbr: Bbr,
    loss: LossEst,
    delivered: u64,
    delivered_t: f64,
    next_send: f64,
    last_progress: f64,
    largest_acked: Option<u32>,
    complete: bool,
    fec: f64,
    pub stats: Stats,
}

impl BulkSender {
    pub fn new(xfer: u32, data: Vec<u8>, p: Params) -> BulkSender {
        let cb = p.chunk_bytes();
        let total = data.len() as u64;
        let n = n_chunks(total, cb as u64);
        let mut hashes = Vec::with_capacity(n);
        let mut chunks = Vec::with_capacity(n);
        for c in 0..n {
            let len = chunk_len(total, cb as u64, c);
            let s = c * cb;
            hashes.push(chunk_hash(&data[s..s + len]));
            chunks.push(Chunk { k: k_of(len, p.sym_len) as u8, ..Default::default() });
        }
        let offer = Offer { epoch: 0, xfer, total_len: total, chunk_bytes: cb as u32, sym_len: p.sym_len as u16, root: root_of(&hashes) };
        let bbr = Bbr::new(p.max_rate);
        let fec = p.fec_ratio;
        BulkSender {
            xfer, epoch: 0, data, p, chunks, hashes, offer, offer_acked: false, offer_sent: None, next_pn: 0, inflight: BTreeMap::new(), inflight_bytes: 0,
            repair_q: VecDeque::new(), cursor: 0, done_chunks: 0, rtt: RttEst::default(), bbr, loss: LossEst::default(), delivered: 0, delivered_t: 0.0,
            next_send: 0.0, last_progress: 0.0, largest_acked: None, complete: false, fec, stats: Stats::default(),
        }
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.done_chunks, self.chunks.len())
    }

    pub fn offer(&self) -> &Offer {
        &self.offer
    }

    /// Chunks the receiver reported verified, as ranges (what a resume needs).
    pub fn done_ranges(&self) -> Vec<(u32, u32)> {
        ranges_of(self.chunks.iter().map(|c| c.done))
    }

    /// The transfer moves to a new path (or the connection was re-made): packets in flight are
    /// forgotten without counting as loss, the rate controller starts over, the epoch changes so
    /// the receiver restarts its packet number tracking. Chunk state (what is acknowledged)
    /// and the packet number sequence continue.
    pub fn path_changed(&mut self, now: f64, new_cap: f64) {
        for (_, s) in std::mem::take(&mut self.inflight) {
            let ch = &mut self.chunks[s.chunk as usize];
            ch.inflight = ch.inflight.saturating_sub(1);
            if !ch.done {
                self.repair_q.push_back(s.chunk);
            }
        }
        self.inflight_bytes = 0;
        self.epoch = self.epoch.wrapping_add(1);
        self.offer.epoch = self.epoch;
        self.offer_acked = false;
        self.offer_sent = None;
        self.largest_acked = None;
        self.rtt = RttEst::default();
        self.bbr = Bbr::new(new_cap);
        self.next_send = now;
        self.last_progress = now;
    }

    /// Marks chunks the receiver already has (a resume from the receiver's saved state).
    pub fn apply_done(&mut self, ranges: &[(u32, u32)]) {
        for &(s, l) in ranges {
            for c in s..s.saturating_add(l) {
                self.mark_done(c as usize);
            }
        }
    }

    fn mark_done(&mut self, c: usize) {
        if let Some(ch) = self.chunks.get_mut(c) {
            if !ch.done {
                ch.done = true;
                self.done_chunks += 1;
            }
        }
    }

    fn pacing(&self) -> f64 {
        self.bbr.pacing_rate().min(self.p.max_rate)
    }

    fn pick(&mut self) -> Option<(u32, u8, bool)> {
        // replacements for lost symbols first
        while let Some(c) = self.repair_q.pop_front() {
            let ch = &mut self.chunks[c as usize];
            if ch.done || ch.acked + ch.inflight >= ch.k as u16 {
                continue;
            }
            let j = ch.next_rep;
            ch.next_rep = ch.next_rep.wrapping_add(1) % 128;
            return Some((c, REPAIR_BASE + j, true));
        }
        while self.cursor < self.chunks.len() {
            let ch = &mut self.chunks[self.cursor];
            if ch.done {
                self.cursor += 1;
                continue;
            }
            if !ch.started {
                ch.started = true;
                ch.proactive_left = (ch.k as f64 * self.fec).ceil().min(127.0) as u8;
            }
            let c = self.cursor as u32;
            if ch.next_src < ch.k {
                let i = ch.next_src;
                ch.next_src += 1;
                return Some((c, i, false));
            }
            if ch.proactive_left > 0 {
                ch.proactive_left -= 1;
                let j = ch.next_rep;
                ch.next_rep = ch.next_rep.wrapping_add(1) % 128;
                self.cursor += 1;
                return Some((c, REPAIR_BASE + j, true));
            }
            self.cursor += 1;
        }
        // everything has been sent once: top up chunks that still lack symbols in flight or acked
        for (i, ch) in self.chunks.iter_mut().enumerate() {
            if !ch.done && ch.started && ch.acked + ch.inflight < ch.k as u16 {
                let j = ch.next_rep;
                ch.next_rep = ch.next_rep.wrapping_add(1) % 128;
                return Some((i as u32, REPAIR_BASE + j, true));
            }
        }
        None
    }

    fn build(&self, c: u32, idx: u8, pn: u32) -> Vec<u8> {
        let cb = self.p.chunk_bytes();
        let t = self.p.sym_len;
        let len = chunk_len(self.data.len() as u64, cb as u64, c as usize);
        let k = self.chunks[c as usize].k as usize;
        let start = c as usize * cb;
        // the block is chunk bytes, then the hash, zero padded to k * t
        let block_byte = |off: usize| -> u8 {
            if off < len {
                self.data[start + off]
            } else if off < len + HASH_LEN {
                self.hashes[c as usize][off - len]
            } else {
                0
            }
        };
        let sym = |i: usize| -> Vec<u8> { (0..t).map(|b| block_byte(i * t + b)).collect() };
        let payload = if (idx as usize) < k {
            sym(idx as usize)
        } else {
            let srcs: Vec<Vec<u8>> = (0..k).map(sym).collect();
            let refs: Vec<&[u8]> = srcs.iter().map(|v| &v[..]).collect();
            encode_repair(&refs, idx - REPAIR_BASE)
        };
        wire::encode(&Packet::Sym(Sym { flags: 0, xfer: self.xfer, pn, block: c, k: k as u8, idx, live: None, payload }))
    }

    fn lose(&mut self, pn: u32) {
        if let Some(s) = self.inflight.remove(&pn) {
            self.inflight_bytes -= s.size;
            self.stats.lost += 1;
            self.loss.on_outcome(true);
            let ch = &mut self.chunks[s.chunk as usize];
            ch.inflight = ch.inflight.saturating_sub(1);
            if !ch.done && ch.acked + ch.inflight < ch.k as u16 {
                self.repair_q.push_back(s.chunk);
            }
        }
    }

    fn detect_loss(&mut self, now: f64) {
        let Some(la) = self.largest_acked else { return };
        let thresh = 1.125 * self.rtt.srtt.max(self.rtt.latest);
        let lost: Vec<u32> = self
            .inflight
            .range(..la)
            .filter(|(pn, s)| **pn + 3 <= la || now - s.t >= thresh + 0.002)
            .map(|(pn, _)| *pn)
            .collect();
        for pn in lost {
            self.lose(pn);
        }
    }
}

fn ranges_of(it: impl Iterator<Item = bool>) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (i, d) in it.enumerate() {
        if d {
            match out.last_mut() {
                Some(l) if l.0 + l.1 == i as u32 => l.1 += 1,
                _ => out.push((i as u32, 1)),
            }
        }
    }
    out
}

impl Endpoint for BulkSender {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>> {
        if self.complete {
            return None;
        }
        if !self.offer_acked {
            let due = self.offer_sent.is_none_or(|t| now - t >= self.rtt.rto().max(0.05));
            if due {
                self.offer_sent = Some(now);
                self.last_progress = now;
                return Some(wire::encode(&Packet::Offer(self.offer.clone())));
            }
            return None;
        }
        if now < self.next_send || (self.inflight_bytes as f64) >= self.bbr.cwnd() {
            return None;
        }
        let (c, idx, repair) = self.pick()?;
        let pn = self.next_pn;
        self.next_pn += 1;
        let d = self.build(c, idx, pn);
        if self.inflight.is_empty() {
            self.last_progress = now;
        }
        self.inflight.insert(pn, Sent { chunk: c, idx, size: d.len(), t: now, delivered: self.delivered, delivered_t: self.delivered_t.max(0.0) });
        self.inflight_bytes += d.len();
        self.chunks[c as usize].inflight += 1;
        self.stats.packets_sent += 1;
        self.stats.bytes_sent += d.len() as u64;
        self.stats.repair_sent += repair as u64;
        self.next_send = self.next_send.max(now - 0.002) + d.len() as f64 / self.pacing();
        Some(d)
    }

    fn on_datagram(&mut self, now: f64, d: &[u8]) {
        let Some(Packet::Ack(a)) = wire::decode(d) else { return };
        if a.xfer != self.xfer || self.complete {
            return;
        }
        if a.flags & A_OFFER_SEEN != 0 {
            self.offer_acked = true;
        }
        let mut progressed = false;
        // newly acknowledged packets
        let mut newly: Vec<(u32, Sent)> = Vec::new();
        for &(start, len) in &a.sack {
            let end = start.saturating_add(len as u32);
            let pns: Vec<u32> = self.inflight.range(start..end).map(|(p, _)| *p).collect();
            for pn in pns {
                if let Some(s) = self.inflight.remove(&pn) {
                    newly.push((pn, s));
                }
            }
        }
        for (pn, s) in &newly {
            self.inflight_bytes -= s.size;
            self.delivered += s.size as u64;
            self.delivered_t = now;
            self.loss.on_outcome(false);
            let ch = &mut self.chunks[s.chunk as usize];
            ch.inflight = ch.inflight.saturating_sub(1);
            let bit = s.idx as usize;
            if ch.mask[bit / 64] >> (bit % 64) & 1 == 0 {
                ch.mask[bit / 64] |= 1 << (bit % 64);
                ch.acked += 1;
            }
            if self.largest_acked.is_none_or(|l| *pn > l) {
                self.largest_acked = Some(*pn);
            }
            let dt = (now - s.delivered_t.max(s.t)).max(1e-4);
            let rate = (self.delivered - s.delivered) as f64 / dt;
            if self.rtt.has_sample() || rate > 0.0 {
                // a delivery rate counts only what survived; while no queue stands, the loss is the
                // path's and the bottleneck carries 1 / (1 - p) times as much
                let scale = if self.bbr.queue_small() { 1.0 / (1.0 - self.loss.p.min(0.8)) } else { 1.0 };
                self.bbr.on_sample(now, (rate * scale).min(self.p.max_rate * 1.5), (now - s.t).max(1e-4));
            }
            progressed = true;
        }
        if let Some((_, s)) = newly.iter().max_by_key(|(p, _)| *p) {
            self.rtt.on_sample(((now - s.t) - a.delay_us as f64 / 1e6).max(1e-4));
        }
        for &(s, l) in &a.done {
            for c in s..s.saturating_add(l).min(self.chunks.len() as u32) {
                if !self.chunks[c as usize].done {
                    self.mark_done(c as usize);
                    progressed = true;
                }
            }
        }
        for &b in &a.bad {
            if let Some(ch) = self.chunks.get_mut(b as usize) {
                if !ch.done || ch.acked > 0 {
                    ch.done = false;
                    ch.acked = 0;
                    ch.mask = [0; 4];
                    self.stats.bad_chunks += 1;
                    for _ in 0..ch.k {
                        self.repair_q.push_back(b);
                    }
                }
            }
        }
        if a.flags & A_COMPLETE != 0 {
            self.complete = true;
        }
        if self.done_chunks == self.chunks.len() && self.offer_acked && a.flags & A_COMPLETE != 0 {
            self.complete = true;
        }
        if progressed {
            self.last_progress = now;
            self.rtt = self.rtt.clone();
        }
        self.detect_loss(now);
        if self.p.auto_fec && self.loss.p > 0.0 {
            let k = self.p.k;
            let want = fec_ratio_for(k, self.loss.p, self.loss.burst_len(), 0.05).min(1.0);
            self.fec = 0.5 * self.fec + 0.5 * want.max(self.p.fec_ratio.min(0.02));
        }
        self.stats.srtt_ms = self.rtt.srtt * 1000.0;
        self.stats.rate_mbps = self.pacing() * 8.0 / 1e6;
        self.stats.loss = self.loss.p;
        self.stats.burst = self.loss.burst_len();
        self.stats.fec_ratio = self.fec;
    }

    fn next_wakeup(&self, now: f64) -> Option<f64> {
        if self.complete {
            return None;
        }
        if !self.offer_acked {
            return Some(self.offer_sent.map_or(now, |t| t + self.rtt.rto().max(0.05)));
        }
        let mut t: Option<f64> = None;
        let mut upd = |x: f64| t = Some(t.map_or(x, |y| y.min(x)));
        if !self.inflight.is_empty() {
            upd(self.last_progress + self.rtt.rto());
            if let Some(la) = self.largest_acked {
                // time-threshold loss detection for packets older than the largest acked
                if let Some((_, s)) = self.inflight.range(..la).next() {
                    upd(s.t + 1.125 * self.rtt.srtt.max(self.rtt.latest) + 0.002);
                }
            }
        }
        if (self.inflight_bytes as f64) < self.bbr.cwnd() && (!self.repair_q.is_empty() || self.cursor < self.chunks.len() || self.done_chunks < self.chunks.len()) {
            upd(self.next_send.max(now));
        }
        t
    }

    fn on_timeout(&mut self, now: f64) {
        if self.complete {
            return;
        }
        if let Some(la) = self.largest_acked {
            self.detect_loss(now.max(0.0));
            let _ = la;
        }
        if !self.inflight.is_empty() && now - self.last_progress >= self.rtt.rto() {
            // nothing came back for a full timeout: treat the oldest flight as lost
            self.stats.timeouts += 1;
            let all: Vec<u32> = self.inflight.keys().copied().take(32).collect();
            for pn in all {
                self.lose(pn);
            }
            self.rtt.back_off();
            self.last_progress = now;
            self.largest_acked = self.largest_acked.or(Some(0));
        }
    }
}

struct RxChunk {
    done: bool,
    syms: Vec<(u8, Vec<u8>)>,
}

/// What the receiver keeps to survive a reconnect: which chunks are verified and their hashes.
#[derive(Clone, Debug, PartialEq)]
pub struct ResumeState {
    pub xfer: u32,
    pub root: [u8; 32],
    pub hashes: Vec<Option<[u8; HASH_LEN]>>,
}

pub struct BulkReceiver {
    offer: Option<Offer>,
    epoch: u8,
    chunks: Vec<RxChunk>,
    hashes: Vec<Option<[u8; HASH_LEN]>>,
    ranges: Vec<(u32, u32)>,
    largest: Option<(u32, f64)>,
    unacked: u32,
    first_unacked_at: f64,
    ack_now: bool,
    out: VecDeque<(u32, Vec<u8>)>,
    bad: Vec<u32>,
    saved: Option<ResumeState>,
    done_chunks: usize,
    complete: bool,
    pub failed: bool,
    pub symbols_received: u64,
    pub duplicate_symbols: u64,
}

const ACK_DELAY: f64 = 0.004;

impl BulkReceiver {
    pub fn new() -> BulkReceiver {
        BulkReceiver {
            offer: None, epoch: 0, chunks: vec![], hashes: vec![], ranges: vec![], largest: None, unacked: 0, first_unacked_at: 0.0, ack_now: false, out: VecDeque::new(), bad: vec![],
            saved: None, done_chunks: 0, complete: false, failed: false, symbols_received: 0, duplicate_symbols: 0,
        }
    }

    /// A receiver that already holds verified chunks from an earlier connection.
    pub fn resume(state: ResumeState) -> BulkReceiver {
        let mut r = BulkReceiver::new();
        r.saved = Some(state);
        r
    }

    pub fn export_state(&self) -> Option<ResumeState> {
        let o = self.offer.as_ref()?;
        Some(ResumeState { xfer: o.xfer, root: o.root, hashes: self.hashes.clone() })
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.done_chunks, self.chunks.len())
    }

    /// Verified chunks since the last call: (chunk index, bytes). The caller writes them to disk.
    pub fn pop_chunks(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.out.drain(..).collect()
    }

    fn chunk_k(&self, c: usize) -> usize {
        let o = self.offer.as_ref().expect("offer");
        k_of(chunk_len(o.total_len, o.chunk_bytes as u64, c), o.sym_len as usize)
    }

    fn on_offer(&mut self, o: Offer) {
        let fresh = self.offer.as_ref().is_none_or(|x| x.xfer != o.xfer || x.root != o.root);
        if fresh {
            let n = n_chunks(o.total_len, o.chunk_bytes as u64);
            self.chunks = (0..n).map(|_| RxChunk { done: false, syms: vec![] }).collect();
            self.hashes = vec![None; n];
            self.done_chunks = 0;
            self.complete = false;
            if let Some(s) = self.saved.take().filter(|s| s.xfer == o.xfer && s.root == o.root && s.hashes.len() == n) {
                for (i, h) in s.hashes.iter().enumerate() {
                    if h.is_some() {
                        self.chunks[i].done = true;
                        self.hashes[i] = *h;
                        self.done_chunks += 1;
                    }
                }
            }
            self.rebuild_done_ranges();
            self.offer = Some(o.clone());
            self.epoch = o.epoch;
            self.ranges.clear();
            self.largest = None;
        } else if o.epoch != self.epoch {
            self.epoch = o.epoch;
            self.ranges.clear();
            self.largest = None;
        }
        self.ack_now = true;
    }

    fn rebuild_done_ranges(&mut self) {}

    fn note_pn(&mut self, pn: u32, now: f64) {
        // insert pn into the ordered range list
        let i = self.ranges.partition_point(|r| r.0 + r.1 < pn);
        if i < self.ranges.len() && self.ranges[i].0 <= pn && pn < self.ranges[i].0 + self.ranges[i].1 {
            return;
        }
        if i < self.ranges.len() && self.ranges[i].0 + self.ranges[i].1 == pn {
            self.ranges[i].1 += 1;
            if i + 1 < self.ranges.len() && self.ranges[i + 1].0 == pn + 1 {
                self.ranges[i].1 += self.ranges[i + 1].1;
                self.ranges.remove(i + 1);
            }
        } else if i < self.ranges.len() && self.ranges[i].0 == pn + 1 {
            self.ranges[i].0 = pn;
            self.ranges[i].1 += 1;
        } else {
            self.ranges.insert(i, (pn, 1));
        }
        if self.ranges.len() > 64 {
            self.ranges.remove(0);
        }
        if self.largest.is_none_or(|l| pn > l.0) {
            self.largest = Some((pn, now));
        }
    }

    fn try_decode(&mut self, c: usize) {
        let o = self.offer.clone().expect("offer");
        let k = self.chunk_k(c);
        if self.chunks[c].syms.len() < k {
            return;
        }
        let rx: Vec<(u8, &[u8])> = self.chunks[c].syms.iter().map(|(i, s)| (*i, &s[..])).collect();
        let Some(src) = rs_decode(k, &rx) else { return };
        let len = chunk_len(o.total_len, o.chunk_bytes as u64, c);
        let mut block: Vec<u8> = src.concat();
        block.truncate(len + HASH_LEN);
        let (data, tr) = block.split_at(len);
        if chunk_hash(data)[..] == tr[..] {
            self.hashes[c] = Some(tr.try_into().expect("16"));
            self.chunks[c].done = true;
            self.chunks[c].syms = vec![];
            self.done_chunks += 1;
            self.out.push_back((c as u32, data.to_vec()));
            if self.done_chunks == self.chunks.len() {
                let hs: Vec<[u8; HASH_LEN]> = self.hashes.iter().map(|h| h.expect("all done")).collect();
                if root_of(&hs) == o.root {
                    self.complete = true;
                } else {
                    self.failed = true;
                }
            }
            self.ack_now = true;
        } else {
            self.chunks[c].syms.clear();
            self.bad.push(c as u32);
            self.ack_now = true;
        }
    }

    fn build_ack(&mut self, now: f64) -> Vec<u8> {
        let o = self.offer.as_ref().expect("offer");
        let mut done = ranges_of(self.chunks.iter().map(|c| c.done));
        if done.len() > MAX_DONE {
            let tail = done.split_off(done.len() - MAX_DONE / 2);
            done.truncate(MAX_DONE / 2);
            done.extend(tail);
        }
        let sack: Vec<(u32, u16)> = self.ranges.iter().rev().take(wire::MAX_SACK).map(|r| (r.0, r.1.min(u16::MAX as u32) as u16)).collect();
        let (largest, lt) = self.largest.unwrap_or((0, now));
        let a = Ack {
            flags: A_OFFER_SEEN | if self.complete { A_COMPLETE } else { 0 },
            xfer: o.xfer,
            largest,
            delay_us: ((now - lt).max(0.0) * 1e6) as u32,
            sack,
            done,
            bad: std::mem::take(&mut self.bad).into_iter().take(wire::MAX_BAD).collect(),
        };
        self.unacked = 0;
        self.ack_now = false;
        wire::encode(&Packet::Ack(a))
    }
}

impl Default for BulkReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Endpoint for BulkReceiver {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>> {
        self.offer.as_ref()?;
        let due = self.ack_now || self.unacked >= 2 || (self.unacked > 0 && now >= self.first_unacked_at + ACK_DELAY);
        due.then(|| self.build_ack(now))
    }

    fn on_datagram(&mut self, now: f64, d: &[u8]) {
        match wire::decode(d) {
            Some(Packet::Offer(o)) => self.on_offer(o),
            Some(Packet::Sym(s)) => {
                let Some(o) = self.offer.clone() else { return };
                if s.xfer != o.xfer || s.live.is_some() {
                    return;
                }
                let c = s.block as usize;
                if c >= self.chunks.len() || s.payload.len() != o.sym_len as usize {
                    return;
                }
                self.note_pn(s.pn, now);
                if self.unacked == 0 {
                    self.first_unacked_at = now;
                }
                self.unacked += 1;
                self.symbols_received += 1;
                if self.chunks[c].done || self.chunks[c].syms.iter().any(|(i, _)| *i == s.idx) {
                    self.duplicate_symbols += 1;
                    if self.chunks[c].done {
                        self.ack_now = true;
                    }
                    return;
                }
                self.chunks[c].syms.push((s.idx, s.payload));
                self.try_decode(c);
            }
            _ => {}
        }
    }

    fn next_wakeup(&self, _now: f64) -> Option<f64> {
        (self.unacked > 0).then_some(self.first_unacked_at + ACK_DELAY)
    }

    fn on_timeout(&mut self, _now: f64) {}
}
