//! The in-process API: start, ready, stop, start again in one process; stop while still waiting
//! for the phone; "already running". Replay data and the bundled libusb0.dll only, no phone.

use screen_mirror_windows::api;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tetherly_windows::{Ctx, Host, Stream};

#[derive(Default)]
struct Capture {
    lines: Mutex<Vec<String>>,
    ready: Mutex<u32>,
    events: Mutex<Vec<(String, String)>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, _d: &str) {
        *self.ready.lock().unwrap() += 1;
    }
    fn event(&self, kind: &str, json: &str) {
        self.events
            .lock()
            .unwrap()
            .push((kind.to_string(), json.to_string()));
    }
}

// The tests share process-wide state (one mirror at a time), so they run one after another.
static SERIAL: Mutex<()> = Mutex::new(());

fn recording() -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../screen-mirror/testdata/captures/live18.vrec");
    p.exists().then_some(p)
}

fn wait_ready(h: &Capture, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if *h.ready.lock().unwrap() > 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn quiet(mut o: api::Options) -> api::Options {
    // Never touch the power plan or this machine's priorities from a test.
    o.boost = false;
    o.mmcss = false;
    o.pin_threads = false;
    o.show_window = false;
    o
}

#[test]
fn replay_twice_in_one_process_and_stop() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = recording() else {
        eprintln!("skipped: live18.vrec not found");
        return;
    };
    if gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared).is_err() {
        eprintln!("skipped: no NVDEC");
        return;
    }
    for round in 0..2 {
        let o = quiet(
            api::Options::from_args(&[
                "--replay".into(),
                rec.display().to_string(),
                "--stats".into(),
            ])
            .unwrap(),
        );
        let host = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(host.clone());
        let t = std::thread::spawn(move || api::run(o, ctx));
        assert!(
            wait_ready(&host, Duration::from_secs(30)),
            "round {round}: no ready"
        );
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end
            && !host
                .lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("shown") && !l.contains("shown 0 "))
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        let has_rx = |h: &Capture| {
            h.events
                .lock()
                .unwrap()
                .iter()
                .any(|(k, j)| k == "latency" && j.contains("\"name\":\"receiver\""))
        };
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end && !has_rx(&host) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            has_rx(&host),
            "round {round}: no latency event with the receiver stage"
        );
        {
            let ev = host.events.lock().unwrap();
            let (_, j) = ev.iter().rev().find(|(k, _)| k == "latency").unwrap();
            assert!(
                j.starts_with("{\"feature\":\"screen-mirror\",\"stages\":[")
                    && j.contains("\"p99_us\":"),
                "{j}"
            );
        }
        let t0 = Instant::now();
        ctl.stop.stop();
        let code = t.join().unwrap();
        assert_eq!(code, 0, "round {round}");
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "stop took {:?}",
            t0.elapsed()
        );
        eprintln!("round {round}: replay stop took {:?}", t0.elapsed());
        // The shared CUDA context goes with its last user (nothing else holds it in this test).
        assert!(
            gpu_nvidia::context::wait_released(Duration::from_secs(3)),
            "round {round}: CUDA context left behind"
        );
        let lines = host.lines.lock().unwrap();
        let summary = lines
            .iter()
            .find(|l| l.starts_with("presented "))
            .expect("summary line");
        assert!(summary.contains("map errors 0, copy errors 0"), "{summary}");
        assert!(
            !lines.iter().any(|l| l.contains("presented 0,")),
            "round {round}: nothing presented"
        );
    }
}

#[test]
fn already_running_in_process() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = recording() else {
        eprintln!("skipped: live18.vrec not found");
        return;
    };
    if gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared).is_err() {
        eprintln!("skipped: no NVDEC");
        return;
    }
    let o =
        quiet(api::Options::from_args(&["--replay".into(), rec.display().to_string()]).unwrap());
    let host = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(host.clone());
    let t = std::thread::spawn(move || api::run(o.clone(), ctx));
    assert!(wait_ready(&host, Duration::from_secs(30)));
    let h2 = Arc::new(Capture::default());
    let (ctx2, _ctl2) = Ctx::new(h2.clone());
    assert_eq!(
        api::run(api::Options::default(), ctx2),
        api::ALREADY_RUNNING_IN_PROCESS
    );
    ctl.stop.stop();
    assert_eq!(t.join().unwrap(), 0);
}

/// A stop must end the retrying USB source promptly. Needs libusb0.dll next to the test exe.
#[test]
fn stop_while_waiting_for_the_phone() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../screen-mirror/windows/third_party/libusb-win32-1.4.0.2/bin/amd64/libusb0.dll");
    let exe_dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let dst = exe_dir.join("libusb0.dll");
    if !dst.exists() && (!src.exists() || std::fs::copy(&src, &dst).is_err()) {
        eprintln!("skipped: libusb0.dll not available");
        return;
    }
    if gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared).is_err() {
        eprintln!("skipped: no NVDEC");
        return;
    }
    if !screen_mirror_windows::usb::probe::find_apple_devices(false).is_empty() {
        eprintln!("skipped: an Apple device is attached; this test must not touch a phone");
        return;
    }
    for _ in 0..2 {
        let host = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(host.clone());
        let t = std::thread::spawn(move || api::run(quiet(api::Options::default()), ctx));
        assert!(
            wait_ready(&host, Duration::from_secs(30)),
            "{:?}",
            host.lines.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(800));
        let t0 = Instant::now();
        ctl.stop.stop();
        assert_eq!(t.join().unwrap(), 0);
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "stop took {:?}: {:?}",
            t0.elapsed(),
            host.lines.lock().unwrap()
        );
        eprintln!("stop while waiting for the phone took {:?}", t0.elapsed());
        assert!(
            gpu_nvidia::context::wait_released(Duration::from_secs(3)),
            "CUDA context left behind"
        );
        assert!(
            host.lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("waiting for the phone"))
        );
    }
}

#[test]
fn muxd_already_running_returns_at_once() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    use windows_mic::Win32::System::Threading::CreateMutexW;
    // hold csmuxd's mutex like a running csmuxd: run must not start (no port 27015, no AMDS)
    let m = unsafe {
        CreateMutexW(
            None,
            false,
            windows_mic::core::w!("Local\\ContinuityScreen.Muxd"),
        )
    }
    .unwrap();
    for _ in 0..2 {
        let host = Arc::new(Capture::default());
        let (ctx, _ctl) = Ctx::new(host.clone());
        assert_eq!(api::muxd::run(api::muxd::Options::default(), ctx), 0);
        assert!(
            host.lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("already running"))
        );
        assert_eq!(*host.ready.lock().unwrap(), 0);
    }
    unsafe {
        let _ = windows_mic::Win32::Foundation::CloseHandle(m);
    }
}

#[test]
fn options_from_args_and_one_shots() {
    let o = api::Options::from_args(&[
        "--size".into(),
        "auto".into(),
        "--audio".into(),
        "--fullscreen".into(),
        "--stats".into(),
    ])
    .unwrap();
    assert!(!o.size_native && o.audio && !o.windowed && o.stats);
    assert!(api::Options::from_args(&["phone-test".into()]).is_err());
    let m = api::muxd::Options::from_args(&[
        "--serial".into(),
        "0000-ABCD".into(),
        "--priority".into(),
        "normal".into(),
    ])
    .unwrap();
    assert_eq!(
        (m.serial.as_str(), m.high, m.take_over),
        ("0000ABCD", false, true)
    );
    let pf = tetherly_tests::mirror::preflight(true);
    let json = pf.as_ref().unwrap_or_else(|e| e);
    assert!(
        json.starts_with('[') && json.contains("\"check\":\"libusb0.dll\""),
        "{json}"
    );
}
