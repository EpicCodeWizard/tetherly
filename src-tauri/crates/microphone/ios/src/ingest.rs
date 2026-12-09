//! The audio path in: phone packets (data link channel, socket or synthetic phone) are split, converted to float and
//! published into the shared ring on one thread, with no hand-off.

use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;

use tetherly_windows::cpu::Role;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimerEx,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

use crate::console::{EV_RECV, Ev, hot_event};
use crate::frame_types::{ClockEstimate, PacketRing, PacketTiming};
use crate::hot::raise_audio_thread;
use crate::options::Options;
use crate::pcm;
use crate::qpc::{qpc, ticks_to_us, us_to_ticks};
use crate::rng::Mt19937;
use crate::wire::{self, Packet};

/// Where the receive thread publishes each converted packet: the shared ring (the Windows side's
/// `Publisher`), written on the receive thread itself, with no hand-off.
pub trait Sink: Send + Sync + 'static {
    fn set_format(&self, sample_rate: u32, channels: u32);
    fn set_streaming(&self, on: bool);
    /// Returns the publish QPC.
    fn write(&self, frames: &[f32], n: u32, seq: u32, recv_qpc: u64, capture_qpc: i64) -> u64;
}

/// A byte source the receive thread reads. `read_by` may give up at a deadline (Ok(None)) so a
/// late Opus frame can be concealed; sources without one just block.
pub trait Source: Read {
    fn read_by(&mut self, buf: &mut [u8], _deadline: Option<Instant>) -> io::Result<Option<usize>> {
        self.read(buf).map(Some)
    }
}

impl Source for TcpStream {}

impl Source for crate::link_io::Reader {
    fn read_by(&mut self, buf: &mut [u8], deadline: Option<Instant>) -> io::Result<Option<usize>> {
        match deadline {
            Some(d) => self.read_until(buf, d),
            None => self.read(buf).map(Some),
        }
    }
}

/// The few libopus entry points ingest uses (libopus is compiled in by build.rs).
mod opus_ffi {
    use std::ffi::c_int;
    #[repr(C)]
    pub struct OpusDecoder {
        _p: [u8; 0],
    }
    pub const OPUS_OK: c_int = 0;
    pub const OPUS_RESET_STATE: c_int = 4028;
    unsafe extern "C" {
        pub fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
        pub fn opus_decode_float(
            st: *mut OpusDecoder,
            data: *const u8,
            len: i32,
            pcm: *mut f32,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;
        pub fn opus_decoder_ctl(st: *mut OpusDecoder, request: c_int, ...) -> c_int;
        pub fn opus_decoder_destroy(st: *mut OpusDecoder);
    }
}
use opus_ffi as opusic_sys;

/// Opus decoder at 48 kHz mono (libopus built from source into the exe). Allocated once per
/// stream, never per packet.
struct OpusDec(*mut opusic_sys::OpusDecoder);

// only the receive thread uses it
unsafe impl Send for OpusDec {}

impl OpusDec {
    fn new() -> Option<OpusDec> {
        let mut err = 0;
        let p = unsafe { opusic_sys::opus_decoder_create(48000, 1, &mut err) };
        (err == opusic_sys::OPUS_OK && !p.is_null()).then_some(OpusDec(p))
    }
    fn reset(&mut self) {
        unsafe {
            opusic_sys::opus_decoder_ctl(self.0, opusic_sys::OPUS_RESET_STATE);
        }
    }
    /// Samples decoded, or < 0 on a bad packet.
    fn decode(&mut self, data: &[u8], out: &mut [f32]) -> i32 {
        unsafe {
            opusic_sys::opus_decode_float(self.0, data.as_ptr(), data.len() as i32, out.as_mut_ptr(), out.len() as i32, 0)
        }
    }
    /// Packet loss concealment for exactly `out.len()` samples (a multiple of 2.5 ms).
    fn conceal(&mut self, out: &mut [f32]) -> i32 {
        unsafe {
            opusic_sys::opus_decode_float(self.0, std::ptr::null(), 0, out.as_mut_ptr(), out.len() as i32, 0)
        }
    }
}

impl Drop for OpusDec {
    fn drop(&mut self) {
        unsafe { opusic_sys::opus_decoder_destroy(self.0) }
    }
}

/// 120 ms, the largest Opus packet.
const OPUS_MAX_SAMPLES: usize = 5760;
/// Concealment stops after this much (Opus fades it to silence by then anyway); a longer gap is a
/// pause, not a late frame.
const MAX_CONCEAL_SAMPLES: usize = 4800;

#[derive(Default)]
pub struct IngestStats {
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    pub frames: AtomicU64,
    pub seq_gaps: AtomicU64,
    pub lost_packets: AtomicU64,
    pub discontinuities: AtomicU64,
    pub format_changes: AtomicU64,
    pub protocol_errors: AtomicU64,
    pub muted_packets: AtomicU64,
    pub last_packet_qpc: AtomicU64,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    pub format: AtomicU32,
    pub last_frames: AtomicU32,
    /// samples made up by Opus packet loss concealment (lost or late frames)
    pub concealed_samples: AtomicU64,
    /// decoded samples of late frames dropped because concealment already played their time
    pub late_dropped_samples: AtomicU64,
    pub opus_decode_errors: AtomicU64,
}

/// Called once when the receive thread ends on its own, so the owner reacts at once rather than
/// on its next poll.
pub type OnEnd = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Shared {
    stats: Arc<IngestStats>,
    stop: AtomicBool,
    ended: AtomicBool,
    on_end: std::sync::Mutex<Option<OnEnd>>,
}

impl Shared {
    fn end(&self) {
        self.ended.store(true, Ordering::Release);
        let f = self.on_end.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    }
}

struct Worker<P: Sink> {
    opt: Options,
    publ: Arc<P>,
    timing: Arc<PacketRing>,
    clock: Arc<ClockEstimate>,
    shared: Arc<Shared>,
    scratch: Vec<f32>,
    last_seq: u32,
    opus: Option<OpusDec>,
    plc: Vec<f32>,
    /// samples per Opus frame, from the last decoded packet
    opus_frame: usize,
    /// samples concealment played ahead of frames that have not arrived yet
    conceal_ahead: usize,
    /// when the next late frame is due (Opus stream only)
    late_deadline: Option<Instant>,
}

pub struct Ingest<P: Sink> {
    opt: Options,
    publ: Arc<P>,
    timing: Arc<PacketRing>,
    clock: Arc<ClockEstimate>,
    shared: Arc<Shared>,
    /// unblocks the receive thread's read (socket shutdown or channel close)
    closer: Option<Box<dyn FnOnce() + Send>>,
    thread: Option<JoinHandle<()>>,
}

impl<P: Sink> Ingest<P> {
    pub fn new(
        o: &Options,
        publ: Arc<P>,
        timing: Arc<PacketRing>,
        clock: Arc<ClockEstimate>,
    ) -> Self {
        Self {
            opt: o.clone(),
            publ,
            timing,
            clock,
            shared: Arc::new(Shared::default()),
            closer: None,
            thread: None,
        }
    }

    pub fn set_on_end(&self, f: Option<OnEnd>) {
        *self.shared.on_end.lock().unwrap_or_else(|e| e.into_inner()) = f;
    }

    pub fn stats(&self) -> &IngestStats {
        &self.shared.stats
    }

    pub fn stats_handle(&self) -> Arc<IngestStats> {
        self.shared.stats.clone()
    }

    fn worker(&self) -> Worker<P> {
        Worker {
            opt: self.opt.clone(),
            publ: self.publ.clone(),
            timing: self.timing.clone(),
            clock: self.clock.clone(),
            shared: self.shared.clone(),
            scratch: vec![0.0; (wire::MAX_FRAMES as usize * 8).max(OPUS_MAX_SAMPLES)],
            last_seq: 0,
            opus: None,
            plc: vec![0.0; OPUS_MAX_SAMPLES],
            opus_frame: 240,
            conceal_ahead: 0,
            late_deadline: None,
        }
    }

    /// The audio channel from the data link (the phone's realtime "microphone" channel).
    pub fn start_channel(&mut self, ch: datalink::Channel) -> bool {
        self.stop();
        let (r, w, closer, _) = crate::link_io::split(ch);
        drop(w); // the receiver never sends on the audio stream
        self.start_reader(r, Box::new(move || closer.close()))
    }

    /// A connected socket carrying the audio stream (loopback tests).
    pub fn start_socket(&mut self, s: TcpStream) -> bool {
        self.stop();
        let _ = s.set_nodelay(true);
        let _ = socket2::SockRef::from(&s).set_recv_buffer_size(256 << 10);
        let Ok(clone) = s.try_clone() else {
            return false;
        };
        self.start_reader(
            s,
            Box::new(move || {
                let _ = clone.shutdown(Shutdown::Both);
            }),
        )
    }

    fn start_reader<R: Source + Send + 'static>(
        &mut self,
        r: R,
        closer: Box<dyn FnOnce() + Send>,
    ) -> bool {
        self.closer = Some(closer);
        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.ended.store(false, Ordering::SeqCst);
        let w = self.worker();
        self.thread = std::thread::Builder::new()
            .name("receive".into())
            .spawn(move || w.socket_loop(r))
            .ok();
        self.thread.is_some()
    }

    pub fn start_synthetic(&mut self) -> bool {
        self.stop();
        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.ended.store(false, Ordering::SeqCst);
        let w = self.worker();
        self.thread = std::thread::Builder::new()
            .name("synthetic".into())
            .spawn(move || w.synthetic_loop())
            .ok();
        self.thread.is_some()
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(close) = self.closer.take() {
            close();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }
}

impl<P: Sink> Drop for Ingest<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The phone's u64 microseconds from their low 32 bits, nearest to `near` (the phone's clock now,
/// from the clock estimate). The header carries 32 bits to keep Bluetooth packets small; they wrap
/// every 71 minutes, far beyond any delay.
fn widen_us(low: u32, near: i64) -> u64 {
    let near = near.max(0) as u64;
    let mut v = (near & !0xFFFF_FFFF) | low as u64;
    if v > near + (1 << 31) {
        v = v.wrapping_sub(1 << 32);
    } else if v + (1 << 31) < near {
        v += 1 << 32;
    }
    v
}

impl<P: Sink> Worker<P> {
    fn on_packet(&mut self, p: &Packet, payload: &[u8], recv_qpc: u64) {
        let stats = self.shared.stats.clone();
        let st = &*stats;
        if p.sample_rate != st.sample_rate.load(Ordering::Relaxed)
            || p.channels as u32 != st.channels.load(Ordering::Relaxed)
        {
            self.publ.set_format(p.sample_rate, p.channels as u32);
            st.sample_rate.store(p.sample_rate, Ordering::SeqCst);
            st.channels.store(p.channels as u32, Ordering::SeqCst);
            st.format_changes.fetch_add(1, Ordering::Relaxed);
            hot_event(EV_RECV, Ev::FormatChange, p.sample_rate, p.channels as u64);
        }
        st.format.store(p.format as u32, Ordering::Relaxed);
        if p.format != wire::OPUS {
            st.last_frames.store(p.frames, Ordering::Relaxed);
        }
        let mut lost = 0u32;
        if self.last_seq != 0 && p.seq != self.last_seq.wrapping_add(1) && p.seq != 1 {
            st.seq_gaps.fetch_add(1, Ordering::Relaxed);
            if p.seq > self.last_seq {
                lost = p.seq - self.last_seq - 1;
                st.lost_packets.fetch_add(lost as u64, Ordering::Relaxed);
            }
            hot_event(EV_RECV, Ev::SeqGap, p.seq, self.last_seq as u64);
        }
        self.last_seq = p.seq;
        if p.flags & wire::DISCONTINUITY != 0 {
            st.discontinuities.fetch_add(1, Ordering::Relaxed);
            hot_event(EV_RECV, Ev::Discontinuity, p.seq, 0);
        }
        if p.flags & wire::MUTED != 0 {
            st.muted_packets.fetch_add(1, Ordering::Relaxed);
        }
        let rtt = self.clock.rtt_us.load(Ordering::Relaxed);
        let off = self.clock.offset_us.load(Ordering::Relaxed);
        let mut p = *p;
        let mut first = 0usize;
        if p.format == wire::OPUS {
            if rtt >= 0 {
                p.capture_us = widen_us(p.capture_us as u32, ticks_to_us(recv_qpc as i64) as i64 + off);
            } else {
                p.capture_us = 0;
            }
            match self.decode_opus(&p, payload, lost, recv_qpc) {
                Some((skip, n)) => {
                    first = skip;
                    p.frames = n as u32;
                    if p.capture_us != 0 {
                        p.capture_us += (skip as u64 * 1000) / 48;
                    }
                }
                None => return,
            }
            st.last_frames.store((first + p.frames as usize) as u32, Ordering::Relaxed);
            if p.frames == 0 {
                // all of it was concealed already; it still counts as the stream moving
                st.packets.fetch_add(1, Ordering::Relaxed);
                return;
            }
        } else {
            self.late_deadline = None;
            let samples = p.frames * p.channels as u32;
            pcm::to_float(payload, p.format, samples, &mut self.scratch);
        }
        let samples = p.frames * p.channels as u32;
        let p = &p;

        let capture_qpc = if rtt >= 0 && p.capture_us != 0 {
            us_to_ticks((p.capture_us as i64 - off) as f64)
        } else {
            0
        };
        let published = self.publ.write(
            &self.scratch[first..first + samples as usize],
            p.frames,
            p.seq,
            recv_qpc,
            capture_qpc,
        );

        st.packets.fetch_add(1, Ordering::Relaxed);
        st.frames.fetch_add(p.frames as u64, Ordering::Relaxed);
        let hs = if p.format == wire::OPUS { wire::OPUS_HEADER_SIZE } else { wire::HEADER_SIZE };
        st.bytes.fetch_add((hs + p.payload_bytes) as u64, Ordering::Relaxed);
        st.last_packet_qpc.store(published, Ordering::Relaxed);
        let t = PacketTiming {
            seq: p.seq,
            frames: p.frames,
            sample_rate: p.sample_rate,
            flags: p.flags,
            channels: p.channels,
            format: p.format,
            capture_us: p.capture_us,
            callback_us: p.callback_us,
            send_us: p.send_us,
            recv_qpc,
            publish_qpc: published,
            offset_us: off,
            rtt_us: rtt,
        };
        if !self.timing.push(t) {
            hot_event(EV_RECV, Ev::TelemetryRingFull, 0, 0);
        }
    }

    /// Decodes into scratch; returns (samples to skip at the start, samples to publish). Lost
    /// frames are concealed (and published) first, unless late concealment already covered them.
    fn decode_opus(&mut self, p: &Packet, payload: &[u8], lost: u32, recv_qpc: u64) -> Option<(usize, usize)> {
        if self.opus.is_none() {
            self.opus = OpusDec::new();
            if self.opus.is_none() {
                crate::log_error!("cannot create the Opus decoder");
                return None;
            }
        }
        if p.flags & wire::FORMAT_CHANGED != 0 || p.seq == 1 {
            self.opus.as_mut()?.reset();
            self.conceal_ahead = 0;
        } else if lost != 0 {
            let missing = (lost as usize * self.opus_frame).min(MAX_CONCEAL_SAMPLES);
            if self.conceal_ahead >= missing {
                self.conceal_ahead -= missing;
            } else {
                let n = missing - self.conceal_ahead;
                self.conceal_ahead = 0;
                self.conceal(n, p.seq, recv_qpc);
            }
        }
        let n = self.opus.as_mut()?.decode(payload, &mut self.scratch[..OPUS_MAX_SAMPLES]);
        if n <= 0 {
            self.shared.stats.opus_decode_errors.fetch_add(1, Ordering::Relaxed);
            let f = self.opus_frame;
            self.conceal(f, p.seq, recv_qpc);
            return Some((0, 0));
        }
        let n = n as usize;
        self.opus_frame = n;
        // concealment already played this frame's time: keep the decoder in step, drop the audio
        let skip = self.conceal_ahead.min(n);
        self.conceal_ahead -= skip;
        if skip != 0 {
            self.shared.stats.late_dropped_samples.fetch_add(skip as u64, Ordering::Relaxed);
        }
        self.late_deadline = Some(Instant::now() + Duration::from_secs_f64(self.opt.opus_late_ms.max(1.0) / 1000.0));
        Some((skip, n - skip))
    }

    /// Publishes `samples` of Opus concealment, one frame at a time.
    fn conceal(&mut self, samples: usize, seq: u32, recv_qpc: u64) {
        let Some(dec) = self.opus.as_mut() else { return };
        let frame = self.opus_frame.clamp(120, OPUS_MAX_SAMPLES);
        let mut left = samples;
        while left > 0 {
            let got = dec.conceal(&mut self.plc[..frame]);
            if got <= 0 {
                break;
            }
            let got = got as usize;
            self.publ.write(&self.plc[..got], got as u32, seq, recv_qpc, 0);
            self.shared.stats.concealed_samples.fetch_add(got as u64, Ordering::Relaxed);
            left = left.saturating_sub(got);
        }
    }

    /// No Opus frame by its deadline: conceal one frame now, again each frame period, up to
    /// MAX_CONCEAL_SAMPLES; the frames that then arrive late are decoded but not played.
    fn on_late(&mut self) {
        let frame = self.opus_frame;
        if self.conceal_ahead + frame > MAX_CONCEAL_SAMPLES {
            // a pause (call, capture stopped), not a late frame: play what comes next in full
            self.conceal_ahead = 0;
            self.late_deadline = None;
            return;
        }
        let seq = self.last_seq;
        self.conceal(frame, seq, qpc());
        self.conceal_ahead += frame;
        self.late_deadline = Some(Instant::now() + Duration::from_micros(frame as u64 * 1000 / 48));
    }

    fn socket_loop<R: Source>(mut self, mut s: R) {
        let _w = crate::console::WorkerGuard;
        let _mm = raise_audio_thread(&self.opt, Role::MicIngest, "receive");
        self.publ.set_streaming(true);
        let mut buf = vec![0u8; 256 << 10];
        let mut parser = wire::StreamParser::new();
        while !self.shared.stop.load(Ordering::Relaxed) {
            let r = s.read_by(&mut buf, self.late_deadline);
            let t = qpc();
            let n = match r {
                Ok(None) => {
                    self.on_late();
                    continue;
                }
                Ok(Some(n)) if n > 0 => n,
                Ok(Some(_)) => {
                    if !self.shared.stop.load(Ordering::SeqCst) {
                        hot_event(EV_RECV, Ev::RecvError, 0, 0);
                    }
                    break;
                }
                Err(e) => {
                    if !self.shared.stop.load(Ordering::SeqCst) {
                        hot_event(
                            EV_RECV,
                            Ev::RecvError,
                            e.raw_os_error().unwrap_or(0) as u32,
                            0,
                        );
                    }
                    break;
                }
            };
            // every packet completed by this recv() shares its timestamp
            if !parser.feed(&buf[..n], |p, payload| self.on_packet(p, payload, t)) {
                self.shared
                    .stats
                    .protocol_errors
                    .fetch_add(1, Ordering::SeqCst);
                hot_event(EV_RECV, Ev::ProtocolError, 0, 0);
                crate::log_error!("audio stream protocol error (bad packet header); reconnecting");
                break;
            }
        }
        self.publ.set_streaming(false);
        self.shared.end();
    }

    /// Packets at the phone's (drifting) clock, delayed 0..syn_jitter_ms in order, as TCP delivers.
    fn synthetic_loop(mut self) {
        let _w = crate::console::WorkerGuard;
        let _mm = raise_audio_thread(&self.opt, Role::MicIngest, "synthetic");
        self.publ.set_streaming(true);
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        let (rate, frames, ch, fmt) = (
            self.opt.syn_rate,
            self.opt.syn_frames,
            self.opt.syn_channels,
            self.opt.syn_format,
        );
        let sb = wire::sample_bytes(fmt) as usize;
        let period_us = frames as f64 * 1e6 / (rate as f64 * (1.0 + self.opt.syn_drift_ppm * 1e-6));
        let mut payload = vec![0u8; frames as usize * ch as usize * sb];
        let mut rng = Mt19937::new(12345);
        let jitter_max = self.opt.syn_jitter_ms * 1000.0;
        let start_us = ticks_to_us(qpc() as i64) + 20000.0;
        let (mut phase, mut last_arrival) = (0f64, 0f64);
        let mut sample_time = 0u64;
        #[allow(clippy::approx_constant)] // same literal as the C++ reference, so phases match
        let two_pi = 2.0 * 3.14159265358979;
        let mut seq = 1u32;
        while !self.shared.stop.load(Ordering::Relaxed) {
            let gen_us = start_us + (seq - 1) as f64 * period_us;
            let extra = if self.opt.syn_jitter_ms > 0.0 {
                rng.uniform(0.0, jitter_max)
            } else {
                0.0
            };
            let arrival = last_arrival.max(gen_us + extra);
            last_arrival = arrival;
            // sleep to just before the arrival time, then spin
            let now_us = ticks_to_us(qpc() as i64);
            if arrival - now_us > 1500.0 {
                let due = -(((arrival - now_us - 1000.0) * 10.0) as i64);
                match timer {
                    Some(t)
                        if unsafe { SetWaitableTimerEx(t, &due, 0, None, None, None, 0) }
                            .is_ok() =>
                    unsafe {
                        WaitForSingleObject(t, 1000);
                    },
                    _ => std::thread::sleep(std::time::Duration::from_micros(
                        (arrival - now_us) as u64,
                    )),
                }
            }
            while ticks_to_us(qpc() as i64) < arrival && !self.shared.stop.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            for i in 0..frames as usize {
                let v = if self.opt.syn_silent {
                    0.0f32
                } else {
                    0.1f32 * phase.sin() as f32
                };
                phase += two_pi * 440.0 / rate as f64;
                if phase > two_pi {
                    phase -= two_pi;
                }
                for c in 0..ch as usize {
                    let d = &mut payload[(i * ch as usize + c) * sb..];
                    match fmt {
                        wire::S16 => d[..2].copy_from_slice(&pcm::to_s16(v).to_le_bytes()),
                        wire::F32 => d[..4].copy_from_slice(&v.to_le_bytes()),
                        wire::S24 => {
                            let s = (v * 8388607.0) as i32;
                            d[0] = s as u8;
                            d[1] = (s >> 8) as u8;
                            d[2] = (s >> 16) as u8;
                        }
                        wire::S32 => d[..4]
                            .copy_from_slice(&((v as f64 * 2147483647.0) as i32).to_le_bytes()),
                        _ => {}
                    }
                }
            }
            // the synthetic phone's clock is this PC's QPC; capture is one buffer before the callback
            let p = Packet {
                flags: if seq == 1 { wire::FORMAT_CHANGED } else { 0 },
                seq,
                frames,
                sample_rate: rate,
                channels: ch as u8,
                format: fmt,
                payload_bytes: payload.len() as u32,
                sample_time,
                callback_us: gen_us as u64,
                capture_us: (gen_us - frames as f64 * 1e6 / rate as f64) as u64,
                send_us: gen_us as u64 + 20,
            };
            sample_time += frames as u64;
            let payload_copy = std::mem::take(&mut payload);
            self.on_packet(&p, &payload_copy, qpc());
            payload = payload_copy;
            seq = seq.wrapping_add(1);
        }
        if let Some(t) = timer {
            unsafe {
                let _ = CloseHandle(t);
            }
        }
        self.publ.set_streaming(false);
        self.shared.end();
    }
}
