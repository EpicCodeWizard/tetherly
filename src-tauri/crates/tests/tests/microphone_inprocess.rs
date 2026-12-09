// The receiver as a library in one test process. Synthetic phone or the data link's fake phone
// only, no microphones created, no usbmuxd boost.
use tetherly_tests::microphone::common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use microphone_windows::api::{self, Mics, Options, Synthetic};
use tetherly_windows::{Ctx, Host, Stream, process};

#[derive(Default)]
struct Capture {
    lines: Mutex<Vec<String>>,
    ready: Mutex<Vec<String>>,
    events: Mutex<Vec<(String, String)>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, detail: &str) {
        self.ready.lock().unwrap().push(detail.to_string());
    }
    fn event(&self, kind: &str, json: &str) {
        self.events
            .lock()
            .unwrap()
            .push((kind.to_string(), json.to_string()));
    }
}

impl Capture {
    fn has(&self, needle: &str) -> bool {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains(needle))
    }
}

fn quiet() -> Options {
    Options {
        mics: Mics::None,
        mmcss: false,
        amds_boost: false,
        usbip_attach: false,
        ..Default::default()
    }
}

fn synthetic() -> Options {
    Options {
        synthetic: Some(Synthetic::default()),
        ..quiet()
    }
}

fn start(
    opts: Options,
) -> (
    std::thread::JoinHandle<i32>,
    tetherly_windows::Controller,
    Arc<Capture>,
) {
    let cap = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let t = std::thread::spawn(move || api::run(opts, ctx));
    (t, ctl, cap)
}

fn wait_for(what: impl Fn() -> bool, secs: u64) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if what() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Fails at once, not after the timeout, when the run already returned.
fn wait_ready(t: &std::thread::JoinHandle<i32>, cap: &Capture, secs: u64) -> bool {
    let ok = wait_for(
        || !cap.ready.lock().unwrap().is_empty() || t.is_finished(),
        secs,
    );
    assert!(
        !t.is_finished() || !cap.ready.lock().unwrap().is_empty(),
        "run returned before ready: {:?}",
        cap.lines.lock().unwrap()
    );
    ok
}

#[test]
fn start_ready_stop_twice_then_named_event() {
    let _g = common::section();
    for round in 0..2 {
        let (t, ctl, cap) = start(synthetic());
        assert!(wait_ready(&t, &cap, 15), "round {round}: no ready");
        assert!(
            wait_for(|| cap.has("pkt/s"), 5),
            "round {round}: no telemetry"
        );
        assert!(process::holders(process::PRIORITY_CLASS) >= 1);
        let s = Instant::now();
        ctl.stop.stop();
        let rc = t.join().unwrap();
        assert_eq!(rc, 0, "round {round}");
        assert!(
            s.elapsed() < Duration::from_secs(3),
            "round {round}: stop took {:?}",
            s.elapsed()
        );
        assert!(cap.has("shutting down"));
        assert_eq!(process::holders(process::PRIORITY_CLASS), 0);
        assert_eq!(process::holders(process::KEEP_AWAKE), 0);
    }
    // the named event, as Portal stops it
    let (t, _ctl, cap) = start(synthetic());
    assert!(wait_ready(&t, &cap, 15));
    use windows_mic::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    unsafe {
        let e = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            windows_mic::core::w!("Local\\ContinuityMicrophone.Stop"),
        )
        .unwrap();
        SetEvent(e).unwrap();
        let _ = windows_mic::Win32::Foundation::CloseHandle(e);
    }
    assert_eq!(t.join().unwrap(), 0);
}

#[test]
fn latency_event_once_a_second() {
    let _g = common::section();
    let (t, ctl, cap) = start(synthetic());
    assert!(wait_ready(&t, &cap, 15));
    assert!(
        wait_for(
            || cap.events.lock().unwrap().iter().any(|e| e.0 == "latency"),
            10
        ),
        "no latency event"
    );
    ctl.stop.stop();
    assert_eq!(t.join().unwrap(), 0);
    let ev = cap
        .events
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.0 == "latency")
        .unwrap()
        .1
        .clone();
    let j: serde_json::Value = serde_json::from_str(&ev).unwrap();
    assert_eq!(j["feature"], "microphone");
    let stages = j["stages"].as_array().unwrap();
    let names: Vec<&str> = stages.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"receive to publish"), "{ev}");
    assert!(names.contains(&"capture to publish"), "{ev}");
    let s = stages
        .iter()
        .find(|s| s["name"] == "receive to publish")
        .unwrap();
    // one second of 128-frame packets at 48 kHz is 375; the first event can cover less
    assert!(
        s["n"].as_u64().unwrap() > 0 && s["n"].as_u64().unwrap() <= 800,
        "{ev}"
    );
}

#[test]
fn synthetic_thread_runs_on_the_mic_ingest_cpus() {
    use tetherly_windows::cpu::{Role, plan};
    let _g = common::section();
    let mut want = plan().cpus(Role::MicIngest).to_vec();
    want.sort_unstable();
    for (pin, expect) in [(true, want), (false, Vec::new())] {
        microphone_windows::hot::forget_applied("synthetic");
        let (t, ctl, cap) = start(Options {
            pin_cpus: pin,
            ..synthetic()
        });
        assert!(wait_ready(&t, &cap, 15));
        assert!(wait_for(
            || microphone_windows::hot::applied_cpu_sets("synthetic").is_some(),
            5
        ));
        assert_eq!(
            microphone_windows::hot::applied_cpu_sets("synthetic"),
            Some(expect),
            "pin_cpus {pin}"
        );
        ctl.stop.stop();
        assert_eq!(t.join().unwrap(), 0);
    }
}

#[test]
fn second_run_is_already_running() {
    let _g = common::section();
    let (t, ctl, cap) = start(synthetic());
    assert!(wait_ready(&t, &cap, 15));
    let (t2, _c2, cap2) = start(synthetic());
    assert_eq!(t2.join().unwrap(), api::EXIT_ALREADY_RUNNING);
    assert!(cap2.has("already running"));
    ctl.stop.stop();
    assert_eq!(t.join().unwrap(), 0);
    let (t3, c3, cap3) = start(synthetic());
    assert!(wait_ready(&t3, &cap3, 15));
    c3.stop.stop();
    assert_eq!(t3.join().unwrap(), 0);
}

#[test]
fn stop_while_waiting_for_the_app() {
    let _g = common::section();
    // the link is up but the app offers no microphone (turned off): open fails `unknown`
    let phone = datalink::testing::FakePhone::start().unwrap();
    let _p = phone.lock();
    phone.plug().unwrap();
    phone.unserve(microphone_windows::app::SERVICE);
    let (t, ctl, cap) = start(quiet());
    assert!(
        wait_for(|| cap.has("the phone is connected but its microphone is off"), 15),
        "{:?}",
        cap.lines.lock().unwrap()
    );
    let s = Instant::now();
    ctl.stop.stop();
    let rc = t.join().unwrap();
    assert_eq!(
        rc, 1,
        "the exe returned 1 when stopped before the app answered"
    );
    assert!(
        s.elapsed() < Duration::from_millis(1500),
        "stop took {:?}",
        s.elapsed()
    );
    assert!(cap.ready.lock().unwrap().is_empty());
    assert_eq!(process::holders(process::PRIORITY_CLASS), 0);
}

#[test]
fn options_from_args_round_trip() {
    let o = Options::from_args(&[
        "--mics".into(),
        "hw".into(),
        "--jitter-ms".into(),
        "3".into(),
        "--name".into(),
        "Phone".into(),
    ])
    .unwrap();
    assert_eq!(o.mics, Mics::Hw);
    assert_eq!(o.jitter_ms, 3.0);
    assert_eq!(o.name.as_deref(), Some("Phone"));
    let i = o.to_internal().unwrap();
    assert!(i.no_sw && !i.no_hw && i.name_override == "Phone");
    let d = Options::default();
    assert_eq!(
        (d.mics, d.usbip_port, d.jitter_ms, d.ds_catchup_ms),
        (Mics::Both, 3241, 2.0, 100.0)
    );
    assert!(Options::from_args(&["--bogus".into()]).is_err());
}

#[test]
fn preflight_install_only_is_json() {
    let j: serde_json::Value = serde_json::from_str(&api::preflight(true).unwrap()).unwrap();
    assert!(
        j["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "kernel_driver")
    );
}
