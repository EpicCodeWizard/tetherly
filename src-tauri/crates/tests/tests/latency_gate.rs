//! Latency regression gate: replays camera, screen mirror and microphone alone, together, and
//! together with a file copy onto a local-folder mount, in this process, and compares each
//! stage's p50/p99 with `latency_gate_baseline.json` next to this file.
//!
//! cargo test -p tetherly-tests --release --features camera,mirror,microphone,files --test latency_gate -- --ignored --nocapture
//!
//! Environment: TETHERLY_GATE_SECONDS (20 per mode), TETHERLY_GATE_SKIP (3 warm-up seconds per
//! feature), TETHERLY_GATE_BAND (0.25) and TETHERLY_GATE_FLOOR_US (100) for the allowed growth,
//! TETHERLY_GATE_MODES (alone,together,together-files), TETHERLY_GATE_MIRROR_REPLAY and
//! TETHERLY_GATE_CAMERA_REPLAY, TETHERLY_GATE_LETTER (T) and TETHERLY_GATE_COPY_MB (256) for the
//! file copy, TETHERLY_GATE_UPDATE=1 to write the baseline instead (on an idle machine),
//! TETHERLY_GATE_DUMP=<file> to append the raw latency lines.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tetherly_windows::{Ctx, Host, StopToken, Stream};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keeps every latency event as one JSON line with `unix_ms` and `id`, like the app's latency log.
struct Collect {
    id: &'static str,
    lines: Arc<Mutex<Vec<String>>>,
    tail: Mutex<Vec<String>>,
    ready: AtomicBool,
}

impl Host for Collect {
    fn log(&self, _s: Stream, line: &str) {
        let mut t = self.tail.lock().unwrap();
        if t.len() >= 20 {
            t.remove(0);
        }
        t.push(line.to_string());
    }

    fn ready(&self, _detail: &str) {
        self.ready.store(true, Ordering::SeqCst);
    }

    fn event(&self, kind: &str, json: &str) {
        if kind != logging::latency::KIND {
            return;
        }
        let mut m = Map::new();
        m.insert("unix_ms".into(), Value::from(now_ms()));
        m.insert("id".into(), Value::String(self.id.into()));
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(json) {
            for (k, v) in o {
                m.entry(k).or_insert(v);
            }
        }
        self.lines.lock().unwrap().push(Value::Object(m).to_string());
    }
}

type Start = Box<dyn FnOnce(Ctx) -> i32 + Send>;

struct Paths {
    camera: PathBuf,
    mirror: PathBuf,
}

/// The same flags the old `--run-many` gate passed to each feature.
fn feature(id: &'static str, p: &Paths) -> (&'static str, Start) {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let start: Start = match id {
        "camera" => {
            let mut o = camera_windows::api::Options::from_args(&s(&[
                "--replay",
                &p.camera.display().to_string(),
                "--no-amds-boost",
                "--no-fs-boost",
            ]))
            .unwrap();
            // other features in this process own sockets, as in the app
            o.abort_on_foreign_sockets = false;
            Box::new(move |ctx| camera_windows::api::run(o, ctx))
        }
        "screen-mirror" => {
            // TETHERLY_GATE_MIRROR_ARGS: extra mirror flags (A/B runs, e.g. "--decoder d3d11")
            let extra = std::env::var("TETHERLY_GATE_MIRROR_ARGS").unwrap_or_default();
            let mut args = vec!["--replay".to_string(), p.mirror.display().to_string()];
            args.extend(extra.split_whitespace().map(String::from));
            let o = screen_mirror_windows::api::Options::from_args(&args).unwrap();
            Box::new(move |ctx| screen_mirror_windows::api::run(o, ctx))
        }
        "microphone" => {
            let o = microphone_windows::api::Options::from_args(&s(&[
                "--synthetic",
                "--no-hw",
                "--no-amds-boost",
            ]))
            .unwrap();
            Box::new(move |ctx| microphone_windows::api::run(o, ctx))
        }
        other => panic!("no gate run for {other}"),
    };
    (id, start)
}

/// Runs the features together for `secs`, calls `before_stop`, then stops them; their latency lines.
fn run_together(
    features: Vec<(&'static str, Start)>,
    secs: u64,
    before_stop: impl FnOnce(),
) -> Vec<String> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let hold = tetherly_windows::process::realtime("Tetherly latency gate");
    let mut running = Vec::new();
    for (id, start) in features {
        let host = Arc::new(Collect {
            id,
            lines: lines.clone(),
            tail: Mutex::new(Vec::new()),
            ready: AtomicBool::new(false),
        });
        let (ctx, ctl) = Ctx::new(host.clone());
        let t = std::thread::Builder::new()
            .name(format!("gate-{id}"))
            .spawn(move || start(ctx))
            .unwrap();
        running.push((id, host, ctl, t));
    }
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end && !running.iter().any(|(_, _, _, t)| t.is_finished()) {
        std::thread::sleep(Duration::from_millis(50));
    }
    before_stop();
    for (_, _, ctl, _) in &running {
        ctl.stop.stop();
    }
    for (id, host, _, t) in running {
        let give_up = Instant::now() + Duration::from_secs(20);
        while !t.is_finished() && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.is_finished(), "{id} did not stop");
        let code = t.join().unwrap();
        let ready = host.ready.load(Ordering::SeqCst);
        eprintln!("   {id} returned {code} (ready: {ready})");
        if code != 0 || !ready {
            for l in host.tail.lock().unwrap().iter() {
                eprintln!("   {id}: {l}");
            }
        }
    }
    drop(hold);
    let out = std::mem::take(&mut *lines.lock().unwrap());
    eprintln!("   {} latency line(s)", out.len());
    out
}

/// `cmd` runs in its own process: the process that serves a WinFsp volume must never do I/O on it.
/// The line goes to cmd.exe raw: Rust's argument quoting turns its inner quotes into `\"`,
/// which cmd does not unescape, so a quoted path never matched.
fn cmd(args: &str) -> bool {
    use std::os::windows::process::CommandExt;
    Command::new("cmd.exe")
        .args(["/d", "/c"])
        .raw_arg(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn copy_source(dir: &Path, mb: usize) -> PathBuf {
    let src = dir.join("copy-source.bin");
    let mut buf = vec![0u8; 1 << 20];
    let mut x = 7u64;
    for b in buf.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    let mut f = std::fs::File::create(&src).unwrap();
    for _ in 0..mb {
        std::io::Write::write_all(&mut f, &buf).unwrap();
    }
    src
}

/// The three replays and a files mount on a local folder, with a copy loop onto the drive.
fn run_with_files(p: &Paths, secs: u64, dir: &Path) -> Vec<String> {
    let letter: String = env("TETHERLY_GATE_LETTER", "T".to_string());
    let mb: usize = env("TETHERLY_GATE_COPY_MB", 256);
    let folder = dir.join("files-backing");
    std::fs::create_dir_all(&folder).unwrap();
    let src = copy_source(dir, mb);
    let o = files_windows::api::Options::from_args(&[
        "--local".into(),
        folder.display().to_string(),
        "--letter".into(),
        letter.clone(),
        "--name".into(),
        "gate".into(),
    ])
    .unwrap();
    let mut list: Vec<(&'static str, Start)> = ["camera", "screen-mirror", "microphone"]
        .into_iter()
        .map(|id| feature(id, p))
        .collect();
    list.push(("files", Box::new(move |ctx| files_windows::api::run(o, ctx))));

    let stop = StopToken::new();
    let copier = {
        let stop = stop.clone();
        let drive = format!("{letter}:\\");
        let src = src.display().to_string();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(secs.min(30));
            while !cmd(&format!("if exist {drive} (exit 0) else (exit 1)")) {
                if stop.wait(Duration::from_millis(200)) || Instant::now() > deadline {
                    eprintln!("   drive {drive} did not appear (WinFsp missing or the mount failed); no copy load");
                    return 0;
                }
            }
            let mut copies = 0;
            while !stop.is_stopped() {
                if !cmd(&format!("copy /y \"{src}\" \"{drive}gate-copy.bin\"")) {
                    if !stop.is_stopped() {
                        eprintln!("   copy failed");
                    }
                    break;
                }
                copies += 1;
            }
            copies
        })
    };
    let lines = run_together(list, secs, || stop.stop());
    let copies = copier.join().unwrap();
    eprintln!("   {copies} copy(ies) of {mb} MB onto {letter}:");
    let _ = std::fs::remove_dir_all(&folder);
    let _ = std::fs::remove_file(&src);
    lines
}

#[derive(Clone, Debug, PartialEq)]
struct StageSummary {
    /// Median over the run of each second's p50.
    p50_us: u64,
    /// Median of each second's p99, so a single bad second does not decide it.
    p99_us: u64,
    seconds: u64,
}

/// mode -> feature -> stage -> numbers.
type Report = BTreeMap<String, BTreeMap<String, BTreeMap<String, StageSummary>>>;

fn median(v: &mut [u64]) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[(v.len() - 1) / 2]
}

/// The first `skip_s` seconds of each feature are warm-up and left out, as are stages with `n` 0.
fn summarize(lines: &[String], skip_s: u64) -> BTreeMap<String, BTreeMap<String, StageSummary>> {
    let mut first: BTreeMap<String, u64> = BTreeMap::new();
    let mut acc: BTreeMap<(String, String), (Vec<u64>, Vec<u64>)> = BTreeMap::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let feature = v
            .get("feature")
            .and_then(Value::as_str)
            .or_else(|| v.get("id").and_then(Value::as_str));
        let (Some(feature), Some(t), Some(stages)) = (
            feature,
            v.get("unix_ms").and_then(Value::as_u64),
            v.get("stages").and_then(Value::as_array),
        ) else {
            continue;
        };
        let t0 = *first.entry(feature.to_string()).or_insert(t);
        if t < t0 + skip_s * 1000 {
            continue;
        }
        for s in stages {
            let (Some(name), Some(p50), Some(p99)) = (
                s.get("name").and_then(Value::as_str),
                s.get("p50_us").and_then(Value::as_u64),
                s.get("p99_us").and_then(Value::as_u64),
            ) else {
                continue;
            };
            if s.get("n").and_then(Value::as_u64) == Some(0) {
                continue;
            }
            let e = acc.entry((feature.to_string(), name.to_string())).or_default();
            e.0.push(p50);
            e.1.push(p99);
        }
    }
    let mut out: BTreeMap<String, BTreeMap<String, StageSummary>> = BTreeMap::new();
    for ((f, s), (mut a, mut b)) in acc {
        let seconds = a.len() as u64;
        out.entry(f).or_default().insert(
            s,
            StageSummary {
                p50_us: median(&mut a),
                p99_us: median(&mut b),
                seconds,
            },
        );
    }
    out
}

fn report_to_json(r: &Report) -> Value {
    let mut modes = Map::new();
    for (mode, features) in r {
        let mut fm = Map::new();
        for (feature, stages) in features {
            let mut sm = Map::new();
            for (stage, s) in stages {
                let mut o = Map::new();
                o.insert("p50_us".into(), s.p50_us.into());
                o.insert("p99_us".into(), s.p99_us.into());
                o.insert("seconds".into(), s.seconds.into());
                sm.insert(stage.clone(), Value::Object(o));
            }
            fm.insert(feature.clone(), Value::Object(sm));
        }
        modes.insert(mode.clone(), Value::Object(fm));
    }
    Value::Object(modes)
}

fn report_from_json(v: &Value) -> Report {
    let mut r = Report::new();
    let obj = |v: &Value| v.as_object().cloned().unwrap_or_default();
    for (mode, features) in obj(v) {
        for (feature, stages) in obj(&features) {
            for (stage, s) in obj(&stages) {
                let n = |k: &str| s.get(k).and_then(Value::as_u64).unwrap_or(0);
                r.entry(mode.clone())
                    .or_default()
                    .entry(feature.clone())
                    .or_default()
                    .insert(
                        stage,
                        StageSummary {
                            p50_us: n("p50_us"),
                            p99_us: n("p99_us"),
                            seconds: n("seconds"),
                        },
                    );
            }
        }
    }
    r
}

#[derive(Clone, Copy, Debug)]
struct Band {
    rel: f64,
    /// Absolute growth in µs on top; small stages are noisy in relative terms.
    abs_us: u64,
}

/// A stage missing from the current run fails too; new stages are listed, not judged.
fn compare(current: &Report, baseline: &Report, band: Band) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut failed = false;
    let limit = |base: u64| (base as f64 * (1.0 + band.rel)).round() as u64 + band.abs_us;
    for (mode, features) in baseline {
        for (feature, stages) in features {
            for (stage, b) in stages {
                let cur = current
                    .get(mode)
                    .and_then(|f| f.get(feature))
                    .and_then(|s| s.get(stage));
                match cur {
                    None => {
                        failed = true;
                        lines.push(format!(
                            "FAIL {mode} / {feature} / {stage}: missing (baseline p50 {} p99 {} us)",
                            b.p50_us, b.p99_us
                        ));
                    }
                    Some(c) => {
                        let bad = c.p50_us > limit(b.p50_us) || c.p99_us > limit(b.p99_us);
                        failed |= bad;
                        lines.push(format!(
                            "{} {mode} / {feature} / {stage}: p50 {} us (baseline {}), p99 {} us (baseline {})",
                            if bad { "FAIL" } else { "ok  " },
                            c.p50_us,
                            b.p50_us,
                            c.p99_us,
                            b.p99_us
                        ));
                    }
                }
            }
        }
    }
    for (mode, features) in current {
        for (feature, stages) in features {
            for stage in stages.keys() {
                let known = baseline
                    .get(mode)
                    .and_then(|f| f.get(feature))
                    .is_some_and(|s| s.contains_key(stage));
                if !known {
                    lines.push(format!("new  {mode} / {feature} / {stage}: not in the baseline"));
                }
            }
        }
    }
    (lines, failed)
}

fn baseline_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(r"tests\latency_gate_baseline.json")
}

#[test]
#[ignore = "replays for minutes on the GPU; run in release on an idle machine"]
fn latency_gate() {
    // TETHERLY_GATE_PREF=cpu|gpu|auto: the "Hardware acceleration" setting for the run
    if let Ok(p) = std::env::var("TETHERLY_GATE_PREF") {
        gpu::set_pref(gpu::Pref::from_key(&p));
    }
    let secs: u64 = env("TETHERLY_GATE_SECONDS", 20);
    let skip: u64 = env("TETHERLY_GATE_SKIP", 3);
    let band = Band {
        rel: env("TETHERLY_GATE_BAND", 0.25),
        abs_us: env("TETHERLY_GATE_FLOOR_US", 100),
    };
    let modes: String = env("TETHERLY_GATE_MODES", "alone,together,together-files".to_string());
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let p = Paths {
        camera: env(
            "TETHERLY_GATE_CAMERA_REPLAY",
            manifest.join(r"data\camera\1080p60_4slice_aud.h264"),
        ),
        mirror: env(
            "TETHERLY_GATE_MIRROR_REPLAY",
            manifest.join(r"..\..\..\..\screen-mirror\testdata\captures\live18.vrec"),
        ),
    };
    for f in [&p.camera, &p.mirror] {
        assert!(f.is_file(), "not found: {}", f.display());
    }
    let _ = tetherly_windows::cpu::plan();
    let dir = std::env::temp_dir().join(format!("tetherly-gate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ids = ["camera", "screen-mirror", "microphone"];
    let mut report = Report::new();
    for mode in modes.split(',').map(str::trim) {
        let lines = match mode {
            "alone" => {
                let mut all = Vec::new();
                for id in ids {
                    eprintln!("== alone {id} ({secs} s)");
                    all.extend(run_together(vec![feature(id, &p)], secs, || {}));
                }
                all
            }
            "together" => {
                eprintln!("== together ({secs} s)");
                let list = ids.into_iter().map(|id| feature(id, &p)).collect();
                run_together(list, secs, || {})
            }
            "together-files" => {
                eprintln!("== together with a file copy ({secs} s)");
                run_with_files(&p, secs, &dir)
            }
            other => panic!("unknown mode {other}"),
        };
        // TETHERLY_GATE_DUMP=<file>: the raw latency lines too (flip modes, per-second spread)
        if let Ok(path) = std::env::var("TETHERLY_GATE_DUMP") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                for l in &lines {
                    let _ = writeln!(f, "{{\"mode\":\"{mode}\",\"line\":{l}}}");
                }
            }
        }
        report.insert(mode.to_string(), summarize(&lines, skip));
    }
    let _ = std::fs::remove_dir_all(&dir);
    let json = serde_json::to_string_pretty(&report_to_json(&report)).unwrap();
    if env("TETHERLY_GATE_UPDATE", 0u8) == 1 {
        std::fs::write(baseline_path(), json + "\n").unwrap();
        eprintln!("baseline written: {}", baseline_path().display());
        return;
    }
    eprintln!("{json}");
    let text = std::fs::read_to_string(baseline_path()).expect("no baseline: run with TETHERLY_GATE_UPDATE=1");
    let base = report_from_json(&serde_json::from_str(&text).expect("baseline is not JSON"));
    let (lines, failed) = compare(&report, &base, band);
    for l in &lines {
        eprintln!("{l}");
    }
    assert!(
        !failed,
        "latency gate: FAIL (band {:.0} % + {} us)",
        band.rel * 100.0,
        band.abs_us
    );
    eprintln!(
        "latency gate: pass (band {:.0} % + {} us)",
        band.rel * 100.0,
        band.abs_us
    );
}

/// The gate's own arithmetic, without replays.
#[test]
fn summarize_and_compare() {
    let line = |t: u64, p50: u64, p99: u64| {
        format!(
            r#"{{"unix_ms":{t},"id":"camera","feature":"camera","stages":[{{"name":"s","p50_us":{p50},"p99_us":{p99},"max_us":0,"n":60}}]}}"#
        )
    };
    let lines = vec![
        line(0, 9999, 9999), // warm-up
        line(1000, 100, 200),
        line(2000, 300, 900),
        line(3000, 200, 400),
        "garbage".to_string(),
    ];
    let s = summarize(&lines, 1);
    assert_eq!(
        s["camera"]["s"],
        StageSummary {
            p50_us: 200,
            p99_us: 400,
            seconds: 3
        }
    );
    let mk = |p50, p99| {
        let mut r = Report::new();
        r.entry("alone".into())
            .or_default()
            .entry("camera".into())
            .or_default()
            .insert(
                "s".into(),
                StageSummary {
                    p50_us: p50,
                    p99_us: p99,
                    seconds: 10,
                },
            );
        r
    };
    let base = mk(1000, 2000);
    let band = Band {
        rel: 0.25,
        abs_us: 100,
    };
    assert!(!compare(&mk(1300, 2600), &base, band).1, "inside 25 % + 100 us");
    assert!(compare(&mk(1400, 2000), &base, band).1, "p50 too high");
    assert!(compare(&mk(1000, 2700), &base, band).1, "p99 too high");
    let (lines, failed) = compare(&Report::new(), &base, band);
    assert!(failed && lines[0].contains("missing"));
    let (lines, failed) = compare(&base, &Report::new(), band);
    assert!(!failed && lines[0].starts_with("new"));
    assert_eq!(report_from_json(&report_to_json(&base)), base);
    // the checked-in baseline parses and covers the three modes
    let text = std::fs::read_to_string(baseline_path()).unwrap();
    let b = report_from_json(&serde_json::from_str(&text).unwrap());
    assert_eq!(
        b.keys().map(String::as_str).collect::<Vec<_>>(),
        ["alone", "together", "together-files"]
    );
}
