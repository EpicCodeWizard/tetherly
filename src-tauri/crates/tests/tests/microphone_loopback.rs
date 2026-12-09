// The audio path over loopback, no phone: into the real ingest and ring, read back by the filter's
// reader logic and by the C++ filter DLL itself; and the USB/IP server.
use tetherly_tests::microphone::common;

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use microphone_windows::frame_types::{ClockEstimate, PacketRing};
use microphone_windows::ingest::Ingest;
use microphone_windows::ipc;
use microphone_windows::jitter::StreamResampler;
use microphone_windows::options::Options;
use microphone_windows::pcm;
use microphone_windows::publisher::Publisher;
use tetherly_tests::microphone::selftest::{ShmReader, usbip_loopback};
use microphone_windows::wire;

const RAMP: u64 = 30000;

fn ramp_value(n: u64) -> f32 {
    (n % RAMP) as f32 / 32768.0
}

/// Ramp audio as CMA1 packets, paced in real time.
struct Phone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Phone {
    fn start(ingest: &mut Ingest, format: u8, frames: u32) -> Phone {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tx = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (rx, _) = l.accept().unwrap();
        assert!(ingest.start_socket(rx));
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let thread = std::thread::spawn(move || {
            let _ = tx.set_nodelay(true);
            let sb = wire::sample_bytes(format) as usize;
            let start = Instant::now();
            let (mut n, mut seq) = (0u64, 1u32);
            while !s2.load(Ordering::SeqCst) {
                let mut payload = Vec::with_capacity(frames as usize * sb);
                for i in 0..frames as u64 {
                    match format {
                        wire::F32 => payload.extend_from_slice(&ramp_value(n + i).to_le_bytes()),
                        wire::S16 => {
                            payload.extend_from_slice(&(((n + i) % RAMP) as i16).to_le_bytes())
                        }
                        _ => unreachable!(),
                    }
                }
                let p = wire::Packet {
                    seq,
                    frames,
                    sample_rate: 48000,
                    channels: 1,
                    format,
                    payload_bytes: payload.len() as u32,
                    ..Default::default()
                };
                let mut h = [0u8; 64];
                wire::write_header(&mut h, &p);
                if tx.write_all(&h).is_err() || tx.write_all(&payload).is_err() {
                    break;
                }
                n += frames as u64;
                seq += 1;
                let due = Duration::from_secs_f64(n as f64 / 48000.0);
                let el = start.elapsed();
                if due > el {
                    std::thread::sleep(due - el);
                }
            }
        });
        Phone {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn receiver(o: &Options) -> (Arc<Publisher>, Ingest) {
    let publ = Arc::new(Publisher::create().unwrap());
    publ.set_name("Loopback");
    let ring = Arc::<PacketRing>::from(PacketRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    let ing = Ingest::new(o, publ.clone(), ring, clock);
    (publ, ing)
}

/// MicPin::FillBuffer of ds_filter.cpp, the ring side, line by line, for 48 kHz mono.
struct FilterReader {
    r: ShmReader,
    seen_format: u32,
    read_pos: u64,
    resampler: StreamResampler,
    out_rate: u32,
    out_ch: u32,
}

impl FilterReader {
    fn fill(&mut self, cap: u32, out16: &mut Vec<i16>, outf: &mut Vec<f32>) {
        let h = self.r.header();
        let fs = h.format_seq.load(Ordering::Acquire);
        let (sr, sc) = (
            h.sample_rate.load(Ordering::Relaxed),
            h.channels.load(Ordering::Relaxed),
        );
        if fs != self.seen_format && sr != 0 && sc != 0 {
            self.seen_format = fs;
            self.read_pos = h.write_frame.load(Ordering::Acquire);
            self.resampler.configure(sr, sc, self.out_rate, self.out_ch);
        }
        if self.seen_format == 0 {
            std::thread::sleep(Duration::from_millis(10));
            return;
        }
        let min_in = h.deliver_frames.load(Ordering::Relaxed).max(1) as u64;
        let start = Instant::now();
        let w = loop {
            let w = h.write_frame.load(Ordering::Acquire);
            if w >= self.read_pos + min_in {
                break w;
            }
            if start.elapsed() > Duration::from_millis(100) {
                return;
            }
            ipc::wait_for_data(h, self.r.idx, self.read_pos + min_in - 1, self.r.event, 20);
            ipc::heartbeat(h, self.r.idx);
        };
        ipc::heartbeat(h, self.r.idx);
        let slot = &h.readers[self.r.idx as usize];
        let mut avail = w - self.read_pos;
        let catch_up = h.catch_up_frames.load(Ordering::Relaxed) as u64;
        if avail > (ipc::RING_FRAMES - 4096) as u64 {
            self.read_pos = w - min_in;
            slot.overruns.fetch_add(1, Ordering::Relaxed);
        } else if catch_up != 0 && avail > catch_up {
            let keep = ipc::packet_at(h, w)
                .filter(|e| e.frames != 0)
                .map(|e| e.frames as u64)
                .unwrap_or(min_in);
            self.read_pos = w - keep.min(avail);
            slot.catch_ups.fetch_add(1, Ordering::Relaxed);
        }
        avail = w - self.read_pos;
        let room = if sr == self.out_rate {
            cap as u64
        } else {
            (if cap > 2 { cap - 2 } else { 1 }) as u64 * sr as u64 / self.out_rate as u64
        };
        let n_in = avail.min(room).max(1) as u32;
        let sc = sc as usize;
        let mut scratch = vec![0f32; n_in as usize * sc];
        let mut done = 0u32;
        while done < n_in {
            let at = ((self.read_pos + done as u64) & (ipc::RING_FRAMES as u64 - 1)) as u32;
            let chunk = (n_in - done).min(ipc::RING_FRAMES - at);
            let src = unsafe {
                std::slice::from_raw_parts(self.r.ring().add(at as usize * sc), chunk as usize * sc)
            };
            scratch[done as usize * sc..(done + chunk) as usize * sc].copy_from_slice(src);
            done += chunk;
        }
        self.read_pos += n_in as u64;
        let mut conv =
            vec![0f32; (self.resampler.max_output(n_in) + cap) as usize * self.out_ch as usize];
        let n_out = self.resampler.process(&scratch, n_in, &mut conv, cap);
        for &v in &conv[..(n_out * self.out_ch) as usize] {
            outf.push(v);
            out16.push(pcm::to_s16(v.clamp(-1.0, 1.0)));
        }
        if let Some(e) = ipc::packet_at(h, self.read_pos) {
            ipc::record_consumed(
                h,
                self.r.idx,
                ipc::ConsumeEntry {
                    published_qpc: e.published_qpc,
                    consumed_qpc: ipc::now_qpc(),
                    capture_qpc: e.capture_qpc,
                    frames: n_out,
                    backlog_frames: (w - self.read_pos) as u32,
                },
            );
        }
        slot.delivered.fetch_add(1, Ordering::Relaxed);
    }
}

fn check_ramp(out16: &[i16], outf: &[f32]) -> (usize, usize) {
    let first = out16
        .iter()
        .position(|&x| x != 0)
        .expect("no audio delivered");
    let (mut good, mut breaks) = (0, 0);
    for i in first + 1..out16.len() {
        if out16[i] as u64 == (out16[i - 1] as u64 + 1) % RAMP {
            good += 1;
        } else {
            breaks += 1;
        }
        assert_eq!(
            outf[i],
            ramp_value(out16[i] as u64),
            "float path not bit-exact at {i}"
        );
    }
    (good, breaks)
}

fn ingest_to_filter_reader(format: u8, frames: u32) {
    let _g = common::section();
    let o = Options {
        mmcss: false,
        ..Default::default()
    };
    let (publ, mut ing) = receiver(&o);
    let mut fr = FilterReader {
        r: ShmReader::attach().unwrap(),
        seen_format: 0,
        read_pos: 0,
        resampler: StreamResampler::default(),
        out_rate: 48000,
        out_ch: 1,
    };
    let phone = Phone::start(&mut ing, format, frames);
    let (mut o16, mut of) = (Vec::new(), Vec::new());
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1500) {
        fr.fill(960, &mut o16, &mut of);
    }
    drop(phone);
    ing.stop();
    let delivered = publ.header().readers[fr.r.idx as usize]
        .delivered
        .load(Ordering::SeqCst);
    let (good, breaks) = check_ramp(&o16, &of);
    assert_eq!(breaks, 0);
    assert!(good > 48000, "only {good} continuous frames");
    assert!(delivered > 100);
    assert_eq!(ing.stats().protocol_errors.load(Ordering::SeqCst), 0);
}

#[test]
fn ingest_f32_to_filter_reader() {
    ingest_to_filter_reader(wire::F32, 128);
}

#[test]
fn ingest_s16_to_filter_reader_odd_packets() {
    ingest_to_filter_reader(wire::S16, 333);
}

/// The C++ filter from the DLL (no registration) reading the Rust-made ring through a graph in
/// this process (was ds_loopback.exe).
fn cpp_filter(arch: &str) {
    let Some(dll) = common::native(arch, "continuitymicrophone_ds.dll") else {
        eprintln!("SKIP {arch}: build native/ds_filter first (build.cmd)");
        return;
    };
    let _g = common::section();
    let o = Options {
        mmcss: false,
        ..Default::default()
    };
    let (publ, mut ing) = receiver(&o);
    let phone = Phone::start(&mut ing, wire::F32, 128);
    std::thread::sleep(Duration::from_millis(100));
    let (code, text) = microphone_windows::ds_check::loopback_dll(&dll, 3.0);
    drop(phone);
    ing.stop();
    eprintln!("{arch}: {}", text.trim());
    assert_eq!(code, 0, "{arch}: {text}");
    assert!(text.contains("48000 Hz 1 ch 16-bit"), "{text}");
    assert!(text.contains("breaks 0"), "{text}");
    let delivered: u64 = publ
        .header()
        .readers
        .iter()
        .map(|r| r.delivered.load(Ordering::SeqCst))
        .sum();
    assert!(
        delivered > 100,
        "the C++ reader did not count its deliveries in the Rust-made section"
    );
}

#[test]
fn cpp_filter_x64_reads_rust_ring() {
    cpp_filter("x64");
}

#[test]
fn usbip_server_paces_10ms_transfers() {
    let _g = common::section();
    let o = Options {
        mmcss: false,
        ..Default::default()
    };
    let r = usbip_loopback(&o, 30, 6, false).unwrap();
    assert!(r.fail.is_empty(), "{}", r.fail);
    assert_eq!(r.gaps_ms.len(), 30);
    for g in &r.gaps_ms[2..] {
        assert!(*g > 7.0 && *g < 14.0, "{:?}", r.gaps_ms);
    }
    assert!(r.loud >= 20, "tone in {} of 30", r.loud);
}

#[test]
fn usbip_server_class2_paces_microframe_transfers() {
    let _g = common::section();
    let o = Options {
        mmcss: false,
        usb_class: 2,
        ..Default::default()
    };
    let r = usbip_loopback(&o, 30, 6, false).unwrap();
    assert!(r.fail.is_empty(), "{}", r.fail);
    assert_eq!(r.gaps_ms.len(), 30);
    for g in &r.gaps_ms[2..] {
        assert!(*g > 7.0 && *g < 14.0, "{:?}", r.gaps_ms);
    }
    assert!(r.loud >= 20, "tone in {} of 30", r.loud);
}
