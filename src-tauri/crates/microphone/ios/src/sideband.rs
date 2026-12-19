//! Sideband to the iOS app (the interactive "microphone" channel on the data link): Hello,
//! FormatChange, ClockPing/ClockPong, Stats.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use crate::clock_sync::{MinRttFilter, ntp_sample};
use crate::frame_types::ClockEstimate;
use crate::qpc::{qpc, ticks_to_us, us_to_ticks};
use crate::wire::{self, Hello, StreamInfo};

fn now_us() -> u64 {
    ticks_to_us(qpc() as i64) as u64
}

enum Msg {
    Eof,
    Bad,
    Ok(usize, u16),
}

fn read_message(s: &mut impl Read, buf: &mut [u8; wire::MAX_MESSAGE]) -> Msg {
    if s.read_exact(&mut buf[..8]).is_err() {
        return Msg::Eof;
    }
    let len = wire::get32(buf) as usize;
    if !(4..=wire::MAX_MESSAGE - 4).contains(&len) {
        return Msg::Bad;
    }
    let ty = wire::get16(&buf[4..]);
    if s.read_exact(&mut buf[8..len + 4]).is_err() {
        return Msg::Eof;
    }
    Msg::Ok(len + 4, ty)
}

/// What the codec request asks for when the channel is low class (set from the options).
static OPUS_BITRATE: AtomicU32 = AtomicU32::new(48_000);
static OPUS_FRAME_48K: AtomicU16 = AtomicU16::new(240);

pub fn set_opus_prefs(bitrate: u32, frame_48k: u16) {
    OPUS_BITRATE.store(bitrate, Ordering::Relaxed);
    OPUS_FRAME_48K.store(frame_48k, Ordering::Relaxed);
}

#[derive(Default)]
pub struct PingStats {
    pub count: AtomicU64,
    pub min_rtt_us: AtomicI64,
    pub last_rtt_us: AtomicI64,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    dead: AtomicBool,
    send: Mutex<Option<Box<dyn Write + Send>>>,
    last_format: RwLock<StreamInfo>,
    last_stats: RwLock<wire::Stats>,
    format_changes: AtomicU64,
    stats_messages: AtomicU64,
    ping: PingStats,
    /// stop wakes the ping thread out of its wait, so stop (and a reconnect) never waits out a nap
    nap: (Mutex<()>, Condvar),
    on_dead: Mutex<Option<crate::ingest::OnEnd>>,
}

impl Shared {
    fn mark_dead(&self) {
        self.dead.store(true, Ordering::SeqCst);
        let f = self.on_dead.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Sleeps `d` unless stop comes first; true when stopped.
    fn nap(&self, d: Duration) -> bool {
        let g = self.nap.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.nap.1.wait_timeout_while(g, d, |_| !self.stop.load(Ordering::SeqCst));
        self.stop.load(Ordering::SeqCst)
    }
}

/// One sideband connection: a data link channel or (loopback tests) a socket.
struct Conn {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    close: Box<dyn Fn() + Send + Sync>,
}

impl Conn {
    fn socket(s: TcpStream) -> Result<Conn, String> {
        let _ = s.set_nodelay(true);
        let w = s.try_clone().map_err(|e| e.to_string())?;
        let c = s.try_clone().map_err(|e| e.to_string())?;
        Ok(Conn {
            reader: Box::new(s),
            writer: Box::new(w),
            close: Box::new(move || {
                let _ = c.shutdown(Shutdown::Both);
            }),
        })
    }

    fn channel(ch: datalink::Channel) -> Conn {
        let (r, w, closer, _) = crate::link_io::split(ch);
        Conn {
            reader: Box::new(r),
            writer: Box::new(w),
            close: Box::new(move || closer.close()),
        }
    }
}

pub struct Sideband {
    reader: Option<Box<dyn Read + Send>>,
    close: Option<Arc<dyn Fn() + Send + Sync>>,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Default for Sideband {
    fn default() -> Self {
        let shared = Shared::default();
        shared.ping.min_rtt_us.store(-1, Ordering::Relaxed);
        shared.ping.last_rtt_us.store(-1, Ordering::Relaxed);
        Self {
            reader: None,
            close: None,
            shared: Arc::new(shared),
            threads: Vec::new(),
        }
    }
}

impl Sideband {
    /// A socket to the sideband (loopback tests).
    pub fn handshake(&mut self, s: TcpStream, timeout_ms: u64) -> Result<Hello, String> {
        let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let conn = Conn::socket(s.try_clone().map_err(|e| e.to_string())?)?;
        let r = self.handshake_conn(conn);
        let _ = s.set_read_timeout(None);
        r
    }

    fn handshake_conn(&mut self, mut conn: Conn) -> Result<Hello, String> {
        let close: Arc<dyn Fn() + Send + Sync> = Arc::from(std::mem::replace(&mut conn.close, Box::new(|| {})));
        let mut buf = [0u8; wire::MAX_MESSAGE];
        let r = read_message(&mut conn.reader, &mut buf);
        self.close = Some(close);
        self.reader = Some(conn.reader);
        *self.shared.send.lock().unwrap() = Some(conn.writer);
        parse_first(r, &buf)
    }

    /// The sideband channel from the data link; the phone sends Hello as soon as it is open.
    /// The codec follows the channel's class as the layer reports it: Opus on low class
    /// (Bluetooth), PCM otherwise (lowest latency where the bandwidth is there).
    pub fn handshake_channel(&mut self, ch: datalink::Channel, timeout_ms: u64) -> Result<Hello, String> {
        self.request_codec(ch)?;
        self.read_hello(timeout_ms)
    }

    /// First half of `handshake_channel`: sends the codec request without waiting for Hello (the
    /// phone reads it whenever it gets to it), so the caller can open the audio channel while
    /// Hello is on its way and the phone already knows the codec when audio starts.
    pub fn request_codec(&mut self, ch: datalink::Channel) -> Result<(), String> {
        let low = ch.transport.kind.class() == datalink::Class::Low;
        let mut conn = Conn::channel(ch);
        let close: Arc<dyn Fn() + Send + Sync> = Arc::from(std::mem::replace(&mut conn.close, Box::new(|| {})));
        self.close = Some(close);
        self.reader = Some(conn.reader);
        *self.shared.send.lock().unwrap() = Some(conn.writer);
        let want = if low { wire::CODEC_OPUS } else { wire::CODEC_PCM };
        let req = wire::codec_request(
            wire::CAPS_OPUS,
            want,
            OPUS_BITRATE.load(Ordering::Relaxed),
            OPUS_FRAME_48K.load(Ordering::Relaxed),
        );
        if !send_raw(&self.shared, &req) {
            return Err("sideband closed while sending the codec request".into());
        }
        Ok(())
    }

    /// Second half of `handshake_channel`: Hello within `timeout_ms`.
    pub fn read_hello(&mut self, timeout_ms: u64) -> Result<Hello, String> {
        let Some(mut reader) = self.reader.take() else {
            return Err("sideband not open".into());
        };
        let close = self.close.clone().unwrap_or_else(|| Arc::new(|| {}));
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let t = Duration::from_millis(timeout_ms);
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(t) {
                close();
            }
        });
        let mut buf = [0u8; wire::MAX_MESSAGE];
        let r = read_message(&mut reader, &mut buf);
        drop(done);
        self.reader = Some(reader);
        parse_first(r, &buf)
    }

    pub fn start(&mut self, clock: Arc<ClockEstimate>) {
        let Some(rs) = self.reader.take() else { return };
        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.dead.store(false, Ordering::SeqCst);
        let sh = self.shared.clone();
        self.threads
            .push(std::thread::spawn(move || recv_loop(sh, rs, clock)));
        let sh = self.shared.clone();
        self.threads.push(std::thread::spawn(move || ping_loop(sh)));
    }

    /// Called when the sideband dies on its own (closed, moved, protocol error).
    pub fn set_on_dead(&self, f: Option<crate::ingest::OnEnd>) {
        *self.shared.on_dead.lock().unwrap_or_else(|e| e.into_inner()) = f;
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        drop(self.shared.nap.0.lock().unwrap_or_else(|e| e.into_inner()));
        self.shared.nap.1.notify_all();
        if let Some(c) = self.close.take() {
            c();
        }
        self.reader = None;
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        *self.shared.send.lock().unwrap() = None;
    }

    pub fn connected(&self) -> bool {
        self.close.is_some() && !self.shared.dead.load(Ordering::SeqCst)
    }

    pub fn latest_format(&self) -> Option<StreamInfo> {
        if self.shared.format_changes.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some(*self.shared.last_format.read().unwrap())
    }

    pub fn latest_stats(&self) -> Option<wire::Stats> {
        if self.shared.stats_messages.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some(*self.shared.last_stats.read().unwrap())
    }

    pub fn ping(&self) -> &PingStats {
        &self.shared.ping
    }
}

impl Drop for Sideband {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Hello as the first sideband message.
fn parse_first(r: Msg, buf: &[u8; wire::MAX_MESSAGE]) -> Result<Hello, String> {
    let (n, ty) = match r {
        Msg::Eof => {
            return Err("sideband closed or timed out before Hello".into());
        }
        Msg::Bad => {
            return Err("sideband protocol error: impossible msgLen in first message".into());
        }
        Msg::Ok(n, ty) => (n, ty),
    };
    let mut hello = Hello::default();
    if ty != wire::HELLO || !wire::parse_hello(&buf[..n], &mut hello) {
        return Err(format!(
            "sideband: first message is type {ty} ({n} bytes), expected Hello"
        ));
    }
    if hello.info.protocol_version != wire::PROTOCOL_VERSION {
        crate::log_warn!(
            "sideband protocol version {} (this receiver implements version {})",
            hello.info.protocol_version,
            wire::PROTOCOL_VERSION
        );
    }
    Ok(hello)
}

fn send_raw(sh: &Shared, p: &[u8]) -> bool {
    let mut g = sh.send.lock().unwrap();
    let ok = match g.as_mut() {
        Some(s) => s.write_all(p).is_ok(),
        None => false,
    };
    if !ok {
        sh.mark_dead();
    }
    ok
}

fn recv_loop(sh: Arc<Shared>, mut s: Box<dyn Read + Send>, clock: Arc<ClockEstimate>) {
    let _w = crate::console::WorkerGuard;
    // the pong's t4 must be stamped promptly
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut buf = [0u8; wire::MAX_MESSAGE];
    let mut filt = MinRttFilter::default();
    while !sh.stop.load(Ordering::SeqCst) {
        let r = read_message(&mut s, &mut buf);
        let t4 = now_us();
        let (n, ty) = match r {
            Msg::Ok(n, ty) => (n, ty),
            Msg::Bad => {
                crate::log_error!(
                    "sideband protocol error (impossible msgLen); closing the sideband"
                );
                sh.mark_dead();
                break;
            }
            Msg::Eof => {
                sh.mark_dead();
                break;
            }
        };
        match ty {
            wire::CLOCK_PONG if n >= wire::PONG_SIZE => {
                let t1 = wire::get64(&buf[16..]) as i64;
                let t2 = wire::get64(&buf[24..]) as i64;
                let t3 = wire::get64(&buf[32..]) as i64;
                let cs = ntp_sample(t1, t2, t3, t4 as i64);
                if cs.rtt_us >= 0 {
                    filt.add(cs);
                    if let Some(best) = filt.best() {
                        clock.offset_us.store(best.offset_us, Ordering::SeqCst);
                        clock.rtt_us.store(best.rtt_us, Ordering::SeqCst);
                        clock.samples.fetch_add(1, Ordering::SeqCst);
                    }
                    sh.ping.count.fetch_add(1, Ordering::SeqCst);
                    sh.ping.last_rtt_us.store(cs.rtt_us, Ordering::SeqCst);
                    let mn = sh.ping.min_rtt_us.load(Ordering::SeqCst);
                    if mn < 0 || cs.rtt_us < mn {
                        sh.ping.min_rtt_us.store(cs.rtt_us, Ordering::SeqCst);
                    }
                }
            }
            wire::FORMAT_CHANGE if n >= wire::FORMAT_CHANGE_SIZE => {
                *sh.last_format.write().unwrap() = wire::read_info(&buf[..n]);
                sh.format_changes.fetch_add(1, Ordering::Release);
            }
            wire::STATS => {
                let mut st = wire::Stats::default();
                if wire::parse_stats(&buf[..n], &mut st) {
                    *sh.last_stats.write().unwrap() = st;
                    sh.stats_messages.fetch_add(1, Ordering::Release);
                }
            }
            _ => {} // Hello repeats and unknown types are skipped by length
        }
    }
}

/// A burst of 8 pings every 2 s.
fn ping_loop(sh: Arc<Shared>) {
    let _w = crate::console::WorkerGuard;
    let mut next_burst = 0u64;
    let mut seq = 0u32;
    while !sh.stop.load(Ordering::SeqCst) && !sh.dead.load(Ordering::SeqCst) {
        if qpc() >= next_burst {
            for _ in 0..8 {
                if sh.stop.load(Ordering::SeqCst) {
                    break;
                }
                let mut m = [0u8; wire::PING_SIZE];
                seq += 1;
                wire::clock_ping(&mut m, seq, now_us());
                if !send_raw(&sh, &m) || sh.nap(Duration::from_millis(15)) {
                    break;
                }
            }
            next_burst = qpc() + us_to_ticks(2e6) as u64;
        }
        if sh.nap(Duration::from_millis(20)) {
            break;
        }
    }
}
