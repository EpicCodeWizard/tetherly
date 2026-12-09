//! The sources against the loopback fake phone, and `api::once` / `api::run` as the old exe's
//! `once` and `watch` used them (the exe is gone: they run in process here).
//!
//! Each source is tied to a transport: the cable gives lockdown only, Wi-Fi the app's `status`
//! service only (Bluetooth, the phone's own GATT, has no fake here). `sources` names the source
//! of every field.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tetherly_ios::{Config, Logger, api};
use tetherly_tests::status::fake as common;
use tetherly_windows::{Ctx, Host, Stream};

/// `LOCALAPPDATA` is process-wide: tests that change it take turns.
static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn cfg(addr: &str) -> Config {
    Config {
        lockdown_mux: addr.into(),
    }
}

fn opts(addr: &str) -> api::Options {
    api::Options {
        usbmux: Some(addr.into()),
        ..Default::default()
    }
}

/// Every log line, in order.
fn capture() -> (Logger, Arc<Mutex<Vec<String>>>) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let l2 = lines.clone();
    let log = Logger::default().with_sink(Arc::new(move |l: &str| l2.lock().unwrap().push(l.to_owned())));
    (log, lines)
}

#[derive(Default)]
struct Capture {
    ready: Mutex<Vec<String>>,
    events: Mutex<Vec<(Instant, String)>>,
    logs: Mutex<Vec<String>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.logs.lock().unwrap().push(line.to_owned());
    }
    fn ready(&self, detail: &str) {
        self.ready.lock().unwrap().push(detail.to_owned());
    }
    fn event(&self, _kind: &str, json: &str) {
        self.events.lock().unwrap().push((Instant::now(), json.to_owned()));
    }
}

/// `api::run` on its own thread (it has its own runtime) while the fake keeps running here.
async fn run_api(o: api::Options) -> (i32, Arc<Capture>) {
    let cap = Arc::new(Capture::default());
    let (ctx, _ctl) = Ctx::new(cap.clone());
    let code = tokio::task::spawn_blocking(move || api::run(o, ctx)).await.unwrap();
    (code, cap)
}

fn tmpdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("device-status-test-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Every field came from `from`, and these fields are among them.
fn sources_are(snap: &tetherly_ios::Snapshot, from: &str, fields: &[&str]) {
    assert!(snap.sources.values().all(|v| *v == from), "{:?}", snap.sources);
    for f in fields {
        assert_eq!(snap.sources.get(f), Some(&from), "{f}: {:?}", snap.sources);
    }
}

#[tokio::test]
async fn once_on_the_cable_uses_lockdown_only() {
    // the app is up on Wi-Fi too: a live lockdown session means the cable, which ignores it
    let fake = common::start(common::Opts::default()).await;
    let t0 = Instant::now();
    let (snap, _) = tetherly_ios::once(
        cfg(&fake.addr),
        Logger::default(),
        Duration::from_secs(10),
        std::future::pending(),
    )
    .await;
    assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}", t0.elapsed());
    assert!(snap.connected);
    assert_eq!(snap.via, Some("usb"));
    assert_eq!(snap.percent, Some(83));
    assert_eq!(snap.percent_source, Some("lockdown"));
    let l = snap.lockdown.unwrap();
    assert!(l.charging && l.external_connected && !l.fully_charged);
    assert_eq!((snap.plugged_in, snap.charging, snap.full), (Some(true), Some(true), Some(false)));
    assert_eq!(snap.name.as_deref(), Some(common::DEVICE_NAME));
    assert_eq!(snap.model_number.as_deref(), Some("MQ0T3LL/A"));
    assert_eq!((snap.tz_offset, snap.time_pattern.as_deref()), (Some(common::TZ_OFFSET as i32), Some("HH:mm")));
    assert!(snap.clock.as_deref().is_some_and(|c| c.contains(':')));
    // nothing from the app on the cable, though it answered on the link
    assert!(snap.app.is_none() && snap.low_power.is_none() && snap.thermal.is_none());
    sources_are(&snap, "lockdown", &["percent", "pluggedIn", "name", "time", "clock", "storageTotal"]);
    let seen = fake.seen.lock().unwrap();
    assert!(seen.client_cert, "the pairing record's certificate was not presented");
    assert!(seen.stop_session, "no StopSession: {:?}", seen.lockdown);
    // only lockdown uses usbmux now (tags 1 / 2 / 3); the app's line rides the data link
    assert!(seen.mux.contains(&(3, "Connect".into())) && !seen.mux.contains(&(2, "Connect".into())));
    assert!(seen.mux.contains(&(2, "ReadPairRecord".into())));
}

#[tokio::test]
async fn plain_lockdown_without_ssl() {
    let fake = common::start(common::Opts {
        tls: false,
        battery: vec![12],
        ..Default::default()
    })
    .await;
    let (snap, _) = tetherly_ios::once(
        cfg(&fake.addr),
        Logger::default(),
        Duration::from_secs(10),
        std::future::pending(),
    )
    .await;
    assert_eq!(snap.percent, Some(12));
    assert!(!fake.seen.lock().unwrap().client_cert);
}

#[tokio::test]
async fn cable_without_the_link() {
    // no link at all (the app is not needed on the cable): lockdown fills everything
    let fake = common::start(common::Opts::cable_only()).await;
    let (snap, st) = tetherly_ios::once(
        cfg(&fake.addr),
        Logger::default(),
        Duration::from_secs(10),
        std::future::pending(),
    )
    .await;
    assert!(st.app_failed);
    assert!(snap.connected);
    assert_eq!((snap.via, snap.percent), (Some("usb"), Some(83)));
    assert!(snap.clock.is_some() && snap.app.is_none());
    sources_are(&snap, "lockdown", &["percent", "clock"]);
}

#[tokio::test]
async fn wifi_uses_the_app_only() {
    let fake = common::start(common::Opts::wifi_only()).await;
    let (log, lines) = capture();
    let (snap, st) = tetherly_ios::once(cfg(&fake.addr), log, Duration::from_secs(10), std::future::pending()).await;
    assert!(st.lockdown_failed, "{:?}", lines.lock().unwrap());
    assert!(snap.connected);
    // the fake phone's transport is wifi:loopback
    assert_eq!(snap.via, Some("wifi"));
    // no battery percent on Wi-Fi (the owner's chart), though the app's line carries one
    assert_eq!((snap.percent, snap.percent_source), (None, None));
    assert_eq!((snap.low_power, snap.plugged_in), (Some(false), Some(true)));
    assert_eq!(snap.time_pattern.as_deref(), Some("h:mm"));
    assert!(snap.lockdown.is_none() && snap.name.is_none());
    assert_eq!(snap.app.as_ref().unwrap()["percent"], 85);
    sources_are(&snap, "app", &["lowPower", "pluggedIn", "clock"]);
    assert!(!snap.sources.contains_key("percent"));
    assert!(
        lines.lock().unwrap().iter().any(|l| l.contains("link: connected (wifi:loopback)")),
        "{:?}",
        lines.lock().unwrap()
    );
}

#[tokio::test]
async fn once_prints_one_snapshot() {
    let fake = common::start(common::Opts::default()).await;
    let tmp = tmpdir("once");
    let _env = ENV.lock().await;
    // Keep the change log out of the real %LOCALAPPDATA%.
    let saved = std::env::var_os("LOCALAPPDATA");
    std::env::set_var("LOCALAPPDATA", &tmp);
    let o = opts(&fake.addr);
    let r = tokio::task::spawn_blocking(move || api::once(o, Duration::from_secs(10))).await.unwrap();
    if let Some(v) = saved {
        std::env::set_var("LOCALAPPDATA", v);
    }
    let line = r.unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    let j: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(j["connected"], true);
    assert_eq!(j["via"], "usb");
    assert_eq!(j["percent"], 83);
    assert_eq!(j["app"], Value::Null);
    assert!(j["clock"].as_str().is_some_and(|c| c.contains(':')));
    assert_eq!(j["sources"]["percent"], "lockdown");
    assert_eq!(j["sources"]["clock"], "lockdown");
    assert!(j["sources"].as_object().unwrap().values().all(|v| v == "lockdown"), "{j}");
    let log = std::fs::read_to_string(tmp.join("StatusMirror").join("log.txt")).unwrap();
    assert!(log.contains(" battery: lockdown session open\r\n"), "{log}");
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn once_without_phone_fails_fast() {
    let fake = common::start(common::Opts::no_phone()).await;
    let (log, lines) = capture();
    let t0 = Instant::now();
    let (snap, _) = tetherly_ios::once(cfg(&fake.addr), log, Duration::from_secs(10), std::future::pending()).await;
    assert!(t0.elapsed() < Duration::from_secs(5));
    let err = lines.lock().unwrap().join("\n");
    assert!(err.contains("battery: no phone"), "{err}");
    // no link, so no Wi-Fi: the app is not used
    assert!(err.contains("link: status app not used (Wi-Fi is not the active transport)"), "{err}");
    let j: Value = serde_json::from_str(&snap.to_line()).unwrap();
    assert_eq!(j["connected"], false);
    assert_eq!(j["percent"], Value::Null);
    assert!(snap.sources.is_empty(), "{:?}", snap.sources);
    let o = api::Options {
        no_log_file: true,
        ..opts(&fake.addr)
    };
    let t0 = Instant::now();
    let e = tokio::task::spawn_blocking(move || api::once(o, Duration::from_secs(10))).await.unwrap().unwrap_err();
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(e.starts_with("No status from the phone"), "{e}");
}

#[tokio::test]
async fn once_without_usbmux_explains() {
    // holds the fake phone's turn with no link up, so no other test's app line shows up here
    let _fake = common::start(common::Opts::no_phone()).await;
    // Bind and drop to get a port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (log, lines) = capture();
    let (snap, _) = tetherly_ios::once(
        cfg(&format!("127.0.0.1:{port}")),
        log,
        Duration::from_secs(10),
        std::future::pending(),
    )
    .await;
    assert!(!snap.connected && snap.percent.is_none());
    let err = lines.lock().unwrap().join("\n");
    assert!(
        err.contains("cannot reach Apple Mobile Device Service at 127.0.0.1:"),
        "{err}"
    );
}

#[tokio::test]
async fn run_rejects_bad_usbmux() {
    let (code, cap) = run_api(api::Options {
        usbmux: Some("nope".into()),
        no_log_file: true,
    })
    .await;
    assert_eq!(code, 2);
    assert!(cap.ready.lock().unwrap().is_empty());
    assert!(cap.logs.lock().unwrap().join("\n").contains("expected host:port"));
}

#[tokio::test]
async fn run_streams_changes_and_stops() {
    let fake = common::start(common::Opts {
        battery: vec![83, 83, 84],
        ..common::Opts::cable_only()
    })
    .await;
    let cap = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let o = api::Options {
        no_log_file: true,
        ..opts(&fake.addr)
    };
    let h = tokio::task::spawn_blocking(move || api::run(o, ctx));
    let t0 = Instant::now();
    while cap.ready.lock().unwrap().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(5), "no ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let parse = |c: &Capture| -> Vec<(Instant, Value)> {
        c.events.lock().unwrap().iter().map(|(at, j)| (*at, serde_json::from_str(j).unwrap())).collect()
    };
    let t0 = Instant::now();
    let mut got = Vec::new();
    while t0.elapsed() < Duration::from_secs(8) {
        got = parse(&cap);
        if got.last().is_some_and(|(_, j)| j["percent"] == 84) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let last = &got.last().unwrap().1;
    assert_eq!(last["percent"], 84, "{got:?}");
    // the cable: lockdown's values, nothing only the app knows
    assert_eq!((&last["via"], &last["pluggedIn"], &last["timePattern"]), (&Value::from("usb"), &Value::from(true), &Value::from("HH:mm")));
    assert_eq!(last["lowPower"], Value::Null);
    assert_eq!(last["sources"]["percent"], "lockdown");
    assert!(got.iter().any(|(_, j)| j["connected"] == true && j["percent"] == 83));
    // Steady state still emits at least once a second.
    let n = got.len();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let later = parse(&cap);
    assert!(later.len() >= n + 2, "{} new lines in 2.5 s", later.len() - n);
    for w in later[n - 1..].windows(2) {
        assert!(w[1].0 - w[0].0 < Duration::from_millis(1300), "no line for 1.3 s");
    }

    ctl.stop.stop();
    let code = tokio::time::timeout(Duration::from_secs(5), h)
        .await
        .expect("run did not return after stop")
        .unwrap();
    assert_eq!(code, 0);
    assert!(
        fake.seen.lock().unwrap().stop_session,
        "StopSession was not sent on shutdown"
    );
}
