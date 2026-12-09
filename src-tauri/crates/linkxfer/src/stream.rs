//! The same chunk-hash integrity over a reliable byte stream (TCP, QUIC stream, WebSocket), plus the
//! application-side stale-frame queue for live media on a stream. No FEC and no congestion
//! control here: the transport does that. What remains is end-to-end verification (a bit flip the
//! TCP checksum missed, a proxy bug), refetch of single chunks, and resume after a reconnect.
//!
//! Frame: `u8 type, u32 len, body` (big endian), see the spec in setup-architecture.md.

use crate::bulk::{chunk_hash, n_chunks, root_of, HASH_LEN};
use std::collections::VecDeque;

pub const S_OFFER: u8 = 1;
pub const S_HAVE: u8 = 2;
pub const S_CHUNK: u8 = 3;
pub const S_BAD: u8 = 4;
pub const S_DONE: u8 = 5;
pub const S_LIVE: u8 = 6;
pub const DEFAULT_CHUNK: usize = 256 * 1024;
const MAX_FRAME: usize = 64 << 20;

pub fn frame(t: u8, body: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(5 + body.len());
    o.push(t);
    o.extend_from_slice(&(body.len() as u32).to_be_bytes());
    o.extend_from_slice(body);
    o
}

/// A frame announced more than the limit: the stream is broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadLength;

/// Reassembles frames from arbitrary read sizes.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
}

impl FrameBuf {
    pub fn push(&mut self, d: &[u8]) {
        self.buf.extend_from_slice(d);
    }
    /// The next whole frame, or Err on a length beyond the limit (the stream is broken).
    pub fn next_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, BadLength> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_FRAME {
            return Err(BadLength);
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        let t = self.buf[0];
        let body = self.buf[5..5 + len].to_vec();
        self.buf.drain(..5 + len);
        Ok(Some((t, body)))
    }
}

pub struct StreamSender {
    xfer: u32,
    data: Vec<u8>,
    chunk: usize,
    hashes: Vec<[u8; HASH_LEN]>,
    have: Vec<bool>,
    queue: VecDeque<u32>,
    started: bool,
    offered: bool,
    fb: FrameBuf,
    pub complete: bool,
    pub resent: u64,
}

impl StreamSender {
    pub fn new(xfer: u32, data: Vec<u8>, chunk: usize) -> StreamSender {
        let n = n_chunks(data.len() as u64, chunk as u64);
        let hashes = (0..n).map(|c| chunk_hash(&data[c * chunk..((c + 1) * chunk).min(data.len())])).collect();
        StreamSender { xfer, data, chunk, hashes, have: vec![false; n], queue: VecDeque::new(), started: false, offered: false, fb: FrameBuf::default(), complete: false, resent: 0 }
    }

    pub fn on_bytes(&mut self, d: &[u8]) {
        self.fb.push(d);
        while let Ok(Some((t, b))) = self.fb.next_frame() {
            match t {
                S_HAVE if b.len() >= 4 => {
                    let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
                    for i in 0..n {
                        let o = 4 + i * 8;
                        if b.len() < o + 8 {
                            break;
                        }
                        let (s, l) = (u32::from_be_bytes(b[o..o + 4].try_into().unwrap()), u32::from_be_bytes(b[o + 4..o + 8].try_into().unwrap()));
                        for c in s..s.saturating_add(l).min(self.have.len() as u32) {
                            self.have[c as usize] = true;
                        }
                    }
                    self.queue = (0..self.have.len() as u32).filter(|c| !self.have[*c as usize]).collect();
                    self.started = true;
                }
                S_BAD if b.len() >= 4 => {
                    let c = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    if (c as usize) < self.have.len() {
                        self.queue.push_back(c);
                        self.resent += 1;
                    }
                }
                S_DONE => self.complete = true,
                _ => {}
            }
        }
    }

    /// Up to about `max` bytes to write now (whole frames).
    pub fn poll_bytes(&mut self, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.offered {
            self.offered = true;
            let mut b = Vec::new();
            b.extend_from_slice(&self.xfer.to_be_bytes());
            b.extend_from_slice(&(self.data.len() as u64).to_be_bytes());
            b.extend_from_slice(&(self.chunk as u32).to_be_bytes());
            b.extend_from_slice(&root_of(&self.hashes));
            out.extend(frame(S_OFFER, &b));
        }
        while self.started && out.len() < max {
            let Some(c) = self.queue.pop_front() else { break };
            let c = c as usize;
            let mut b = (c as u32).to_be_bytes().to_vec();
            b.extend_from_slice(&self.data[c * self.chunk..((c + 1) * self.chunk).min(self.data.len())]);
            b.extend_from_slice(&self.hashes[c]);
            out.extend(frame(S_CHUNK, &b));
        }
        out
    }
}

pub struct StreamReceiver {
    fb: FrameBuf,
    total: u64,
    chunk: usize,
    root: [u8; 32],
    xfer: u32,
    hashes: Vec<Option<[u8; HASH_LEN]>>,
    out_q: Vec<u8>,
    chunks: VecDeque<(u32, Vec<u8>)>,
    pub complete: bool,
    pub failed: bool,
    pub bad_chunks: u64,
}

impl StreamReceiver {
    /// `have`: hashes of chunks verified in an earlier connection (None for a fresh start).
    pub fn new(have: Option<Vec<Option<[u8; HASH_LEN]>>>) -> StreamReceiver {
        StreamReceiver { fb: FrameBuf::default(), total: 0, chunk: 0, root: [0; 32], xfer: 0, hashes: have.unwrap_or_default(), out_q: vec![], chunks: VecDeque::new(), complete: false, failed: false, bad_chunks: 0 }
    }

    pub fn hashes(&self) -> &[Option<[u8; HASH_LEN]>] {
        &self.hashes
    }

    pub fn pop_chunks(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.chunks.drain(..).collect()
    }

    pub fn poll_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out_q)
    }

    pub fn on_bytes(&mut self, d: &[u8]) {
        self.fb.push(d);
        loop {
            match self.fb.next_frame() {
                Ok(Some((S_OFFER, b))) if b.len() >= 48 => {
                    self.xfer = u32::from_be_bytes(b[0..4].try_into().unwrap());
                    self.total = u64::from_be_bytes(b[4..12].try_into().unwrap());
                    self.chunk = u32::from_be_bytes(b[12..16].try_into().unwrap()) as usize;
                    self.root.copy_from_slice(&b[16..48]);
                    let n = n_chunks(self.total, self.chunk as u64);
                    if self.hashes.len() != n {
                        self.hashes = vec![None; n];
                    }
                    let mut have: Vec<(u32, u32)> = Vec::new();
                    for (i, h) in self.hashes.iter().enumerate() {
                        if h.is_some() {
                            match have.last_mut() {
                                Some(l) if l.0 + l.1 == i as u32 => l.1 += 1,
                                _ => have.push((i as u32, 1)),
                            }
                        }
                    }
                    let mut body = (have.len() as u32).to_be_bytes().to_vec();
                    for (s, l) in have {
                        body.extend_from_slice(&s.to_be_bytes());
                        body.extend_from_slice(&l.to_be_bytes());
                    }
                    self.out_q.extend(frame(S_HAVE, &body));
                    self.check_done();
                }
                Ok(Some((S_CHUNK, b))) if b.len() >= 4 + HASH_LEN => {
                    let c = u32::from_be_bytes(b[0..4].try_into().unwrap()) as usize;
                    let (data, tr) = b[4..].split_at(b.len() - 4 - HASH_LEN);
                    if c < self.hashes.len() && chunk_hash(data)[..] == tr[..] && data.len() == (self.total as usize - c * self.chunk).min(self.chunk) {
                        if self.hashes[c].is_none() {
                            self.hashes[c] = Some(tr.try_into().unwrap());
                            self.chunks.push_back((c as u32, data.to_vec()));
                        }
                        self.check_done();
                    } else if c < self.hashes.len() {
                        self.bad_chunks += 1;
                        self.out_q.extend(frame(S_BAD, &(c as u32).to_be_bytes()));
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(BadLength) => {
                    self.failed = true;
                    break;
                }
            }
        }
    }

    fn check_done(&mut self) {
        if !self.complete && !self.hashes.is_empty() && self.hashes.iter().all(|h| h.is_some()) {
            let hs: Vec<[u8; HASH_LEN]> = self.hashes.iter().map(|h| h.unwrap()).collect();
            if root_of(&hs) == self.root {
                self.complete = true;
                self.out_q.extend(frame(S_DONE, &self.xfer.to_be_bytes()));
            } else {
                self.failed = true;
            }
        }
    }
}

/// Live frames on a stream: a bounded queue that drops what can no longer be useful. The writer
/// takes the freshest frames; anything older than the deadline, or beyond the byte budget (the
/// socket's send buffer is full because the path is slower than the encoder), is dropped, oldest
/// first, never a keyframe unless nothing else is left.
pub struct StaleQueue {
    q: VecDeque<(f64, bool, Vec<u8>)>,
    bytes: usize,
    pub max_bytes: usize,
    pub deadline: f64,
    pub dropped: u64,
}

impl StaleQueue {
    pub fn new(max_bytes: usize, deadline_s: f64) -> StaleQueue {
        StaleQueue { q: VecDeque::new(), bytes: 0, max_bytes, deadline: deadline_s, dropped: 0 }
    }

    pub fn push(&mut self, now: f64, key: bool, data: Vec<u8>) {
        self.bytes += data.len();
        self.q.push_back((now, key, data));
        while self.bytes > self.max_bytes && self.q.len() > 1 {
            let i = self.q.iter().position(|f| !f.1).unwrap_or(0);
            if i == self.q.len() - 1 {
                break;
            }
            if let Some(f) = self.q.remove(i) {
                self.bytes -= f.2.len();
                self.dropped += 1;
            }
        }
    }

    pub fn pop(&mut self, now: f64) -> Option<(bool, Vec<u8>)> {
        while let Some(f) = self.q.pop_front() {
            self.bytes -= f.2.len();
            if now - f.0 <= self.deadline || f.1 && self.q.is_empty() {
                return Some((f.1, f.2));
            }
            self.dropped += 1;
        }
        None
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::random_data;

    fn pump(tx: &mut StreamSender, rx: &mut StreamReceiver, flip: Option<usize>) {
        let mut n = 0usize;
        for _ in 0..1000 {
            let mut w = tx.poll_bytes(1 << 20);
            if let Some(f) = flip {
                if n == 0 && w.len() > f + 100 {
                    w[f + 60] ^= 1;
                    n += 1;
                }
            }
            // arbitrary read sizes
            for part in w.chunks(777) {
                rx.on_bytes(part);
            }
            let r = rx.poll_bytes();
            tx.on_bytes(&r);
            if tx.complete {
                break;
            }
        }
    }

    #[test]
    fn verified_transfer_and_a_bit_flip_refetches_one_chunk() {
        let data = random_data(1 << 20, 3);
        let mut tx = StreamSender::new(1, data.clone(), 64 * 1024);
        let mut rx = StreamReceiver::new(None);
        // flip one bit inside the first chunk frame
        pump(&mut tx, &mut rx, Some(1000));
        assert!(tx.complete && rx.complete && rx.bad_chunks == 1 && tx.resent == 1);
        let mut got = vec![None; 16];
        for (c, d) in rx.pop_chunks() {
            got[c as usize] = Some(d);
        }
        assert_eq!(got.into_iter().flat_map(|x| x.unwrap()).collect::<Vec<u8>>(), data);
    }

    #[test]
    fn resume_skips_the_chunks_already_held() {
        let data = random_data(1 << 20, 4);
        let mut tx = StreamSender::new(2, data.clone(), 64 * 1024);
        let mut rx = StreamReceiver::new(None);
        let w = tx.poll_bytes(0);
        rx.on_bytes(&w);
        tx.on_bytes(&rx.poll_bytes());
        // send only the first 6 chunks, then the connection dies
        let part = tx.poll_bytes(6 * 65_600);
        rx.on_bytes(&part);
        let held: Vec<_> = rx.hashes().to_vec();
        let have = held.iter().filter(|h| h.is_some()).count();
        assert!((6..=8).contains(&have), "{have}");
        let mut tx2 = StreamSender::new(2, data.clone(), 64 * 1024);
        let mut rx2 = StreamReceiver::new(Some(held));
        rx2.on_bytes(&tx2.poll_bytes(0));
        tx2.on_bytes(&rx2.poll_bytes());
        let rest = tx2.poll_bytes(usize::MAX);
        assert!(rest.len() < data.len() - have * 64 * 1024 + 4096, "{} bytes", rest.len());
        rx2.on_bytes(&rest);
        tx2.on_bytes(&rx2.poll_bytes());
        assert!(rx2.complete && tx2.complete);
    }

    #[test]
    fn stale_queue_drops_old_frames_and_keeps_keyframes() {
        let mut q = StaleQueue::new(10_000, 0.06);
        q.push(0.0, true, vec![0; 4000]);
        for i in 1..6 {
            q.push(i as f64 * 0.016, false, vec![i as u8; 4000]);
        }
        assert!(q.dropped >= 3);
        assert!(q.pop(0.1).is_some());
        q.push(1.0, false, vec![1; 100]);
        assert_eq!(q.pop(1.5).map(|x| x.1.len()), None);
        assert!(q.dropped >= 4);
    }
}
