use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tetherly_lib::feature::Feature;

// the dummy feature is test-only in the lib (`#[cfg(test)]`), so it is compiled in here too
mod feature {
    pub use tetherly_lib::feature::*;
}
#[path = "../src/features/dummy.rs"]
#[allow(dead_code)]
mod dummy;
use dummy::{Dummy, Mode};
use tetherly_lib::host::{Event, Host, Options, State};

struct Harness {
    host: Host,
    events: Arc<Mutex<Vec<Event>>>,
}

fn harness(features: Vec<Arc<dyn Feature>>) -> Harness {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    let opts = Options {
        require_timeout: Duration::from_millis(1500),
        action_timeout: Duration::from_millis(1500),
        ..Options::default()
    };
    let host = Host::new(
        features,
        opts,
        Arc::new(move |e| sink_events.lock().unwrap().push(e)),
    );
    Harness { host, events }
}

fn wait_until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Harness {
    fn state(&self, row: &str) -> State {
        self.host.status(row).unwrap().state
    }

    fn wait_state(&self, row: &str, want: State) {
        wait_until(&format!("{row} {want:?}"), Duration::from_secs(5), || {
            self.state(row) == want
        });
    }

    fn log_has(&self, row: &str, text: &str) -> bool {
        self.host
            .status(row)
            .unwrap()
            .log
            .iter()
            .any(|l| l.line.contains(text))
    }

    fn states(&self, row: &str) -> Vec<State> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::State { id, state } if id == row => Some(state.clone()),
                _ => None,
            })
            .collect()
    }

    fn feature_events(&self, row: &str) -> Vec<String> {
        self.all_events()
            .into_iter()
            .filter_map(|e| match e {
                Event::Feature { id, kind, json } if id == row => Some(format!("{kind} {json}")),
                _ => None,
            })
            .collect()
    }

    fn all_events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .flat_map(Event::flatten)
            .collect()
    }

    fn start_running(&self, row: &str) {
        self.host.start(row).unwrap();
        self.wait_state(row, State::Running);
    }
}

fn dummy(id: &'static str, mode: Mode) -> Arc<dyn Feature> {
    Arc::new(Dummy::new(id, mode))
}

#[test]
fn start_ready_events_commands_stop_and_restart() {
    let h = harness(vec![dummy("a", Mode::Normal)]);
    h.start_running("a");
    assert!(h.log_has("a", "dummy a run 1"));
    assert!(h.log_has("a", "dummy on stderr"));
    // events arrive with the next drain pass, at most 100 ms later
    wait_until("status event", Duration::from_secs(10), || {
        h.host.status("a").unwrap().last_line.as_deref() == Some("{\"run\":1}")
    });
    wait_until("batched event", Duration::from_secs(10), || {
        h.feature_events("a") == vec!["status {\"run\":1}".to_string()]
    });

    assert!(
        h.host.send_command("a", "echo", None).is_err(),
        "input is required"
    );
    assert_eq!(
        h.host.send_command("a", "echo", Some(" hi ")).unwrap(),
        "echo hi"
    );
    wait_until("echo", Duration::from_secs(10), || h.log_has("a", "got hi"));
    assert!(h.host.send_command("a", "nope", None).is_err());
    let res = h.host.run_action("a", "echo", Some("there")).unwrap();
    assert_eq!(res.sent.as_deref(), Some("echo there"));

    let t = Instant::now();
    assert_eq!(h.host.stop("a").unwrap().state, State::Stopped);
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(h.log_has("a", "bye"));
    assert!(
        h.host
            .send_command("a", "echo", Some("x"))
            .unwrap_err()
            .contains("not running")
    );
    assert_eq!(
        h.states("a"),
        vec![
            State::Starting,
            State::Running,
            State::Stopping,
            State::Stopped
        ]
    );

    h.start_running("a");
    assert!(
        h.log_has("a", "dummy a run 2"),
        "a restart gets a fresh log"
    );
    assert!(!h.log_has("a", "bye"));
    h.host.stop_all();
    assert_eq!(h.state("a"), State::Stopped);
    assert!(h.host.live().is_empty());
}

#[test]
fn a_panic_crashes_only_that_feature() {
    let h = harness(vec![
        dummy("a", Mode::Normal),
        dummy("p", Mode::Panic),
        dummy("b", Mode::Normal),
    ]);
    h.start_running("a");
    h.host.start("p").unwrap();
    h.wait_state(
        "p",
        State::Crashed {
            message: "dummy panic".into(),
        },
    );
    assert!(h.log_has("p", "crashed: dummy panic"));
    assert_eq!(h.state("a"), State::Running);

    h.host.send_command("a", "boom", None).unwrap();
    h.wait_state(
        "a",
        State::Crashed {
            message: "boom".into(),
        },
    );
    h.start_running("b");
    h.start_running("a");
    h.host.stop_all();
}

#[test]
fn slow_stop_reports_not_stopped_and_settles_later() {
    let slow = Dummy::new("s", Mode::SlowStop(Duration::from_millis(800)))
        .stop_timeout(Duration::from_millis(200));
    let h = harness(vec![Arc::new(slow)]);
    h.start_running("s");
    let t = Instant::now();
    assert_eq!(h.host.stop("s").unwrap().state, State::NotStopped);
    assert!(
        t.elapsed() < Duration::from_millis(600),
        "stop must not hang"
    );
    assert!(
        h.host.start("s").unwrap_err().contains("already running"),
        "its thread still runs"
    );
    assert_eq!(h.host.live(), vec!["s".to_string()]);
    h.wait_state("s", State::Stopped);
    assert!(h.log_has("s", "bye"));
    h.start_running("s");
    h.host.stop_all();
}

#[test]
fn requires_starts_the_dependency_first_and_leaves_it_running() {
    let h = harness(vec![
        dummy("mux", Mode::Normal),
        Arc::new(Dummy::new("mirror", Mode::Normal).requires("mux")),
    ]);
    h.start_running("mirror");
    assert_eq!(h.state("mux"), State::Running);
    // mux was ready before mirror started
    let events = h.events.lock().unwrap().clone();
    let pos = |row: &str, st: State| {
        events
            .iter()
            .position(|e| matches!(e, Event::State { id, state } if id == row && *state == st))
            .unwrap()
    };
    assert!(pos("mux", State::Running) < pos("mirror", State::Starting));
    assert_eq!(h.host.stop("mirror").unwrap().state, State::Stopped);
    assert_eq!(
        h.state("mux"),
        State::Running,
        "other features may still use it"
    );
    h.start_running("mirror");
    assert_eq!(
        h.states("mux")
            .iter()
            .filter(|s| **s == State::Starting)
            .count(),
        1,
        "started once"
    );

    // stop_all stops mirror before the mux it requires
    h.events.lock().unwrap().clear();
    h.host.stop_all();
    let events = h.events.lock().unwrap().clone();
    let pos = |row: &str| {
        events.iter().position(|e| matches!(e, Event::State { id, state } if id == row && *state == State::Stopped)).unwrap()
    };
    let stopping_mux = events
        .iter()
        .position(
            |e| matches!(e, Event::State { id, state } if id == "mux" && *state == State::Stopping),
        )
        .unwrap();
    assert!(pos("mirror") < stopping_mux);
    assert_eq!(h.state("mux"), State::Stopped);
}

#[test]
fn requires_failures_keep_the_feature_stopped() {
    let h = harness(vec![
        Arc::new(Dummy::new("d", Mode::Code(4))),
        Arc::new(Dummy::new("c", Mode::Normal).requires("d")),
        dummy("f", Mode::NoReady),
        Arc::new(Dummy::new("e", Mode::Normal).requires("f")),
        Arc::new(Dummy::new("n", Mode::Code(5)).exit_note(5, "Already running elsewhere.")),
        Arc::new(Dummy::new("m", Mode::Normal).requires("n")),
    ]);
    let err = h.host.start("c").unwrap_err();
    assert_eq!(err, "d did not start: dummy on stderr");
    assert_eq!(h.state("c"), State::Stopped);

    let t = Instant::now();
    assert_eq!(h.host.start("e").unwrap_err(), "f did not get ready");
    assert!(t.elapsed() < Duration::from_secs(3));
    assert_eq!(h.state("e"), State::Stopped);
    assert_eq!(
        h.state("f"),
        State::Stopped,
        "a dependency that never got ready is stopped again"
    );

    assert_eq!(
        h.host.start("m").unwrap_err(),
        "n: Already running elsewhere."
    );
}

#[test]
fn variants_are_mutually_exclusive() {
    let notif = Dummy::new("both", Mode::Normal)
        .variant("notif-only", Mode::Normal)
        .variant("media-only", Mode::Normal);
    let h = harness(vec![Arc::new(notif)]);
    h.start_running("notif-only");
    assert_eq!(h.state("both"), State::Stopped);
    assert!(h.log_has("notif-only", "dummy notif-only run 1"));
    assert_eq!(h.host.start("both").unwrap_err(), "stop notif-only first");
    // starting the row that runs is a no-op, not an error
    assert_eq!(h.host.start("notif-only").unwrap().state, State::Running);
    assert!(!h.log_has("notif-only", "dummy notif-only run 2"));
    assert!(
        h.host
            .send_command("media-only", "echo", Some("x"))
            .is_err(),
        "commands go to the running row only"
    );
    h.host.stop("notif-only").unwrap();
    h.start_running("media-only");
    assert_eq!(h.state("notif-only"), State::Stopped);
    h.host.stop_all();
}

#[test]
fn exit_codes_map_to_notes_only_before_ready() {
    let h = harness(vec![
        Arc::new(Dummy::new("five", Mode::Code(5)).exit_note(5, "Already running elsewhere.")),
        Arc::new(Dummy::new("other", Mode::Code(7)).exit_note(5, "Already running elsewhere.")),
    ]);
    h.host.start("five").unwrap();
    h.wait_state(
        "five",
        State::Exited {
            code: 5,
            note: Some("Already running elsewhere.".into()),
        },
    );
    h.host.start("other").unwrap();
    h.wait_state(
        "other",
        State::Exited {
            code: 7,
            note: None,
        },
    );
    h.host.start("five").unwrap();
    h.wait_state(
        "five",
        State::Exited {
            code: 5,
            note: Some("Already running elsewhere.".into()),
        },
    );
}

#[test]
fn stop_all_stops_everything_in_parallel() {
    let slowish = |id| -> Arc<dyn Feature> {
        Arc::new(Dummy::new(id, Mode::SlowStop(Duration::from_millis(300))))
    };
    let h = harness(vec![slowish("a"), slowish("b"), slowish("c")]);
    for r in ["a", "b", "c"] {
        h.start_running(r);
    }
    let t = Instant::now();
    h.host.stop_all();
    assert!(
        t.elapsed() < Duration::from_millis(800),
        "stops run in parallel: {:?}",
        t.elapsed()
    );
    for r in ["a", "b", "c"] {
        assert_eq!(h.state(r), State::Stopped);
    }
    assert!(h.host.live().is_empty());
}

#[test]
fn one_shot_actions_run_on_a_worker() {
    let h = harness(vec![dummy("a", Mode::Normal)]);
    let r = h.host.run_action("a", "hello", None).unwrap();
    assert_eq!((r.code, r.stdout.as_str()), (Some(0), "hello from dummy"));
    let r = h.host.run_action("a", "fail", None).unwrap();
    assert_eq!((r.code, r.stderr.as_str()), (Some(1), "dummy failed"));
    assert!(
        h.host.run_action("a", "say", None).is_err(),
        "input is required"
    );
    assert_eq!(
        h.host.run_action("a", "say", Some("hi")).unwrap().stdout,
        "said hi"
    );
    let t = Instant::now();
    assert!(h.host.run_action("a", "hang", None).unwrap().timed_out);
    assert!(t.elapsed() < Duration::from_millis(2500));
    assert!(h.host.run_action("a", "nope", None).is_err());
    assert_eq!(
        h.state("a"),
        State::Stopped,
        "actions are not the feature's run"
    );
}

#[test]
fn rows_list_variants_with_actions_on_the_first() {
    let h = harness(vec![Arc::new(
        Dummy::new("x", Mode::Normal).variant("x-audio", Mode::Normal),
    )]);
    let rows = h.host.rows();
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["x", "x-audio"]
    );
    assert!(rows.iter().all(|r| r.feature == "x"));
    assert!(!rows[0].actions.is_empty() && rows[1].actions.is_empty());
    assert_eq!(rows[1].commands.len(), 2);
}

/// Only the internal `--tool` mode answers without starting the app; it never prints a console.
#[test]
fn tool_mode_runs_a_step_and_logs_to_the_given_file() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_tetherly"))
        .args(["--tool", "no-such-feature"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let log = std::env::temp_dir().join(format!("tetherly-tool-test-{}.log", std::process::id()));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_tetherly"))
        .args(["--tool-log"])
        .arg(&log)
        .args(["--tool", "device-status", "no-such-step"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("device-status has no such step: no-such-step"),
        "{text}"
    );
    let _ = std::fs::remove_file(&log);
}

#[test]
fn setup_runs_the_feature_tool_elevated() {
    struct WithSetup;
    impl Feature for WithSetup {
        fn spec(&self) -> tetherly_lib::feature::Spec {
            tetherly_lib::feature::Spec::new("w", "Test", tetherly_lib::feature::Kind::Toggle)
                .variant("w", "W", "")
                .setup_actions()
        }
        fn run(
            &self,
            _: &str,
            ctx: tetherly_windows::Ctx,
            _: std::sync::mpsc::Receiver<tetherly_lib::feature::CommandCall>,
        ) -> i32 {
            ctx.ready("");
            ctx.stop.wait_forever();
            0
        }
    }
    let h = harness(vec![Arc::new(WithSetup)]);
    let ids: Vec<&str> = h.host.rows()[0].actions.iter().map(|a| a.id).collect();
    assert_eq!(ids, ["setup", "uninstall"]);
    h.start_running("w");
    // tests never elevate: the step stops the feature, then refuses
    let err = h.host.run_action("w", "setup", None).unwrap_err();
    assert!(err.contains("elevated steps are off"), "{err}");
    assert_eq!(h.state("w"), State::Stopped);
    assert_eq!(
        tetherly_lib::host::tool_args("C:\\t.log", "w", "uninstall"),
        ["--tool-log", "C:\\t.log", "--tool", "w", "uninstall"]
    );
}

#[test]
fn latency_events_go_to_the_log_file_only() {
    let path = std::env::temp_dir().join(format!(
        "tetherly-latency-test-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    let opts = Options {
        latency_log: Some(path.clone()),
        ..Options::default()
    };
    let h = Harness {
        host: Host::new(
            vec![dummy("lat", Mode::Latency)],
            opts,
            Arc::new(move |e| sink_events.lock().unwrap().push(e)),
        ),
        events,
    };
    h.start_running("lat");
    assert!(
        h.feature_events("lat")
            .iter()
            .all(|e| !e.starts_with("latency")),
        "latency events are not row events"
    );
    assert!(
        !h.host
            .status("lat")
            .unwrap()
            .last_line
            .unwrap_or_default()
            .contains("stages")
    );
    wait_until("three logged events", Duration::from_secs(5), || {
        std::fs::read_to_string(&path)
            .map(|t| t.lines().count() >= 3)
            .unwrap_or(false)
    });
    h.host.stop("lat").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.len() >= 3, "{text}");
    for v in &lines {
        assert_eq!(v["id"], "lat");
        assert_eq!(v["feature"], "dummy");
        assert!(v["time"].as_str().unwrap().ends_with('Z'));
        assert_eq!(v["stages"][0]["name"], "dummy stage");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_flood_of_log_lines_never_blocks_and_drops_are_counted() {
    let h = harness(vec![dummy("f", Mode::Flood(200_000))]);
    let t = Instant::now();
    h.start_running("f");
    wait_until("flood done", Duration::from_secs(20), || {
        h.log_has("f", "flood done") || h.host.dropped_total() > 0 && h.log_has("f", "dropped")
    });
    let elapsed = t.elapsed();
    let dropped = h.host.dropped_total();
    eprintln!("200000 lines in {elapsed:?}, {dropped} dropped");
    h.host.flush();
    // the ring holds 4096 lines: a feature that logs faster than the drain loses lines, never time
    if dropped > 0 {
        // the row keeps only 200 lines, so look at what the sink got
        assert!(h.all_events().iter().any(|e| matches!(e, Event::Log { line, .. } if line.contains("log line(s) dropped: the log ring was full"))));
        assert!(
            h.all_events()
                .iter()
                .any(|e| matches!(e, Event::Dropped { total } if *total > 0))
        );
    }
    h.host.stop_all();
}

#[test]
fn log_lines_reach_the_sink_in_batches_at_most_ten_a_second() {
    struct Chatty;
    impl Feature for Chatty {
        fn spec(&self) -> tetherly_lib::feature::Spec {
            tetherly_lib::feature::Spec::new("c", "Test", tetherly_lib::feature::Kind::Toggle)
                .variant("c", "c", "")
        }
        fn run(
            &self,
            _v: &str,
            ctx: tetherly_windows::Ctx,
            _c: std::sync::mpsc::Receiver<tetherly_lib::feature::CommandCall>,
        ) -> i32 {
            ctx.ready("");
            let mut i = 0;
            while !ctx.stop.wait(Duration::from_millis(2)) {
                ctx.out(&format!("line {i}"));
                i += 1;
            }
            0
        }
    }
    let h = harness(vec![Arc::new(Chatty)]);
    h.start_running("c");
    std::thread::sleep(Duration::from_millis(1100));
    h.host.stop("c").unwrap();
    let ev = h.events.lock().unwrap().clone();
    let batches = ev.iter().filter(|e| matches!(e, Event::Batch(_))).count();
    let lines = h
        .all_events()
        .iter()
        .filter(|e| matches!(e, Event::Log { id, .. } if id == "c"))
        .count();
    eprintln!("{lines} lines in {batches} batches");
    assert!(lines > 30, "{lines}");
    // about 11 timed batches in 1.1 s, plus the ready, stop and finish flushes
    assert!(batches <= 16, "{batches} batches");
    assert!(
        ev.iter().all(|e| !matches!(e, Event::Log { .. })),
        "log lines only travel in batches"
    );
}

#[test]
fn a_realtime_feature_holds_the_process_settings_while_it_runs() {
    use tetherly_windows::process;
    let h = harness(vec![
        Arc::new(Dummy::new("rt", Mode::Normal).realtime()),
        dummy("plain", Mode::Normal),
    ]);
    h.start_running("plain");
    assert_eq!(process::holders(process::TIMER_RESOLUTION), 0);
    h.start_running("rt");
    assert_eq!(process::holders(process::TIMER_RESOLUTION), 1);
    assert_eq!(process::holders(process::PRIORITY_CLASS), 1);
    assert!(h.log_has("rt", "host: real-time settings held"));
    h.host.stop("rt").unwrap();
    assert_eq!(process::holders(process::TIMER_RESOLUTION), 0);
    assert_eq!(process::holders(process::KEEP_AWAKE), 0);
    h.host.stop_all();
}

/// A feature's `ctx.event` to the window's sink (the Tauri emit), the
/// path a general info snapshot, a pairing code or a call takes. One event every 37 ms, so no
/// batching gap applies. Run: `cargo test -p tetherly --test host -- --ignored --nocapture bench_`.
#[test]
#[ignore]
fn bench_feature_event_to_sink() {
    use std::sync::OnceLock;
    static T0: OnceLock<Instant> = OnceLock::new();
    let t0 = *T0.get_or_init(Instant::now);
    struct Pinger;
    impl Feature for Pinger {
        fn spec(&self) -> tetherly_lib::feature::Spec {
            tetherly_lib::feature::Spec::new("p", "Test", tetherly_lib::feature::Kind::Toggle).variant("p", "p", "")
        }
        fn run(&self, _v: &str, ctx: tetherly_windows::Ctx, _c: std::sync::mpsc::Receiver<tetherly_lib::feature::CommandCall>) -> i32 {
            ctx.ready("");
            let t0 = *T0.get().unwrap();
            while !ctx.stop.wait(Duration::from_millis(37)) {
                ctx.event("status", &format!("{{\"at\":{}}}", t0.elapsed().as_micros()));
            }
            0
        }
    }
    let lat: Arc<Mutex<Vec<u64>>> = Arc::default();
    let l2 = lat.clone();
    let host = Host::new(
        vec![Arc::new(Pinger)],
        Options::default(),
        Arc::new(move |e: Event| {
            let now = t0.elapsed().as_micros() as u64;
            for e in e.flatten() {
                if let Event::Feature { json, .. } = e {
                    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
                    l2.lock().unwrap().push(now - v["at"].as_u64().unwrap());
                }
            }
        }),
    );
    host.start("p").unwrap();
    let n: usize = std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    wait_until("events", Duration::from_secs(60), || lat.lock().unwrap().len() >= n);
    host.stop_all();
    let mut us = lat.lock().unwrap().clone();
    us.sort_unstable();
    let p = |q: f64| us[((us.len() as f64 * q).ceil() as usize).clamp(1, us.len()) - 1];
    println!(
        "bench ui feature event to sink: n={} p50={}us p95={}us p99={}us max={}us",
        us.len(),
        p(0.5),
        p(0.95),
        p(0.99),
        us[us.len() - 1]
    );
}
