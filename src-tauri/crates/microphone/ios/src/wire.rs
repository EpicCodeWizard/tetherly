//! ContinuityMicrophone wire protocol, version 1 (the iOS app's protocol document is the authority).

pub const PROTOCOL_VERSION: u32 = 1;

pub const PACKET_MAGIC: u32 = 0x3141_4D43; // "CMA1"
pub const HEADER_SIZE: u32 = 64;
pub const MAX_FRAMES: u32 = 4096;
pub const MAX_PAYLOAD: u32 = 4096 * 8 * 4;

pub const S16: u8 = 1;
pub const F32: u8 = 2;
pub const S24: u8 = 3;
pub const S32: u8 = 4;
/// Opus packets ("CMO1" header): mono, decoded at 48 kHz. Only sent after the PC asked for it.
pub const OPUS: u8 = 16;

/// "CMO1": the compact header of an Opus packet. Bluetooth carries ~100-200 kbit/s, so the
/// 64-byte PCM header (102 kbit/s at 200 packets/s) would cost more than the audio.
pub const OPUS_MAGIC: u32 = 0x314F_4D43;
pub const OPUS_HEADER_SIZE: u32 = 16;
/// Largest Opus packet (RFC 6716).
pub const OPUS_MAX_PAYLOAD: u32 = 1275;

pub const DISCONTINUITY: u16 = 1;
pub const FORMAT_CHANGED: u16 = 2;
pub const MUTED: u16 = 4;

pub fn sample_bytes(f: u8) -> u32 {
    match f {
        S16 => 2,
        F32 => 4,
        S24 => 3,
        S32 => 4,
        _ => 0,
    }
}

pub fn format_name(f: u8) -> &'static str {
    match f {
        S16 => "16-bit",
        F32 => "32-bit float",
        S24 => "24-bit",
        S32 => "32-bit integer",
        OPUS => "Opus",
        _ => "unknown",
    }
}

#[inline]
pub fn get16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}
#[inline]
pub fn get32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}
#[inline]
pub fn get64(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}
#[inline]
pub fn put16(p: &mut [u8], v: u16) {
    p[..2].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn put32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn put64(p: &mut [u8], v: u64) {
    p[..8].copy_from_slice(&v.to_le_bytes());
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Packet {
    pub flags: u16,
    pub payload_bytes: u32,
    pub seq: u32,
    pub frames: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: u8,
    pub sample_time: u64,
    pub capture_us: u64,
    pub callback_us: u64,
    pub send_us: u64,
}

/// Packet size, 0 when more bytes are needed, -1 when invalid (cannot resynchronize).
pub fn parse_header(b: &[u8], p: &mut Packet) -> i64 {
    if b.len() < HEADER_SIZE as usize {
        return 0;
    }
    if get32(b) != PACKET_MAGIC || get16(&b[4..]) as u32 != HEADER_SIZE {
        return -1;
    }
    p.flags = get16(&b[6..]);
    p.payload_bytes = get32(&b[8..]);
    p.seq = get32(&b[12..]);
    p.frames = get32(&b[16..]);
    p.sample_rate = get32(&b[20..]);
    p.channels = b[24];
    p.format = b[25];
    p.sample_time = get64(&b[32..]);
    p.capture_us = get64(&b[40..]);
    p.callback_us = get64(&b[48..]);
    p.send_us = get64(&b[56..]);
    let sb = sample_bytes(p.format);
    if sb == 0 || p.channels == 0 || p.channels > 8 || p.sample_rate == 0 || p.frames > MAX_FRAMES {
        return -1;
    }
    if p.payload_bytes > MAX_PAYLOAD || p.payload_bytes != p.frames * p.channels as u32 * sb {
        return -1;
    }
    HEADER_SIZE as i64 + p.payload_bytes as i64
}

/// Opus header: magic, flags u16, payload bytes u16, seq u32, low 32 bits of capture_us. Fills
/// `capture_us` with those low bits only (ingest widens them with the clock estimate).
pub fn parse_opus_header(b: &[u8], p: &mut Packet) -> i64 {
    if b.len() < OPUS_HEADER_SIZE as usize {
        return 0;
    }
    if get32(b) != OPUS_MAGIC {
        return -1;
    }
    *p = Packet {
        flags: get16(&b[4..]),
        payload_bytes: get16(&b[6..]) as u32,
        seq: get32(&b[8..]),
        capture_us: get32(&b[12..]) as u64,
        sample_rate: 48000,
        channels: 1,
        format: OPUS,
        ..Packet::default()
    };
    if p.payload_bytes == 0 || p.payload_bytes > OPUS_MAX_PAYLOAD {
        return -1;
    }
    OPUS_HEADER_SIZE as i64 + p.payload_bytes as i64
}

pub fn write_opus_header(b: &mut [u8], p: &Packet) {
    put32(b, OPUS_MAGIC);
    put16(&mut b[4..], p.flags);
    put16(&mut b[6..], p.payload_bytes as u16);
    put32(&mut b[8..], p.seq);
    put32(&mut b[12..], p.capture_us as u32);
}

/// Header size for a packet's magic, 0 for an unknown magic.
pub fn header_size_of(magic: u32) -> usize {
    match magic {
        PACKET_MAGIC => HEADER_SIZE as usize,
        OPUS_MAGIC => OPUS_HEADER_SIZE as usize,
        _ => 0,
    }
}

/// Either packet kind: size, 0 when more bytes are needed, -1 when invalid.
pub fn parse_packet(b: &[u8], p: &mut Packet) -> i64 {
    if b.len() < 4 {
        return 0;
    }
    match get32(b) {
        PACKET_MAGIC => parse_header(b, p),
        OPUS_MAGIC => parse_opus_header(b, p),
        _ => -1,
    }
}

pub fn write_header(b: &mut [u8], p: &Packet) {
    put32(b, PACKET_MAGIC);
    put16(&mut b[4..], HEADER_SIZE as u16);
    put16(&mut b[6..], p.flags);
    put32(&mut b[8..], p.payload_bytes);
    put32(&mut b[12..], p.seq);
    put32(&mut b[16..], p.frames);
    put32(&mut b[20..], p.sample_rate);
    b[24] = p.channels;
    b[25] = p.format;
    b[26..32].fill(0);
    put64(&mut b[32..], p.sample_time);
    put64(&mut b[40..], p.capture_us);
    put64(&mut b[48..], p.callback_us);
    put64(&mut b[56..], p.send_us);
}

/// Packets that arrived whole are passed straight from the caller's buffer, without a copy.
pub struct StreamParser {
    buf: Vec<u8>,
    have: usize,
    need: usize,
    hdr: Packet,
}

impl Default for StreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamParser {
    pub fn new() -> Self {
        Self {
            buf: vec![0; (HEADER_SIZE + MAX_PAYLOAD) as usize],
            have: 0,
            need: 0,
            hdr: Packet::default(),
        }
    }

    /// False on a protocol error; the caller closes the connection.
    pub fn feed(&mut self, mut p: &[u8], mut on_packet: impl FnMut(&Packet, &[u8])) -> bool {
        while !p.is_empty() {
            if self.have == 0 {
                let mut h = Packet::default();
                let total = parse_packet(p, &mut h);
                if total < 0 {
                    return false;
                }
                if total > 0 && total as usize <= p.len() {
                    let total = total as usize;
                    let hs = header_size_of(get32(p));
                    on_packet(&h, &p[hs..total]);
                    p = &p[total..];
                    continue;
                }
            }
            // the magic decides the header size, so read it first: an Opus packet can be shorter
            // than a PCM header
            let hs = if self.have < 4 {
                4
            } else {
                header_size_of(get32(&self.buf))
            };
            let want = if self.need == 0 {
                hs - self.have
            } else {
                self.need - self.have
            };
            let take = want.min(p.len());
            self.buf[self.have..self.have + take].copy_from_slice(&p[..take]);
            self.have += take;
            p = &p[take..];
            if self.need == 0 && self.have >= 4 {
                let hs = header_size_of(get32(&self.buf));
                if hs == 0 {
                    return false;
                }
                if self.have == hs {
                    let total = parse_packet(&self.buf[..hs], &mut self.hdr);
                    if total < 0 {
                        return false;
                    }
                    self.need = total as usize;
                }
            }
            if self.need != 0 && self.have == self.need {
                let hs = header_size_of(get32(&self.buf));
                on_packet(&self.hdr, &self.buf[hs..self.need]);
                self.have = 0;
                self.need = 0;
            }
        }
        true
    }

    pub fn reset(&mut self) {
        self.have = 0;
        self.need = 0;
    }

    pub fn pending(&self) -> usize {
        self.have
    }
}


pub const HELLO: u16 = 1;
pub const FORMAT_CHANGE: u16 = 2;
pub const CLOCK_PING: u16 = 3;
pub const CLOCK_PONG: u16 = 4;
pub const STATS: u16 = 5;
/// PC to phone: what the PC can decode and which codec its channel's class calls for.
pub const CODEC_REQUEST: u16 = 6;
pub const HELLO_FIXED: usize = 40;
pub const FORMAT_CHANGE_SIZE: usize = 32;
pub const PING_SIZE: usize = 24;
pub const PONG_SIZE: usize = 40;
pub const STATS_SIZE: usize = 48;
pub const CODEC_REQUEST_SIZE: usize = 20;
pub const CAPS_OPUS: u16 = 1;
pub const CODEC_PCM: u16 = 0;
pub const CODEC_OPUS: u16 = 1;
pub const MAX_MESSAGE: usize = 4096;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub protocol_version: u32,
    pub format: u16,
    pub sample_rate: u32,
    pub channels: u16,
    /// 1 voice processing, 2 muted
    pub flags: u16,
    pub io_buffer_frames: u32,
    pub input_latency_us: u32,
    /// CODEC_PCM or CODEC_OPUS (bytes 28..29, zero from phones that predate it)
    pub codec: u16,
    /// samples per Opus frame at the stream's rate (bytes 30..31)
    pub codec_frames: u16,
}

#[derive(Clone, Default, Debug)]
pub struct Hello {
    pub valid: bool,
    pub info: StreamInfo,
    pub device_name: String,
    pub input_name: String,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub captured: u64,
    pub sent: u64,
    pub dropped: u64,
    pub render_errors: u64,
    pub interruptions: u32,
    pub route_changes: u32,
}

/// Message size, 0 when more bytes are needed, -1 on an impossible length.
pub fn frame(b: &[u8], ty: &mut u16) -> i64 {
    if b.len() < 4 {
        return 0;
    }
    let len = get32(b);
    if len < 4 || len as u64 + 4 > MAX_MESSAGE as u64 {
        return -1;
    }
    if b.len() < len as usize + 4 {
        return 0;
    }
    *ty = get16(&b[4..]);
    len as i64 + 4
}

pub fn read_info(m: &[u8]) -> StreamInfo {
    StreamInfo {
        protocol_version: get16(&m[8..]) as u32,
        format: get16(&m[10..]),
        sample_rate: get32(&m[12..]),
        channels: get16(&m[16..]),
        flags: get16(&m[18..]),
        io_buffer_frames: get32(&m[20..]),
        input_latency_us: get32(&m[24..]),
        codec: get16(&m[28..]),
        codec_frames: get16(&m[30..]),
    }
}

pub fn parse_hello(m: &[u8], h: &mut Hello) -> bool {
    if m.len() < HELLO_FIXED || get16(&m[4..]) != HELLO {
        return false;
    }
    *h = Hello::default();
    h.info = read_info(m);
    let dl = get32(&m[32..]) as u64;
    let il = get32(&m[36..]) as u64;
    if HELLO_FIXED as u64 + dl + il > m.len() as u64 {
        return false;
    }
    let (dl, il) = (dl as usize, il as usize);
    h.device_name = String::from_utf8_lossy(&m[HELLO_FIXED..HELLO_FIXED + dl]).into_owned();
    h.input_name =
        String::from_utf8_lossy(&m[HELLO_FIXED + dl..HELLO_FIXED + dl + il]).into_owned();
    h.valid = true;
    true
}

pub fn parse_stats(m: &[u8], s: &mut Stats) -> bool {
    if m.len() < STATS_SIZE || get16(&m[4..]) != STATS {
        return false;
    }
    s.captured = get64(&m[8..]);
    s.sent = get64(&m[16..]);
    s.dropped = get64(&m[24..]);
    s.render_errors = get64(&m[32..]);
    s.interruptions = get32(&m[40..]);
    s.route_changes = get32(&m[44..]);
    true
}

pub fn clock_ping(m: &mut [u8; PING_SIZE], seq: u32, t1: u64) -> usize {
    m.fill(0);
    put32(m, PING_SIZE as u32 - 4);
    put16(&mut m[4..], CLOCK_PING);
    put32(&mut m[8..], seq);
    put64(&mut m[16..], t1);
    PING_SIZE
}

/// For tests and the synthetic phone.
pub fn hello(s: &StreamInfo, device: &str, input: &str) -> Vec<u8> {
    let mut m = vec![0u8; HELLO_FIXED + device.len() + input.len()];
    let n = m.len() as u32 - 4;
    put32(&mut m, n);
    put16(&mut m[4..], HELLO);
    put16(&mut m[8..], PROTOCOL_VERSION as u16);
    put16(&mut m[10..], s.format);
    put32(&mut m[12..], s.sample_rate);
    put16(&mut m[16..], s.channels);
    put16(&mut m[18..], s.flags);
    put32(&mut m[20..], s.io_buffer_frames);
    put32(&mut m[24..], s.input_latency_us);
    put16(&mut m[28..], s.codec);
    put16(&mut m[30..], s.codec_frames);
    put32(&mut m[32..], device.len() as u32);
    put32(&mut m[36..], input.len() as u32);
    m[HELLO_FIXED..HELLO_FIXED + device.len()].copy_from_slice(device.as_bytes());
    m[HELLO_FIXED + device.len()..].copy_from_slice(input.as_bytes());
    m
}

/// caps: CAPS_*; want: CODEC_*; bitrate in bit/s; frame: samples per Opus frame at 48 kHz.
/// Phones that predate it skip it by its length.
pub fn codec_request(caps: u16, want: u16, bitrate: u32, frame_48k: u16) -> [u8; CODEC_REQUEST_SIZE] {
    let mut m = [0u8; CODEC_REQUEST_SIZE];
    put32(&mut m, CODEC_REQUEST_SIZE as u32 - 4);
    put16(&mut m[4..], CODEC_REQUEST);
    put16(&mut m[8..], caps);
    put16(&mut m[10..], want);
    put32(&mut m[12..], bitrate);
    put16(&mut m[16..], frame_48k);
    m
}
