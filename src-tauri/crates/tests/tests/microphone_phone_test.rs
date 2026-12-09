// phone-test against the data link's fake phone (datalink::testing) serving the app's
// "microphone" service, with --no-sw --no-hw so nothing is registered or attached.
use tetherly_tests::microphone::{self, common};
use tetherly_windows::{Ctx, Host, Stream};

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use datalink::Priority;
use datalink::testing::FakePhone;
use microphone_windows::app::SERVICE;
use microphone_windows::qpc::{qpc, ticks_to_us};
use microphone_windows::wire;

fn now_us() -> u64 {
    ticks_to_us(qpc() as i64) as u64
}

fn sideband(mut s: impl Read + Write) {
    let info = wire::StreamInfo {
        format: wire::F32 as u16,
        sample_rate: 48000,
        channels: 1,
        io_buffer_frames: 48,
        ..Default::default()
    };
    if s.write_all(&wire::hello(&info, "Fake Phone", "Bottom"))
        .is_err()
    {
        return;
    }
    let mut buf = [0u8; 4096];
    loop {
        if s.read_exact(&mut buf[..8]).is_err() {
            return;
        }
        let len = wire::get32(&buf) as usize;
        let ty = wire::get16(&buf[4..]);
        if !(4..=4092).contains(&len) || s.read_exact(&mut buf[8..len + 4]).is_err() {
            return;
        }
        if ty == wire::CLOCK_PING {
            let now = now_us();
            let mut m = [0u8; wire::PONG_SIZE];
            wire::put32(&mut m, wire::PONG_SIZE as u32 - 4);
            wire::put16(&mut m[4..], wire::CLOCK_PONG);
            m[8..12].copy_from_slice(&buf[8..12]);
            m[16..24].copy_from_slice(&buf[16..24]);
            wire::put64(&mut m[24..], now);
            wire::put64(&mut m[32..], now);
            if s.write_all(&m).is_err() {
                return;
            }
        }
    }
}

fn audio(mut s: impl Write) {
    let start = std::time::Instant::now();
    let mut phase = 0f64;
    for seq in 1u32.. {
        let mut payload = Vec::with_capacity(48 * 4);
        for _ in 0..48 {
            payload.extend_from_slice(&((0.1 * phase.sin()) as f32).to_le_bytes());
            phase += 2.0 * std::f64::consts::PI * 440.0 / 48000.0;
        }
        let now = now_us();
        let p = wire::Packet {
            seq,
            frames: 48,
            sample_rate: 48000,
            channels: 1,
            format: wire::F32,
            payload_bytes: payload.len() as u32,
            capture_us: now - 1000,
            callback_us: now,
            send_us: now,
            ..Default::default()
        };
        let mut h = [0u8; 64];
        wire::write_header(&mut h, &p);
        if s.write_all(&h).is_err() || s.write_all(&payload).is_err() {
            return;
        }
        let due = Duration::from_millis(seq as u64);
        if let Some(d) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(d);
        }
    }
}

/// The phone app's "microphone" service on the data link's fake phone: Hello on the sideband
/// (interactive) channel, a 440 Hz tone on the audio (realtime) one. In-process pipes, so the
/// tester's USB-only socket check sees no sockets of the fake.
struct FakeApp {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FakeApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        FakePhone::global().unserve(SERVICE);
    }
}

fn fake_app() -> FakeApp {
    let mut svc = FakePhone::global().serve(SERVICE);
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    let thread = std::thread::spawn(move || {
        while !st.load(Ordering::SeqCst) {
            let Some(a) = svc.accept(Duration::from_millis(200)) else { continue };
            let realtime = a.priority == Priority::Realtime;
            let s = a.into_blocking();
            std::thread::spawn(move || if realtime { audio(s) } else { sideband(s) });
        }
    });
    FakeApp { stop, thread: Some(thread) }
}

/// Collects the tester's progress records and prints its lines.
struct Events(Mutex<Vec<serde_json::Value>>);

impl Host for Events {
    fn log(&self, _s: Stream, line: &str) {
        eprintln!("{line}");
    }
    fn ready(&self, _detail: &str) {}
    fn event(&self, kind: &str, json: &str) {
        if kind == "phone-test" {
            if let Ok(v) = serde_json::from_str(json) {
                self.0.lock().unwrap().push(v);
            }
        }
    }
}

/// A port nothing listens on: the tester no longer talks to usbmuxd, and must not reach a real one.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The guided test in this process, its lines and records through a host (as the window runs it).
fn run_tester(extra: &[&str], appdata: &PathBuf) -> (i32, Vec<serde_json::Value>) {
    // the fake phone's link is up (or deliberately down): never bring up the real cable link
    microphone::phone_test::NO_LINK_SETUP.store(true, Ordering::SeqCst);
    let port = closed_port().to_string();
    let args: Vec<String> = [
        "--non-interactive",
        "--json",
        "--no-sw",
        "--no-hw",
        "--no-boost",
        "--usbmux-port",
        &port,
    ]
    .iter()
    .chain(extra)
    .map(|s| s.to_string())
    .collect();
    let a = microphone::parse_phone_test(&args).unwrap();
    // the report folder; the tests hold common::section(), so one runs at a time
    std::env::set_var("LOCALAPPDATA", appdata);
    let host = Arc::new(Events(Mutex::new(Vec::new())));
    let (ctx, _ctl) = Ctx::new(host.clone());
    let code = microphone::phone_test(a, ctx);
    let events = std::mem::take(&mut *host.0.lock().unwrap());
    (code, events)
}

fn step(events: &[serde_json::Value], n: u64) -> String {
    events
        .iter()
        .find(|e| e["type"] == "step" && e["step"] == n)
        .map(|e| e["result"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

fn appdata(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "microphone-phone-test-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn reports(dir: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_dir(dir.join("Tetherly").join("phone-test"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("microphone-"))
                .map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn phone_test_against_fakes() {
    let _g = common::section();
    let phone = FakePhone::start().unwrap();
    let _p = phone.lock();
    phone.plug().unwrap();
    let _app = fake_app();

    let dir = appdata("all");
    let (code, ev) = run_tester(&[], &dir);
    for name in ["link", "app_streaming"] {
        let c = ev
            .iter()
            .find(|e| e["type"] == "check" && e["name"] == name)
            .expect(name);
        assert_eq!(c["ok"], true, "{name}: {c}");
    }
    assert_eq!(step(&ev, 1), "PASS");
    assert_eq!(step(&ev, 2), "SKIP");
    assert_eq!(step(&ev, 3), "SKIP");
    assert_eq!(step(&ev, 4), "PASS", "{ev:?}");
    assert_eq!(step(&ev, 5), "PASS", "{ev:?}");
    assert_eq!(step(&ev, 6), "PASS", "{ev:?}");
    assert_eq!(code, 0);
    let r = reports(&dir);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["failed"], 0);
    assert_eq!(r[0]["steps"].as_array().unwrap().len(), 6);
    let s4 = &r[0]["steps"][3]["numbers"];
    assert!(s4["ours_p99_us"].as_f64().unwrap() <= microphone::phone_test::MAX_OURS_P99_US);
    assert!(s4["capture_publish_p50_us"].as_f64().is_some());

    // one step on its own starts and stops the receiver itself
    let dir = appdata("one");
    let (code, ev) = run_tester(&["--step", "4"], &dir);
    assert_eq!(code, 0);
    assert_eq!(ev.iter().filter(|e| e["type"] == "step").count(), 1);
    assert_eq!(step(&ev, 4), "PASS");

    let dir = appdata("pre");
    let (code, ev) = run_tester(&["--preflight-only"], &dir);
    assert_eq!(code, 0);
    assert!(
        ev.iter()
            .any(|e| e["type"] == "check" && e["name"] == "kernel_driver")
    );
    assert!(reports(&dir).is_empty());
}

#[test]
fn phone_test_without_link_fails_cleanly() {
    let _g = common::section();
    let phone = FakePhone::start().unwrap();
    let _p = phone.lock();
    phone.unplug();
    let dir = appdata("none");
    let (code, ev) = run_tester(&["--from", "5"], &dir);
    phone.plug().unwrap();
    assert_eq!(code, 1);
    let c = ev
        .iter()
        .find(|e| e["type"] == "check" && e["name"] == "link")
        .unwrap();
    assert_eq!(c["ok"], false);
    assert!(c["hint"].as_str().unwrap().contains("connect the phone in Tetherly"));
    assert_eq!(step(&ev, 5), "SKIP");
    assert_eq!(step(&ev, 6), "SKIP");
    assert_eq!(reports(&dir)[0]["failed"], 1);
}
