//! Sideband to the iOS app (protocol version 1); every message is
//! `u32 msgLen | u16 msgType | u16 reserved | payload`, little-endian, at most 4096 bytes.
//! It runs on any [`Stream`]: in the app, the data link's interactive "camera" channel.

use crate::clock_sync::{MinRttFilter, ntp_sample};
use crate::telemetry::{ClockEstimate, PhoneTiming, PhoneTimingRing};
use camera_ipc::qpc;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::*};
use tetherly_windows::thread::HotGuard;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MSG_HELLO: u16 = 1;
const MSG_FRAME_TIMING: u16 = 2;
const MSG_CLOCK_PING: u16 = 3;
const MSG_CLOCK_PONG: u16 = 4;
const MSG_REQUEST_IDR: u16 = 5;
const MSG_FORMAT_CHANGE: u16 = 6;
/// Computer to phone: camera profile; sent only when Hello carries `CAP_SET_PROFILE`.
const MSG_SET_PROFILE: u16 = 7;
const SET_PROFILE_SIZE: usize = 16;
/// Phone to computer: streaming (0) or paused (1) and why; apps that predate it never send it.
const MSG_STREAM_STATE: u16 = 8;
const STREAM_STATE_SIZE: usize = 16;
pub const PAUSE_REASON_BACKGROUND: u32 = 1;
pub const CAP_SET_PROFILE: u8 = 0x01;
pub const CAP_HEVC: u8 = 0x02;
const HELLO_FIXED: usize = 44;
const FRAME_TIMING_SIZE: usize = 80;
const PING_SIZE: usize = 24;
const PONG_SIZE: usize = 40;
const IDR_SIZE: usize = 16;
const FORMAT_CHANGE_SIZE: usize = 40;
const MAX_MSG: usize = 4096;

/// What the sideband threads reach in the receiver (the pipeline, in camera-windows).
pub trait SidebandHost: Send + Sync + 'static {
    /// Joins the receiver's hot-thread plan for the sideband receive loop.
    fn enter_hot(&self) -> HotGuard;
    fn note_panic(&self);
    fn phone(&self) -> &PhoneTimingRing;
    fn clock(&self) -> &ClockEstimate;
    /// The assembler's and the decoder's "request an IDR" flags.
    fn want_idr(&self) -> [&AtomicBool; 2];
}

/// A duplex byte stream the sideband runs on. Kept abstract so this crate needs no transport.
pub trait Stream: Read + Write + Send + 'static {
    /// Another handle on the same stream (the receive thread reads while sends write).
    fn try_clone(&self) -> std::io::Result<Box<dyn Stream>>;
    /// None blocks; a timed-out read returns `TimedOut` and consumes nothing.
    fn set_read_timeout(&self, t: Option<Duration>) -> std::io::Result<()>;
    /// Ends blocked and later reads and writes on every handle.
    fn shutdown(&self);
}

#[derive(Clone, Debug, Default)]
pub struct DeviceHello {
    pub valid: bool,
    pub protocol_version: u32,
    pub device_name: String,
    pub codec: String,
    pub profile: String,
    pub level: u32,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub slices_per_frame: u32,
    pub slices_progressive: bool,
    pub aud_after_last_slice: bool,
    /// `CAP_*` bits (byte 37; 0 from apps that predate them).
    pub caps: u8,
    /// Profile streaming now (byte 38): 0 standard, 1 low latency, 2 low latency HEVC.
    pub active_profile: u8,
}

impl DeviceHello {
    pub fn profile_label(&self) -> &'static str {
        match self.active_profile {
            1 => "low latency",
            2 => "low latency HEVC",
            _ => "standard",
        }
    }
}

fn g16(p: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([p[o], p[o + 1]])
}
fn g32(p: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(p[o..o + 4].try_into().unwrap())
}
fn g64(p: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(p[o..o + 8].try_into().unwrap())
}

fn profile_name(p: u16) -> &'static str {
    match p {
        1 => "Constrained Baseline",
        2 => "Constrained High",
        3 => "Main",
        4 => "High",
        5 => "Main (HEVC)",
        _ => "unknown",
    }
}

fn parse_stream_info(m: &[u8], h: &mut DeviceHello) {
    h.protocol_version = g16(m, 8) as u32;
    let c = g16(m, 10);
    h.codec = match c {
        1 => "h264".into(),
        2 => "hevc".into(),
        _ => format!("unknown({c})"),
    };
    h.profile = profile_name(g16(m, 12)).into();
    h.level = g16(m, 14) as u32;
    h.width = g32(m, 16);
    h.height = g32(m, 20);
    h.fps_num = g32(m, 24);
    h.fps_den = if g32(m, 28) != 0 { g32(m, 28) } else { 1 };
    h.slices_per_frame = g32(m, 32);
    h.slices_progressive = m[36] != 0;
    h.caps = m[37];
    h.active_profile = m[38];
}

pub mod wire {
    use super::*;

    pub fn clock_ping(seq: u32, t1: u64) -> [u8; PING_SIZE] {
        let mut m = [0u8; PING_SIZE];
        m[0..4].copy_from_slice(&(PING_SIZE as u32 - 4).to_le_bytes());
        m[4..6].copy_from_slice(&MSG_CLOCK_PING.to_le_bytes());
        m[8..12].copy_from_slice(&seq.to_le_bytes());
        m[16..24].copy_from_slice(&t1.to_le_bytes());
        m
    }

    pub fn request_idr(seq: u32, reason: u32) -> [u8; IDR_SIZE] {
        let mut m = [0u8; IDR_SIZE];
        m[0..4].copy_from_slice(&(IDR_SIZE as u32 - 4).to_le_bytes());
        m[4..6].copy_from_slice(&MSG_REQUEST_IDR.to_le_bytes());
        m[8..12].copy_from_slice(&seq.to_le_bytes());
        m[12..16].copy_from_slice(&reason.to_le_bytes());
        m
    }

    pub fn set_profile(seq: u32, profile: u32) -> [u8; SET_PROFILE_SIZE] {
        let mut m = [0u8; SET_PROFILE_SIZE];
        m[0..4].copy_from_slice(&(SET_PROFILE_SIZE as u32 - 4).to_le_bytes());
        m[4..6].copy_from_slice(&MSG_SET_PROFILE.to_le_bytes());
        m[8..12].copy_from_slice(&seq.to_le_bytes());
        m[12..16].copy_from_slice(&profile.to_le_bytes());
        m
    }

    pub fn frame_timing(b: &[u8]) -> Option<PhoneTiming> {
        if b.len() < FRAME_TIMING_SIZE || g16(b, 4) != MSG_FRAME_TIMING {
            return None;
        }
        Some(PhoneTiming {
            frame_id: g32(b, 8) as u64,
            is_idr: b[12],
            slice_count: b[13],
            frame_bytes: g32(b, 16),
            capture_pts_us: g64(b, 24),
            capture_callback_us: g64(b, 32),
            encode_submit_us: g64(b, 40),
            encode_output_us: g64(b, 48),
            encode_complete_us: g64(b, 56),
            first_byte_send_us: g64(b, 64),
            last_byte_send_us: g64(b, 72),
        })
    }

    /// (paused, reason) from a StreamState message.
    pub fn stream_state(b: &[u8]) -> Option<(bool, u32)> {
        if b.len() < STREAM_STATE_SIZE || g16(b, 4) != MSG_STREAM_STATE {
            return None;
        }
        Some((g32(b, 8) != 0, g32(b, 12)))
    }

    pub fn hello(b: &[u8]) -> Option<DeviceHello> {
        if b.len() < HELLO_FIXED || g16(b, 4) != MSG_HELLO {
            return None;
        }
        let mut h = DeviceHello::default();
        parse_stream_info(b, &mut h);
        let name_len = g32(b, 40) as usize;
        if HELLO_FIXED + name_len > b.len() {
            return None;
        }
        h.device_name =
            String::from_utf8_lossy(&b[HELLO_FIXED..HELLO_FIXED + name_len]).into_owned();
        h.aud_after_last_slice = true;
        h.valid = true;
        Some(h)
    }
}

fn now_us() -> u64 {
    qpc::ticks_to_us(qpc::now() as i64) as u64
}

enum Msg {
    Eof,
    Bad,
    Ok(usize, u16),
}

fn read_message(s: &mut dyn Stream, buf: &mut [u8; MAX_MSG]) -> Msg {
    if s.read_exact(&mut buf[..8]).is_err() {
        return Msg::Eof;
    }
    let len = g32(buf, 0) as usize;
    if !(4..=MAX_MSG - 4).contains(&len) {
        return Msg::Bad;
    }
    let ty = g16(buf, 4);
    if s.read_exact(&mut buf[8..len + 4]).is_err() {
        return Msg::Eof;
    }
    Msg::Ok(len + 4, ty)
}

#[derive(Default)]
pub struct PingStats {
    pub count: AtomicU64,
    pub min_rtt_us: AtomicI64,
    pub last_rtt_us: AtomicI64,
    pub sum_rtt_us: AtomicU64,
}

pub struct Sideband {
    sock: Mutex<Option<Box<dyn Stream>>>, // send side, under the send lock
    raw: Mutex<Option<Box<dyn Stream>>>,  // for shutdown
    threads: Mutex<Vec<JoinHandle<()>>>,
    stop: AtomicBool,
    dead: AtomicBool,
    last_format: Mutex<DeviceHello>,
    idr_seq: Mutex<u32>,
    pub ping: PingStats,
    pub frame_timings: AtomicU64,
    pub idr_requests: AtomicU64,
    pub format_changes: AtomicU64,
    /// The phone's last StreamState: paused, and the reason (`PAUSE_REASON_*`).
    pub phone_paused: AtomicBool,
    pub pause_reason: AtomicU32,
}

impl Default for Sideband {
    fn default() -> Self {
        Self::new()
    }
}

impl Sideband {
    pub fn new() -> Self {
        Sideband {
            sock: Mutex::new(None),
            raw: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            last_format: Mutex::new(DeviceHello::default()),
            idr_seq: Mutex::new(0),
            ping: PingStats {
                min_rtt_us: AtomicI64::new(-1),
                last_rtt_us: AtomicI64::new(-1),
                ..Default::default()
            },
            frame_timings: AtomicU64::new(0),
            idr_requests: AtomicU64::new(0),
            format_changes: AtomicU64::new(0),
            phone_paused: AtomicBool::new(false),
            pause_reason: AtomicU32::new(0),
        }
    }

    pub fn handshake(&self, mut s: Box<dyn Stream>, timeout_ms: u64) -> Result<DeviceHello, String> {
        let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let mut buf = [0u8; MAX_MSG];
        let r = read_message(&mut *s, &mut buf);
        let _ = s.set_read_timeout(None);
        let (n, ty) = match r {
            Msg::Eof => {
                return Err("sideband closed or timed out before Hello".into());
            }
            Msg::Bad => {
                return Err("sideband protocol error: impossible msgLen in first message".into());
            }
            Msg::Ok(n, ty) => (n, ty),
        };
        if ty != MSG_HELLO || n < HELLO_FIXED {
            return Err(format!(
                "sideband: first message is type {ty} ({n} bytes), expected Hello"
            ));
        }
        let Some(h) = wire::hello(&buf[..n]) else {
            return Err(format!(
                "sideband: malformed Hello (deviceNameLen {} in a {n}-byte message)",
                g32(&buf, 40)
            ));
        };
        if h.protocol_version != 1 {
            warn!(
                "sideband protocol version {} (this receiver implements version 1)",
                h.protocol_version
            );
        }
        *self.raw.lock().unwrap() = s.try_clone().ok();
        *self.sock.lock().unwrap() = Some(s);
        Ok(h)
    }

    pub fn start<P: SidebandHost>(self: &Arc<Self>, p: Arc<P>) {
        self.stop.store(false, SeqCst);
        self.dead.store(false, SeqCst);
        let rs = self
            .sock
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|s| s.try_clone().ok());
        let mut th = self.threads.lock().unwrap();
        if let Some(rs) = rs {
            let me = self.clone();
            let p2 = p.clone();
            if let Ok(t) = std::thread::Builder::new()
                .name("cf-sideband".into())
                .spawn(move || {
                    let p3 = p2.clone();
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        me.recv_loop(rs, p2)
                    }))
                    .is_err()
                    {
                        p3.note_panic();
                    }
                })
            {
                th.push(t);
            }
        }
        let me = self.clone();
        if let Ok(t) = std::thread::Builder::new()
            .name("cf-ping".into())
            .spawn(move || {
                let p2 = p.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.ping_loop(p)))
                    .is_err()
                {
                    p2.note_panic();
                }
            })
        {
            th.push(t);
        }
    }

    pub fn connected(&self) -> bool {
        self.sock.lock().unwrap().is_some() && !self.dead.load(SeqCst)
    }

    fn send_raw(&self, b: &[u8]) -> bool {
        let mut g = self.sock.lock().unwrap();
        let ok = g.as_mut().is_some_and(|s| s.write_all(b).is_ok());
        if !ok {
            self.dead.store(true, SeqCst);
        }
        ok
    }

    /// reason: 0 unspecified, 1 decode error, 2 client joined, 3 manual/debug
    pub fn request_idr(&self, reason: u32) -> bool {
        if !self.connected() {
            return false;
        }
        let seq = {
            let mut s = self.idr_seq.lock().unwrap();
            *s += 1;
            *s
        };
        self.idr_requests.fetch_add(1, Relaxed);
        self.send_raw(&wire::request_idr(seq, reason))
    }

    /// 0 phone's own, 1 low latency, 2 low latency HEVC, 3 standard; needs `CAP_SET_PROFILE`.
    pub fn request_profile(&self, profile: u32) -> bool {
        if !self.connected() {
            return false;
        }
        let seq = {
            let mut s = self.idr_seq.lock().unwrap();
            *s += 1;
            *s
        };
        self.send_raw(&wire::set_profile(seq, profile))
    }

    pub fn latest_format(&self) -> Option<DeviceHello> {
        if self.format_changes.load(Acquire) == 0 {
            return None;
        }
        Some(self.last_format.lock().unwrap().clone())
    }

    fn recv_loop<P: SidebandHost>(&self, mut s: Box<dyn Stream>, p: Arc<P>) {
        // a hot thread: the pong's t4 must be stamped promptly
        let _hot = p.enter_hot();
        let mut buf = [0u8; MAX_MSG];
        let mut filt = MinRttFilter::default();
        while !self.stop.load(SeqCst) {
            let r = read_message(&mut *s, &mut buf);
            let t4 = now_us();
            let (n, ty) = match r {
                Msg::Ok(n, ty) => (n, ty),
                Msg::Bad => {
                    error!("sideband protocol error (impossible msgLen); closing the sideband");
                    self.dead.store(true, SeqCst);
                    break;
                }
                Msg::Eof => {
                    self.dead.store(true, SeqCst);
                    break;
                }
            };
            match ty {
                MSG_FRAME_TIMING => {
                    if let Some(pt) = wire::frame_timing(&buf[..n]) {
                        self.frame_timings.fetch_add(1, Relaxed);
                        let _ = p.phone().push(pt);
                    }
                }
                MSG_CLOCK_PONG if n >= PONG_SIZE => {
                    let (t1, t2, t3) = (
                        g64(&buf, 16) as i64,
                        g64(&buf, 24) as i64,
                        g64(&buf, 32) as i64,
                    );
                    let cs = ntp_sample(t1, t2, t3, t4 as i64);
                    if cs.rtt_us >= 0 {
                        filt.add(cs);
                        if let Some(best) = filt.best() {
                            p.clock().offset_us.store(best.offset_us, Relaxed);
                            p.clock().rtt_us.store(best.rtt_us, Relaxed);
                            p.clock().samples.fetch_add(1, Relaxed);
                        }
                        self.ping.count.fetch_add(1, Relaxed);
                        self.ping.last_rtt_us.store(cs.rtt_us, Relaxed);
                        let mn = self.ping.min_rtt_us.load(Relaxed);
                        if mn < 0 || cs.rtt_us < mn {
                            self.ping.min_rtt_us.store(cs.rtt_us, Relaxed);
                        }
                        self.ping.sum_rtt_us.fetch_add(cs.rtt_us as u64, Relaxed);
                    }
                }
                MSG_FORMAT_CHANGE if n >= FORMAT_CHANGE_SIZE => {
                    let mut h = DeviceHello::default();
                    parse_stream_info(&buf, &mut h);
                    *self.last_format.lock().unwrap() = h;
                    self.format_changes.fetch_add(1, Release);
                }
                MSG_STREAM_STATE => {
                    if let Some((paused, reason)) = wire::stream_state(&buf[..n]) {
                        self.pause_reason.store(reason, Relaxed);
                        self.phone_paused.store(paused, Release);
                    }
                }
                _ => {} // Hello repeats and unknown types are skipped by length
            }
        }
    }

    fn ping_loop<P: SidebandHost>(&self, p: Arc<P>) {
        let mut next_burst = 0u64;
        let mut last_idr = 0u64;
        let mut seq = 0u32;
        while !self.stop.load(SeqCst) && !self.dead.load(SeqCst) {
            let now = qpc::now();
            if now >= next_burst {
                for _ in 0..8 {
                    if self.stop.load(SeqCst) {
                        break;
                    }
                    seq += 1;
                    if !self.send_raw(&wire::clock_ping(seq, now_us())) {
                        break;
                    }
                    self.nap(Duration::from_millis(15));
                }
                next_burst = qpc::now() + qpc::us_to_ticks(2e6) as u64;
            }
            let [a, d] = p.want_idr();
            if (a.load(Relaxed) || d.load(Relaxed))
                && now - last_idr > qpc::us_to_ticks(250_000.0) as u64
            {
                a.store(false, Relaxed);
                d.store(false, Relaxed);
                self.request_idr(1);
                last_idr = now;
            }
            self.nap(Duration::from_millis(10));
        }
    }

    /// Sleeps `d` on the ping thread; `stop` cuts it short, so a reconnect never waits it out.
    fn nap(&self, d: Duration) {
        let end = std::time::Instant::now() + d;
        while !self.stop.load(SeqCst) {
            let now = std::time::Instant::now();
            if now >= end {
                break;
            }
            std::thread::park_timeout(end - now);
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
        if let Some(s) = self.raw.lock().unwrap().take() {
            s.shutdown();
        }
        for t in self.threads.lock().unwrap().drain(..) {
            t.thread().unpark();
            let _ = t.join();
        }
        *self.sock.lock().unwrap() = None;
    }
}

impl Drop for Sideband {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_profile_bytes() {
        let m = wire::set_profile(3, 1);
        assert_eq!(m, [12, 0, 0, 0, 7, 0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0]);
    }

    #[test]
    fn stream_state_parse() {
        let m = [12, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
        assert_eq!(wire::stream_state(&m), Some((true, PAUSE_REASON_BACKGROUND)));
        let mut r = m;
        r[8] = 0;
        r[12] = 0;
        assert_eq!(wire::stream_state(&r), Some((false, 0)));
        // wrong type or short: ignored
        assert_eq!(wire::stream_state(&wire::set_profile(1, 1)), None);
        assert_eq!(wire::stream_state(&m[..12]), None);
    }

    fn hello_bytes(caps: u8, profile: u8, codec: u16) -> Vec<u8> {
        let name = b"Phone";
        let mut m = vec![0u8; HELLO_FIXED + name.len()];
        let total = m.len() as u32;
        m[0..4].copy_from_slice(&(total - 4).to_le_bytes());
        m[4..6].copy_from_slice(&MSG_HELLO.to_le_bytes());
        m[8..10].copy_from_slice(&1u16.to_le_bytes());
        m[10..12].copy_from_slice(&codec.to_le_bytes());
        m[12..14].copy_from_slice(&1u16.to_le_bytes());
        m[16..20].copy_from_slice(&1920u32.to_le_bytes());
        m[20..24].copy_from_slice(&1080u32.to_le_bytes());
        m[24..28].copy_from_slice(&60u32.to_le_bytes());
        m[28..32].copy_from_slice(&1u32.to_le_bytes());
        m[37] = caps;
        m[38] = profile;
        m[40..44].copy_from_slice(&(name.len() as u32).to_le_bytes());
        m[44..].copy_from_slice(name);
        m
    }

    #[test]
    fn hello_caps_and_profile() {
        // an app that predates the caps byte: zero, standard, no requests
        let h = wire::hello(&hello_bytes(0, 0, 1)).unwrap();
        assert_eq!((h.caps, h.active_profile, h.codec.as_str()), (0, 0, "h264"));
        assert_eq!(h.profile_label(), "standard");
        let h = wire::hello(&hello_bytes(CAP_SET_PROFILE | CAP_HEVC, 2, 2)).unwrap();
        assert_eq!((h.caps, h.active_profile, h.codec.as_str()), (3, 2, "hevc"));
        assert_eq!(h.profile_label(), "low latency HEVC");
        assert_eq!(
            (h.width, h.height, h.fps_num, h.device_name.as_str()),
            (1920, 1080, 60, "Phone")
        );
    }
}
