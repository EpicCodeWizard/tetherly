//! Host-only latency benches for the microphone cells (latency pass 2026-12).
//!
//! cargo test -p tetherly-tests --release --features microphone --test latency_microphone -- --ignored --nocapture --test-threads 1
//!
//! Every bench runs against the data link's fake phone (`datalink::testing::FakePhone`, transport
//! `wifi:loopback`), so the PC side is the real link, channel, receive thread, decoder and shared
//! ring. The phone is played by this process on the same clock, so its timestamps need no clock
//! sync. Lines are `MIC <name>: n=.. p50=.. p95=.. p99=.. max=.. us`.
//!
//! - `fake_phone_pcm`: PCM packets (the wired and Wi-Fi codec), frame ready on the phone to
//!   published in the shared ring.
//! - `fake_phone_opus`: Opus low delay (the Bluetooth-class codec), frame ready (before encode)
//!   to published, so phone encode + link + decode + publish.
//! - `opus_codec_cost`: encode and decode per frame, plus the algorithmic delay.
//! - `start_and_reconnect`: `api::run` start to the first published frame, and link back up after
//!   `moved` to the first published frame of the reopened stream.
//!
//! Environment: TETHERLY_MIC_BENCH_SECONDS (10) per streaming bench, TETHERLY_MIC_BENCH_ROUNDS (10)
//! for start and reconnect, TETHERLY_MIC_PCM_FRAMES (128 per packet).

use std::ffi::c_int;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use datalink::testing::{Accepted, FakePhone};
use datalink::{Link, Priority};
use microphone_windows::frame_types::{ClockEstimate, PacketRing};
use microphone_windows::ipc::{self, RegionHeader};
use microphone_windows::options::Options;
use microphone_windows::publisher::Publisher;
use microphone_windows::qpc::{qpc, ticks_to_us};
use microphone_windows::wire;
use tetherly_tests::microphone::common;

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn now_us() -> u64 {
    ticks_to_us(qpc() as i64) as u64
}

fn report(name: &str, v: &mut [f64]) {
    if v.is_empty() {
        println!("MIC {name}: no samples");
        return;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    println!(
        "MIC {name}: n={} p50={:.1} p95={:.1} p99={:.1} max={:.1} us",
        v.len(),
        q(0.50),
        q(0.95),
        q(0.99),
        v[v.len() - 1]
    );
}

// ---- libopus (compiled into microphone-ios from the phone's COpus) ----

#[allow(non_camel_case_types)]
type opus_ptr = *mut std::ffi::c_void;

unsafe extern "C" {
    fn opus_encoder_create(fs: i32, channels: c_int, application: c_int, error: *mut c_int) -> opus_ptr;
    fn opus_encoder_ctl(st: opus_ptr, request: c_int, ...) -> c_int;
    fn opus_encode_float(st: opus_ptr, pcm: *const f32, frame_size: c_int, data: *mut u8, max: i32) -> i32;
    fn opus_encoder_destroy(st: opus_ptr);
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> opus_ptr;
    fn opus_decode_float(st: opus_ptr, data: *const u8, len: i32, pcm: *mut f32, frame_size: c_int, fec: c_int) -> c_int;
    fn opus_decoder_ctl(st: opus_ptr, request: c_int, ...) -> c_int;
    fn opus_decoder_destroy(st: opus_ptr);
}

const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE: c_int = 4002;
const OPUS_SET_VBR: c_int = 4006;
const OPUS_SET_COMPLEXITY: c_int = 4010;
const OPUS_SET_INBAND_FEC: c_int = 4012;
const OPUS_SET_PACKET_LOSS_PERC: c_int = 4014;
const OPUS_SET_DTX: c_int = 4016;
const OPUS_GET_LOOKAHEAD: c_int = 4027;

/// The phone's encoder exactly as cm_opus_init sets it up (CMicWire/cm_opus.c).
struct Enc(opus_ptr);

impl Enc {
    fn phone(bitrate: i32, complexity: i32) -> Enc {
        let mut err = 0;
        let e = unsafe { opus_encoder_create(48000, 1, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &mut err) };
        assert!(err == 0 && !e.is_null(), "opus_encoder_create {err}");
        unsafe {
            opus_encoder_ctl(e, OPUS_SET_BITRATE, bitrate);
            opus_encoder_ctl(e, OPUS_SET_VBR, 0 as c_int);
            opus_encoder_ctl(e, OPUS_SET_INBAND_FEC, 0 as c_int);
            opus_encoder_ctl(e, OPUS_SET_DTX, 0 as c_int);
            opus_encoder_ctl(e, OPUS_SET_PACKET_LOSS_PERC, 0 as c_int);
            opus_encoder_ctl(e, OPUS_SET_COMPLEXITY, complexity);
        }
        Enc(e)
    }
    fn lookahead(&self) -> i32 {
        let mut v: i32 = 0;
        unsafe { opus_encoder_ctl(self.0, OPUS_GET_LOOKAHEAD, &mut v as *mut i32) };
        v
    }
    fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> usize {
        let n = unsafe { opus_encode_float(self.0, pcm.as_ptr(), pcm.len() as c_int, out.as_mut_ptr(), out.len() as i32) };
        assert!(n > 0, "opus_encode_float {n}");
        n as usize
    }
}

impl Drop for Enc {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) }
    }
}

struct Dec(opus_ptr);

impl Dec {
    fn new() -> Dec {
        let mut err = 0;
        let d = unsafe { opus_decoder_create(48000, 1, &mut err) };
        assert!(err == 0 && !d.is_null());
        Dec(d)
    }
    fn lookahead(&self) -> i32 {
        let mut v: i32 = 0;
        unsafe { opus_decoder_ctl(self.0, OPUS_GET_LOOKAHEAD, &mut v as *mut i32) };
        v
    }
}

impl Drop for Dec {
    fn drop(&mut self) {
        unsafe { opus_decoder_destroy(self.0) }
    }
}

/// Speech-like test signal: two tones and a little noise.
struct Signal {
    n: u64,
    rng: u32,
}

impl Signal {
    fn new() -> Signal {
        Signal { n: 0, rng: 0x1234_5678 }
    }
    fn fill(&mut self, out: &mut [f32]) {
        for v in out {
            let t = self.n as f64 / 48000.0;
            self.rng = self.rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (self.rng >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
            *v = (0.2 * (std::f64::consts::TAU * 220.0 * t).sin() + 0.1 * (std::f64::consts::TAU * 1370.0 * t).sin())
                as f32
                + 0.02 * noise;
            self.n += 1;
        }
    }
}

// ---- the receive side under test: the real ingest and ring, with each publish recorded ----

/// The real publisher; also records publish minus the frame's phone timestamp.
struct Rec {
    publ: Publisher,
    lat_us: Mutex<Vec<f64>>,
    published: std::sync::atomic::AtomicU64,
}

impl microphone_ios::ingest::Sink for Rec {
    fn set_format(&self, sample_rate: u32, channels: u32) {
        self.publ.set_format(sample_rate, channels)
    }
    fn set_streaming(&self, on: bool) {
        self.publ.set_streaming(on)
    }
    fn write(&self, frames: &[f32], n: u32, seq: u32, recv_qpc: u64, capture_qpc: i64) -> u64 {
        let p = self.publ.write(frames, n, seq, recv_qpc, capture_qpc);
        if capture_qpc > 0 {
            self.lat_us.lock().unwrap().push(ticks_to_us(p as i64 - capture_qpc));
        }
        self.published.fetch_add(n as u64, Ordering::Relaxed);
        p
    }
}

/// Opens the realtime "microphone" channel from the PC and returns both ends.
fn open_audio(svc: &mut datalink::testing::Service) -> (datalink::Channel, Accepted) {
    let opener = std::thread::spawn(|| Link::global().open(microphone_windows::app::SERVICE, Priority::Realtime));
    let a = svc.accept(Duration::from_secs(5)).expect("the fake phone saw no open");
    let ch = opener.join().unwrap().expect("open");
    assert_eq!(a.priority, Priority::Realtime);
    (ch, a)
}

enum Codec {
    Pcm { frames: u32 },
    Opus { frame: usize, bitrate: i32 },
}

/// Streams `secs` of audio from the fake phone at real time into the real ingest; returns the
/// per-packet (frame ready on the phone -> published) latencies and the phone-side encode times.
fn stream(codec: Codec, secs: f64) -> (Vec<f64>, Vec<f64>) {
    let phone = FakePhone::start().unwrap();
    let _p = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve(microphone_windows::app::SERVICE);
    let (ch, acc) = open_audio(&mut svc);

    let rec = Arc::new(Rec {
        publ: Publisher::create().unwrap(),
        lat_us: Mutex::new(Vec::with_capacity(400_000)),
        published: Default::default(),
    });
    rec.publ.set_name("Latency bench");
    let clock = Arc::new(ClockEstimate::default());
    // the fake phone runs on this PC's clock
    clock.offset_us.store(0, Ordering::SeqCst);
    clock.rtt_us.store(0, Ordering::SeqCst);
    let o = Options { amds_boost: false, ..Options::default() };
    let mut ing = microphone_ios::ingest::Ingest::new(&o, rec.clone(), Arc::<PacketRing>::from(PacketRing::boxed()), clock);
    assert!(ing.start_channel(ch));

    let mut io = acc.into_blocking();
    let mut enc_us = Vec::new();
    let mut sig = Signal::new();
    let start = Instant::now();
    let mut sent_frames = 0u64;
    let mut seq = 1u32;
    let mut pkt = vec![0u8; (wire::HEADER_SIZE + wire::MAX_PAYLOAD) as usize];
    match codec {
        Codec::Pcm { frames } => {
            let mut pcm = vec![0f32; frames as usize];
            while start.elapsed().as_secs_f64() < secs {
                // the buffer's last sample exists once its period has passed
                sent_frames += frames as u64;
                sleep_until(start + Duration::from_secs_f64(sent_frames as f64 / 48000.0));
                sig.fill(&mut pcm);
                let ready = now_us();
                let p = wire::Packet {
                    flags: if seq == 1 { wire::FORMAT_CHANGED } else { 0 },
                    seq,
                    frames,
                    sample_rate: 48000,
                    channels: 1,
                    format: wire::F32,
                    payload_bytes: frames * 4,
                    capture_us: ready,
                    callback_us: ready,
                    send_us: ready,
                    ..Default::default()
                };
                wire::write_header(&mut pkt, &p);
                for (i, v) in pcm.iter().enumerate() {
                    pkt[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                io.write_all(&pkt[..64 + frames as usize * 4]).unwrap();
                seq += 1;
            }
        }
        Codec::Opus { frame, bitrate } => {
            let mut enc = Enc::phone(bitrate, 5);
            let mut pcm = vec![0f32; frame];
            while start.elapsed().as_secs_f64() < secs {
                sent_frames += frame as u64;
                sleep_until(start + Duration::from_secs_f64(sent_frames as f64 / 48000.0));
                sig.fill(&mut pcm);
                let ready = now_us();
                let t = Instant::now();
                let n = enc.encode(&pcm, &mut pkt[16..16 + wire::OPUS_MAX_PAYLOAD as usize]);
                enc_us.push(t.elapsed().as_secs_f64() * 1e6);
                let p = wire::Packet {
                    flags: if seq == 1 { wire::FORMAT_CHANGED } else { 0 },
                    payload_bytes: n as u32,
                    seq,
                    capture_us: ready,
                    ..Default::default()
                };
                wire::write_opus_header(&mut pkt, &p);
                io.write_all(&pkt[..16 + n]).unwrap();
                seq += 1;
            }
        }
    }
    // let the last packets land
    let want = sent_frames;
    let until = Instant::now() + Duration::from_secs(2);
    while rec.published.load(Ordering::Relaxed) < want && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    ing.stop();
    drop(io);
    phone.unserve(microphone_windows::app::SERVICE);
    let mut lat = std::mem::take(&mut *rec.lat_us.lock().unwrap());
    // the first packets pay one-time costs (thread start, page faults)
    let skip = lat.len().min(50);
    lat.drain(..skip);
    (lat, enc_us)
}

/// High-resolution sleep (std uses a high-resolution waitable timer), then a short spin.
fn sleep_until(t: Instant) {
    let now = Instant::now();
    if t > now + Duration::from_micros(1500) {
        std::thread::sleep(t - now - Duration::from_micros(1000));
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

#[test]
#[ignore]
fn fake_phone_pcm() {
    let _g = common::section();
    let secs = env("TETHERLY_MIC_BENCH_SECONDS", 10.0);
    let frames = env("TETHERLY_MIC_PCM_FRAMES", 128u32);
    let (mut lat, _) = stream(Codec::Pcm { frames }, secs);
    report(&format!("pcm f32 {frames}-frame packets, phone frame ready -> published (wired/wifi codec)"), &mut lat);
    assert!(lat.len() as f64 > secs * 48000.0 / frames as f64 * 0.9, "packets missing: {}", lat.len());
}

#[test]
#[ignore]
fn fake_phone_opus() {
    let _g = common::section();
    let secs = env("TETHERLY_MIC_BENCH_SECONDS", 10.0);
    for (frame, label) in [(240usize, "5 ms (default)"), (120, "2.5 ms")] {
        let (mut lat, mut enc) = stream(Codec::Opus { frame, bitrate: 48000 }, secs);
        let n = lat.len();
        report(&format!("opus {label} frames 48 kbit/s, phone frame ready -> published (bluetooth codec, encode+link+decode)"), &mut lat);
        report(&format!("opus {label} encode on the fake phone (PC CPU)"), &mut enc);
        assert!(n as f64 > secs * 48000.0 / frame as f64 * 0.9, "packets missing: {n}");
    }
}

#[test]
#[ignore]
fn opus_codec_cost() {
    let n = 20_000;
    for (frame, label) in [(240usize, "5 ms"), (120, "2.5 ms")] {
        for complexity in [5, 10] {
            let mut enc = Enc::phone(48000, complexity);
            let dec = Dec::new();
            let mut sig = Signal::new();
            let mut pcm = vec![0f32; frame];
            let mut out = vec![0f32; 5760];
            let mut pkt = [0u8; 1275];
            let (mut e_us, mut d_us) = (Vec::with_capacity(n), Vec::with_capacity(n));
            for _ in 0..n {
                sig.fill(&mut pcm);
                let t = Instant::now();
                let len = enc.encode(&pcm, &mut pkt);
                e_us.push(t.elapsed().as_secs_f64() * 1e6);
                let t = Instant::now();
                let got = unsafe { opus_decode_float(dec.0, pkt.as_ptr(), len as i32, out.as_mut_ptr(), 5760, 0) };
                d_us.push(t.elapsed().as_secs_f64() * 1e6);
                assert_eq!(got as usize, frame);
            }
            report(&format!("opus {label} complexity {complexity} encode per frame"), &mut e_us);
            report(&format!("opus {label} complexity {complexity} decode per frame"), &mut d_us);
            if complexity == 5 {
                let la = enc.lookahead();
                println!(
                    "MIC opus {label} algorithmic delay: frame {:.2} ms + encoder lookahead {:.2} ms (decoder reports {}) = {:.2} ms",
                    frame as f64 / 48.0,
                    la as f64 / 48.0,
                    dec.lookahead(),
                    (frame as f64 + la as f64) / 48.0
                );
            }
        }
    }
}

// ---- api::run against a fake phone app: start and reconnect ----

/// The phone app's side of the "microphone" service: Hello on every sideband, audio (PCM,
/// 128 frames at real time) on every audio channel until it ends.
struct FakeApp {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// qpc of each audio channel's arrival
    audio_opened: Arc<Mutex<Vec<u64>>>,
    side_opened: Arc<Mutex<Vec<u64>>>,
}

impl FakeApp {
    fn start(mut svc: datalink::testing::Service) -> FakeApp {
        let stop = Arc::new(AtomicBool::new(false));
        let audio_opened = Arc::new(Mutex::new(Vec::new()));
        let side_opened = Arc::new(Mutex::new(Vec::new()));
        let (s2, ao, so) = (stop.clone(), audio_opened.clone(), side_opened.clone());
        let thread = std::thread::spawn(move || {
            while !s2.load(Ordering::SeqCst) {
                let Some(a) = svc.accept(Duration::from_millis(50)) else { continue };
                if a.priority == Priority::Realtime {
                    ao.lock().unwrap().push(qpc());
                    let s3 = s2.clone();
                    std::thread::spawn(move || send_audio(a, s3));
                } else {
                    so.lock().unwrap().push(qpc());
                    std::thread::spawn(move || sideband(a));
                }
            }
        });
        FakeApp { stop, thread: Some(thread), audio_opened, side_opened }
    }
}

impl Drop for FakeApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn sideband(a: Accepted) {
    let mut io = a.into_blocking();
    let info = wire::StreamInfo {
        protocol_version: wire::PROTOCOL_VERSION,
        format: wire::F32 as u16,
        sample_rate: 48000,
        channels: 1,
        io_buffer_frames: 128,
        ..Default::default()
    };
    if io.write_all(&wire::hello(&info, "Bench iPhone", "Microphone")).is_err() {
        return;
    }
    // drain the codec request and the clock pings until the PC closes it
    let mut b = [0u8; 4096];
    while matches!(io.read(&mut b), Ok(n) if n > 0) {}
}

fn send_audio(a: Accepted, stop: Arc<AtomicBool>) {
    let mut io = a.into_blocking();
    let frames = 128u32;
    let start = Instant::now();
    let mut pkt = vec![0u8; 64 + frames as usize * 4];
    let mut sent = 0u64;
    let mut seq = 1u32;
    while !stop.load(Ordering::SeqCst) {
        let now = now_us();
        let p = wire::Packet {
            flags: if seq == 1 { wire::FORMAT_CHANGED } else { 0 },
            seq,
            frames,
            sample_rate: 48000,
            channels: 1,
            format: wire::F32,
            payload_bytes: frames * 4,
            capture_us: now,
            callback_us: now,
            send_us: now,
            ..Default::default()
        };
        wire::write_header(&mut pkt, &p);
        if io.write_all(&pkt).is_err() {
            return;
        }
        seq += 1;
        sent += frames as u64;
        sleep_until(start + Duration::from_secs_f64(sent as f64 / 48000.0));
    }
}

/// The section `api::run` publishes into, mapped read-only by name.
struct Section {
    base: *const u8,
}

impl Section {
    fn open() -> Option<Section> {
        use windows_mic::Win32::System::Memory::{FILE_MAP_READ, MapViewOfFile, OpenFileMappingW};
        let n: Vec<u16> = ipc::SECTION_NAME.encode_utf16().chain([0]).collect();
        let h = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, windows_mic::core::PCWSTR(n.as_ptr())) }.ok()?;
        let v = unsafe { MapViewOfFile(h, FILE_MAP_READ, 0, 0, 0) };
        // the mapping keeps the section alive while mapped; the handle is not needed
        unsafe {
            let _ = windows_mic::Win32::Foundation::CloseHandle(h);
        }
        (!v.Value.is_null() && unsafe { ipc::valid_region(v.Value as *const u8) }).then_some(Section { base: v.Value as *const u8 })
    }
    fn header(&self) -> &RegionHeader {
        unsafe { &*(self.base as *const RegionHeader) }
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_mic::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.base as *mut _ });
        }
    }
}

/// Waits for the packet log to move past `head` with a packet published after `after`; its
/// publish qpc.
fn first_publish_after(sec: &Section, head: u32, after: u64, timeout: Duration) -> Option<u64> {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        let h = sec.header();
        let ph = h.packet_head.load(Ordering::Acquire);
        let mut i = head;
        while i != ph {
            let e = h.packet(i);
            if e.published_qpc > after {
                return Some(e.published_qpc);
            }
            i = i.wrapping_add(1);
        }
        std::thread::yield_now();
    }
    None
}

#[derive(Default)]
struct Cap;

impl tetherly_windows::Host for Cap {
    fn log(&self, _s: tetherly_windows::Stream, _line: &str) {}
    fn ready(&self, _detail: &str) {}
}

#[test]
#[ignore]
fn start_and_reconnect() {
    use microphone_windows::api::{self, Mics};
    let _g = common::section();
    let rounds = env("TETHERLY_MIC_BENCH_ROUNDS", 10usize);
    let phone = FakePhone::start().unwrap();
    let _p = phone.lock();
    phone.plug().unwrap();
    let app = FakeApp::start(phone.serve(microphone_windows::app::SERVICE));
    let opts = || api::Options { mics: Mics::None, amds_boost: false, usbip_attach: false, ..Default::default() };

    let (mut start_us, mut side_us, mut audio_us) = (Vec::new(), Vec::new(), Vec::new());
    let (mut moved_us, mut reopen_us) = (Vec::new(), Vec::new());
    for _ in 0..rounds {
        let (ctx, ctl) = tetherly_windows::Ctx::new(Arc::new(Cap));
        let (s0, a0) = (app.side_opened.lock().unwrap().len(), app.audio_opened.lock().unwrap().len());
        let t0 = qpc();
        let t = std::thread::spawn(move || api::run(opts(), ctx));
        // the section exists once run created its publisher
        let sec = loop {
            if let Some(s) = Section::open() {
                break s;
            }
            assert!(!t.is_finished(), "run returned");
            std::thread::yield_now();
        };
        let first = first_publish_after(&sec, sec.header().packet_head.load(Ordering::Acquire), t0, Duration::from_secs(10))
            .expect("no audio published after start");
        start_us.push(ticks_to_us((first - t0) as i64));
        if let Some(&s) = app.side_opened.lock().unwrap().get(s0) {
            side_us.push(ticks_to_us((s - t0) as i64));
        }
        if let Some(&a) = app.audio_opened.lock().unwrap().get(a0) {
            audio_us.push(ticks_to_us((a - t0) as i64));
        }
        // stream a moment, then the transport goes away (`moved`) and comes back
        std::thread::sleep(Duration::from_millis(300));
        let head = sec.header().packet_head.load(Ordering::Acquire);
        let u0 = qpc();
        phone.unplug();
        let u1 = qpc();
        moved_us.push(ticks_to_us((u1 - u0) as i64));
        std::thread::sleep(Duration::from_millis(200));
        let head2 = sec.header().packet_head.load(Ordering::Acquire);
        phone.plug().unwrap();
        let up = qpc();
        let again = first_publish_after(&sec, head2.max(head), up, Duration::from_secs(10))
            .expect("no audio published after the link came back");
        reopen_us.push(ticks_to_us((again - up) as i64));
        ctl.stop.stop();
        assert_eq!(t.join().unwrap(), 0);
    }
    drop(app);
    phone.unserve(microphone_windows::app::SERVICE);
    report("mic start (api::run) -> first published frame", &mut start_us);
    report("mic start -> sideband channel at the phone", &mut side_us);
    report("mic start -> audio channel at the phone", &mut audio_us);
    report("link back up after moved -> first published frame", &mut reopen_us);
    report("(fake phone unplug until the link saw it)", &mut moved_us);
}

/// What `run` does before it opens the phone's channels, step by step (real options: both
/// microphones, the relay boost on), so the start path's fixed costs are visible.
#[test]
#[ignore]
fn start_steps() {
    use microphone_windows::{env_check, tuning};
    let _g = common::section();
    let rounds = env("TETHERLY_MIC_BENCH_ROUNDS", 10usize);
    let o = Options::default();
    let (mut env_us, mut tune_us, mut boost_us, mut publ_us) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..rounds {
        let t = Instant::now();
        env_check::check_environment(&o, false);
        env_us.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        let pt = tuning::acquire_process();
        tune_us.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        let mut b = tuning::Boosts::default();
        b.refresh(true);
        boost_us.push(t.elapsed().as_secs_f64() * 1e6);
        let t = Instant::now();
        let p = Publisher::create().unwrap();
        publ_us.push(t.elapsed().as_secs_f64() * 1e6);
        drop(p);
        drop(b);
        drop(pt);
    }
    report("start step: environment check (both microphones)", &mut env_us);
    report("start step: process tuning", &mut tune_us);
    report("start step: relay boost refresh", &mut boost_us);
    report("start step: shared ring create", &mut publ_us);
}
