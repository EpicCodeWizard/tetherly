//! Rebuilt 2026-12-08 after the original `audio.rs` was deleted with no copy left; same public
//! API (what `server.rs`, `speaker.rs` and the tests crate use).
//!
//! AirPlay audio (stream type 96, "realtime" RTP over UDP), the receiver side UxPlay and
//! RPiPlay implement: each RTP payload is AES-128-CBC encrypted with the session key and SETUP's
//! `eiv` (IV reset per packet, a trailing partial block in the clear), then ALAC, AAC-LC or
//! AAC-ELD ([`decode`]).
//!
//! Lowest latency: no schedule from the RTP or NTP times and no hold-back. Packets play the
//! moment they arrive, in sequence order: a gap is skipped (counted lost), a packet arriving
//! after a newer one played is dropped (counted late, no longer lost), copies are dropped. The
//! jitter buffer is the output's own cushion ([`screen_mirror_windows::audio_player`]), a few
//! ms, adapted to underruns. Buffered audio (type 103, AirPlay 2 with PTP) is not advertised,
//! so iOS uses this realtime stream for music too.

pub mod decode;
pub mod meta;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use aes::Aes128;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};

pub use decode::{ASC_AAC_ELD, ASC_AAC_LC, Decoder, Format, RATE};

type CbcDec = cbc::Decryptor<Aes128>;
type CbcEnc = cbc::Encryptor<Aes128>;

/// Where decoded audio goes: interleaved stereo s16 at 44.1 kHz. Created, used and dropped on
/// the stream's thread.
pub trait AudioSink {
    /// The stream was set up: open the output now, so the first packet does not wait for it.
    fn prepare(&mut self) {}
    /// One packet; `gain` is the sender's volume (linear, 0 mutes).
    fn pcm(&mut self, samples: &[i16], gain: f32);
    /// FLUSH: what is queued is stale (pause, seek, track change).
    fn flush(&mut self) {}
    /// One line on the output, for the log once it is open.
    fn describe(&self) -> String {
        String::new()
    }
    /// The output's live state, for the periodic stats line.
    fn status(&self) -> String {
        String::new()
    }
}

// `Sync` here is the marker trait; `audio::Sync` is the control-port sync packet
pub type AudioFactory = Arc<dyn Fn() -> Box<dyn AudioSink> + Send + std::marker::Sync>;

/// The payload's whole 16-byte blocks, AES-128-CBC with the IV reset per packet.
pub fn decrypt(key: &[u8; 16], iv: &[u8; 16], payload: &mut [u8]) {
    let n = payload.len() / 16 * 16;
    if n > 0 {
        let _ = CbcDec::new(key.into(), iv.into()).decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut payload[..n]);
    }
}

/// The sender's side of [`decrypt`] (fake phones in tests).
pub fn encrypt(key: &[u8; 16], iv: &[u8; 16], payload: &mut [u8]) {
    let n = payload.len() / 16 * 16;
    if n > 0 {
        let _ = CbcEnc::new(key.into(), iv.into()).encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut payload[..n], n);
    }
}

/// The phone's silence marker before timing settles: 4 bytes, sent in the clear.
const EMPTY_MARKER: [u8; 4] = [0x00, 0x68, 0x34, 0x00];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Played.
    pub packets: u64,
    /// Skipped gaps, less those that turned up late.
    pub lost: u64,
    /// Arrived after a newer packet played.
    pub late: u64,
    pub duplicates: u64,
    /// Duplicates with the same bytes (the phone's redundant sends).
    pub duplicates_identical: u64,
    /// Dropped as before a FLUSH's sequence number.
    pub flushed: u64,
    /// Did not parse, decrypt or decode.
    pub errors: u64,
}

const RECENT: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    None,
    Played(u64),
    Missing,
}

/// One type 96 stream: sequence order, decrypt and decode, into a sink.
pub struct Stream {
    key: [u8; 16],
    iv: [u8; 16],
    dec: Decoder,
    next: Option<u16>,
    flush_before: Option<u16>,
    /// What happened to the last [`RECENT`] sequence numbers.
    recent: Box<[(u16, Seen); RECENT]>,
    buf: Vec<u8>,
    pub counts: Counts,
}

fn ahead(a: u16, b: u16) -> i16 {
    a.wrapping_sub(b) as i16
}

/// FNV-1a: enough to tell the phone's identical resends from other packets.
fn digest(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3))
}

impl Stream {
    pub fn new(key: [u8; 16], iv: [u8; 16], dec: Decoder) -> Stream {
        Stream { key, iv, dec, next: None, flush_before: None, recent: Box::new([(0, Seen::None); RECENT]), buf: Vec::with_capacity(2048), counts: Counts::default() }
    }

    pub fn format(&self) -> Format {
        self.dec.format()
    }

    fn mark(&mut self, seq: u16, s: Seen) {
        self.recent[seq as usize % RECENT] = (seq, s);
    }

    fn seen(&self, seq: u16) -> Seen {
        let (s, v) = self.recent[seq as usize % RECENT];
        if s == seq { v } else { Seen::None }
    }

    /// One RTP data packet (12-byte header, then the payload). Plays it now if it is the next
    /// or newer; returns its RTP timestamp, None if nothing played.
    pub fn packet(&mut self, d: &[u8], gain: f32, sink: &mut dyn AudioSink) -> Option<u32> {
        if d.len() < 12 || d[0] >> 6 != 2 || d[1] & 0x7f != 0x60 {
            self.counts.errors += 1;
            return None;
        }
        if d.len() == 12 {
            return None; // keepalive before timing settles
        }
        let seq = u16::from_be_bytes([d[2], d[3]]);
        let ts = u32::from_be_bytes([d[4], d[5], d[6], d[7]]);
        if let Some(f) = self.flush_before {
            if ahead(seq, f) < 0 {
                self.counts.flushed += 1;
                return None;
            }
            self.flush_before = None;
        }
        if let Some(n) = self.next {
            let a = ahead(seq, n);
            if a < 0 {
                match self.seen(seq) {
                    Seen::Played(h) => {
                        self.counts.duplicates += 1;
                        if h == digest(d) {
                            self.counts.duplicates_identical += 1;
                        }
                    }
                    Seen::Missing => {
                        self.counts.late += 1;
                        self.counts.lost = self.counts.lost.saturating_sub(1);
                        self.mark(seq, Seen::None);
                    }
                    Seen::None => self.counts.late += 1,
                }
                return None;
            }
            // a gap: skipped now, not waited for
            self.counts.lost += a as u64;
            for i in 0..(a as u16).min(RECENT as u16) {
                self.mark(n.wrapping_add(i), Seen::Missing);
            }
        }
        self.next = Some(seq.wrapping_add(1));
        self.mark(seq, Seen::Played(digest(d)));
        let payload = &d[12..];
        let pcm = if payload == EMPTY_MARKER {
            self.dec.silence()
        } else {
            self.buf.clear();
            self.buf.extend_from_slice(payload);
            decrypt(&self.key, &self.iv, &mut self.buf);
            match self.dec.decode(&self.buf) {
                Ok(p) => p,
                Err(_) => {
                    self.counts.errors += 1;
                    return None;
                }
            }
        };
        if pcm.is_empty() {
            return None;
        }
        self.counts.packets += 1;
        sink.pcm(pcm, gain);
        Some(ts)
    }

    /// FLUSH with `RTP-Info: seq=N`: packets before N are dropped, playback resumes at N.
    pub fn flush(&mut self, seq: u16, sink: &mut dyn AudioSink) {
        self.flush_before = Some(seq);
        self.next = None;
        sink.flush();
    }
}

/// The sender's volume as a linear gain, shared by the RTSP and stream threads.
pub struct Volume(AtomicU32);

impl Default for Volume {
    fn default() -> Volume {
        Volume(AtomicU32::new(1f32.to_bits()))
    }
}

impl Volume {
    pub fn set(&self, g: f32) {
        self.0.store(g.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// SET_PARAMETER `volume: <dB>` as a linear gain (mute at -144).
pub fn parse_volume(body: &str) -> Option<f32> {
    meta::parse_volume(body).map(meta::gain_of_db)
}

/// FLUSH's `RTP-Info: seq=N;rtptime=...`.
pub fn parse_flush_seq(h: &str) -> Option<u16> {
    meta::rtp_info_seq(h)
}

/// A control-port sync packet (type 0x54): the NTP time that belongs to `rtp_sending`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sync {
    /// RTP time now, less the sender's latency.
    pub rtp_playing: u32,
    pub ntp: u64,
    /// RTP time being sent at `ntp`.
    pub rtp_sending: u32,
}

pub fn parse_sync(p: &[u8]) -> Option<Sync> {
    if p.len() < 20 || p[1] & 0x7f != 0x54 {
        return None;
    }
    let be32 = |i: usize| u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    Some(Sync { rtp_playing: be32(4), ntp: (be32(8) as u64) << 32 | be32(12) as u64, rtp_sending: be32(16) })
}

impl Format {
    /// SETUP's `ct` (and `spf`, which must be the codec's own frame size) to a format.
    pub fn from_setup(ct: Option<i128>, spf: Option<i128>) -> Option<Format> {
        let f = Format::from_ct(ct?)?;
        match spf {
            Some(n) if n != f.default_frames() as i128 => None,
            _ => Some(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Sink {
        pcm: Vec<(Vec<i16>, f32)>,
        flushes: u32,
    }

    impl AudioSink for Sink {
        fn pcm(&mut self, s: &[i16], g: f32) {
            self.pcm.push((s.to_vec(), g));
        }
        fn flush(&mut self) {
            self.flushes += 1;
        }
    }

    const KEY: [u8; 16] = [0x11; 16];
    const IV: [u8; 16] = [0x22; 16];

    /// An RTP packet of big-endian PCM whose samples all equal `seq`.
    fn pkt(seq: u16) -> Vec<u8> {
        let mut d = vec![0x80, 0x60];
        d.extend_from_slice(&seq.to_be_bytes());
        d.extend_from_slice(&(seq as u32 * 352).to_be_bytes());
        d.extend_from_slice(&[0, 0, 0, 0]);
        let mut p: Vec<u8> = (0..36).flat_map(|_| (seq as i16).to_be_bytes()).collect();
        encrypt(&KEY, &IV, &mut p);
        d.extend_from_slice(&p);
        d
    }

    fn stream() -> Stream {
        Stream::new(KEY, IV, Decoder::new(Format::Pcm).unwrap())
    }

    #[test]
    fn cbc_round_trip_leaves_the_tail_clear() {
        let mut p: Vec<u8> = (0..37).collect();
        encrypt(&KEY, &IV, &mut p);
        assert_ne!(&p[..32], &(0..32).collect::<Vec<u8>>()[..]);
        assert_eq!(&p[32..], &[32, 33, 34, 35, 36]);
        decrypt(&KEY, &IV, &mut p);
        assert_eq!(p, (0..37).collect::<Vec<u8>>());
        let mut short = vec![1, 2, 3];
        decrypt(&KEY, &IV, &mut short);
        assert_eq!(short, [1, 2, 3]);
    }

    #[test]
    fn in_order_gaps_late_and_copies() {
        let mut st = stream();
        let mut sink = Sink::default();
        for s in [100u16, 101, 103, 104] {
            assert_eq!(st.packet(&pkt(s), 1.0, &mut sink), Some(s as u32 * 352));
        }
        assert_eq!(st.counts.lost, 1);
        assert_eq!(st.packet(&pkt(102), 1.0, &mut sink), None, "late: a newer one played");
        assert_eq!((st.counts.lost, st.counts.late), (0, 1));
        assert_eq!(st.packet(&pkt(103), 1.0, &mut sink), None);
        assert_eq!((st.counts.duplicates, st.counts.duplicates_identical), (1, 1));
        let played: Vec<i16> = sink.pcm.iter().map(|(p, _)| p[0]).collect();
        assert_eq!(played, [100, 101, 103, 104]);
        assert_eq!(st.counts.packets, 4);
    }

    #[test]
    fn sequence_wraps() {
        let mut st = stream();
        let mut sink = Sink::default();
        for s in [65534u16, 65535, 0, 1] {
            assert!(st.packet(&pkt(s), 0.5, &mut sink).is_some());
        }
        assert_eq!(st.counts.lost, 0);
        assert!(sink.pcm.iter().all(|(_, g)| *g == 0.5));
    }

    #[test]
    fn flush_drops_until_its_sequence() {
        let mut st = stream();
        let mut sink = Sink::default();
        st.packet(&pkt(10), 1.0, &mut sink);
        st.flush(20, &mut sink);
        assert_eq!(sink.flushes, 1);
        assert_eq!(st.packet(&pkt(11), 1.0, &mut sink), None);
        assert_eq!(st.packet(&pkt(19), 1.0, &mut sink), None);
        assert_eq!(st.counts.flushed, 2);
        assert!(st.packet(&pkt(21), 1.0, &mut sink).is_some(), "the flush point itself may be lost");
        assert_eq!(st.counts.lost, 0, "a flush restarts the sequence");
    }

    #[test]
    fn junk_and_markers() {
        let mut st = stream();
        let mut sink = Sink::default();
        assert_eq!(st.packet(&[0x80, 0x60, 0], 1.0, &mut sink), None);
        assert_eq!(st.packet(&[0x00; 20], 1.0, &mut sink), None, "not RTP v2");
        assert_eq!(st.counts.errors, 2);
        let mut m = pkt(5)[..12].to_vec();
        assert_eq!(st.packet(&m, 1.0, &mut sink), None, "header only");
        m.extend_from_slice(&EMPTY_MARKER);
        assert_eq!(st.packet(&m, 1.0, &mut sink), Some(5 * 352), "silence of one packet");
        assert_eq!(sink.pcm[0].0.len(), 704);
        assert!(sink.pcm[0].0.iter().all(|&v| v == 0));
    }

    #[test]
    fn volume_flush_sync_and_setup() {
        let v = Volume::default();
        assert_eq!(v.get(), 1.0);
        v.set(parse_volume("volume: -20.000000\r\n").unwrap());
        assert!((v.get() - 0.1).abs() < 1e-6);
        assert_eq!(parse_volume("volume: -144.0"), Some(0.0));
        assert_eq!(parse_flush_seq("seq=77;rtptime=1"), Some(77));
        let mut p = vec![0x90, 0xd4, 0, 7];
        p.extend_from_slice(&100u32.to_be_bytes());
        p.extend_from_slice(&5u32.to_be_bytes());
        p.extend_from_slice(&6u32.to_be_bytes());
        p.extend_from_slice(&200u32.to_be_bytes());
        assert_eq!(parse_sync(&p), Some(Sync { rtp_playing: 100, ntp: 5 << 32 | 6, rtp_sending: 200 }));
        assert_eq!(parse_sync(&p[..19]), None);
        p[1] = 0xd6;
        assert_eq!(parse_sync(&p), None);
        assert_eq!(Format::from_setup(Some(8), Some(480)), Some(Format::AacEld));
        assert_eq!(Format::from_setup(Some(2), None), Some(Format::Alac));
        assert_eq!(Format::from_setup(Some(2), Some(4096)), None);
        assert_eq!(Format::from_setup(None, Some(480)), None);
    }
}
