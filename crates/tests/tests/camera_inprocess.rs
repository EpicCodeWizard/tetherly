//! `api::run` in the test process against the usbmux fake: restart, already running, early stop.

use tetherly_tests::camera::fake;

use camera_windows::api::{self, Options};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tetherly_windows::{Controller, Ctx, Host, Stream};

#[derive(Default)]
struct Cap {
    lines: Mutex<Vec<String>>,
    ready: Mutex<Option<String>>,
}

impl Host for Cap {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, d: &str) {
        *self.ready.lock().unwrap() = Some(d.to_string());
    }
}

struct Running {
    cap: Arc<Cap>,
    ctl: Controller,
    t: std::thread::JoinHandle<i32>,
}

fn opts() -> Options {
    Options {
        amds_boost: false,
        frame_server_boost: false,
        stats: true,
        // the fake AMDS lives in this process: its sockets are ours too
        abort_on_foreign_sockets: false,
        ..Default::default()
    }
}

fn start() -> Running {
    let cap = Arc::new(Cap::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let t = std::thread::spawn(move || api::run(opts(), ctx));
    Running { cap, ctl, t }
}

fn wait_ready(r: &Running, secs: u64) -> String {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(d) = r.cap.ready.lock().unwrap().clone() {
            return d;
        }
        assert!(
            !r.t.is_finished(),
            "run returned before ready: {:#?}",
            r.cap.lines.lock().unwrap()
        );
        assert!(
            Instant::now() < end,
            "no ready within {secs} s: {:#?}",
            r.cap.lines.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stop(r: Running, max: Duration) -> (i32, Vec<String>, Duration) {
    let t0 = Instant::now();
    r.ctl.stop.stop();
    while !r.t.is_finished() {
        assert!(t0.elapsed() < max, "run did not return within {max:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let code = r.t.join().unwrap();
    let lines = r.cap.lines.lock().unwrap().clone();
    (code, lines, t0.elapsed())
}

#[test]
fn run_twice_already_running_and_stop_while_waiting() {
    let Some(td) = fake::testdata() else {
        eprintln!("testdata missing; skipped");
        return;
    };
    let camera_off = Arc::new(AtomicBool::new(false));
    let port = fake::start(std::fs::read(td).unwrap(), camera_off.clone());
    // test-process environment only (the api itself never sets variables)
    {
        std::env::set_var("CAMERAFY_TEST_AMDS_PORT", port.to_string());
        std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("CamerafyIp{}", std::process::id()));
        std::env::set_var("CAMERAFY_TEST_NO_CAMERAS", "1");
    }

    for round in 1..=2 {
        let r = start();
        let detail = wait_ready(&r, 40);
        assert!(
            detail.contains("Fake-Phone Webcam (Tether fast)") && detail.ends_with("1920x1080"),
            "{detail}"
        );
        std::thread::sleep(Duration::from_secs(4)); // past the 120-frame warm-up
        let (code, lines, took) = stop(r, Duration::from_secs(15));
        assert_eq!(code, 0, "round {round}: {lines:#?}");
        assert!(
            lines.iter().any(|l| l.contains(" fps | OURS")),
            "round {round}: no frames"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("OURS last byte->publish")),
            "round {round}: no --stats table"
        );
        assert_eq!(
            api::live_objects(),
            (0, 0),
            "round {round}: CUDA context or section left behind"
        );
        assert_eq!(
            tetherly_windows::process::holders(tetherly_windows::process::PRIORITY_CLASS),
            0
        );
        eprintln!("round {round}: stop took {took:?}");
    }

    // a second run while one holds the instance mutex
    let a = start();
    wait_ready(&a, 40);
    let cap = Arc::new(Cap::default());
    let (ctx, _ctl) = Ctx::new(cap.clone());
    let t0 = Instant::now();
    assert_eq!(api::run(opts(), ctx), api::EXIT_ALREADY_RUNNING);
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(
        cap.lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("already running"))
    );
    let (code, _, _) = stop(a, Duration::from_secs(15));
    assert_eq!(code, 0);

    // the app is there but its camera is off (no Hello): run waits; a stop ends it promptly
    camera_off.store(true, Ordering::SeqCst);
    let w = start();
    let end = Instant::now() + Duration::from_secs(20);
    while !w
        .cap
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("waiting for the camera on the phone"))
    {
        assert!(
            Instant::now() < end,
            "never waited: {:#?}",
            w.cap.lines.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let (code, _, took) = stop(w, Duration::from_secs(5));
    assert_eq!(code, 1);
    assert!(
        took < Duration::from_secs(3),
        "stop while waiting took {took:?}"
    );
    assert_eq!(api::live_objects(), (0, 0));
    camera_off.store(false, Ordering::SeqCst);
}
