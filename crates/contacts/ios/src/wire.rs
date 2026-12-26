//! Frames of the `contacts` service. Both channels (`interactive` for the list, `bulk` for the
//! thumbnails) carry `type u8, flags u8, length u32 BE, payload`. Flag bit 0: the payload is raw
//! deflate (the phone compresses JSON batches; Bluetooth is the slow case this is for).
//!
//! List channel: PC `hello {v, e, g}` (its stored token, `e` null when it has none), phone
//! `begin {e, g, full, n?}`, then `records` (JSON array) and `deleted` (JSON array of ids) frames,
//! then `synced {e, g}`. It stays open and repeats begin..synced for every change on the phone.
//! `full`: everything follows, and what the PC had but does not receive is gone.
//!
//! Thumbnail channel: PC `photos {v, e, g}` with its own photo token, phone `begin`, `photo`
//! frames (`u16 BE id length, id, u64 BE hash, image bytes`; no bytes = the photo was removed),
//! `synced`. Same repeat and `full` rules.
//!
//! `error {code, msg}` from the phone: `denied` (no Contacts permission) or `failed`.

use serde::{Deserialize, Serialize};
use std::io::{self, Read};

/// The service name the phone registers with `DataLink.shared`.
pub const SERVICE: &str = "contacts";
pub const VERSION: u32 = 1;

pub const HEADER_LEN: usize = 6;
/// A JSON batch or one thumbnail; anything larger is a broken stream.
pub const MAX_PAYLOAD: usize = 8 << 20;
pub const FLAG_DEFLATE: u8 = 1;

pub mod ty {
    // PC to phone
    pub const HELLO: u8 = 1;
    pub const PHOTOS: u8 = 2;
    // phone to PC
    pub const BEGIN: u8 = 16;
    pub const RECORDS: u8 = 17;
    pub const DELETED: u8 = 18;
    pub const PHOTO: u8 = 19;
    pub const SYNCED: u8 = 20;
    pub const ERROR: u8 = 21;
}

/// What the PC already has: the phone's journal epoch and generation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    #[serde(default)]
    pub e: Option<String>,
    #[serde(default)]
    pub g: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub v: u32,
    #[serde(flatten)]
    pub token: Token,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Begin {
    pub e: String,
    pub g: u64,
    #[serde(default)]
    pub full: bool,
    /// How many records or photos follow, when the phone knows.
    #[serde(default)]
    pub n: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneError {
    pub code: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub ty: u8,
    pub flags: u8,
    pub len: usize,
}

impl Header {
    pub fn parse(b: &[u8; HEADER_LEN]) -> io::Result<Header> {
        let len = u32::from_be_bytes([b[2], b[3], b[4], b[5]]) as usize;
        if len > MAX_PAYLOAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("contacts frame of {len} bytes")));
        }
        Ok(Header { ty: b[0], flags: b[1], len })
    }
}

/// One frame, deflated when `compress` and that makes it smaller.
pub fn encode(ty: u8, payload: &[u8], compress: bool) -> Vec<u8> {
    let packed = if compress && payload.len() > 256 { deflate(payload).filter(|d| d.len() < payload.len()) } else { None };
    let (flags, body) = match &packed {
        Some(d) => (FLAG_DEFLATE, d.as_slice()),
        None => (0, payload),
    };
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.push(ty);
    out.push(flags);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

pub fn encode_json<T: Serialize>(ty: u8, v: &T) -> Vec<u8> {
    encode(ty, &serde_json::to_vec(v).unwrap_or_default(), false)
}

/// The payload as sent, inflated when flagged.
pub fn unpack(flags: u8, body: Vec<u8>) -> io::Result<Vec<u8>> {
    if flags & FLAG_DEFLATE == 0 {
        return Ok(body);
    }
    let mut out = Vec::with_capacity(body.len() * 4);
    flate2::read::DeflateDecoder::new(body.as_slice()).take(MAX_PAYLOAD as u64 * 4).read_to_end(&mut out)?;
    Ok(out)
}

fn deflate(b: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b).ok()?;
    e.finish().ok()
}

/// A `photo` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Photo {
    pub id: String,
    pub hash: u64,
    /// JPEG or PNG; empty when the contact no longer has one.
    pub bytes: Vec<u8>,
}

impl Photo {
    pub fn parse(p: &[u8]) -> io::Result<Photo> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "short contacts photo frame");
        let n = u16::from_be_bytes([*p.first().ok_or_else(bad)?, *p.get(1).ok_or_else(bad)?]) as usize;
        let id = p.get(2..2 + n).ok_or_else(bad)?;
        let h = p.get(2 + n..10 + n).ok_or_else(bad)?;
        Ok(Photo {
            id: String::from_utf8_lossy(id).into_owned(),
            hash: u64::from_be_bytes(h.try_into().map_err(|_| bad())?),
            bytes: p[10 + n..].to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let id = self.id.as_bytes();
        let mut p = Vec::with_capacity(10 + id.len() + self.bytes.len());
        p.extend_from_slice(&(id.len() as u16).to_be_bytes());
        p.extend_from_slice(id);
        p.extend_from_slice(&self.hash.to_be_bytes());
        p.extend_from_slice(&self.bytes);
        p
    }
}

/// FNV-1a 64, the hash both sides use for photos and cache file names.
pub fn fnv64(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_with_and_without_deflate() {
        let json = serde_json::to_vec(&vec!["Anna Bell"; 200]).unwrap();
        for compress in [false, true] {
            let f = encode(ty::RECORDS, &json, compress);
            let h = Header::parse(f[..HEADER_LEN].try_into().unwrap()).unwrap();
            assert_eq!(h.ty, ty::RECORDS);
            assert_eq!(h.flags & FLAG_DEFLATE != 0, compress);
            assert_eq!(h.len, f.len() - HEADER_LEN);
            assert_eq!(unpack(h.flags, f[HEADER_LEN..].to_vec()).unwrap(), json);
        }
        // tiny payloads stay plain
        assert_eq!(encode(ty::SYNCED, b"{}", true)[1], 0);
    }

    #[test]
    fn photo_payload_round_trip() {
        let p = Photo { id: "410FE041:ABPerson".into(), hash: 0x0102_0304_0506_0708, bytes: vec![0xFF, 0xD8, 1, 2] };
        assert_eq!(Photo::parse(&p.encode()).unwrap(), p);
        assert!(Photo::parse(&[0, 9, 1]).is_err());
    }

    #[test]
    fn hello_is_compact_json() {
        let h = Hello { v: VERSION, token: Token { e: Some("E".into()), g: 7 } };
        assert_eq!(serde_json::to_string(&h).unwrap(), r#"{"v":1,"e":"E","g":7}"#);
        let none: Hello = serde_json::from_str(r#"{"v":1}"#).unwrap();
        assert_eq!(none.token, Token::default());
    }

    #[test]
    fn fnv_matches_reference() {
        assert_eq!(fnv64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
