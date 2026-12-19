//! OBEX (IrOBEX 1.5 / GOEP over RFCOMM): packet and header encoding and parsing (pure, tested),
//! Application Parameter TLVs, and a stop-and-wait client over any byte link that logs every
//! packet sent and received as hex.

use crate::log::Ctx;
use crate::util::{be16, be32, hex, Fail, R};
use std::time::{Duration, Instant};

pub mod op {
    pub const CONNECT: u8 = 0x80;
    pub const DISCONNECT: u8 = 0x81;
    pub const PUT: u8 = 0x02;
    pub const PUT_FINAL: u8 = 0x82;
    pub const GET_FINAL: u8 = 0x83;
    pub const SETPATH: u8 = 0x85;
    pub const ABORT: u8 = 0xFF;
}

pub mod hi {
    pub const NAME: u8 = 0x01;
    pub const IMG_HANDLE: u8 = 0x30;
    pub const TYPE: u8 = 0x42;
    pub const TARGET: u8 = 0x46;
    pub const BODY: u8 = 0x48;
    pub const END_OF_BODY: u8 = 0x49;
    pub const WHO: u8 = 0x4A;
    pub const APP_PARAMS: u8 = 0x4C;
    pub const AUTH_CHALLENGE: u8 = 0x4D;
    pub const AUTH_RESPONSE: u8 = 0x4E;
    pub const IMG_DESCRIPTOR: u8 = 0x71;
    pub const SRM: u8 = 0x97;
    pub const SRMP: u8 = 0x98;
    pub const LENGTH: u8 = 0xC3;
    pub const CONNECTION_ID: u8 = 0xCB;
}

pub const PBAP_TARGET: [u8; 16] = [0x79, 0x61, 0x35, 0xF0, 0xF0, 0xC5, 0x11, 0xD8, 0x09, 0x66, 0x08, 0x00, 0x20, 0x0C, 0x9A, 0x66];
pub const MAS_TARGET: [u8; 16] = [0xBB, 0x58, 0x2B, 0x40, 0x42, 0x0C, 0x11, 0xDB, 0xB0, 0xDE, 0x08, 0x00, 0x20, 0x0C, 0x9A, 0x66];
pub const MNS_TARGET: [u8; 16] = [0xBB, 0x58, 0x2B, 0x41, 0x42, 0x0C, 0x11, 0xDB, 0xB0, 0xDE, 0x08, 0x00, 0x20, 0x0C, 0x9A, 0x66];
pub const BIP_COVER_ART_TARGET: [u8; 16] = [0x71, 0x63, 0xDD, 0x54, 0x4A, 0x7E, 0x11, 0xE2, 0xB4, 0x7C, 0x00, 0x50, 0xC2, 0x49, 0x00, 0x48];

pub fn code_name(c: u8) -> &'static str {
    match c & 0x7F {
        0x10 => "Continue",
        0x20 => "OK",
        0x21 => "Created",
        0x22 => "Accepted",
        0x40 => "Bad Request",
        0x41 => "Unauthorized",
        0x43 => "Forbidden",
        0x44 => "Not Found",
        0x45 => "Method Not Allowed",
        0x46 => "Not Acceptable",
        0x48 => "Request Timeout",
        0x49 => "Conflict",
        0x4C => "Precondition Failed",
        0x4D => "Request Entity Too Large",
        0x4F => "Unsupported Media Type",
        0x50 => "Internal Server Error",
        0x51 => "Not Implemented",
        0x53 => "Service Unavailable",
        0x60 => "Database Full",
        0x61 => "Database Locked",
        _ => "unknown",
    }
}

/// `OBEX 0xC3 Forbidden` style code text.
pub fn code_text(c: u8) -> String {
    format!("OBEX 0x{c:02X} {}", code_name(c))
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
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Hdr::Bytes(_, b) => Some(b),
            _ => None,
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
pub fn conn_id(id: u32) -> Hdr {
    Hdr::Int(hi::CONNECTION_ID, id)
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

/// TLVs; a truncated tail is returned as tag 0xFF with the leftover bytes.
pub fn app_decode(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= b.len() {
        let t = b[i];
        let l = b[i + 1] as usize;
        if i + 2 + l > b.len() {
            out.push((0xFF, b[i..].to_vec()));
            return out;
        }
        out.push((t, b[i + 2..i + 2 + l].to_vec()));
        i += 2 + l;
    }
    if i < b.len() {
        out.push((0xFF, b[i..].to_vec()));
    }
    out
}

/// Readable app params: `Name(0x08)=0x05A1` (numbers up to 8 bytes shown big-endian).
pub fn app_text(b: &[u8], namer: fn(u8) -> &'static str) -> String {
    app_decode(b)
        .iter()
        .map(|(t, v)| {
            let val = if v.len() <= 8 && !v.is_empty() && !v.iter().all(|c| c.is_ascii_graphic()) {
                format!("0x{}", v.iter().map(|x| format!("{x:02X}")).collect::<String>())
            } else if v.iter().all(|c| c.is_ascii_graphic() || *c == b' ') && !v.is_empty() {
                format!("{:?}", String::from_utf8_lossy(v))
            } else {
                hex(v)
            };
            format!("{}(0x{t:02X})={val}", namer(*t))
        })
        .collect::<Vec<_>>()
        .join(" ")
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
    packet(op::CONNECT, &[0x10, 0x00, m[0], m[1]], headers)
}

/// SETPATH: flags (bit0 up, bit1 no-create), constants 0.
pub fn setpath_packet(flags: u8, headers: &[Hdr]) -> Vec<u8> {
    packet(op::SETPATH, &[flags, 0x00], headers)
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
                    let units: Vec<u16> = v.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    let s = String::from_utf16_lossy(&units).trim_end_matches('\0').to_string();
                    out.push(Hdr::Unicode(id, s));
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
    pub raw: Vec<u8>,
}

impl Resp {
    pub fn ok(&self) -> bool {
        self.code == 0xA0
    }
    pub fn hdr(&self, id: u8) -> Option<&Hdr> {
        self.headers.iter().find(|h| h.id() == id)
    }
    pub fn conn_id(&self) -> Option<u32> {
        match self.hdr(hi::CONNECTION_ID) {
            Some(Hdr::Int(_, v)) => Some(*v),
            _ => None,
        }
    }
    pub fn app_params(&self) -> Vec<u8> {
        self.headers.iter().filter(|h| h.id() == hi::APP_PARAMS).filter_map(|h| h.bytes()).flatten().copied().collect()
    }
    pub fn body(&self) -> Vec<u8> {
        self.headers
            .iter()
            .filter(|h| h.id() == hi::BODY || h.id() == hi::END_OF_BODY)
            .filter_map(|h| h.bytes())
            .flatten()
            .copied()
            .collect()
    }
    pub fn name(&self) -> Option<String> {
        match self.hdr(hi::NAME) {
            Some(Hdr::Unicode(_, s)) => Some(s.clone()),
            _ => None,
        }
    }
}

/// A full packet (response, or a request when acting as a server).
pub fn parse_packet(b: &[u8], with_connect_fields: bool) -> Result<Resp, String> {
    if b.len() < 3 {
        return Err("packet shorter than 3 bytes".into());
    }
    let len = be16(b, 1).unwrap() as usize;
    if len != b.len() {
        return Err(format!("length field {len} does not match {} bytes", b.len()));
    }
    let (connect, hstart) = if with_connect_fields && b.len() >= 7 {
        (Some((b[3], b[4], be16(b, 5).unwrap())), 7)
    } else {
        (None, 3)
    };
    let headers = parse_headers(&b[hstart..])?;
    Ok(Resp { code: b[0], connect, headers, raw: b.to_vec() })
}

pub fn hdr_name(id: u8) -> &'static str {
    match id {
        hi::NAME => "Name",
        hi::IMG_HANDLE => "Img-Handle",
        hi::TYPE => "Type",
        hi::TARGET => "Target",
        hi::BODY => "Body",
        hi::END_OF_BODY => "End-of-Body",
        hi::WHO => "Who",
        hi::APP_PARAMS => "AppParams",
        hi::AUTH_CHALLENGE => "AuthChallenge",
        hi::AUTH_RESPONSE => "AuthResponse",
        hi::IMG_DESCRIPTOR => "Img-Description",
        hi::SRM => "SRM",
        hi::SRMP => "SRMP",
        hi::LENGTH => "Length",
        hi::CONNECTION_ID => "ConnectionID",
        _ => "header",
    }
}

/// Compact header list for the log (bodies as sizes).
pub fn headers_text(hs: &[Hdr], namer: fn(u8) -> &'static str) -> String {
    hs.iter()
        .map(|h| match h {
            Hdr::Unicode(i, s) => format!("{}={s:?}", hdr_name(*i)),
            Hdr::Bytes(i, b) if *i == hi::BODY || *i == hi::END_OF_BODY => format!("{}[{} B]", hdr_name(*i), b.len()),
            Hdr::Bytes(i, b) if *i == hi::APP_PARAMS => format!("AppParams{{{}}}", app_text(b, namer)),
            Hdr::Bytes(i, b) if *i == hi::TYPE => format!("Type={:?}", String::from_utf8_lossy(b).trim_end_matches('\0')),
            Hdr::Bytes(i, b) if *i == hi::AUTH_CHALLENGE => {
                let tl = app_decode(b);
                let parts: Vec<String> = tl
                    .iter()
                    .map(|(t, v)| match t {
                        0 => format!("nonce={}", hex(v)),
                        1 => format!("options={}", hex(v)),
                        2 => format!("realm={:?}", String::from_utf8_lossy(v.get(1..).unwrap_or(&[]))),
                        _ => format!("tag{t}={}", hex(v)),
                    })
                    .collect();
                format!("AuthChallenge{{{}}}", parts.join(" "))
            }
            Hdr::Bytes(i, b) => format!("{}={}", hdr_name(*i), hex(b)),
            Hdr::Byte(i, v) => format!("{}=0x{v:02X}", hdr_name(*i)),
            Hdr::Int(i, v) => format!("{}=0x{v:08X}", hdr_name(*i)),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn resp_text(r: &Resp, namer: fn(u8) -> &'static str) -> String {
    let mut s = code_text(r.code);
    if let Some((v, f, m)) = r.connect {
        s.push_str(&format!(" version 0x{v:02X} flags 0x{f:02X} max_packet {m}"));
    }
    if !r.headers.is_empty() {
        s.push(' ');
        s.push_str(&headers_text(&r.headers, namer));
    }
    s
}

pub fn no_names(_: u8) -> &'static str {
    "tag"
}

/// A byte stream an OBEX session runs over.
pub trait Link: Send {
    fn send(&mut self, b: &[u8]) -> R<()>;
    fn recv_exact(&mut self, n: usize, deadline: Instant) -> R<Vec<u8>>;
    fn close(&mut self);
}

impl Link for crate::sock::BtSock {
    fn send(&mut self, b: &[u8]) -> R<()> {
        crate::sock::BtSock::send(self, b)
    }
    fn recv_exact(&mut self, n: usize, deadline: Instant) -> R<Vec<u8>> {
        crate::sock::BtSock::recv_exact(self, n, deadline)
    }
    fn close(&mut self) {
        crate::sock::BtSock::close(self)
    }
}

/// Reads one OBEX packet from the link.
pub fn read_packet(link: &mut dyn Link, deadline: Instant) -> R<Vec<u8>> {
    let head = link.recv_exact(3, deadline)?;
    let len = be16(&head, 1).unwrap_or(3) as usize;
    if len < 3 {
        return Err(Fail::new("OBEX_BAD", format!("packet length field {len}")));
    }
    let mut pkt = head;
    if len > 3 {
        pkt.extend(link.recv_exact(len - 3, deadline)?);
    }
    Ok(pkt)
}

/// What a GET collected over all its response packets.
#[derive(Clone, Debug, Default)]
pub struct GetResult {
    pub code: u8,
    pub body: Vec<u8>,
    pub app_params: Vec<u8>,
    pub headers: Vec<Hdr>,
    pub packets: u32,
    pub ms: u128,
    pub aborted: bool,
}

pub struct Client {
    link: Box<dyn Link>,
    pub conn_id: Option<u32>,
    pub peer_max: u16,
    pub our_max: u16,
    pub ctx: Ctx,
    pub namer: fn(u8) -> &'static str,
}

impl Client {
    pub fn new(link: Box<dyn Link>, ctx: Ctx, our_max: u16, namer: fn(u8) -> &'static str) -> Client {
        Client { link, conn_id: None, peer_max: 255, our_max, ctx, namer }
    }

    fn max(&self) -> usize {
        self.peer_max.min(self.our_max).max(255) as usize
    }

    /// Sends one packet and reads one response; logs both.
    pub fn exchange(&mut self, step: &str, what: &str, pkt: &[u8], timeout: Duration, is_connect: bool) -> R<Resp> {
        self.ctx.tx(step, pkt, &format!(">> {what}"));
        self.link.send(pkt)?;
        let raw = read_packet(self.link.as_mut(), Instant::now() + timeout)?;
        let r = parse_packet(&raw, is_connect).map_err(|e| Fail::new("OBEX_PARSE", e))?;
        self.ctx.ev(step, &raw, &format!("<< {}", resp_text(&r, self.namer)));
        Ok(r)
    }

    fn with_conn(&self, mut hs: Vec<Hdr>) -> Vec<Hdr> {
        if let Some(c) = self.conn_id {
            hs.insert(0, conn_id(c));
        }
        hs
    }

    pub fn connect(&mut self, step: &str, headers: Vec<Hdr>, timeout: Duration) -> R<Resp> {
        let pkt = connect_packet(self.our_max, &headers);
        let r = self.exchange(step, &format!("CONNECT {}", headers_text(&headers, self.namer)), &pkt, timeout, true)?;
        if let Some((_, _, m)) = r.connect {
            self.peer_max = m;
        }
        if r.ok() {
            self.conn_id = r.conn_id();
        }
        Ok(r)
    }

    pub fn setpath(&mut self, step: &str, flags: u8, name_hdr: Option<&str>, timeout: Duration) -> R<Resp> {
        let mut hs = Vec::new();
        if let Some(n) = name_hdr {
            hs.push(name(n));
        }
        let hs = self.with_conn(hs);
        let pkt = setpath_packet(flags, &hs);
        self.exchange(step, &format!("SETPATH flags 0x{flags:02X} {}", headers_text(&hs, self.namer)), &pkt, timeout, false)
    }

    /// GET with Final set, then one bare GET per 0x90 Continue until a final code. Stops with an
    /// ABORT after `total` (or `per_packet` of silence).
    pub fn get(&mut self, step: &str, headers: Vec<Hdr>, per_packet: Duration, total: Duration) -> R<GetResult> {
        let t0 = Instant::now();
        let hs = self.with_conn(headers);
        let mut out = GetResult::default();
        let mut pkt = packet(op::GET_FINAL, &[], &hs);
        let mut what = format!("GET {}", headers_text(&hs, self.namer));
        loop {
            if pkt.len() > self.max() {
                return Err(Fail::new("OBEX_TOO_BIG", format!("request of {} B exceeds max packet {}", pkt.len(), self.max())));
            }
            let r = match self.exchange(step, &what, &pkt, per_packet, false) {
                Ok(r) => r,
                Err(e) => {
                    if !out.body.is_empty() {
                        self.ctx.say(&format!("Transfer broke after {} B in {} packets", out.body.len(), out.packets));
                    }
                    return Err(e);
                }
            };
            out.packets += 1;
            out.body.extend(r.body());
            out.app_params.extend(r.app_params());
            out.headers.extend(r.headers.iter().filter(|h| h.id() != hi::BODY && h.id() != hi::END_OF_BODY).cloned());
            out.code = r.code;
            if r.code != 0x90 {
                break;
            }
            if t0.elapsed() > total {
                self.ctx.say(&format!("Transfer passed {} s; sending ABORT", total.as_secs()));
                let _ = self.abort(step);
                out.aborted = true;
                break;
            }
            pkt = packet(op::GET_FINAL, &[], &self.with_conn(vec![]));
            what = "GET (continue)".into();
        }
        out.ms = t0.elapsed().as_millis();
        Ok(out)
    }

    /// PUT, splitting the body to the packet size; the last packet carries End-of-Body.
    pub fn put(&mut self, step: &str, headers: Vec<Hdr>, body: &[u8], timeout: Duration) -> R<Resp> {
        let first = self.with_conn(headers);
        let mut head = Vec::new();
        for h in &first {
            h.encode(&mut head);
        }
        let room_first = self.max().saturating_sub(3 + head.len() + 3).max(1);
        let room = self.max().saturating_sub(3 + 3).max(1);
        let mut chunks: Vec<&[u8]> = Vec::new();
        if body.len() <= room_first {
            chunks.push(body);
        } else {
            chunks.push(&body[..room_first]);
            chunks.extend(body[room_first..].chunks(room));
        }
        let n = chunks.len();
        let mut last = None;
        for (i, c) in chunks.into_iter().enumerate() {
            let fin = i + 1 == n;
            let mut hs = if i == 0 { first.clone() } else { vec![] };
            hs.push(Hdr::Bytes(if fin { hi::END_OF_BODY } else { hi::BODY }, c.to_vec()));
            let pkt = packet(if fin { op::PUT_FINAL } else { op::PUT }, &[], &hs);
            let r = self.exchange(step, &format!("PUT{} {}", if fin { " (final)" } else { "" }, headers_text(&hs, self.namer)), &pkt, timeout, false)?;
            if !fin && r.code != 0x90 {
                return Ok(r);
            }
            last = Some(r);
        }
        last.ok_or_else(|| Fail::new("OBEX_PUT", "nothing sent"))
    }

    pub fn abort(&mut self, step: &str) -> R<Resp> {
        let pkt = packet(op::ABORT, &[], &self.with_conn(vec![]));
        self.exchange(step, "ABORT", &pkt, Duration::from_secs(10), false)
    }

    pub fn disconnect(&mut self, step: &str) -> R<Resp> {
        let pkt = packet(op::DISCONNECT, &[], &self.with_conn(vec![]));
        self.exchange(step, "DISCONNECT", &pkt, Duration::from_secs(10), false)
    }

    pub fn close(&mut self) {
        self.link.close();
    }
}

/// OBEX failure from a response code (for the log's code column).
pub fn fail_code(r: &Resp, ctx: &str) -> Fail {
    Fail::new(code_text(r.code), format!("{ctx}: {}", code_name(r.code)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbap_connect_matches_note() {
        let p = connect_packet(0xFFFF, &[Hdr::Bytes(hi::TARGET, PBAP_TARGET.to_vec()), app(&[(0x10, vec![0, 0, 3, 0xFF])])]);
        let want = crate::util::parse_hex(
            "80 00 23 10 00 FF FF 46 00 13 79 61 35 F0 F0 C5 11 D8 09 66 08 00 20 0C 9A 66 4C 00 09 10 04 00 00 03 FF",
        )
        .unwrap();
        assert_eq!(p, want);
    }

    #[test]
    fn mas_connect_matches_note() {
        let p = connect_packet(0x2000, &[Hdr::Bytes(hi::TARGET, MAS_TARGET.to_vec()), app(&[(0x29, vec![0, 0, 0, 0x4F])])]);
        assert_eq!(p.len(), 0x23);
        assert_eq!(&p[..7], &[0x80, 0x00, 0x23, 0x10, 0x00, 0x20, 0x00]);
    }

    #[test]
    fn get_size_packet_length() {
        // telecom/pb.vcf GetPhonebookSize. The note sums 3+5+33+18+10 = 0x45, but its AppParams
        // header (two 4-byte TLVs) is 3+8 = 11 bytes, so the packet is 0x46.
        let p = packet(
            op::GET_FINAL,
            &[],
            &[conn_id(1), name("telecom/pb.vcf"), typ("x-bt/phonebook"), app(&[(0x04, vec![0, 0]), (0x05, vec![0, 0])])],
        );
        assert_eq!(p.len(), 0x46);
        assert_eq!(&p[..3], &[0x83, 0x00, 0x46]);
        assert_eq!(&p[8..11], &[0x01, 0x00, 0x21]);
    }

    #[test]
    fn setpath_packets_match_note() {
        let root = setpath_packet(0x02, &[conn_id(0x11223344), name("")]);
        assert_eq!(root, crate::util::parse_hex("85 00 0D 02 00 CB 11 22 33 44 01 00 03").unwrap());
        let down = setpath_packet(0x02, &[conn_id(0x11223344), name("telecom")]);
        assert_eq!(down.len(), 0x1D);
        assert_eq!(&down[10..13], &[0x01, 0x00, 0x13]);
        // the note writes `85 00 08 03 00 CB <connid>`, but those are 10 bytes, so the length is 0x0A
        let up = setpath_packet(0x03, &[conn_id(0x11223344)]);
        assert_eq!(up, crate::util::parse_hex("85 00 0A 03 00 CB 11 22 33 44").unwrap());
    }

    #[test]
    fn parses_connect_response() {
        let mut b = vec![0xA0, 0x00, 0x1F, 0x10, 0x00, 0x20, 0x00, 0xCB, 0x00, 0x00, 0x00, 0x01, 0x4A, 0x00, 0x13];
        b.extend(MNS_TARGET);
        let r = parse_packet(&b, true).unwrap();
        assert!(r.ok());
        assert_eq!(r.connect, Some((0x10, 0x00, 0x2000)));
        assert_eq!(r.conn_id(), Some(1));
        assert_eq!(r.hdr(hi::WHO).and_then(|h| h.bytes()), Some(&MNS_TARGET[..]));
        assert!(parse_packet(&b[..10], true).is_err());
    }

    #[test]
    fn parses_body_and_app_params() {
        let b = packet(0x90, &[], &[app(&[(0x08, vec![0x05, 0xA1])]), Hdr::Bytes(hi::BODY, b"BEGIN:VCARD".to_vec())]);
        let r = parse_packet(&b, false).unwrap();
        assert_eq!(r.code, 0x90);
        assert_eq!(r.body(), b"BEGIN:VCARD");
        assert_eq!(app_decode(&r.app_params()), vec![(0x08, vec![0x05, 0xA1])]);
        assert_eq!(code_text(0xC3), "OBEX 0xC3 Forbidden");
        assert_eq!(code_name(0xD1), "Not Implemented");
    }

    #[test]
    fn unicode_name_round_trip() {
        let mut v = Vec::new();
        name("pb").encode(&mut v);
        assert_eq!(v, vec![0x01, 0x00, 0x09, 0x00, 0x70, 0x00, 0x62, 0x00, 0x00]);
        let hs = parse_headers(&v).unwrap();
        assert_eq!(hs, vec![Hdr::Unicode(0x01, "pb".into())]);
        let mut e = Vec::new();
        name("").encode(&mut e);
        assert_eq!(e, vec![0x01, 0x00, 0x03]);
    }

    #[test]
    fn app_tlv_truncated() {
        assert_eq!(app_decode(&[0x01, 0x02, 0x00]), vec![(0xFF, vec![0x01, 0x02, 0x00])]);
        assert_eq!(app_encode(&[(0x07, vec![1])]), vec![0x07, 0x01, 0x01]);
    }

    #[test]
    fn auth_challenge_text() {
        let hs = vec![Hdr::Bytes(hi::AUTH_CHALLENGE, vec![0x00, 0x02, 0xAA, 0xBB, 0x01, 0x01, 0x00])];
        let t = headers_text(&hs, no_names);
        assert!(t.contains("nonce=AA BB") && t.contains("options=00"), "{t}");
    }
}
