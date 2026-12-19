//! Host-only latency benches for the screen cells (latency pass 2026-12). Every bench is
//! ignored; run them one at a time on a quiet machine:
//!
//! cargo test -p tetherly-tests --release --features mirror,airplay --test latency_screen -- --ignored --nocapture --test-threads 1
//!
//! - `airplay_video`: a fake phone on 127.0.0.1 sends a 1080p60 H.264 recording at 60 fps through
//!   the real receiver (decrypt, Annex B, decoder, presenter on its own thread, offscreen) and
//!   the presenter's trace gives last byte to Present. Burst writes, and writes paced like a
//!   100 Mbit/s Wi-Fi link (TETHERLY_SCREEN_WIRE_MBPS).
//! - `airplay_video_startup`: codec packet sent to first picture presented, five sessions.
//! - `airplay_audio`: PCM (and AAC-ELD) RTP over UDP into the receiver and the real low-latency
//!   output: packet sent to decoded, audio buffered between the ring and the device, and a quiet
//!   1 ms marker timed back through loopback capture (packet sent to mixed by the engine).
//! - `mirror_audio`: the mirror's output (`AudioOut`, the cable's 48 kHz PCM) the same way.
//!
//! The marker benches play -40 dBFS clicks on the default output and skip the loopback part when
//! other audio is playing. Env: TETHERLY_SCREEN_FRAMES (600), TETHERLY_SCREEN_AUDIO_SECS (8),
//! TETHERLY_SCREEN_AUDIO_FRAMES (480, the mirror's packet size).

use std::io::Write;
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use airplay_windows::protocol::mirror::{CodecConfig, StreamFormat, build};
use airplay_windows::protocol::{keys, plistv};
use airplay_windows::server::{self, Event, FrameInfo, VideoFactory, VideoSink};
use airplay_windows::video::{GpuVideo, VideoOptions};
use plist::Value;
use screen_mirror_windows::audio_cushion::now_us;
use screen_mirror_windows::audio_probe::Loopback;
use screen_mirror_windows::frame::FrameRecord;
use tetherly_tests::airplay::*;
use tetherly_windows::qpc::{freq, qpc};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn qpc_us(a: u64, b: u64) -> f64 {
    (b as f64 - a as f64) * 1e6 / freq() as f64
}

/// One labelled line: p50/p95/p99/max in microseconds.
fn report(label: &str, v: &mut [f64]) {
    if v.is_empty() {
        println!("{label}: no samples");
        return;
    }
    v.sort_by(f64::total_cmp);
    let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    println!("{label}: n {} p50 {:.0} p95 {:.0} p99 {:.0} max {:.0} us", v.len(), p(0.5), p(0.95), p(0.99), v[v.len() - 1]);
}

/// Sleeps most of the way, spins the rest.
fn wait_until(t: Instant) {
    let now = Instant::now();
    if t > now + Duration::from_millis(2) {
        std::thread::sleep(t - now - Duration::from_millis(1));
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

fn int(v: i64) -> Value {
    Value::Integer(v.into())
}

/// fp-setup and SETUP #1 with recorded FairPlay; the session key the phone would hold.
fn handshake(c: &mut Rtsp) -> [u8; 16] {
    let (keymsg, ekey, aes) = fairplay_vectors().swap_remove(0);
    c.call("POST", "/fp-setup", "application/octet-stream", vec![0x46, 0x50, 0x4c, 0x59, 3, 1, 1, 0, 0, 0, 0, 4, 2, 0, keymsg[12], 0xbb]);
    c.call("POST", "/fp-setup", "application/octet-stream", keymsg);
    c.plist("SETUP", "rtsp://127.0.0.1/1", plistv::dict(vec![("ekey", Value::Data(ekey)), ("eiv", Value::Data(vec![3; 16]))]));
    keys::session_key(&aes, None)
}

/// Runs a loopback receiver; `f` gets the RTSP port.
fn with_receiver(video: VideoFactory, audio: Option<airplay_windows::audio::AudioFactory>, f: impl FnOnce(u16)) {
    let cfg = loopback_config();
    let stop = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<Event>();
    let tx = Mutex::new(tx);
    std::thread::scope(|s| {
        let server = s.spawn(|| {
            let ev = |e: Event| {
                let _ = tx.lock().unwrap().send(e);
            };
            server::run(&cfg, &stop, video, audio, &ev)
        });
        let port = loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("receiver did not start") {
                Event::Listening { rtsp_port } => break rtsp_port,
                _ => continue,
            }
        };
        f(port);
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    });
}

// ---------------------------------------------------------------------------------------------
// AirPlay video

#[derive(Default)]
struct VideoOut {
    recs: Vec<FrameRecord>,
    frames: u64,
    done: bool,
}

/// GpuVideo with the production present thread; collects the presenter's trace.
struct Probe {
    v: GpuVideo,
    out: Arc<Mutex<VideoOut>>,
    recs: Vec<FrameRecord>,
}

impl VideoSink for Probe {
    fn prepare(&mut self) {
        self.v.prepare();
    }
    fn codec(&mut self, cfg: &CodecConfig, fmt: StreamFormat) -> Result<(), String> {
        self.v.codec(cfg, fmt)
    }
    fn frame(&mut self, annexb: &[u8], starts: &[u32], info: &FrameInfo) {
        self.v.frame(annexb, starts, info);
        let recs = &mut self.recs;
        self.v.drain_trace(|r| recs.push(r));
        let mut o = self.out.lock().unwrap();
        o.frames += 1;
        if !self.recs.is_empty() {
            o.recs.append(&mut self.recs);
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        // the present thread may still finish the last pictures
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            let recs = &mut self.recs;
            self.v.drain_trace(|r| recs.push(r));
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut o = self.out.lock().unwrap();
        o.recs.append(&mut self.recs);
        o.done = true;
    }
}

struct Session {
    /// QPC after the last byte of each access unit was written.
    sent: Vec<u64>,
    /// QPC just before the codec packet was written.
    codec_sent: u64,
    /// QPC when SETUP 110 was answered.
    setup_done: u64,
    out: VideoOut,
}

/// One mirroring session of `n` access units at 60 fps; `mbps` > 0 paces each packet's bytes.
fn video_session(stream: &PhoneStream, n: usize, mbps: f64, gap: Duration) -> Session {
    let out = Arc::new(Mutex::new(VideoOut::default()));
    let o2 = out.clone();
    let vopts = VideoOptions { show_window: env("TETHERLY_SCREEN_WINDOW", 1u8) != 0, inline_present: false, gpu_ordinal: 0, hot_thread: true };
    let video: VideoFactory = Arc::new(move || Box::new(Probe { v: GpuVideo::new(vopts, Arc::new(|_: &str| {})), out: o2.clone(), recs: Vec::new() }));
    let mut sent = Vec::with_capacity(n);
    let mut codec_sent = 0;
    let mut setup_done = 0;
    with_receiver(video, None, |port| {
        let mut c = Rtsp::connect(port);
        let sk = handshake(&mut c);
        let id = 0x5eed_u64;
        let st = Value::Array(vec![Value::Dictionary(plistv::dict(vec![("type", int(110)), ("streamConnectionID", Value::Integer(id.into()))]))]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", plistv::dict(vec![("streams", st)]));
        let dport = r["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        setup_done = qpc();
        // the phone's encoder start between SETUP and its first codec packet
        std::thread::sleep(gap);
        let (k, iv) = keys::stream_key_iv(&sk, id);
        let mut d = TcpStream::connect(("127.0.0.1", dport)).unwrap();
        d.set_nodelay(true).unwrap();
        let mut snd = build::Sender::new(&k, &iv);
        let p = &stream.params;
        codec_sent = qpc();
        d.write_all(&build::codec_packet(&build::avcc(&p[0], &p[1]), false, 1920.0, 1080.0)).unwrap();
        let t0 = Instant::now() + Duration::from_millis(5);
        let aus = &stream.access_units;
        for i in 0..n {
            let au = &aus[i % aus.len()];
            let nals: Vec<&[u8]> = au.iter().map(|v| &v[..]).collect();
            let pkt = snd.video_packet(&build::length_prefixed(&nals), i as u64, i % aus.len() == 0);
            let due = t0 + Duration::from_micros(i as u64 * 16_667);
            wait_until(due);
            if mbps > 0.0 {
                // 8 segments of 1448 bytes per write, at the link rate
                let start = Instant::now();
                let mut off = 0;
                for ch in pkt.chunks(1448 * 8) {
                    wait_until(start + Duration::from_secs_f64(off as f64 * 8.0 / (mbps * 1e6)));
                    d.write_all(ch).unwrap();
                    off += ch.len();
                }
            } else {
                d.write_all(&pkt).unwrap();
            }
            sent.push(qpc());
        }
        let end = Instant::now() + Duration::from_secs(10);
        while out.lock().unwrap().frames < n as u64 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(d);
        let _ = c.call("TEARDOWN", "rtsp://127.0.0.1/1", "", Vec::new());
        let end = Instant::now() + Duration::from_secs(10);
        while !out.lock().unwrap().done && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let out = std::mem::take(&mut *out.lock().unwrap());
    Session { sent, codec_sent, setup_done, out }
}

fn video_ready() -> Option<PhoneStream> {
    if let Err(e) = airplay_windows::video::decoder_available() {
        eprintln!("skipped: {e}");
        return None;
    }
    let es = std::fs::read(data("camera/1080p60_4slice_aud.h264")).unwrap();
    Some(phone_stream(&es, false, 10_000))
}

#[test]
#[ignore]
fn airplay_video() {
    let Some(stream) = video_ready() else { return };
    let _ = gpu::warm(); // the host warms the decode device at start
    // what decrypting a whole access unit after its last byte costs (the receiver now decrypts
    // each read as it lands, so only the last read's share is left)
    {
        let mut c = airplay_windows::protocol::mirror::StreamCipherState::new(&[7; 16], &[9; 16]);
        let mut v = Vec::new();
        let mut big: Vec<f64> = Vec::new();
        for (i, au) in stream.access_units.iter().enumerate().take(600) {
            let mut b = build::length_prefixed(&au.iter().map(|x| &x[..]).collect::<Vec<_>>());
            let t = Instant::now();
            c.apply(&mut b);
            let us = t.elapsed().as_secs_f64() * 1e6;
            if i == 0 || b.len() > 100_000 { big.push(us) } else { v.push(us) }
        }
        report("airplay video AES-CTR decrypt of a whole P frame (about 18 KB)", &mut v);
        report("airplay video AES-CTR decrypt of a whole keyframe", &mut big);
    }
    let n: usize = env("TETHERLY_SCREEN_FRAMES", 600);
    let skip = 30; // warm-up pictures
    let wire: f64 = env("TETHERLY_SCREEN_WIRE_MBPS", 100.0);
    for mbps in [0.0, wire] {
        let s = video_session(&stream, n, mbps, Duration::ZERO);
        let tag = if mbps > 0.0 { format!("paced {mbps} Mbit/s") } else { "burst".to_string() };
        let (mut sent_present, mut last_present, mut decrypt, mut to_submit, mut submit_present, mut flip) = (vec![], vec![], vec![], vec![], vec![], vec![]);
        let mut presented = 0;
        for r in &s.out.recs {
            let i = r.seq as usize;
            if r.seq == u64::MAX || i < skip || i >= s.sent.len() || r.t_present_queued == 0 {
                continue;
            }
            presented += 1;
            sent_present.push(qpc_us(s.sent[i], r.t_present_queued));
            last_present.push(qpc_us(r.t_last_byte, r.t_present_queued));
            decrypt.push(qpc_us(r.t_last_byte, r.t_annexb));
            if r.t_decode_submit != 0 {
                to_submit.push(qpc_us(r.t_annexb, r.t_decode_submit));
            }
            if r.t_decode_submit != 0 {
                submit_present.push(qpc_us(r.t_decode_submit, r.t_present_queued));
            }
            if r.t_flip > r.t_last_byte {
                flip.push(qpc_us(r.t_last_byte, r.t_flip));
            }
        }
        println!("airplay video [{tag}]: {} frames read, {} traced, {presented} presented after warm-up", s.out.frames, s.out.recs.len());
        report(&format!("airplay video [{tag}] sender last byte to Present"), &mut sent_present);
        report(&format!("airplay video [{tag}] receiver last byte to Present"), &mut last_present);
        report(&format!("airplay video [{tag}] last byte to Annex B (decrypt)"), &mut decrypt);
        report(&format!("airplay video [{tag}] Annex B to decode submit"), &mut to_submit);
        report(&format!("airplay video [{tag}] decode submit to Present"), &mut submit_present);
        report(&format!("airplay video [{tag}] receiver last byte to flip (window)"), &mut flip);
        assert!(presented > 0, "nothing was presented");
    }
    gpu::release_warm();
}

#[test]
#[ignore]
fn airplay_video_startup() {
    let Some(stream) = video_ready() else { return };
    let warm = gpu::warm();
    println!("gpu warm: {warm:?}");
    // TETHERLY_SCREEN_SETUP_GAP_MS: the phone's pause between SETUP 110 and its codec packet
    // (unknown without a phone; 0 is the worst case for building ahead)
    let gaps: Vec<u64> = std::env::var("TETHERLY_SCREEN_SETUP_GAP_MS").ok().map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_else(|| vec![0, 100]);
    for gap in gaps {
        let (mut from_setup, mut from_codec) = (Vec::new(), Vec::new());
        for k in 0..5 {
            let s = video_session(&stream, 60, 0.0, Duration::from_millis(gap));
            let first = s.out.recs.iter().filter(|r| r.t_present_queued != 0).map(|r| r.t_present_queued).min();
            if let Some(f) = first {
                println!("airplay video startup gap {gap} ms session {k}: SETUP to first Present {:.0} us, codec packet to first Present {:.0} us", qpc_us(s.setup_done, f), qpc_us(s.codec_sent, f));
                from_setup.push(qpc_us(s.setup_done, f));
                from_codec.push(qpc_us(s.codec_sent, f));
            }
        }
        report(&format!("airplay video startup gap {gap} ms, SETUP 110 answered to first Present"), &mut from_setup);
        report(&format!("airplay video startup gap {gap} ms, codec packet sent to first Present"), &mut from_codec);
    }
    gpu::release_warm();
}

// ---------------------------------------------------------------------------------------------
// Audio

#[derive(Default)]
struct AudioOutcome {
    /// now_us at each `pcm` call.
    pcm_at: Vec<u64>,
    /// The packet's sequence number where the sender tagged it (PCM), else None.
    pcm_seq: Vec<Option<u16>>,
    /// Ring plus device audio (us), one per device period.
    buffered: Vec<u32>,
    describe: String,
    tagged: bool,
}

/// The receiver's real sinks, timed: `Speaker` (mirroring) or the screen mirror's `Player`
/// (the audio-only receiver, as its `PlayerSink`).
enum RealSink {
    Speaker(airplay_windows::speaker::Speaker),
    Player(screen_mirror_windows::audio_player::Player),
}

struct Timed {
    sink: RealSink,
    out: Arc<Mutex<AudioOutcome>>,
}

impl airplay_windows::audio::AudioSink for Timed {
    fn prepare(&mut self) {
        match &mut self.sink {
            RealSink::Speaker(s) => s.prepare(),
            RealSink::Player(p) => {
                p.open();
            }
        }
    }
    fn pcm(&mut self, samples: &[i16], gain: f32) {
        let t = now_us();
        let mut o = self.out.lock().unwrap();
        // PCM packets carry their sequence number in the last frame's low bits (cleared here)
        let mut tagged;
        let samples = if o.tagged && samples.len() >= 2 {
            tagged = samples.to_vec();
            let n = tagged.len();
            o.pcm_seq.push(Some((tagged[n - 2] as u16 & 0xff) | ((tagged[n - 1] as u16 & 0xff) << 8)));
            tagged[n - 2] = 0;
            tagged[n - 1] = 0;
            &tagged[..]
        } else {
            o.pcm_seq.push(None);
            samples
        };
        match &mut self.sink {
            RealSink::Speaker(s) => {
                s.pcm(samples, gain);
                s.drain_buffered(|v| o.buffered.push(v));
                if o.describe.is_empty() {
                    o.describe = s.describe();
                }
            }
            RealSink::Player(p) => {
                p.set_sender_gain(gain);
                p.play_i16(samples, 2);
                p.drain_buffered(|v| o.buffered.push(v));
                if let (true, Some(s)) = (o.describe.is_empty(), p.stats()) {
                    o.describe = format!("cushion {:.1} ms, period {:.2} ms", s.cushion_ms, s.device_period_ms);
                }
            }
        }
        o.pcm_at.push(t);
    }
}

/// Marker detection on the loopback capture, from a thread of its own.
struct MarkerWatch {
    marks: Arc<Mutex<Vec<(u64, Option<u64>)>>>,
    quiet: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    t: Option<std::thread::JoinHandle<()>>,
}

impl MarkerWatch {
    /// Listens 300 ms for other audio first; `quiet` stays false if any plays.
    fn start() -> MarkerWatch {
        let marks: Arc<Mutex<Vec<(u64, Option<u64>)>>> = Arc::default();
        let quiet = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (m2, q2, s2) = (marks.clone(), quiet.clone(), stop.clone());
        let (ready_tx, ready_rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            let lb = match Loopback::open() {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("loopback unavailable: {e}");
                    let _ = ready_tx.send(());
                    return;
                }
            };
            let end = Instant::now() + Duration::from_millis(300);
            let mut bg = 0f32;
            while Instant::now() < end {
                bg = bg.max(lb.peak());
                std::thread::sleep(Duration::from_millis(5));
            }
            if bg >= 0.002 {
                eprintln!("loopback: other audio is playing (peak {:.1} dBFS), markers not timed", 20.0 * bg.log10());
                let _ = ready_tx.send(());
                return;
            }
            q2.store(true, Ordering::SeqCst);
            let _ = ready_tx.send(());
            while !s2.load(Ordering::Relaxed) {
                let pending = m2.lock().unwrap().iter().position(|m| m.1.is_none());
                if let Some(i) = pending {
                    let at = m2.lock().unwrap()[i].0;
                    if let Some(hit) = lb.find(0.005, at.saturating_sub(1000)) {
                        m2.lock().unwrap()[i].1 = Some(hit);
                    } else if now_us() > at + 2_000_000 {
                        m2.lock().unwrap()[i].1 = Some(0); // lost
                    }
                } else {
                    lb.peak();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let _ = ready_rx.recv_timeout(Duration::from_secs(5));
        MarkerWatch { marks, quiet, stop, t: Some(t) }
    }

    fn mark(&self, at_us: u64) {
        self.marks.lock().unwrap().push((at_us, None));
    }

    /// Waits for the last marker, then (marker index, pushed-to-mixed us) for those timed.
    fn finish(mut self) -> (usize, Vec<(usize, f64)>) {
        let end = Instant::now() + Duration::from_secs(3);
        while self.marks.lock().unwrap().iter().any(|m| m.1.is_none()) && Instant::now() < end && self.quiet.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.t.take() {
            let _ = t.join();
        }
        let m = self.marks.lock().unwrap();
        (m.len(), m.iter().enumerate().filter_map(|(i, &(a, b))| b.filter(|&b| b != 0).map(|b| (i, b as f64 - a as f64))).collect())
    }
}

/// Real-time packet clock: `frames` per packet at `rate`; markers every 200 ms after 1.5 s.
struct Pace {
    t0: Instant,
    frames: u32,
    rate: u32,
}

impl Pace {
    fn due(&self, k: u64) -> Instant {
        self.t0 + Duration::from_secs_f64(k as f64 * self.frames as f64 / self.rate as f64)
    }
    /// The first 300 ms are a quiet tone: the first audio heard times startup (priming drops
    /// whatever is older than its cushion, so a single first-packet click may never play).
    fn startup(&self, k: u64) -> bool {
        k * self.frames as u64 * 1_000_000 / (self.rate as u64) < 300_000
    }
    /// Every 200 ms after 1.5 s.
    fn marker(&self, k: u64, last_mark: &mut u64) -> bool {
        let t = k * self.frames as u64 * 1_000_000 / self.rate as u64;
        if t >= 1_500_000 && t >= *last_mark + 200_000 {
            *last_mark = t;
            return true;
        }
        false
    }
}

fn audio_summary(tag: &str, sent: &[u64], o: &AudioOutcome, marks: (usize, Vec<(usize, f64)>), skip: usize) {
    println!("{tag}: {}", o.describe);
    if o.pcm_seq.iter().all(|s| s.is_some()) {
        let mut recv: Vec<f64> = o.pcm_at.iter().zip(&o.pcm_seq).skip(skip).filter_map(|(&r, s)| sent.get(s.unwrap() as usize).map(|&s| r as f64 - s as f64)).collect();
        report(&format!("{tag} packet sent to decoded"), &mut recv);
    } else if o.pcm_at.len() == sent.len() {
        let mut recv: Vec<f64> = o.pcm_at.iter().zip(sent).skip(skip).map(|(&r, &s)| r as f64 - s as f64).collect();
        report(&format!("{tag} packet sent to decoded"), &mut recv);
    } else {
        println!("{tag} packet sent to decoded: not paired ({} sent, {} decoded)", sent.len(), o.pcm_at.len());
    }
    let n = o.buffered.len();
    let mut buf: Vec<f64> = o.buffered.iter().skip(n / 5).map(|&v| v as f64).collect();
    report(&format!("{tag} buffered ring plus device (per period, after settling)"), &mut buf);
    let (total, mut m) = marks;
    print_marks(tag, "packet sent", total, &mut m);
}

/// The first marker is packet 0: startup to first audio; the rest are steady state.
fn print_marks(tag: &str, what: &str, total: usize, m: &mut Vec<(usize, f64)>) {
    println!("{tag}: {} of {total} markers timed", m.len());
    if let Some(&(0, first)) = m.first() {
        println!("{tag} startup, first {what} to first audio mixed by the engine: {first:.0} us");
    }
    let mut rest: Vec<f64> = m.iter().filter(|x| x.0 != 0).map(|x| x.1).collect();
    report(&format!("{tag} {what} to mixed by the engine (loopback)"), &mut rest);
}

/// AirPlay audio stream 96: `ct` 1 (PCM, timed through loopback) or 8 (AAC-ELD, decode only),
/// into the mirroring sink (`speaker`) or the audio-only receiver's.
fn airplay_audio_run(ct: i64, speaker: bool) {
    let secs: u64 = env("TETHERLY_SCREEN_AUDIO_SECS", 8);
    let outcome = Arc::new(Mutex::new(AudioOutcome { tagged: ct == 1, ..Default::default() }));
    let o2 = outcome.clone();
    let audio: airplay_windows::audio::AudioFactory = Arc::new(move || {
        let sink = if speaker { RealSink::Speaker(Default::default()) } else { RealSink::Player(screen_mirror_windows::audio_player::Player::new(airplay_windows::audio::RATE, Box::new(|_: &str| {}))) };
        Box::new(Timed { sink, out: o2.clone() })
    });
    let video: VideoFactory = Arc::new(|| Box::new(CaptureSink(Arc::default())));
    let spf: u32 = if ct == 8 { 480 } else { 352 };
    let watch = (ct == 1).then(MarkerWatch::start);
    let mut sent = Vec::new();
    with_receiver(video, Some(audio), |port| {
        let mut c = Rtsp::connect(port);
        let sk = handshake(&mut c);
        let st = Value::Array(vec![Value::Dictionary(plistv::dict(vec![("type", int(96)), ("ct", int(ct)), ("spf", int(spf as i64)), ("controlPort", int(50000))]))]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", plistv::dict(vec![("streams", st)]));
        let dport = r["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        // TETHERLY_SCREEN_AUDIO_GAP_MS: the phone's pause between SETUP 96 and its first packet
        std::thread::sleep(Duration::from_millis(env("TETHERLY_SCREEN_AUDIO_GAP_MS", 0)));
        let mut enc = (ct == 8).then(EldEncoder::new);
        let pace = Pace { t0: Instant::now() + Duration::from_millis(5), frames: spf, rate: airplay_windows::audio::RATE };
        let n = secs * airplay_windows::audio::RATE as u64 / spf as u64;
        let mut last_mark = 0;
        let mut seq = 0u16;
        for k in 0..n {
            let marker = pace.marker(k, &mut last_mark);
            let start = pace.startup(k);
            // silence with a 1 ms -40 dBFS marker, or a tone for the codec
            let pcm: Vec<i16> = match &enc {
                Some(_) => tone(k as usize * 480, 3000.0),
                None => {
                    let mut p: Vec<i16> = (0..spf as usize * 2).map(|i| if start || (marker && i < 88) { 320 } else { 0 }).collect();
                    let n = p.len();
                    (p[n - 2], p[n - 1]) = ((seq & 0xff) as i16, (seq >> 8) as i16);
                    p
                }
            };
            let mut payload = match enc.as_mut() {
                Some(e) => match e.encode(&pcm) {
                    Some(au) => au,
                    None => continue,
                },
                None => pcm.iter().flat_map(|s| s.to_be_bytes()).collect(),
            };
            airplay_windows::audio::encrypt(&sk, &[3; 16], &mut payload);
            let mut d = vec![0x80, 0x60];
            d.extend_from_slice(&seq.to_be_bytes());
            d.extend_from_slice(&(seq as u32 * spf).to_be_bytes());
            d.extend_from_slice(&[0, 0, 0, 0]);
            d.extend_from_slice(&payload);
            wait_until(pace.due(k));
            let t = now_us();
            udp.send_to(&d, ("127.0.0.1", dport)).unwrap();
            if let (true, Some(w)) = (marker || k == 0, &watch) {
                w.mark(t);
            }
            sent.push(t);
            seq = seq.wrapping_add(1);
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = c.call("TEARDOWN", "rtsp://127.0.0.1/1", "", Vec::new());
    });
    let marks = watch.map(|w| w.finish()).unwrap_or_default();
    let o = std::mem::take(&mut *outcome.lock().unwrap());
    let tag = format!("airplay audio {} into {}", if ct == 8 { "AAC-ELD" } else { "PCM" }, if speaker { "the mirroring sink" } else { "the audio-only sink" });
    let tag = tag.as_str();
    audio_summary(tag, &sent, &o, marks, 50);
    assert!(!o.pcm_at.is_empty(), "no audio decoded");
}

#[test]
#[ignore]
fn airplay_audio() {
    airplay_audio_run(1, true);
    airplay_audio_run(1, false);
    airplay_audio_run(8, true);
}

/// The mirror's audio output (`AudioOut`, as the QuickTime session feeds it): 48 kHz stereo
/// packets of TETHERLY_SCREEN_AUDIO_FRAMES pushed in real time from this thread.
#[test]
#[ignore]
fn mirror_audio() {
    use screen_mirror_windows::audio_out::AudioOut;
    let secs: u64 = env("TETHERLY_SCREEN_AUDIO_SECS", 8);
    let frames: u32 = env("TETHERLY_SCREEN_AUDIO_FRAMES", 480);
    let o = screen_mirror_windows::options::Options { audio: true, mmcss: false, pin_threads: false, ..Default::default() };
    let watch = MarkerWatch::start();
    let t_open = now_us();
    let out = match AudioOut::start(&o) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("no audio output, skipped: {e}");
            return;
        }
    };
    println!("mirror audio: output opened in {:.0} us: {}", now_us() as f64 - t_open as f64, out.describe());
    let pace = Pace { t0: Instant::now() + Duration::from_millis(5), frames, rate: 48_000 };
    let n = secs * 48_000 / frames as u64;
    let mut last_mark = 0;
    let mut buffered = Vec::new();
    for k in 0..n {
        let marker = pace.marker(k, &mut last_mark);
        let start = pace.startup(k);
        let pcm: Vec<u8> = (0..frames as usize * 2).flat_map(|i| (if start || (marker && i < 96) { 320i16 } else { 0 }).to_le_bytes()).collect();
        wait_until(pace.due(k));
        let t = now_us();
        out.push(&pcm);
        if marker || k == 0 {
            watch.mark(t);
        }
        out.drain_buffered(|v| buffered.push(v));
    }
    let marks = watch.finish();
    let n = buffered.len();
    let mut buf: Vec<f64> = buffered.iter().skip(n / 5).map(|&v| v as f64).collect();
    report("mirror audio buffered ring plus device (per period, after settling)", &mut buf);
    println!("mirror audio: {}", out.status());
    let (total, mut m) = marks;
    print_marks("mirror audio", "push", total, &mut m);
    assert!(!buffered.is_empty(), "the render thread never primed");
}
