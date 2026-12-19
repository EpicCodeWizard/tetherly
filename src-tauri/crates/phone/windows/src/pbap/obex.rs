//! OBEX over RFCOMM, the subset a PBAP client needs: CONNECT with a target, GET with Continue,
//! DISCONNECT. Ported from the bt-survey CLI (`crates\bt-survey\src\obex.rs`) without its packet
//! log. Packet encoding and parsing are pure and tested; the client runs over any [`Link`].

use std::time::{Duration, Instant};

pub mod hi {
    pub const NAME: u8 = 0x01;
    pub const TYPE: u8 = 0x42;
    pub const TARGET: u8 = 0x46;
    pub const BODY: u8 = 0x48;
    pub const END_OF_BODY: u8 = 0x49;
    pub const APP_PARAMS: u8 = 0x4C;
    pub const CONNECTION_ID: u8 = 0xCB;
}

const CONNECT: u8 = 0x80;
const DISCONNECT: u8 = 0x81;
const GET_FINAL: u8 = 0x83;
const ABORT: u8 = 0xFF;
pub const OK: u8 = 0xA0;
pub const CONTINUE: u8 = 0x90;

pub const PBAP_TARGET: [u8; 16] = [0x79, 0x61, 0x35, 0xF0, 0xF0, 0xC5, 0x11, 0xD8, 0x09, 0x66, 0x08, 0x00, 0x20, 0x0C, 0x9A, 0x66];

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, *b.get(i + 3)?]))
}

/// `OBEX 0xC3 Forbidden`
pub fn code_text(c: u8) -> String {
    let n = match c & 0x7F {
        0x10 => "Continue",
        0x20 => "OK",
        0x40 => "Bad Request",
        0x41 => "Unauthorized",
        0x43 => "Forbidden",
        0x44 => "Not Found",
        0x50 => "Internal Server Error",
        0x51 => "Not Implemented",
        0x53 => "Service Unavailable",
        _ => "error",
    };
    format!("OBEX 0x{c:02X} {n}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hdr {
    Unicode(u8, String),
    Bytes(u8, Vec<u8>),
    Byte(u8, u8),
    Int(u8, u32),
}

impl Hdr {
    pub fn id(&self) -> u8 {
        match self {
            Hdr::Unicode(i, _) | Hdr::Bytes(i, _) | Hdr::Byte(i, _) | Hdr::Int(i, _) => *i,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Hdr::Unicode(i, s) => {
                let mut v = Vec::new();
                if !s.is_empty() {
                    for u in s.encode_utf16() {
                        v.extend(u.to_be_bytes());
                    }
                    v.extend([0, 0]);
                }
                out.push(*i);
                out.extend(((v.len() + 3) as u16).to_be_bytes());
                out.extend(v);
            }
            Hdr::Bytes(i, b) => {
                out.push(*i);
                out.extend(((b.len() + 3) as u16).to_be_bytes());
                out.extend(b);
            }
            Hdr::Byte(i, b) => out.extend([*i, *b]),
            Hdr::Int(i, v) => {
                out.push(*i);
                out.extend(v.to_be_bytes());
            }
        }
    }
}

pub fn name(s: &str) -> Hdr {
    Hdr::Unicode(hi::NAME, s.to_string())
}

/// Type: ASCII with a NUL.
pub fn typ(s: &str) -> Hdr {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    Hdr::Bytes(hi::TYPE, b)
}

pub fn app(params: &[(u8, Vec<u8>)]) -> Hdr {
    Hdr::Bytes(hi::APP_PARAMS, app_encode(params))
}

pub fn app_encode(params: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut v = Vec::new();
    for (t, val) in params {
        v.push(*t);
        v.push(val.len() as u8);
        v.extend(val);
    }
    v
}

/// TLVs; a truncated tail is dropped.
pub fn app_decode(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= b.len() {
        let l = b[i + 1] as usize;
        if i + 2 + l > b.len() {
            break;
        }
        out.push((b[i], b[i + 2..i + 2 + l].to_vec()));
        i += 2 + l;
    }
    out
}

pub fn packet(opcode: u8, prefix: &[u8], headers: &[Hdr]) -> Vec<u8> {
    let mut body = prefix.to_vec();
    for h in headers {
        h.encode(&mut body);
    }
    let mut v = vec![opcode];
    v.extend(((body.len() + 3) as u16).to_be_bytes());
    v.extend(body);
    v
}

/// CONNECT: version 1.0, flags 0, our max packet length.
pub fn connect_packet(max: u16, headers: &[Hdr]) -> Vec<u8> {
    let m = max.to_be_bytes();
    packet(CONNECT, &[0x10, 0x00, m[0], m[1]], headers)
}

pub fn parse_headers(b: &[u8]) -> Result<Vec<Hdr>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let id = b[i];
        match id >> 6 {
            0 | 1 => {
                let l = be16(b, i + 1).ok_or("truncated header length")? as usize;
                if l < 3 || i + l > b.len() {
                    return Err(format!("header 0x{id:02X} length {l} runs past the packet"));
                }
                let v = &b[i + 3..i + l];
                if id >> 6 == 0 {
                    let units: Vec<u16> = v.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    out.push(Hdr::Unicode(id, String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()));
                } else {
                    out.push(Hdr::Bytes(id, v.to_vec()));
                }
                i += l;
            }
            2 => {
                out.push(Hdr::Byte(id, *b.get(i + 1).ok_or("truncated 1-byte header")?));
                i += 2;
            }
            _ => {
                out.push(Hdr::Int(id, be32(b, i + 1).ok_or("truncated 4-byte header")?));
                i += 5;
            }
        }
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resp {
    pub code: u8,
    /// CONNECT response: (version, flags, max packet).
    pub connect: Option<(u8, u8, u16)>,
    pub headers: Vec<Hdr>,
}

impl Resp {
    pub fn conn_id(&self) -> Option<u32> {
        self.headers.iter().find_map(|h| match h {
            Hdr::Int(hi::CONNECTION_ID, v) => Some(*v),
            _ => None,
        })
    }

    fn bytes_of(&self, ids: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        for h in &self.headers {
            if let Hdr::Bytes(i, b) = h {
                if ids.contains(i) {
                    v.extend(b);
                }
            }
        }
        v
    }

    pub fn body(&self) -> Vec<u8> {
        self.bytes_of(&[hi::BODY, hi::END_OF_BODY])
    }

    pub fn app_params(&self) -> Vec<u8> {
        self.bytes_of(&[hi::APP_PARAMS])
    }
}

pub fn parse_packet(b: &[u8], with_connect_fields: bool) -> Result<Resp, String> {
    if b.len() < 3 {
        return Err("packet shorter than 3 bytes".into());
    }
    let len = be16(b, 1).unwrap_or(0) as usize;
    if len != b.len() {
        return Err(format!("length field {len} does not match {} bytes", b.len()));
    }
    let (connect, start) = if with_connect_fields && b.len() >= 7 {
        (Some((b[3], b[4], be16(b, 5).unwrap_or(255))), 7)
    } else {
        (None, 3)
    };
    Ok(Resp { code: b[0], connect, headers: parse_headers(&b[start..])? })
}

/// A byte stream an OBEX session runs over.
pub trait Link: Send {
    fn send(&mut self, b: &[u8]) -> Result<(), String>;
    fn recv_exact(&mut self, n: usize, deadline: Instant) -> Result<Vec<u8>, String>;
}

pub fn read_packet(link: &mut dyn Link, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut pkt = link.recv_exact(3, deadline)?;
    let len = be16(&pkt, 1).unwrap_or(3) as usize;
    if len < 3 {
        return Err(format!("OBEX packet length field {len}"));
    }
    if len > 3 {
        pkt.extend(link.recv_exact(len - 3, deadline)?);
    }
    Ok(pkt)
}

#[derive(Clone, Debug, Default)]
pub struct GetResult {
    pub code: u8,
    pub body: Vec<u8>,
    pub app_params: Vec<u8>,
}

pub struct Client {
    link: Box<dyn Link>,
    pub conn_id: Option<u32>,
    pub peer_max: u16,
    our_max: u16,
}

impl Client {
    pub fn new(link: Box<dyn Link>, our_max: u16) -> Client {
        Client { link, conn_id: None, peer_max: 255, our_max }
    }

    fn max(&self) -> usize {
        self.peer_max.min(self.our_max).max(255) as usize
    }

    fn exchange(&mut self, pkt: &[u8], timeout: Duration, is_connect: bool) -> Result<Resp, String> {
        self.link.send(pkt)?;
        let raw = read_packet(self.link.as_mut(), Instant::now() + timeout)?;
        parse_packet(&raw, is_connect)
    }

    fn with_conn(&self, mut hs: Vec<Hdr>) -> Vec<Hdr> {
        if let Some(c) = self.conn_id {
            hs.insert(0, Hdr::Int(hi::CONNECTION_ID, c));
        }
        hs
    }

    pub fn connect(&mut self, headers: Vec<Hdr>, timeout: Duration) -> Result<Resp, String> {
        let r = self.exchange(&connect_packet(self.our_max, &headers), timeout, true)?;
        if let Some((_, _, m)) = r.connect {
            self.peer_max = m;
        }
        if r.code == OK {
            self.conn_id = r.conn_id();
        }
        Ok(r)
    }

    /// GET with Final set, then a bare GET per Continue. ABORTs past `total`.
    pub fn get(&mut self, headers: Vec<Hdr>, per_packet: Duration, total: Duration) -> Result<GetResult, String> {
        let t0 = Instant::now();
        let mut out = GetResult::default();
        let mut pkt = packet(GET_FINAL, &[], &self.with_conn(headers));
        loop {
            if pkt.len() > self.max() {
                return Err(format!("request of {} B exceeds the max packet {}", pkt.len(), self.max()));
            }
            let r = self.exchange(&pkt, per_packet, false)?;
            out.body.extend(r.body());
            out.app_params.extend(r.app_params());
            out.code = r.code;
            if r.code != CONTINUE {
                return Ok(out);
            }
            if t0.elapsed() > total {
                let _ = self.exchange(&packet(ABORT, &[], &self.with_conn(vec![])), Duration::from_secs(5), false);
                return Err(format!("transfer passed {} s", total.as_secs()));
            }
            pkt = packet(GET_FINAL, &[], &self.with_conn(vec![]));
        }
    }

    pub fn disconnect(&mut self) {
        let pkt = packet(DISCONNECT, &[], &self.with_conn(vec![]));
        let _ = self.exchange(&pkt, Duration::from_secs(5), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn pbap_connect_bytes() {
        let p = connect_packet(0xFFFF, &[Hdr::Bytes(hi::TARGET, PBAP_TARGET.to_vec()), app(&[(0x10, vec![0, 0, 3, 0xFF])])]);
        assert_eq!(&p[..7], &[0x80, 0x00, 0x23, 0x10, 0x00, 0xFF, 0xFF]);
        assert_eq!(p.len(), 0x23);
    }

    #[test]
    fn get_size_packet_length() {
        let p = packet(
            GET_FINAL,
            &[],
            &[Hdr::Int(hi::CONNECTION_ID, 1), name("telecom/pb.vcf"), typ("x-bt/phonebook"), app(&[(0x04, vec![0, 0]), (0x05, vec![0, 0])])],
        );
        assert_eq!(&p[..3], &[0x83, 0x00, 0x46]);
    }

    #[test]
    fn body_and_params_parse() {
        let b = packet(0x90, &[], &[app(&[(0x08, vec![0x05, 0xA1])]), Hdr::Bytes(hi::BODY, b"BEGIN:VCARD".to_vec())]);
        let r = parse_packet(&b, false).unwrap();
        assert_eq!(r.code, 0x90);
        assert_eq!(r.body(), b"BEGIN:VCARD");
        assert_eq!(app_decode(&r.app_params()), vec![(0x08, vec![0x05, 0xA1])]);
        let mut v = Vec::new();
        name("pb").encode(&mut v);
        assert_eq!(parse_headers(&v).unwrap(), vec![Hdr::Unicode(0x01, "pb".into())]);
    }

    /// Replays canned responses; records what was sent.
    struct Fake {
        rx: VecDeque<u8>,
        sent: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl Link for Fake {
        fn send(&mut self, b: &[u8]) -> Result<(), String> {
            self.sent.lock().unwrap().push(b.to_vec());
            Ok(())
        }
        fn recv_exact(&mut self, n: usize, _: Instant) -> Result<Vec<u8>, String> {
            if self.rx.len() < n {
                return Err("closed".into());
            }
            Ok(self.rx.drain(..n).collect())
        }
    }

    #[test]
    fn get_follows_continue() {
        let mut rx = Vec::new();
        rx.extend(packet(0xA0, &[0x10, 0x00, 0x04, 0x00], &[Hdr::Int(hi::CONNECTION_ID, 7)]));
        rx.extend(packet(0x90, &[], &[Hdr::Bytes(hi::BODY, b"AB".to_vec())]));
        rx.extend(packet(0xA0, &[], &[Hdr::Bytes(hi::END_OF_BODY, b"CD".to_vec())]));
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = Client::new(Box::new(Fake { rx: rx.into(), sent: sent.clone() }), 0xFFFF);
        let r = c.connect(vec![Hdr::Bytes(hi::TARGET, PBAP_TARGET.to_vec())], Duration::from_secs(1)).unwrap();
        assert_eq!(r.code, OK);
        assert_eq!(c.conn_id, Some(7));
        assert_eq!(c.peer_max, 0x400);
        let g = c.get(vec![name("telecom/fav.vcf")], Duration::from_secs(1), Duration::from_secs(5)).unwrap();
        assert_eq!(g.code, OK);
        assert_eq!(g.body, b"ABCD");
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        // every request after CONNECT carries the connection id first
        assert_eq!(&sent[1][3..8], &[0xCB, 0, 0, 0, 7]);
    }
}
