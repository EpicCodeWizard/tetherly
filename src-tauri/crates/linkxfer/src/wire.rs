//! LXF1 datagram wire format (big endian). The spec with byte layouts is in
//! `app/docs/setup-architecture.md`, section "Route model and transport"; the Swift twin is
//! `LinkXferWire.swift`; shared vectors are in `ios-app/protocol/test-vectors/linkxfer`.

pub const VER: u8 = 1;
pub const T_SYM: u8 = 1;
pub const T_ACK: u8 = 2;
pub const T_OFFER: u8 = 3;
pub const T_CTRL: u8 = 5;
pub const SYM_HDR: usize = 16;
pub const LIVE_HDR: usize = 10;
pub const MAX_SACK: usize = 16;
pub const MAX_DONE: usize = 24;
pub const MAX_BAD: usize = 8;

pub const F_LIVE: u8 = 1;
pub const F_KEY: u8 = 2;

pub const A_OFFER_SEEN: u8 = 1;
pub const A_COMPLETE: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveHdr {
    pub frame_len: u32,
    /// Sender clock, ms (wraps at 2^32).
    pub ts_ms: u32,
    pub deadline_ms: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sym {
    pub flags: u8,
    pub xfer: u32,
    pub pn: u32,
    pub block: u32,
    pub k: u8,
    pub idx: u8,
    pub live: Option<LiveHdr>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Ack {
    pub flags: u8,
    pub xfer: u32,
    pub largest: u32,
    pub delay_us: u32,
    /// Packet number ranges received (start, len), highest first.
    pub sack: Vec<(u32, u16)>,
    /// Chunk ranges verified (start, len).
    pub done: Vec<(u32, u32)>,
    /// Chunks whose hash failed: send again from scratch.
    pub bad: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// Bumped when a sender restarts on a new path or connection (its packet numbers restart).
    pub epoch: u8,
    pub xfer: u32,
    pub total_len: u64,
    pub chunk_bytes: u32,
    pub sym_len: u16,
    pub root: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ctrl {
    /// Receiver to sender: `need` more symbols for `frame`.
    Nack { stream: u32, frame: u32, need: u8 },
    /// An unrecoverable frame: send a keyframe.
    KeyReq { stream: u32, frame: u32 },
    /// Bitrate recommendation from the receiver: target kbit/s, repair per source symbol in
    /// permille, symbol loss seen in ppm.
    Rate { stream: u32, kbps: u32, fec_permille: u16, loss_ppm: u32 },
    /// Clock and RTT probe: sender of the ping puts its clock (ms, u32) in `ts`.
    Ping { stream: u32, ts: u32 },
    /// Answer: echo of `ts` and the answerer's clock.
    Pong { stream: u32, ts: u32, peer_ms: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    Sym(Sym),
    Ack(Ack),
    Offer(Offer),
    Ctrl(Ctrl),
}

fn p32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

pub fn encode(p: &Packet) -> Vec<u8> {
    let mut o = Vec::new();
    match p {
        Packet::Sym(s) => {
            o.push(VER << 4 | T_SYM);
            o.push(s.flags & !F_LIVE | if s.live.is_some() { F_LIVE } else { 0 });
            p32(&mut o, s.xfer);
            p32(&mut o, s.pn);
            p32(&mut o, s.block);
            o.push(s.k);
            o.push(s.idx);
            if let Some(l) = &s.live {
                p32(&mut o, l.frame_len);
                p32(&mut o, l.ts_ms);
                o.extend_from_slice(&l.deadline_ms.to_be_bytes());
            }
            o.extend_from_slice(&s.payload);
        }
        Packet::Ack(a) => {
            o.push(VER << 4 | T_ACK);
            o.push(a.flags);
            p32(&mut o, a.xfer);
            p32(&mut o, a.largest);
            p32(&mut o, a.delay_us);
            o.push(a.sack.len().min(MAX_SACK) as u8);
            for (s, l) in a.sack.iter().take(MAX_SACK) {
                p32(&mut o, *s);
                o.extend_from_slice(&l.to_be_bytes());
            }
            o.push(a.done.len().min(MAX_DONE) as u8);
            for (s, l) in a.done.iter().take(MAX_DONE) {
                p32(&mut o, *s);
                p32(&mut o, *l);
            }
            o.push(a.bad.len().min(MAX_BAD) as u8);
            for b in a.bad.iter().take(MAX_BAD) {
                p32(&mut o, *b);
            }
        }
        Packet::Offer(f) => {
            o.push(VER << 4 | T_OFFER);
            o.push(f.epoch);
            p32(&mut o, f.xfer);
            o.extend_from_slice(&f.total_len.to_be_bytes());
            p32(&mut o, f.chunk_bytes);
            o.extend_from_slice(&f.sym_len.to_be_bytes());
            o.extend_from_slice(&f.root);
        }
        Packet::Ctrl(c) => {
            o.push(VER << 4 | T_CTRL);
            match c {
                Ctrl::Nack { stream, frame, need } => {
                    o.push(1);
                    p32(&mut o, *stream);
                    p32(&mut o, *frame);
                    o.push(*need);
                }
                Ctrl::KeyReq { stream, frame } => {
                    o.push(2);
                    p32(&mut o, *stream);
                    p32(&mut o, *frame);
                }
                Ctrl::Rate { stream, kbps, fec_permille, loss_ppm } => {
                    o.push(3);
                    p32(&mut o, *stream);
                    p32(&mut o, *kbps);
                    o.extend_from_slice(&fec_permille.to_be_bytes());
                    p32(&mut o, *loss_ppm);
                }
                Ctrl::Ping { stream, ts } => {
                    o.push(4);
                    p32(&mut o, *stream);
                    p32(&mut o, *ts);
                }
                Ctrl::Pong { stream, ts, peer_ms } => {
                    o.push(5);
                    p32(&mut o, *stream);
                    p32(&mut o, *ts);
                    p32(&mut o, *peer_ms);
                }
            }
        }
    }
    o
}

struct Rd<'a>(&'a [u8], usize);
impl Rd<'_> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.0.get(self.1)?;
        self.1 += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        let b = self.0.get(self.1..self.1 + 2)?;
        self.1 += 2;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.0.get(self.1..self.1 + 4)?;
        self.1 += 4;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Option<u64> {
        let b = self.0.get(self.1..self.1 + 8)?;
        self.1 += 8;
        Some(u64::from_be_bytes(b.try_into().ok()?))
    }
}

pub fn decode(d: &[u8]) -> Option<Packet> {
    let mut r = Rd(d, 0);
    let b = r.u8()?;
    if b >> 4 != VER {
        return None;
    }
    Some(match b & 15 {
        T_SYM => {
            let flags = r.u8()?;
            let (xfer, pn, block) = (r.u32()?, r.u32()?, r.u32()?);
            let (k, idx) = (r.u8()?, r.u8()?);
            let live = if flags & F_LIVE != 0 { Some(LiveHdr { frame_len: r.u32()?, ts_ms: r.u32()?, deadline_ms: r.u16()? }) } else { None };
            Packet::Sym(Sym { flags, xfer, pn, block, k, idx, live, payload: d[r.1..].to_vec() })
        }
        T_ACK => {
            let flags = r.u8()?;
            let (xfer, largest, delay_us) = (r.u32()?, r.u32()?, r.u32()?);
            let n = r.u8()? as usize;
            if n > MAX_SACK {
                return None;
            }
            let mut sack = Vec::new();
            for _ in 0..n {
                sack.push((r.u32()?, r.u16()?));
            }
            let n = r.u8()? as usize;
            if n > MAX_DONE {
                return None;
            }
            let mut done = Vec::new();
            for _ in 0..n {
                done.push((r.u32()?, r.u32()?));
            }
            let n = r.u8()? as usize;
            if n > MAX_BAD {
                return None;
            }
            let mut bad = Vec::new();
            for _ in 0..n {
                bad.push(r.u32()?);
            }
            Packet::Ack(Ack { flags, xfer, largest, delay_us, sack, done, bad })
        }
        T_OFFER => {
            let epoch = r.u8()?;
            let (xfer, total_len, chunk_bytes, sym_len) = (r.u32()?, r.u64()?, r.u32()?, r.u16()?);
            let root: [u8; 32] = d.get(r.1..r.1 + 32)?.try_into().ok()?;
            Packet::Offer(Offer { epoch, xfer, total_len, chunk_bytes, sym_len, root })
        }
        T_CTRL => {
            let kind = r.u8()?;
            let stream = r.u32()?;
            Packet::Ctrl(match kind {
                1 => Ctrl::Nack { stream, frame: r.u32()?, need: r.u8()? },
                2 => Ctrl::KeyReq { stream, frame: r.u32()? },
                3 => Ctrl::Rate { stream, kbps: r.u32()?, fec_permille: r.u16()?, loss_ppm: r.u32()? },
                4 => Ctrl::Ping { stream, ts: r.u32()? },
                5 => Ctrl::Pong { stream, ts: r.u32()?, peer_ms: r.u32()? },
                _ => return None,
            })
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let ps = vec![
            Packet::Sym(Sym { flags: 0, xfer: 7, pn: 99, block: 3, k: 64, idx: 130, live: None, payload: vec![1, 2, 3] }),
            Packet::Sym(Sym { flags: F_KEY | F_LIVE, xfer: 7, pn: 100, block: 4, k: 8, idx: 2, live: Some(LiveHdr { frame_len: 9000, ts_ms: 12345, deadline_ms: 60 }), payload: vec![9; 5] }),
            Packet::Ack(Ack { flags: A_OFFER_SEEN, xfer: 7, largest: 99, delay_us: 1500, sack: vec![(90, 10), (80, 4)], done: vec![(0, 3)], bad: vec![5] }),
            Packet::Offer(Offer { epoch: 2, xfer: 7, total_len: 1 << 33, chunk_bytes: 74240, sym_len: 1160, root: [7; 32] }),
            Packet::Ctrl(Ctrl::Nack { stream: 1, frame: 2, need: 3 }),
            Packet::Ctrl(Ctrl::KeyReq { stream: 1, frame: 2 }),
            Packet::Ctrl(Ctrl::Rate { stream: 1, kbps: 40000, fec_permille: 150, loss_ppm: 12000 }),
            Packet::Ctrl(Ctrl::Ping { stream: 1, ts: 5 }),
            Packet::Ctrl(Ctrl::Pong { stream: 1, ts: 5, peer_ms: 77 }),
        ];
        for p in ps {
            assert_eq!(decode(&encode(&p)).unwrap(), p);
        }
        assert!(decode(&[0x21, 0]).is_none());
        assert!(decode(&[0x11]).is_none());
    }
}
