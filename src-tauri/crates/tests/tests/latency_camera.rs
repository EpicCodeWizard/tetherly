//! Host-only latency benches for the camera cells (latency pass 2026-12).
//!
//! cargo test -p tetherly-tests --release --features camera --test latency_camera -- --ignored --nocapture --test-threads=1
//!
//! The data link's fake phone serves "camera": Hello on the sideband, the recorded 1080p60 stream
//! (`data/camera/1080p60_4slice_aud.h264`) on the realtime channel at 60 fps, one write per frame
//! cut after the next frame's AUD, as the phone sends it. `api::run` receives it exactly as in the
//! app (data link channel, NVDEC or the CPU fallback, the DirectShow section; no cameras are
//! registered). Measured:
//! - e2e: fake phone's last byte written -> frame published (per frame, from the receiver's CSV);
//! - pc: the receiver's own last byte received -> published;
//! - startup: `run` called -> ready, -> first frame published; video channel accepted -> first frame;
//! - reconnect: the loopback transport unplugged (channels end `moved`) and plugged back ->
//!   first frame published on the new channels;
//! - consumer join: a Media Foundation source played by this process claims a reader ->
//!   first frame published into its section.
//!
//! Environment: TETHERLY_CAM_BENCH_SECS (20, streaming window), TETHERLY_CAM_BENCH_STARTS (3, runs
//! for the startup figure), TETHERLY_CAM_BENCH_RECONNECTS (6), TETHERLY_CAM_BENCH_JOINS (6), TETHERLY_CAM_BENCH_REPLAY (stream).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use camera_ipc::{self as ipc, names, qpc};
use camera_windows::api::{self, Options};
use tetherly_tests::camera::fake;
use tetherly_windows::{Controller, Ctx, Host, Stream};
use windows_mic as windows;

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((p * v.len() as f64) as usize).min(v.len() - 1)]
}

fn line(label: &str, v: &[f64]) {
    let mut v = v.to_vec();
    let n = v.len();
    let (p50, p95, p99, max) = (pct(&mut v, 0.5), pct(&mut v, 0.95), pct(&mut v, 0.99), pct(&mut v, 1.0));
    println!("camera {label}: p50 {p50:.0} us, p95 {p95:.0} us, p99 {p99:.0} us, max {max:.0} us (n {n})");
}

fn us(ticks: u64) -> f64 {
    qpc::ticks_to_us(ticks as i64)
}

#[derive(Default)]
struct Cap {
    lines: Mutex<Vec<String>>,
    stamped: Mutex<Vec<(u64, String)>>,
    ready_qpc: AtomicU64,
}

impl Host for Cap {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
        self.stamped.lock().unwrap().push((qpc::now(), line.to_string()));
    }
    fn ready(&self, _d: &str) {
        self.ready_qpc.store(qpc::now(), Ordering::SeqCst);
    }
}

/// What the fake phone did, in QPC ticks.
#[derive(Default)]
struct Sent {
    /// (first byte written, last byte written) per frame, every connection.
    frames: Vec<(u64, u64)>,
    /// When each video channel was accepted.
    video_accepted: Vec<u64>,
}

fn hello() -> Vec<u8> {
    let name = b"Fake-Phone";
    let mut h = vec![0u8; 44 + name.len()];
    let n = (h.len() - 4) as u32;
    h[0..4].copy_from_slice(&n.to_le_bytes());
    h[4] = 1; // Hello
    h[8] = 1; // protocol 1
    h[10] = 1; // h264
    h[12] = 1; // CBP
    h[14] = 42;
    for (o, v) in [(16, 1920u32), (20, 1080), (24, 60), (28, 1), (32, 4), (40, name.len() as u32)] {
        h[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    h[44..].copy_from_slice(name);
    h
}

fn video(mut s: impl Write, file: Arc<Vec<u8>>, sent: Arc<Mutex<Sent>>) {
    let mut cuts: Vec<usize> = file
        .windows(5)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 0, 1, 9])
        .map(|(i, _)| i + 6)
        .collect();
    cuts.insert(0, 0);
    cuts.push(file.len());
    let interval = qpc::us_to_ticks(16_666.7) as u64;
    let mut next = qpc::now();
    loop {
        for w in cuts.windows(2) {
            if w[1] <= w[0] {
                continue;
            }
            // sleep to just before the due time, spin the rest: frames leave on time
            let margin = qpc::us_to_ticks(1500.0) as u64;
            let now = qpc::now();
            if next > now + margin {
                std::thread::sleep(Duration::from_micros(us(next - now - margin) as u64));
            }
            qpc::spin_until(next);
            next += interval;
            let a = qpc::now();
            if s.write_all(&file[w[0]..w[1]]).is_err() {
                return;
            }
            let b = qpc::now();
            sent.lock().unwrap().frames.push((a, b));
        }
    }
}

/// The phone's camera service on the fake phone; replaces `fake`'s own.
fn serve(file: Arc<Vec<u8>>, sent: Arc<Mutex<Sent>>) {
    let phone = datalink::testing::FakePhone::start().expect("the fake phone's link");
    let mut svc = phone.serve(camera_windows::link::SERVICE);
    std::thread::spawn(move || loop {
        let Some(a) = svc.accept(Duration::from_secs(3600)) else { return };
        let realtime = a.priority == datalink::Priority::Realtime;
        let mut s = a.into_blocking();
        let (f, sent) = (file.clone(), sent.clone());
        std::thread::spawn(move || {
            if realtime {
                sent.lock().unwrap().video_accepted.push(qpc::now());
                return video(s, f, sent);
            }
            let _ = s.write_all(&hello());
            let mut sink = [0u8; 256];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        });
    });
}

/// The DirectShow section, read only (no reader slot claimed, so publishing is unchanged).
struct Section {
    map: windows::Win32::Foundation::HANDLE,
    view: windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Section {
    fn open() -> Option<Section> {
        use windows::Win32::System::Memory::*;
        let wn = names::wide(&names::ds_section());
        let map = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, windows::core::PCWSTR(wn.as_ptr())) }.ok()?;
        let view = unsafe { MapViewOfFile(map, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(map);
            }
            return None;
        }
        Some(Section { map, view })
    }
    fn base(&self) -> *mut u8 {
        self.view.Value as *mut u8
    }
    fn count(&self) -> u64 {
        unsafe { ipc::header(self.base()) }.publish_count.load(Ordering::SeqCst)
    }
    /// The earliest frame published after `after`: its first byte received, AU complete, decoded and mapped, published (QPC).
    fn first_after(&self, after: u64) -> Option<[u64; 4]> {
        (0..ipc::SLOT_COUNT)
            .map(|i| unsafe { ipc::slot_header(self.base(), i) })
            .map(|h| {
                [
                    h.win_recv_qpc.load(Ordering::Acquire),
                    h.win_au_complete_qpc.load(Ordering::Acquire),
                    h.win_decoded_qpc.load(Ordering::Acquire),
                    h.win_published_qpc.load(Ordering::Acquire),
                ]
            })
            .filter(|s| s[3] > after)
            .min_by_key(|s| s[3])
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::*;
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = windows::Win32::Foundation::CloseHandle(self.map);
        }
    }
}

/// Waits until a frame published after `after` shows in the section; its publish time.
fn wait_publish(after: u64, max: Duration) -> Option<u64> {
    wait_stages(after, max).map(|s| s[3])
}

/// [`wait_publish`] with the frame's stage stamps (see [`Section::first_after`]).
fn wait_stages(after: u64, max: Duration) -> Option<[u64; 4]> {
    let end = Instant::now() + max;
    let mut sec: Option<Section> = None;
    while Instant::now() < end {
        if sec.is_none() {
            sec = Section::open();
        }
        if let Some(s) = &sec {
            if s.count() > 0 {
                if let Some(t) = s.first_after(after) {
                    return Some(t);
                }
            }
        }
        std::thread::yield_now();
    }
    None
}

struct Running {
    cap: Arc<Cap>,
    ctl: Controller,
    t: std::thread::JoinHandle<i32>,
    t0: u64,
}

fn start(o: Options) -> Running {
    let cap = Arc::new(Cap::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let t0 = qpc::now();
    let t = std::thread::spawn(move || api::run(o, ctx));
    Running { cap, ctl, t, t0 }
}

fn stop(r: Running) -> Vec<String> {
    r.ctl.stop.stop();
    let end = Instant::now() + Duration::from_secs(20);
    while !r.t.is_finished() {
        assert!(Instant::now() < end, "run did not return: {:#?}", r.cap.lines.lock().unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    let code = r.t.join().unwrap();
    let lines = r.cap.lines.lock().unwrap().clone();
    assert_eq!(code, 0, "{lines:#?}");
    lines
}

/// (fake phone last byte -> published, receiver last byte -> published) per CSV row.
/// Rows whose last byte came before `until` (steady state only).
fn from_csv(path: &PathBuf, sent: &Sent, until: u64) -> (Vec<f64>, Vec<f64>) {
    let text = std::fs::read_to_string(path).expect("the receiver's CSV");
    let hdr: Vec<&str> = text.lines().next().unwrap().split(',').collect();
    let col = |name: &str| hdr.iter().position(|c| *c == name).unwrap();
    let (first_col, ours_first, ours_last) =
        (col("t_recv_first_qpc"), col("ours_first_byte_us"), col("ours_last_byte_us"));
    let starts: Vec<u64> = sent.frames.iter().map(|f| f.0).collect();
    let (mut e2e, mut pc) = (Vec::new(), Vec::new());
    for l in text.lines().skip(1) {
        let c: Vec<&str> = l.split(',').collect();
        let (Ok(first), Ok(of), Ok(ol)) =
            (c[first_col].parse::<u64>(), c[ours_first].parse::<f64>(), c[ours_last].parse::<f64>())
        else {
            continue;
        };
        let pubq = first as f64 + of * qpc::freq() as f64 / 1e6;
        let last = pubq - ol * qpc::freq() as f64 / 1e6;
        if last >= until as f64 {
            continue;
        }
        pc.push(ol);
        // the frame whose write the completing bytes came from
        let k = starts.partition_point(|&s| (s as f64) <= last);
        if k == 0 {
            continue;
        }
        let d = (pubq - sent.frames[k - 1].1 as f64) * 1e6 / qpc::freq() as f64;
        if d >= 0.0 {
            e2e.push(d);
        }
    }
    (e2e, pc)
}

fn setup() -> Option<Arc<Vec<u8>>> {
    let path = std::env::var("TETHERLY_CAM_BENCH_REPLAY").map(PathBuf::from).ok().or_else(fake::testdata)?;
    let file = std::fs::read(path).ok()?;
    // the AMDS fake for the receiver's device checks; its camera service is replaced below
    let port = fake::start(Vec::new(), Arc::new(AtomicBool::new(true)));
    // test-process environment only
    unsafe {
        std::env::set_var("CAMERAFY_TEST_AMDS_PORT", port.to_string());
        std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("CamLat{}", std::process::id()));
        std::env::set_var("CAMERAFY_TEST_NO_CAMERAS", "1");
        // the media source's section in this session, so the bench can play the Frame Server
        std::env::set_var("CAMERAFY_MF_LOCAL_TEST", "1");
    }
    Some(Arc::new(file))
}

fn opts(csv: Option<&PathBuf>) -> Options {
    Options {
        amds_boost: false,
        frame_server_boost: false,
        abort_on_foreign_sockets: false,
        csv_path: csv.map(|p| p.display().to_string()).unwrap_or_default(),
        ..Default::default()
    }
}

#[test]
#[ignore]
fn camera_fake_phone_latency() {
    let Some(file) = setup() else {
        eprintln!("testdata missing; skipped");
        return;
    };
    if env("TETHERLY_CAM_BENCH_WARM", 0u32) != 0 {
        // as tetherly.exe does at host start: the decode device is held before any feature
        println!("camera bench: gpu warm: {:?}", camera_windows::gpu::warm());
    }
    let sent = Arc::new(Mutex::new(Sent::default()));
    serve(file, sent.clone());
    let phone = datalink::testing::FakePhone::global();

    // startup: each run is a fresh pipeline, as each Start in the app
    let (mut ready, mut first, mut from_accept) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..env("TETHERLY_CAM_BENCH_STARTS", 3usize) {
        let r = start(opts(None));
        let st = wait_stages(r.t0, Duration::from_secs(30)).expect("no first frame within 30 s");
        let t = st[3];
        let rel = |q: u64| if q > r.t0 { us(q - r.t0) / 1e3 } else { f64::NAN };
        println!(
            "camera startup run {i} first frame: first byte {:.1} ms, AU complete {:.1} ms, decoded and mapped {:.1} ms, published {:.1} ms (since run)",
            rel(st[0]),
            rel(st[1]),
            rel(st[2]),
            rel(st[3])
        );
        let rq = r.cap.ready_qpc.load(Ordering::SeqCst);
        let acc = sent.lock().unwrap().video_accepted.last().copied().unwrap_or(0);
        println!(
            "camera startup run {i}: run -> ready {:.1} ms, run -> first frame published {:.1} ms, video channel accepted -> first frame {:.1} ms",
            if rq > r.t0 { us(rq - r.t0) / 1e3 } else { f64::NAN },
            us(t - r.t0) / 1e3,
            if acc > r.t0 && t > acc { us(t - acc) / 1e3 } else { f64::NAN },
        );
        if env("TETHERLY_CAM_BENCH_LOG", 0u32) != 0 {
            for (q, l) in r.cap.stamped.lock().unwrap().iter() {
                println!("  {:8.1} ms  {l}", us(q.saturating_sub(r.t0)) / 1e3);
            }
        }
        if rq > r.t0 {
            ready.push(us(rq - r.t0));
        }
        first.push(us(t - r.t0));
        if acc > r.t0 && t > acc {
            from_accept.push(us(t - acc));
        }
        stop(r);
    }
    line("startup run -> ready", &ready);
    line("startup run -> first frame published", &first);
    line("startup video channel accepted -> first frame published", &from_accept);

    // steady state and reconnects, one run
    let csv = std::env::temp_dir().join(format!("tetherly_cam_lat_{}.csv", std::process::id()));
    sent.lock().unwrap().frames.clear();
    let r = start(opts(Some(&csv)));
    wait_publish(r.t0, Duration::from_secs(30)).expect("no first frame within 30 s");
    std::thread::sleep(Duration::from_secs(env("TETHERLY_CAM_BENCH_SECS", 20u64)));

    let steady_end = qpc::now();
    let (mut moved, mut gap) = (Vec::new(), Vec::new());
    for i in 0..env("TETHERLY_CAM_BENCH_RECONNECTS", 6usize) {
        // odd rounds: the transport is gone for 500 ms first; even ones: back at once, as when
        // the link moves to a connection that is already up
        let away = i % 2 == 1;
        phone.unplug();
        if away {
            std::thread::sleep(Duration::from_millis(500));
        }
        phone.plug().expect("plug back");
        let t0 = qpc::now();
        let t = wait_publish(t0, Duration::from_secs(20)).expect("no frame after the reconnect");
        let ms = us(t - t0);
        println!("camera reconnect {i} ({}): plugged -> first frame published {:.1} ms", if away { "after 500 ms" } else { "at once" }, ms / 1e3);
        if away { gap.push(ms) } else { moved.push(ms) }
        // settle: frames flow again before the next round
        std::thread::sleep(Duration::from_secs(2));
    }
    let (first_join, joins) = mf_joins(env("TETHERLY_CAM_BENCH_JOINS", 6usize));
    let lines = stop(r);
    let (e2e, pc) = from_csv(&csv, &sent.lock().unwrap(), steady_end);
    let _ = std::fs::remove_file(&csv);
    assert!(e2e.len() > 100, "too few frames matched ({}): {lines:#?}", e2e.len());
    line("e2e fake phone last byte -> published", &e2e);
    line("pc last byte received -> published", &pc);
    line("reconnect moved (transport back at once) plugged -> first frame published", &moved);
    line("reconnect after 500 ms away, plugged -> first frame published", &gap);
    line("consumer join (MF source, new section) reader claimed -> first frame published", &first_join);
    line("consumer join (MF source, section open) reader claimed -> first frame published", &joins);
}

/// A Media Foundation source as the Frame Server runs one, in this process with Local\ names
/// (`CAMERAFY_MF_LOCAL_TEST`): the section and the format event, then a reader per stream start.
struct MfSource {
    map: windows::Win32::Foundation::HANDLE,
    view: windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    fmt: windows::Win32::Foundation::HANDLE,
}

impl MfSource {
    fn create() -> MfSource {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::System::Memory::*;
        use windows::Win32::System::Threading::CreateEventW;
        let wn = names::wide(&names::mf_section());
        unsafe {
            let map = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE | SEC_COMMIT,
                (ipc::REGION_BYTES >> 32) as u32,
                ipc::REGION_BYTES as u32,
                windows::core::PCWSTR(wn.as_ptr()),
            )
            .expect("the MF section");
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, 0);
            assert!(!view.Value.is_null());
            ipc::init_region(view.Value as *mut u8);
            ipc::pretouch(view.Value as *mut u8, ipc::REGION_HEADER_BYTES as u64);
            let fname = names::wide(&names::mf_format_ready());
            let fmt = CreateEventW(None, true, false, windows::core::PCWSTR(fname.as_ptr())).expect("format event");
            MfSource { map, view, fmt }
        }
    }

    fn hdr(&self) -> &ipc::RegionHeader {
        unsafe { ipc::header(self.view.Value as *mut u8) }
    }

    /// A stream start: claims a reader and its event; claim -> first frame published, in us.
    fn join(&self) -> f64 {
        use windows::Win32::System::Threading::CreateEventW;
        let h = self.hdr();
        let seen = h.publish_count.load(Ordering::SeqCst);
        let t0 = qpc::now();
        let r = ipc::claim_reader(h, ipc::KIND_MEDIA_FOUNDATION);
        assert!(r >= 0);
        let en = names::wide(&names::mf_event(r as u32));
        let ev = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR(en.as_ptr())) }.expect("reader event");
        let end = Instant::now() + Duration::from_secs(10);
        let got = loop {
            if ipc::wait_for_frame(h, r, seen, ev, 50, || {}, None) == ipc::WaitResult::Frame {
                let t = unsafe { ipc::slot_header(self.view.Value as *mut u8, h.latest.load(Ordering::Acquire)) }
                    .win_published_qpc
                    .load(Ordering::Acquire);
                if t > t0 {
                    break Some(us(t - t0));
                }
            }
            ipc::heartbeat(h, r);
            if Instant::now() > end {
                break None;
            }
        };
        ipc::release_reader(h, r);
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
        got.expect("no frame in the MF section within 10 s")
    }
}

impl Drop for MfSource {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::*;
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = windows::Win32::Foundation::CloseHandle(self.map);
            let _ = windows::Win32::Foundation::CloseHandle(self.fmt);
        }
    }
}

/// Consumer joins on the Media Foundation camera: the first with a new section, then `n` more
/// after 300 ms without a reader each (the section stays, as in the Frame Server).
fn mf_joins(n: usize) -> (Vec<f64>, Vec<f64>) {
    let src = MfSource::create();
    let first = src.join();
    println!("camera consumer join 0 (new section): {:.1} ms", first / 1e3);
    let mut v = Vec::new();
    for i in 1..=n {
        std::thread::sleep(Duration::from_millis(300));
        let t = src.join();
        println!("camera consumer join {i}: {:.1} ms", t / 1e3);
        v.push(t);
    }
    (vec![first], v)
}
