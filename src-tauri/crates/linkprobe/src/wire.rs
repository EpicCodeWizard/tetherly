//! Formats shared with the phone app (p2pcommtest scripts and the Swift app): the signed
//! `P2P1|method|from|PING or PONG|nonce|mac` messages, the measurement units and the blob
//! text framing the scripts used for copy and paste.

use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

/// `from` field of the PC and of the phone, as in the scripts.
pub const PC: &str = "win";
pub const PHONE: &str = "ios";

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn rand_hex(bytes: usize) -> String {
    let v: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    hex(&v)
}

/// HMAC key of a side: SHA-256("p2pkey:" + token).
pub fn key_for(token: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"p2pkey:");
    h.update(token.as_bytes());
    h.finalize().into()
}

/// First 32 hex digits of HMAC-SHA256.
pub fn mac(key: &[u8; 32], s: &str) -> String {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    m.update(s.as_bytes());
    let mut h = hex(&m.finalize().into_bytes());
    h.truncate(32);
    h
}

pub fn make_msg(method: &str, from: &str, kind: &str, nonce: &str, key: &[u8; 32]) -> String {
    let base = format!("P2P1|{method}|{from}|{kind}|{nonce}");
    let m = mac(key, &base);
    format!("{base}|{m}")
}

/// One parsed P2P1 line, MAC not yet checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2p1<'a> {
    pub method: &'a str,
    pub from: &'a str,
    pub kind: &'a str,
    pub nonce: &'a str,
    pub mac: &'a str,
    pub base: &'a str,
}

pub fn parse_p2p1(line: &str) -> Option<P2p1<'_>> {
    let line = line.trim();
    if !line.starts_with("P2P1|") {
        return None;
    }
    let p: Vec<&str> = line.split('|').collect();
    if p.len() != 6 {
        return None;
    }
    let base_len = line.len() - p[5].len() - 1;
    Some(P2p1 { method: p[1], from: p[2], kind: p[3], nonce: p[4], mac: p[5], base: &line[..base_len] })
}

/// Constant-time compare of two MAC strings.
pub fn mac_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Size of one load frame, padding included (newline excluded).
pub const LOAD_FRAME: usize = 1200;

/// Measurement frames, shared with the phone app:
/// `P2PE|m|seq|ms` echo, answered at once with `P2PF|m|seq|ms` (same `ms` text);
/// `P2PM|m|seq|ms|pad` load; `P2PS|m|sent|bytes` summary, answered with
/// `P2PR|m|received|reordered|duplicated|bytes|stallMaxMs`.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame<'a> {
    Echo { method: &'a str, seq: u64, ms: &'a str },
    EchoReply { method: &'a str, seq: u64 },
    Load { method: &'a str, seq: u64, len: usize, ms: f64 },
    /// `P2PW|m|step|kbps|seq0|count`: the sender's next load frames, from `seq0`, belong to `step`
    /// (`count` frames, or an open-ended step when `count` is huge). Sent three times on datagram paths.
    SweepStart { method: &'a str, step: u64, kbps: u64, seq0: u64, count: u64 },
    /// `P2PQ|m|step`: report that step.
    SweepQuery { method: &'a str, step: u64 },
    /// `P2PG|m|step|expected|received|owd_p50|owd_p90|gap_ms|reorder|runs|span_ms|bytes`.
    SweepReport { method: &'a str, step: u64, g: SweepStats },
    Summary { method: &'a str, sent: u64, bytes: u64 },
    Report { method: &'a str, received: u64, reordered: u64, duplicated: u64, bytes: u64, stall_ms: f64 },
}

/// What a receiver measured for one sweep step. One-way delays are receive time minus the sender's
/// stamp, so they carry the clock offset; only differences between steps mean anything.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SweepStats {
    pub expected: u64,
    pub received: u64,
    pub owd_p50: f64,
    pub owd_p90: f64,
    pub gap_ms: f64,
    pub reorder: u64,
    pub runs: u64,
    pub span_ms: f64,
    pub bytes: u64,
}

impl Frame<'_> {
    pub fn method(&self) -> &str {
        match self {
            Frame::Echo { method, .. }
            | Frame::EchoReply { method, .. }
            | Frame::Load { method, .. }
            | Frame::SweepStart { method, .. }
            | Frame::SweepQuery { method, .. }
            | Frame::SweepReport { method, .. }
            | Frame::Summary { method, .. }
            | Frame::Report { method, .. } => method,
        }
    }
}

pub fn parse_frame(line: &str) -> Option<Frame<'_>> {
    let line = line.trim_end_matches(['\r', '\n']);
    let tag = line.get(..5)?;
    if !matches!(tag, "P2PE|" | "P2PF|" | "P2PM|" | "P2PS|" | "P2PR|" | "P2PW|" | "P2PQ|" | "P2PG|") {
        return None;
    }
    let p: Vec<&str> = line[5..].splitn(12, '|').collect();
    let fl = |i: usize| -> f64 { p.get(i).and_then(|x| x.trim().parse::<f64>().ok()).unwrap_or(0.0) };
    let n = |i: usize| -> Option<u64> { p.get(i)?.trim().parse::<f64>().ok().map(|x| x as u64) };
    let method = *p.first()?;
    Some(match tag {
        "P2PE|" => Frame::Echo { method, seq: n(1)?, ms: p.get(2).copied().unwrap_or("0") },
        "P2PF|" => Frame::EchoReply { method, seq: n(1)? },
        "P2PM|" => Frame::Load { method, seq: n(1)?, len: line.len(), ms: fl(2) },
        "P2PW|" => Frame::SweepStart { method, step: n(1)?, kbps: n(2)?, seq0: n(3)?, count: n(4)? },
        "P2PQ|" => Frame::SweepQuery { method, step: n(1)? },
        "P2PG|" => Frame::SweepReport {
            method,
            step: n(1)?,
            g: SweepStats { expected: n(2)?, received: n(3)?, owd_p50: fl(4), owd_p90: fl(5), gap_ms: fl(6), reorder: n(7).unwrap_or(0), runs: n(8).unwrap_or(0), span_ms: fl(9), bytes: n(10).unwrap_or(0) },
        },
        "P2PS|" => Frame::Summary { method, sent: n(1)?, bytes: n(2).unwrap_or(0) },
        _ => Frame::Report {
            method,
            received: n(1)?,
            reordered: n(2).unwrap_or(0),
            duplicated: n(3).unwrap_or(0),
            bytes: n(4).unwrap_or(0),
            stall_ms: p.get(5).and_then(|x| x.trim().parse().ok()).unwrap_or(0.0),
        },
    })
}

pub fn echo(method: &str, seq: u64, ms: u64) -> String {
    format!("P2PE|{method}|{seq}|{ms}")
}

pub fn echo_reply(method: &str, seq: u64, ms: &str) -> String {
    format!("P2PF|{method}|{seq}|{ms}")
}

/// A load frame padded to [`LOAD_FRAME`] bytes.
pub fn load(method: &str, seq: u64, ms: u64) -> String {
    let mut s = format!("P2PM|{method}|{seq}|{ms}|");
    if s.len() < LOAD_FRAME {
        s.extend(std::iter::repeat_n('x', LOAD_FRAME - s.len()));
    }
    s
}

/// A load frame of `size` bytes with the send time in ms (three decimals).
pub fn load_at(method: &str, seq: u64, ms: f64, size: usize) -> String {
    let mut s = format!("P2PM|{method}|{seq}|{ms:.3}|");
    if s.len() < size {
        s.extend(std::iter::repeat_n('x', size - s.len()));
    }
    s
}

pub fn sweep_start(method: &str, step: u64, kbps: u64, seq0: u64, count: u64) -> String {
    format!("P2PW|{method}|{step}|{kbps}|{seq0}|{count}")
}

pub fn sweep_query(method: &str, step: u64) -> String {
    format!("P2PQ|{method}|{step}")
}

pub fn sweep_report(method: &str, step: u64, g: &SweepStats) -> String {
    format!(
        "P2PG|{method}|{step}|{}|{}|{:.3}|{:.3}|{:.3}|{}|{}|{:.3}|{}",
        g.expected, g.received, g.owd_p50, g.owd_p90, g.gap_ms, g.reorder, g.runs, g.span_ms, g.bytes
    )
}

pub fn summary(method: &str, sent: u64, bytes: u64) -> String {
    format!("P2PS|{method}|{sent}|{bytes}")
}

pub fn report(method: &str, received: u64, reordered: u64, duplicated: u64, bytes: u64, stall_ms: f64) -> String {
    format!("P2PR|{method}|{received}|{reordered}|{duplicated}|{bytes}|{stall_ms:.1}")
}

/// The scripts' copy/paste text: raw DEFLATE, base64, 76 columns, BEGIN/END lines.
pub fn encode_blob(obj: &serde_json::Value) -> String {
    let raw = serde_json::to_vec(obj).unwrap_or_default();
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = e.write_all(&raw);
    let z = e.finish().unwrap_or_default();
    let b = base64::engine::general_purpose::STANDARD.encode(z);
    let lines: Vec<&str> = b.as_bytes().chunks(76).map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
    format!("-----BEGIN P2P-----\n{}\n-----END P2P-----", lines.join("\n"))
}

/// Accepts raw DEFLATE, zlib or plain JSON inside the base64.
pub fn decode_blob(text: &str) -> Option<serde_json::Value> {
    let t = text.replace("-----BEGIN P2P-----", "").replace("-----END P2P-----", "").replace("P2P:", "");
    let t: String = t.split_whitespace().collect();
    let t = t.trim_end_matches('=');
    let z = base64::engine::general_purpose::STANDARD_NO_PAD.decode(t).ok()?;
    let mut out = Vec::new();
    if flate2::read::DeflateDecoder::new(&z[..]).read_to_end(&mut out).is_ok() {
        if let Ok(v) = serde_json::from_slice(&out) {
            return Some(v);
        }
    }
    out.clear();
    if flate2::read::ZlibDecoder::new(&z[..]).read_to_end(&mut out).is_ok() {
        if let Ok(v) = serde_json::from_slice(&out) {
            return Some(v);
        }
    }
    serde_json::from_slice(&z).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_round_trip_and_mac() {
        let k = key_for("abc");
        let m = make_msg("tcp", PHONE, "PING", "0011", &k);
        let p = parse_p2p1(&m).unwrap();
        assert_eq!((p.method, p.from, p.kind, p.nonce), ("tcp", PHONE, "PING", "0011"));
        assert!(mac_eq(p.mac, &mac(&k, p.base)));
        assert_eq!(p.mac.len(), 32);
        assert!(parse_p2p1("P2P1|a|b|c").is_none());
    }

    #[test]
    fn mac_matches_python() {
        // values from the script's key_for and mac in Python
        let k = key_for("t");
        assert_eq!(hex(&k), "696d6612645e8e0ec69627c4eaee28c4af9ab02beb1eb2c34a3c255b365e6e19");
        assert_eq!(mac(&k, "P2P1|tcp|ios|PING|00"), "d00a4fb4e24d21d454311611a6896ce0");
    }

    #[test]
    fn frames_round_trip() {
        let d = load("udp", 7, 99);
        assert_eq!(d.len(), LOAD_FRAME);
        assert_eq!(parse_frame(&d), Some(Frame::Load { method: "udp", seq: 7, len: LOAD_FRAME, ms: 99.0 }));
        assert_eq!(parse_frame(&sweep_start("udp", 2, 5000, 100, 400)), Some(Frame::SweepStart { method: "udp", step: 2, kbps: 5000, seq0: 100, count: 400 }));
        assert_eq!(parse_frame(&sweep_query("udp", 2)), Some(Frame::SweepQuery { method: "udp", step: 2 }));
        let g = SweepStats { expected: 400, received: 380, owd_p50: 12.5, owd_p90: 14.25, gap_ms: 8.0, reorder: 3, runs: 7, span_ms: 301.5, bytes: 456000 };
        assert_eq!(parse_frame(&sweep_report("udp", 2, &g)), Some(Frame::SweepReport { method: "udp", step: 2, g }));
        assert_eq!(load_at("udp", 1, 5.5, 64).len(), 64);
        assert_eq!(parse_frame(&echo("webrtc", 1, 2)), Some(Frame::Echo { method: "webrtc", seq: 1, ms: "2" }));
        assert_eq!(parse_frame("P2PF|tcp|3|1700000000000.5"), Some(Frame::EchoReply { method: "tcp", seq: 3 }));
        assert_eq!(parse_frame(&summary("tcp", 10, 12000)), Some(Frame::Summary { method: "tcp", sent: 10, bytes: 12000 }));
        assert_eq!(
            parse_frame(&report("tcp", 9, 1, 0, 10800, 12.0)),
            Some(Frame::Report { method: "tcp", received: 9, reordered: 1, duplicated: 0, bytes: 10800, stall_ms: 12.0 })
        );
        assert!(parse_frame("P2P1|tcp|ios|PING|00|x").is_none());
    }

    #[test]
    fn blob_round_trip() {
        let v = serde_json::json!({"t":"info","from":"ios","token":"ab","ips4":[{"a":"192.168.1.5","mask":"255.255.255.0"}]});
        let b = encode_blob(&v);
        let lines: Vec<&str> = b.lines().collect();
        assert_eq!(lines[0], "-----BEGIN P2P-----");
        assert!(lines[1..lines.len() - 1].iter().all(|l| l.len() <= 76));
        assert_eq!(decode_blob(&b).unwrap(), v);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(v.to_string().as_bytes()).unwrap();
        let s = base64::engine::general_purpose::STANDARD.encode(z.finish().unwrap());
        assert_eq!(decode_blob(&s).unwrap(), v);
    }
}
