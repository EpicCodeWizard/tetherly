//! The host suite: tetherly-core's feature host in this process, with the real feature registry,
//! against the mock phone. Times each row's start, its own latency events, the files drive from
//! another process, each row's stop, and what Close waits on (`stop_all`, then the link's bye).
//!
//! It does not call `app::boot` or `app::start`: those claim the single instance, register the
//! tel: handler for this exe, start the Bluetooth and driver watchers and publish the Bluetooth
//! link service. The rows run under ids the gate table does not know (see `Ungated`).

use crate::rig::{wait, Opts, Rig};
use crate::stat::Rec;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::sync::mpsc::Receiver;
use tetherly_core::feature::{CommandCall, Feature, Spec};
use tetherly_core::host::{Event, Host, Options, State};
use tetherly_windows::Ctx;

/// A registry feature under another id. The host asks `featuregate` by feature id before a start;
/// the gates follow `featuregate::start`, which brings in the pairing watchers and, once setup
/// counts as complete, publishes the Bluetooth link service on the real radio. An id the gate
/// table does not know needs no link there, so the bench starts the same `run` with none of that.
struct Ungated(Arc<dyn Feature>);

fn bench_id(id: &str) -> &'static str {
    Box::leak(format!("bench-{id}").into_boxed_str())
}

impl Ungated {
    fn new(f: Arc<dyn Feature>) -> Self {
        Ungated(f)
    }
}

impl Feature for Ungated {
    fn spec(&self) -> Spec {
        let mut s = self.0.spec();
        s.id = bench_id(s.id);
        s.requires = s.requires.iter().map(|r| bench_id(r)).collect();
        s
    }
    fn available(&self) -> bool {
        self.0.available()
    }
    fn run(&self, variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        self.0.run(variant, ctx, commands)
    }
    fn action(&self, id: &str, input: Option<&str>) -> Result<String, String> {
        self.0.action(id, input)
    }
    fn before_start(&self, row: &str) -> Option<&'static str> {
        self.0.before_start(row)
    }
    fn start_failed(&self, row: &str) {
        self.0.start_failed(row)
    }
}

/// Rows the mock serves over the cable. Nothing else is started.
pub const CABLE_ROWS: &[&str] = &["device-status", "contacts", "photos", "clipboard", "files", "camera", "microphone"];

type States = Arc<Mutex<Vec<(Instant, String, State)>>>;

fn seen(states: &States, row: &str, since: Instant, pick: impl Fn(&State) -> bool) -> Option<Instant> {
    states.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(t, r, s)| *t >= since && r == row && pick(s)).map(|x| x.0)
}

fn ended(s: &State) -> bool {
    matches!(s, State::Stopped | State::Exited { .. } | State::Crashed { .. })
}

fn last_line(host: &Host, row: &str) -> String {
    host.status(row).ok().and_then(|s| s.log.last().map(|l| l.line.clone()).or(s.last_line)).unwrap_or_default()
}

/// Starts `row` and waits for Running. None when it did not get there.
fn start_row(host: &Host, states: &States, row: &str, rec: &Rec, cell: Option<&str>) -> bool {
    let t = Instant::now();
    if let Err(e) = host.start(row) {
        let st = tetherly_core::datalinkcmds::datalink_status();
        rec.note(format!("host: {row} did not start: {e} (link: active {:?}, errors {:?})", st.active.map(|t| t.kind), st.errors));
        return false;
    }
    let ok = wait(Duration::from_secs(30), || seen(states, row, t, |s| matches!(s, State::Running) || ended(s)).is_some());
    match seen(states, row, t, |s| matches!(s, State::Running)) {
        Some(at) if ok => {
            if let Some(c) = cell {
                rec.us("host", c, at - t);
            }
            true
        }
        _ => {
            rec.note(format!("host: {row} did not reach Running in 30 s: {}", last_line(host, row)));
            false
        }
    }
}

pub fn run(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "host";
    let states: States = Arc::default();
    let st = states.clone();
    let debug = std::env::var_os("LATENCY_BENCH_DEBUG").is_some();
    let t0 = Instant::now();
    let sink: tetherly_core::host::Sink = Arc::new(move |ev: Event| {
        for e in ev.flatten() {
            match e {
                Event::State { id, state } => {
                    if debug {
                        eprintln!("debug row +{:.3}s {id}: {state:?}", t0.elapsed().as_secs_f64());
                    }
                    st.lock().unwrap_or_else(|e| e.into_inner()).push((Instant::now(), id, state));
                }
                // log lines arrive in batches, at most 100 ms late
                Event::Log { id, line, .. } if debug => eprintln!("debug row +{:.3}s {id}: {}", t0.elapsed().as_secs_f64(), line.chars().take(300).collect::<String>()),
                _ => {}
            }
        }
    });
    let log = rig.dir.join("host-latency.jsonl");
    let t = Instant::now();
    let features = tetherly_core::features::registry().into_iter().map(|f| Arc::new(Ungated::new(f)) as Arc<dyn Feature>).collect();
    let host = Host::new(features, Options { latency_log: Some(log.clone()), ..Options::default() }, sink);
    rec.us(s, "Host::new with the feature registry", t.elapsed());
    for _ in 0..o.n(200) {
        let t = Instant::now();
        std::hint::black_box(tetherly_core::app::list_features(&host));
        rec.us(s, "list_features (every row with its gate)", t.elapsed());
        let t = Instant::now();
        std::hint::black_box(tetherly_core::datalinkcmds::datalink_status());
        rec.us(s, "datalink_status", t.elapsed());
        let t = Instant::now();
        std::hint::black_box(tetherly_core::uiwin::cards_get());
        rec.us(s, "cards_get", t.elapsed());
    }
    let known: Vec<String> = host.rows().into_iter().map(|r| r.id).collect();
    // only rows that live on the cable. The gates are bypassed here, so a Bluetooth row (calls,
    // notifications, remote control, the speaker) would reach for the real, paired iPhone
    let rows: Vec<String> = o.rows.iter().filter(|r| known.contains(r) && CABLE_ROWS.contains(&r.as_str())).cloned().collect();
    for r in o.rows.iter().filter(|r| !rows.contains(r)) {
        rec.note(format!("host: row \"{r}\" is not started by the bench (cable rows only: {})", CABLE_ROWS.join(", ")));
    }
    // each row from cold, one after the other
    let mut up = Vec::new();
    for row in &rows {
        if std::env::var_os("LATENCY_BENCH_DEBUG").is_some() {
            let st = rig.l.status();
            let log = rig.m.stats.log.lock().map(|l| l.iter().rev().take(12).cloned().collect::<Vec<_>>()).unwrap_or_default();
            eprintln!("debug before {row}: wired {} active {:?} connecting {:?} allowed {:?} refused {:?} errors {:?}\n  mock log (newest first): {log:#?}", crate::rig::wired_up(rig.l), st.active, st.connecting, st.allowed, st.refused, st.errors);
        }
        if start_row(&host, &states, row, rec, Some(&format!("cold start of {row} (start to Running)"))) {
            up.push(row.clone());
        }
    }
    if up.is_empty() {
        rec.note("host: no row runs; nothing to time");
        return;
    }
    // the features report their own stages once a second while they run
    std::thread::sleep(Duration::from_secs(o.host_hold_s));
    if up.iter().any(|r| r == "files") {
        drive(rec, o);
    }
    // each row stopped alone
    for row in up.iter().rev() {
        let t = Instant::now();
        let _ = host.stop(row);
        rec.us(s, &format!("stop of {row} alone (stop to run returned)"), t.elapsed());
        if matches!(host.status(row).map(|x| x.state), Ok(State::NotStopped)) {
            rec.note(format!("host: {row} did not stop within its stop timeout"));
        }
    }
    // warm starts, then everything stopped at once: what the tray's Close waits on
    for i in 0..o.n(3) {
        let mut up2 = Vec::new();
        for row in &up {
            if start_row(&host, &states, row, rec, Some(&format!("warm start of {row} (start to Running)"))) {
                up2.push(row.clone());
            }
        }
        if up2.is_empty() {
            rec.note(format!("host: round {i}: no row restarted, stop_all not timed"));
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
        let t = Instant::now();
        host.stop_all();
        let total = t.elapsed();
        rec.us(s, &format!("stop_all with {} rows running (Close waits on this)", up2.len()), total);
        for row in &up2 {
            let a = seen(&states, row, t, |x| matches!(x, State::Stopping));
            let b = seen(&states, row, t, |x| ended(x) || matches!(x, State::NotStopped));
            if let (Some(a), Some(b)) = (a, b) {
                rec.us(s, &format!("stop_all: {row} (Stopping to stopped)"), b.saturating_duration_since(a));
            }
            if seen(&states, row, t, |x| matches!(x, State::NotStopped)).is_some() {
                rec.note(format!("host: round {i}: {row} ran into its stop timeout during stop_all"));
            }
        }
        let live = host.live();
        if !live.is_empty() {
            rec.note(format!("host: still live after stop_all: {}", live.join(", ")));
            let _ = wait(Duration::from_secs(20), || host.live().is_empty());
        }
    }
    host.flush();
    latency_log(&log, rec);
    // the exit as `app::stop_for_exit` orders it: the link says bye first, then every row stops
    // with no link under it, then the warm GPU device goes. Once: the link does not come back.
    // (Left out: the Bluetooth auth guard and the wired driver hand-back, which need the app.)
    let mut up3 = Vec::new();
    for row in &up {
        if start_row(&host, &states, row, rec, None) {
            up3.push(row.clone());
        }
    }
    std::thread::sleep(Duration::from_secs(2));
    let t0 = Instant::now();
    tetherly_core::datalinkcmds::shutdown();
    rec.us(s, "exit order: datalink shutdown (bye on every session)", t0.elapsed());
    let t = Instant::now();
    host.stop_all();
    rec.us(s, &format!("exit order: stop_all after the link's bye, {} rows", up3.len()), t.elapsed());
    for row in &up3 {
        let a = seen(&states, row, t, |x| matches!(x, State::Stopping));
        let b = seen(&states, row, t, |x| ended(x) || matches!(x, State::NotStopped));
        if let (Some(a), Some(b)) = (a, b) {
            rec.us(s, &format!("exit order: {row} (Stopping to stopped)"), b.saturating_duration_since(a));
        }
        if seen(&states, row, t, |x| matches!(x, State::NotStopped)).is_some() {
            rec.note(format!("host: exit order: {row} ran into its stop timeout once the link was gone"));
        }
    }
    let t = Instant::now();
    tetherly_core::tuning::release_gpu_warm();
    rec.us(s, "exit order: release of the warm GPU device", t.elapsed());
    rec.us(s, "exit order: total (bye, stop_all, GPU release)", t0.elapsed());
}

/// Each feature's own stage numbers, one line a second: the median and the worst second.
fn latency_log(path: &std::path::Path, rec: &Rec) {
    let Ok(text) = std::fs::read_to_string(path) else {
        rec.note("host: no latency events were written");
        return;
    };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let feature = v["feature"].as_str().or(v["id"].as_str()).unwrap_or("?").to_string();
        for st in v["stages"].as_array().into_iter().flatten() {
            let (Some(name), Some(n)) = (st["name"].as_str(), st["n"].as_u64()) else { continue };
            if n == 0 {
                continue;
            }
            if let Some(p50) = st["p50_us"].as_f64() {
                rec.us("host stages", &format!("{feature}: {name} (each second's p50)"), Duration::from_secs_f64(p50 / 1e6));
            }
            if let Some(p99) = st["p99_us"].as_f64() {
                rec.us("host stages", &format!("{feature}: {name} (each second's p99)"), Duration::from_secs_f64(p99 / 1e6));
            }
        }
    }
}

/// The mounted drive, used from a child process the way Explorer or a copy would.
fn drive(rec: &Rec, o: &Opts) {
    let root = std::path::Path::new("P:\\");
    if !wait(Duration::from_secs(15), || root.is_dir()) {
        rec.note("host: the files row runs but P:\\ is not there (WinFsp missing, or the volume library is not beside this exe)");
        return;
    }
    let Ok(me) = std::env::current_exe() else { return };
    let out = std::env::temp_dir().join(format!("latency-bench-drive-{}.json", std::process::id()));
    let st = std::process::Command::new(me).args(["drive", "P:\\", "--scale", &o.scale.to_string(), "--json"]).arg(&out).status();
    match (st, crate::stat::load(&out)) {
        (Ok(s), Ok(r)) if s.success() => {
            for c in r.cells {
                for v in &c.samples {
                    if c.lower_is_better {
                        rec.val(&c.suite, &c.name, &c.unit, *v);
                    } else {
                        rec.rate(&c.suite, &c.name, &c.unit, *v);
                    }
                }
            }
            for n in r.notes {
                rec.note(n);
            }
        }
        (st, r) => rec.note(format!("host: the drive pass failed: {st:?} {:?}", r.err())),
    }
    let _ = std::fs::remove_file(out);
}

fn find(root: &std::path::Path, name: &str, depth: usize) -> Option<std::path::PathBuf> {
    let rd = std::fs::read_dir(root).ok()?;
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
            return Some(p);
        }
        if depth > 0 && p.is_dir() {
            dirs.push(p);
        }
    }
    dirs.into_iter().take(16).find_map(|d| find(&d, name, depth - 1))
}

/// `latency-bench drive <root>`: runs in its own process, away from the threads that serve the
/// volume.
pub fn drive_pass(root: &std::path::Path, scale: f64) -> crate::stat::Results {
    use std::io::{Read, Write};
    let rec = Rec::default();
    let s = "host drive";
    let n = |d: usize| ((d as f64 * scale).round() as usize).max(1);
    let t = Instant::now();
    let top = std::fs::read_dir(root).map(|r| r.count()).unwrap_or(0);
    rec.us(s, "first listing of the drive's root", t.elapsed());
    let (hello, big, many) = (find(root, "hello.txt", 3), find(root, "big.bin", 3), find(root, "Many", 3));
    if hello.is_none() && big.is_none() {
        rec.note(format!("drive: the mock's files are not under {} ({top} entries at the root)", root.display()));
        return rec.finish(Default::default());
    }
    if let Some(h) = &hello {
        for _ in 0..n(300) {
            let t = Instant::now();
            if std::fs::metadata(h).is_ok() {
                rec.us(s, "stat of a file through the drive", t.elapsed());
            }
        }
        for i in 0..n(100) {
            let t = Instant::now();
            match std::fs::read(h) {
                Ok(_) => rec.us(s, "open, read and close of a small file", t.elapsed()),
                Err(e) if i == 0 => rec.note(format!("drive: reading {} failed: {e}", h.display())),
                Err(_) => {}
            }
        }
    }
    if let Some(m) = &many {
        for _ in 0..n(30) {
            let t = Instant::now();
            if let Ok(r) = std::fs::read_dir(m) {
                std::hint::black_box(r.count());
                rec.us(s, "listing of Many through the drive", t.elapsed());
            }
        }
        // each file read for the first time, then again: what the volume fetches against what it keeps
        let files: Vec<_> = std::fs::read_dir(m).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.is_file()).take(n(200)).collect()).unwrap_or_default();
        for f in &files {
            let t = Instant::now();
            if std::fs::read(f).is_ok() {
                rec.us(s, "first read of a small file (open, read, close)", t.elapsed());
                let t = Instant::now();
                if std::fs::read(f).is_ok() {
                    rec.us(s, "second read of the same small file", t.elapsed());
                }
            }
        }
    }
    if big.is_none() {
        rec.note(format!("drive: no big.bin under {}", root.display()));
    }
    if let Some(b) = &big {
        use std::io::Seek;
        let size = std::fs::metadata(b).map(|m| m.len()).unwrap_or(0);
        let mut buf = vec![0u8; 4096];
        // the first touch of a large file
        let t = Instant::now();
        if let Ok(mut f) = std::fs::File::open(b) {
            if f.read_exact(&mut buf).is_ok() {
                rec.us(s, "first touch of the large file: open to its first 4 KB", t.elapsed());
            }
        }
        // a copy off the drive, as Explorer does it: 1 MB reads in order. The first one fetches
        // from the phone; the volume may keep what it read
        let tmp = std::env::temp_dir().join(format!("latency-bench-copy-{}.bin", std::process::id()));
        for i in 0..n(2).max(2) {
            let t = Instant::now();
            let mut moved = 0u64;
            if let (Ok(mut f), Ok(mut w)) = (std::fs::File::open(b), std::fs::File::create(&tmp)) {
                let mut buf = vec![0u8; 1 << 20];
                while let Ok(k) = f.read(&mut buf) {
                    if k == 0 || w.write_all(&buf[..k]).is_err() {
                        break;
                    }
                    moved += k as u64;
                }
            }
            if moved > 0 {
                let name = if i == 0 { format!("first copy of {} MB off the drive", size >> 20) } else { "copy off the drive again (what the volume kept)".to_string() };
                rec.rate(s, &name, "MB/s", moved as f64 / t.elapsed().as_secs_f64() / 1e6);
            }
        }
        for i in 0..n(100) as u64 {
            let t = Instant::now();
            let Ok(mut f) = std::fs::File::open(b) else { continue };
            let at = (i * 1_048_583) % size.saturating_sub(4096).max(1);
            if f.seek(std::io::SeekFrom::Start(at)).is_ok() && f.read_exact(&mut buf).is_ok() {
                rec.us(s, "open to 4 KB of the large file, after the copy", t.elapsed());
            }
        }
        // and a copy onto it
        if let Some(dir) = b.parent() {
            let dst = dir.join(format!("bench-copy-{}.bin", std::process::id()));
            let data = vec![0x5Au8; 1 << 20];
            let mb = (size >> 20).clamp(1, 32);
            for _ in 0..n(2) {
                let t = Instant::now();
                let mut moved = 0u64;
                if let Ok(mut w) = std::fs::File::create(&dst) {
                    for _ in 0..mb {
                        if w.write_all(&data).is_err() {
                            break;
                        }
                        moved += data.len() as u64;
                    }
                    let _ = w.sync_all();
                }
                if moved > 0 {
                    rec.rate(s, &format!("copy of {mb} MB onto the drive"), "MB/s", moved as f64 / t.elapsed().as_secs_f64() / 1e6);
                }
                let _ = std::fs::remove_file(&dst);
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
    rec.finish(Default::default())
}
