//! The mirroring data stream (TCP `dataPort` of stream type 110), without the socket.
//!
//! Each packet is a 128-byte little-endian header plus `payload_size` bytes:
//! * 0..4 payload size; 4 type: 0 video (AES-128-CTR, length-prefixed NALs), 1 codec data
//!   (clear avcC, or an `hvc1` sample entry), 2 heartbeat, 5 streaming report (plist)
//! * 5: `0x10` on an IDR; 6..8 option: `16 01` / `1e 01` H.264 / HEVC codec data, `56 01` /
//!   `5e 01` the same while the phone pauses (sleep)
//! * 8..16 sender NTP timestamp; codec data: f32 source size at 40/44, offsets at 48/52 and
//!   the encoded size at 56/60
//!
//! The CTR keystream runs on across all video payloads of one connection. Video payloads are
//! decrypted and turned into Annex B in place: each 4-byte length becomes `00 00 00 01`.

use aes::cipher::StreamCipher;

use super::keys::{AesCtr, aes_ctr};

pub const HEADER_LEN: usize = 128;
pub const TYPE_VIDEO: u8 = 0;
pub const TYPE_CODEC: u8 = 1;
pub const TYPE_HEARTBEAT: u8 = 2;
pub const TYPE_REPORT: u8 = 5;
/// Guard against a corrupt size field allocating gigabytes.
pub const MAX_PAYLOAD: usize = 32 << 20;
/// Where UxPlay reads the HEVC parameter set records (the hvcC arrays of the sample entry).
pub const HEVC_RECORDS_AT: usize = 0x75;

const START: [u8; 4] = [0, 0, 0, 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub payload_size: u32,
    pub payload_type: u8,
    pub idr_flag: bool,
    pub option: [u8; 2],
    pub ntp_raw: u64,
    raw: [u8; HEADER_LEN],
}

impl Header {
    pub fn parse(b: &[u8; HEADER_LEN]) -> Header {
        Header {
            payload_size: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            payload_type: b[4],
            idr_flag: b[5] & 0x10 != 0,
            option: [b[6], b[7]],
            ntp_raw: u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            raw: *b,
        }
    }

    pub fn encode(payload_size: u32, payload_type: u8, option: [u8; 2], ntp_raw: u64) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&payload_size.to_le_bytes());
        b[4] = payload_type;
        b[6..8].copy_from_slice(&option);
        b[8..16].copy_from_slice(&ntp_raw.to_le_bytes());
        b
    }

    pub fn f32_at(&self, off: usize) -> f32 {
        let v = f32::from_le_bytes([self.raw[off], self.raw[off + 1], self.raw[off + 2], self.raw[off + 3]]);
        if v.is_finite() { v } else { 0.0 }
    }

    /// The phone is about to pause (screen off, sleep).
    pub fn pausing(&self) -> bool {
        self.option[0] & 0x40 != 0
    }

    /// Codec data sizes: (encoded w, h, source w, h, x offset, y offset).
    pub fn format(&self) -> StreamFormat {
        let u = |off| self.f32_at(off).clamp(0.0, 65535.0) as u32;
        StreamFormat { width: u(56), height: u(60), source_width: u(40), source_height: u(44), x_offset: u(48), y_offset: u(52) }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamFormat {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub x_offset: u32,
    pub y_offset: u32,
}

/// Parameter sets from a codec packet, in Annex B form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecConfig {
    pub codec: Codec,
    /// Start code + NAL for each VPS/SPS/PPS, in order.
    pub annexb: Vec<u8>,
    /// Bytes per NAL length prefix in video payloads (4 on every phone seen).
    pub nal_len_size: usize,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]) as usize)
}

/// AVCDecoderConfigurationRecord to Annex B parameter sets.
pub fn parse_avcc(b: &[u8]) -> Result<CodecConfig, String> {
    let short = || "avcC too short".to_string();
    if b.len() < 7 || b[0] != 1 {
        return Err("not an avcC record".into());
    }
    let nal_len_size = (b[4] & 3) as usize + 1;
    let mut out = Vec::new();
    let mut p = 5;
    let mut sps = 0;
    for count_mask in [0x1fu8, 0xff] {
        let n = *b.get(p).ok_or_else(short)? & count_mask;
        p += 1;
        for _ in 0..n {
            let len = be16(b, p).ok_or_else(short)?;
            p += 2;
            let nal = b.get(p..p + len).ok_or_else(short)?;
            if nal.is_empty() || nal[0] & 0x80 != 0 {
                return Err("bad parameter set in avcC".into());
            }
            if count_mask == 0x1f {
                sps += 1;
            }
            out.extend_from_slice(&START);
            out.extend_from_slice(nal);
            p += len;
        }
    }
    if sps == 0 {
        return Err("avcC without an SPS".into());
    }
    Ok(CodecConfig { codec: Codec::H264, annexb: out, nal_len_size })
}

/// The hvcC arrays (from `numOfArrays` on) to Annex B, VPS/SPS/PPS order kept.
fn parse_hvcc_arrays(b: &[u8], mut p: usize, arrays: usize, nal_len_size: usize) -> Result<CodecConfig, String> {
    let short = || "hvcC too short".to_string();
    let mut out = Vec::new();
    let mut seen = [false; 3];
    for _ in 0..arrays {
        let t = *b.get(p).ok_or_else(short)? & 0x3f;
        p += 1;
        let n = be16(b, p).ok_or_else(short)?;
        p += 2;
        for _ in 0..n {
            let len = be16(b, p).ok_or_else(short)?;
            p += 2;
            let nal = b.get(p..p + len).ok_or_else(short)?;
            if nal.len() < 2 || nal[0] & 0x80 != 0 {
                return Err("bad parameter set in hvcC".into());
            }
            if (32..=34).contains(&t) {
                seen[(t - 32) as usize] = true;
            }
            out.extend_from_slice(&START);
            out.extend_from_slice(nal);
            p += len;
        }
    }
    if !(seen[1] && seen[2]) {
        return Err("hvcC without SPS and PPS".into());
    }
    Ok(CodecConfig { codec: Codec::Hevc, annexb: out, nal_len_size })
}

/// HEVCDecoderConfigurationRecord to Annex B parameter sets.
pub fn parse_hvcc(b: &[u8]) -> Result<CodecConfig, String> {
    if b.len() < 23 {
        return Err("hvcC too short".into());
    }
    parse_hvcc_arrays(b, 23, b[22] as usize, (b[21] & 3) as usize + 1)
}

/// UxPlay's reading: three records `a0|a1|a2 00 01 <len BE16> <NAL>` from offset 0x75.
pub fn parse_hevc_records(p: &[u8]) -> Result<CodecConfig, String> {
    if p.get(4..8) != Some(b"hvc1") {
        return Err("no hvc1 sample entry".into());
    }
    let nal_len_size = p.get(HEVC_RECORDS_AT - 2).map_or(4, |b| (b & 3) as usize + 1);
    parse_hvcc_arrays(p, HEVC_RECORDS_AT, 3, nal_len_size)
}

/// A codec packet payload: avcC (H.264), or an `hvc1` sample entry holding `hvcC`.
pub fn parse_codec_payload(p: &[u8]) -> Result<CodecConfig, String> {
    if p.is_empty() {
        return Err("empty codec packet: the phone sends HEVC but feature bit 42 is off".into());
    }
    if p.get(4..8) == Some(b"hvc1") {
        return parse_hevc_records(p).or_else(|first| {
            let at = find(p, b"hvcC").ok_or(first)? + 4;
            parse_hvcc(&p[at..])
        });
    }
    if p[0] == 1 {
        return parse_avcc(p);
    }
    let at = find(p, b"avcC").ok_or("unknown codec data")? + 4;
    parse_avcc(&p[at..])
}

pub fn nal_type(codec: Codec, first_byte: u8) -> u8 {
    match codec {
        Codec::Hevc => (first_byte >> 1) & 0x3f,
        Codec::H264 => first_byte & 0x1f,
    }
}

pub fn is_keyframe_nal(codec: Codec, t: u8) -> bool {
    match codec {
        Codec::Hevc => (16..=21).contains(&t),
        Codec::H264 => t == 5,
    }
}

/// What the rewrite saw in one payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nals {
    pub count: u32,
    pub keyframe: bool,
}

/// 4-byte big-endian lengths to start codes, in place; `starts` gets the offset of each
/// `00 00 01` (what h264-config's parser takes to skip its own scan). Fails, leaving the
/// buffer partly rewritten, when the lengths do not add up exactly or a NAL has the
/// forbidden bit: that is how a wrong key shows.
pub fn annexb_in_place(p: &mut [u8], codec: Codec, starts: &mut Vec<u32>) -> Result<Nals, String> {
    starts.clear();
    let mut nals = Nals::default();
    let mut i = 0;
    while i < p.len() {
        if i + 4 > p.len() {
            return Err("truncated NAL length".into());
        }
        let len = u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]) as usize;
        if len == 0 || len > p.len() - i - 4 {
            return Err(format!("NAL length {len} past the end of the payload"));
        }
        let b0 = p[i + 4];
        if b0 & 0x80 != 0 {
            return Err("forbidden zero bit set".into());
        }
        nals.count += 1;
        nals.keyframe |= is_keyframe_nal(codec, nal_type(codec, b0));
        p[i..i + 4].copy_from_slice(&START);
        starts.push(i as u32 + 1);
        i += 4 + len;
    }
    if nals.count == 0 {
        return Err("empty video payload".into());
    }
    Ok(nals)
}

/// Other length sizes (never seen from a phone): converted into `out`.
pub fn annexb_copy(p: &[u8], nal_len_size: usize, codec: Codec, out: &mut Vec<u8>, starts: &mut Vec<u32>) -> Result<Nals, String> {
    out.clear();
    starts.clear();
    let mut nals = Nals::default();
    let mut i = 0;
    while i < p.len() {
        if !(1..=4).contains(&nal_len_size) || i + nal_len_size > p.len() {
            return Err("truncated NAL length".into());
        }
        let len = p[i..i + nal_len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        i += nal_len_size;
        if len == 0 || len > p.len() - i {
            return Err(format!("NAL length {len} past the end of the payload"));
        }
        if p[i] & 0x80 != 0 {
            return Err("forbidden zero bit set".into());
        }
        nals.count += 1;
        nals.keyframe |= is_keyframe_nal(codec, nal_type(codec, p[i]));
        starts.push(out.len() as u32 + 1);
        out.extend_from_slice(&START);
        out.extend_from_slice(&p[i..i + len]);
        i += len;
    }
    if nals.count == 0 {
        return Err("empty video payload".into());
    }
    Ok(nals)
}

/// The stream's keystream. One per data connection; every type-0 byte goes through it in
/// order, dropped packets included, so it never falls out of step.
pub struct StreamCipherState {
    cipher: AesCtr,
}

impl StreamCipherState {
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> StreamCipherState {
        StreamCipherState { cipher: aes_ctr(key, iv) }
    }

    #[inline]
    pub fn apply(&mut self, payload: &mut [u8]) {
        self.cipher.apply_keystream(payload);
    }
}

/// Sender side building blocks (the fake phone in tests).
pub mod build {
    use super::*;

    pub fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut b = vec![1, sps.get(1).copied().unwrap_or(0x64), sps.get(2).copied().unwrap_or(0), sps.get(3).copied().unwrap_or(0x28), 0xff, 0xe1];
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1);
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
        b
    }

    /// An `hvc1` sample entry as the phone sends it: the hvcC arrays land at 0x75.
    pub fn hvc1_entry(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut hv = vec![1u8; 21];
        hv.push(0xf3); // lengthSizeMinusOne = 3
        hv.push(3);
        for (t, n) in [(0xa0u8, vps), (0xa1, sps), (0xa2, pps)] {
            hv.push(t);
            hv.extend_from_slice(&[0, 1]);
            hv.extend_from_slice(&(n.len() as u16).to_be_bytes());
            hv.extend_from_slice(n);
        }
        let mut e = vec![0, 0, 0, 0];
        e.extend_from_slice(b"hvc1");
        e.extend_from_slice(&[0u8; 78]);
        e.extend_from_slice(&((hv.len() + 8) as u32).to_be_bytes());
        e.extend_from_slice(b"hvcC");
        e.extend_from_slice(&hv);
        e
    }

    pub fn length_prefixed(nals: &[&[u8]]) -> Vec<u8> {
        let mut b = Vec::new();
        for n in nals {
            b.extend_from_slice(&(n.len() as u32).to_be_bytes());
            b.extend_from_slice(n);
        }
        b
    }

    pub fn codec_packet(payload: &[u8], hevc: bool, w: f32, h: f32) -> Vec<u8> {
        let mut hdr = Header::encode(payload.len() as u32, TYPE_CODEC, if hevc { [0x1e, 0x01] } else { [0x16, 0x01] }, 0);
        for (off, v) in [(16, w), (20, h), (40, w), (44, h), (56, w), (60, h)] {
            hdr[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut out = hdr.to_vec();
        out.extend_from_slice(payload);
        out
    }

    /// Encrypts like the phone: one keystream across all video payloads.
    pub struct Sender {
        cipher: StreamCipherState,
    }

    impl Sender {
        pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Sender {
            Sender { cipher: StreamCipherState::new(key, iv) }
        }

        pub fn video_packet(&mut self, length_prefixed: &[u8], ntp_raw: u64, idr: bool) -> Vec<u8> {
            let mut p = length_prefixed.to_vec();
            self.cipher.apply(&mut p);
            let mut h = Header::encode(p.len() as u32, TYPE_VIDEO, [0, 0], ntp_raw);
            if idr {
                h[5] = 0x10;
            }
            let mut out = h.to_vec();
            out.extend_from_slice(&p);
            out
        }

        pub fn heartbeat() -> Vec<u8> {
            Header::encode(0, TYPE_HEARTBEAT, [0x1e, 0x00], 0).to_vec()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x28, 0xac, 0x2b, 0x40];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0xb0];

    #[test]
    fn avcc_and_hevc_records() {
        let c = parse_codec_payload(&avcc(SPS, PPS)).unwrap();
        assert_eq!((c.codec, c.nal_len_size), (Codec::H264, 4));
        assert_eq!(c.annexb, [&START[..], SPS, &START, PPS].concat());
        let (vps, sps, pps) = ([0x40u8, 0x01, 0x0c], [0x42u8, 0x01, 0x01, 0x01], [0x44u8, 0x01, 0xc1]);
        let e = hvc1_entry(&vps, &sps, &pps);
        assert_eq!(e[HEVC_RECORDS_AT], 0xa0);
        let c = parse_codec_payload(&e).unwrap();
        assert_eq!(c.codec, Codec::Hevc);
        assert_eq!(c.annexb, [&START[..], &vps, &START, &sps, &START, &pps].concat());
        assert!(parse_codec_payload(&[]).unwrap_err().contains("bit 42"));
    }

    #[test]
    fn in_place_rewrite() {
        let mut p = length_prefixed(&[&[0x65, 1, 2], &[0x06, 5]]);
        let mut st = Vec::new();
        let n = annexb_in_place(&mut p, Codec::H264, &mut st).unwrap();
        assert_eq!(n, Nals { count: 2, keyframe: true });
        assert_eq!(p, [0, 0, 0, 1, 0x65, 1, 2, 0, 0, 0, 1, 0x06, 5]);
        assert_eq!(st, [1, 8]);
        assert!(annexb_in_place(&mut [0, 0, 0, 9, 0x65, 1], Codec::H264, &mut st).is_err());
        assert!(annexb_in_place(&mut [0, 0, 0, 1, 0xe5], Codec::H264, &mut st).is_err());
        assert!(annexb_in_place(&mut [], Codec::H264, &mut st).is_err());
        let mut out = Vec::new();
        assert!(annexb_copy(&[0, 2, 0x26, 1], 2, Codec::Hevc, &mut out, &mut st).unwrap().keyframe);
        assert_eq!(st, [1]);
        assert_eq!(out, [0, 0, 0, 1, 0x26, 1]);
    }
}
