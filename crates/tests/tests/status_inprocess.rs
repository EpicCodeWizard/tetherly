//! `api::run` / `api::once` inside the test process, against the loopback fake phone.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tetherly_ios::api;
use tetherly_tests::status::fake as common;
use tetherly_windows::{Controller, Ctx, Host, Stream};

#[derive(Default)]
struct Capture {
    ready: Mutex<Vec<String>>,
    events: Mutex<Vec<(String, String)>>,
    logs: Mutex<Vec<String>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.logs.lock().unwrap().push(line.to_owned());
    }
    fn ready(&self, detail: &str) {
        self.ready.lock().unwrap().push(detail.to_owned());
    }
    fn event(&self, kind: &str, json: &str) {
        self.events.lock().unwrap().push((kind.to_owned(), json.to_owned()));
    }
}

fn opts(addr: &str) -> api::Options {
    api::Options {
        usbmux: Some(addr.into()),
        no_log_file: true,
    }
}

fn start(o: api::Options) -> (Arc<Capture>, Controller, std::thread::JoinHandle<i32>) {
    let cap = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let h = std::thread::spawn(move || api::run(o, ctx));
    (cap, ctl, h)
}

fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn stop_and_join(ctl: &Controller, h: std::thread::JoinHandle<i32>, limit: Duration) -> i32 {
    let t0 = Instant::now();
    ctl.stop.stop();
    while !h.is_finished() {
        assert!(t0.elapsed() < limit, "run did not return within {limit:?} after stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    h.join().unwrap()
}

/// The fake phone on its own thread and runtime, so `api::run` sees no ambient runtime.
fn start_fake(o: common::Opts) -> common::Fake {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            tx.send(common::start(o).await).unwrap();
            std::future::pending::<()>().await
        });
    });
    rx.recv().unwrap()
}

#[test]
fn run_twice_in_one_process() {
    let fake = start_fake(common::Opts::default());
    for round in 1..=2 {
        let (cap, ctl, h) = start(opts(&fake.addr));
        let full = wait_for(Duration::from_secs(8), || {
            cap.events.lock().unwrap().iter().any(|(k, j)| {
                let v: Value = serde_json::from_str(j).unwrap();
                k == "status" && v["connected"] == true && v["percent"] == 83
            })
        });
        assert!(
            full,
            "round {round}: no full status; logs {:?}",
            cap.logs.lock().unwrap()
        );
        let ready = cap.ready.lock().unwrap().clone();
        assert_eq!(ready.len(), 1);
        assert!(
            ready[0].starts_with("lockdown=127.0.0.1:") && ready[0].ends_with("service=status"),
            "{ready:?}"
        );
        assert_eq!(stop_and_join(&ctl, h, Duration::from_secs(4)), 0);
        let seen = fake.seen.lock().unwrap();
        assert!(seen.stop_session, "round {round}: no StopSession");
        assert_eq!(seen.lockdown.iter().filter(|r| *r == "StartSession").count(), round);
    }
}

#[test]
fn stop_while_waiting_for_the_phone() {
    let fake = start_fake(common::Opts::no_phone());
    let (cap, ctl, h) = start(opts(&fake.addr));
    assert!(wait_for(Duration::from_secs(3), || !cap
        .ready
        .lock()
        .unwrap()
        .is_empty()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stop_and_join(&ctl, h, Duration::from_secs(2)), 0);
    let logs = cap.logs.lock().unwrap();
    assert!(logs.iter().any(|l| l == "battery: no phone"), "{logs:?}");
    let last: Value = serde_json::from_str(&cap.events.lock().unwrap().last().unwrap().1).unwrap();
    assert_eq!(last["connected"], false);
}

#[test]
fn bad_options_return_2_without_ready() {
    let (cap, _ctl, h) = start(api::Options {
        usbmux: Some("nope".into()),
        ..Default::default()
    });
    assert_eq!(h.join().unwrap(), 2);
    assert!(cap.ready.lock().unwrap().is_empty());
    assert!(cap.logs.lock().unwrap()[0].contains("expected host:port"));
}

#[test]
fn once_returns_the_snapshot() {
    let fake = start_fake(common::Opts::default());
    let j: Value = serde_json::from_str(&api::once(opts(&fake.addr), Duration::from_secs(10)).unwrap()).unwrap();
    assert_eq!(j["connected"], true);
    assert_eq!(j["percent"], 83);
    // one fake at a time: the link and the fake phone are process-wide
    drop(fake);
    let none = start_fake(common::Opts::no_phone());
    let e = api::once(opts(&none.addr), Duration::from_secs(10)).unwrap_err();
    assert!(
        e.starts_with("No status from the phone.") && e.contains("Last log: "),
        "{e}"
    );
}

#[test]
fn options_from_args() {
    let o = api::Options::from_args(&[
        "--usbmux".into(),
        "127.0.0.1:5".into(),
        "watch".into(),
    ])
    .unwrap();
    assert_eq!(
        (o.usbmux.as_deref(), o.no_log_file),
        (Some("127.0.0.1:5"), false)
    );
    assert!(api::Options::from_args(&[]).unwrap().usbmux.is_none());
    assert!(api::Options::from_args(&["--usbmux".into(), "x".into()]).is_err());
    assert!(api::Options::from_args(&["once".into()]).is_err());
}

#[test]
fn install_preflight_json() {
    // Install checks only: a TCP connect to 127.0.0.1:27015, sc.exe and tasklist. No phone access.
    let json = tetherly_tests::status::preflight(true).unwrap_or_else(|e| e);
    let v: Vec<Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(v.len(), 2);
    assert!(v.iter().all(|c| c["kind"] == "install" && c["event"] == "preflight"));
}

#[test]
fn phone_test_main_rejects_bad_flags() {
    assert_eq!(tetherly_tests::status::phone_test_main(&["--step".into(), "9".into()]), 2);
}
