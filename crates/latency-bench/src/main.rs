//! `latency-bench`: latency and stress numbers of the backend, from the real PC code against the
//! mock wired phone (made-up data, 127.0.0.1 only, a profile folder of its own).
//!
//! ```text
//! latency-bench run [--suite a,b,..] [--profile usb2] [--scale 1] [--rounds 3] [--load none]
//!                   [--out DIR] [--label NAME] [--exe PATH] [--app-runs 5] [--rows a,b,..]
//!                   [--lock FILE] [--big-mb 64]
//! latency-bench compare BASE.json NEW.json [--band 0.25] [--floor 100]
//! latency-bench list
//! ```
//! Suites: link, files, photos, contacts, clipboard, status, media, cpu (the base set), storm,
//! shaped, contention, host, app. `all` is every one; the default is every one but host and app.
//! host and app start features or the app, and contention (or `--load cpu|all`) fills every
//! core: those take the agents' app lock when one is given (`--lock`, or `TETHERLY_APP_LOCK`).
//!
//! Each round is a new process, so the cold cells (first link, first channel, first request) get
//! one sample a round and every cell's spread between rounds is in the result.

mod apprun;
mod cable;
mod cpu;
mod hostrun;
mod rig;
mod stat;

use rig::{AppLock, Load, Opts, Rig};
use stat::{Rec, Results};
use std::collections::BTreeMap;
use std::path::PathBuf;

const BASE: &[&str] = &["link", "files", "photos", "contacts", "clipboard", "status", "media", "cpu"];
const STRESS: &[&str] = &["storm", "shaped", "contention"];
const LOCKED: &[&str] = &["host", "app"];
const ROWS: &str = "device-status,contacts,photos,clipboard,files,camera,microphone";

fn usage() -> ! {
    eprintln!(
        "usage:\n  latency-bench run [--suite LIST|all] [--profile ideal|usb2|usb3|slow|flaky] [--scale F] [--rounds N]\n                    [--load none|cpu|bulk|streams|thumbs|sync|services|all] [--out DIR] [--label NAME] [--big-mb N]\n                    [--exe PATH] [--app-runs N] [--app-idle S] [--rows LIST] [--host-hold S] [--lock FILE]\n  latency-bench compare BASE.json NEW.json [--band 0.25] [--floor 100]\n  latency-bench list\nsuites: {} | {} | {}",
        BASE.join(", "),
        STRESS.join(", "),
        LOCKED.join(", ")
    );
    std::process::exit(2)
}

fn list(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn parse(args: &[String]) -> (Opts, Option<PathBuf>) {
    let mut o = Opts {
        suites: BASE.iter().chain(STRESS).map(|s| s.to_string()).collect(),
        profile: "usb2".into(),
        scale: 1.0,
        rounds: 3,
        out: PathBuf::from("latency-bench-out"),
        label: "run".into(),
        load: "none".into(),
        exe: None,
        app_runs: 5,
        app_idle_s: 10,
        rows: list(ROWS),
        host_hold_s: 8,
        big_mb: 64,
        lock: std::env::var_os("TETHERLY_APP_LOCK").map(PathBuf::from),
        child: false,
    };
    let mut json = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().unwrap_or_else(|| usage());
        match a.as_str() {
            "--suite" | "--suites" => {
                let v = val();
                o.suites = if v == "all" { BASE.iter().chain(STRESS).chain(LOCKED).map(|s| s.to_string()).collect() } else { list(&v) };
            }
            "--profile" => o.profile = val(),
            "--scale" => o.scale = val().parse().unwrap_or_else(|_| usage()),
            "--rounds" => o.rounds = val().parse().unwrap_or_else(|_| usage()),
            "--load" => o.load = val(),
            "--out" => o.out = PathBuf::from(val()),
            "--label" => o.label = val(),
            "--exe" => o.exe = Some(PathBuf::from(val())),
            "--app-runs" => o.app_runs = val().parse().unwrap_or_else(|_| usage()),
            "--app-idle" => o.app_idle_s = val().parse().unwrap_or_else(|_| usage()),
            "--rows" => o.rows = list(&val()),
            "--host-hold" => o.host_hold_s = val().parse().unwrap_or_else(|_| usage()),
            "--big-mb" => o.big_mb = val().parse().unwrap_or_else(|_| usage()),
            "--lock" => o.lock = Some(PathBuf::from(val())),
            "--child" => o.child = true,
            "--json" => json = Some(PathBuf::from(val())),
            _ => usage(),
        }
    }
    let known: Vec<&str> = BASE.iter().chain(STRESS).chain(LOCKED).copied().collect();
    if let Some(bad) = o.suites.iter().find(|s| !known.contains(&s.as_str())) {
        eprintln!("no suite \"{bad}\"");
        usage();
    }
    if !["none", "cpu", "bulk", "streams", "thumbs", "sync", "services", "all"].contains(&o.load.as_str()) || mock_phone::Shape::profile(&o.profile).is_none() {
        usage();
    }
    (o, json)
}

fn meta(o: &Opts) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    m.insert("unix_time".into(), now.to_string());
    m.insert("suites".into(), o.suites.join(","));
    m.insert("cable".into(), format!("{} {:?}", o.profile, mock_phone::Shape::profile(&o.profile).unwrap_or_default()));
    m.insert("scale".into(), o.scale.to_string());
    m.insert("rounds".into(), o.rounds.to_string());
    m.insert("load".into(), o.load.clone());
    m.insert("cores".into(), std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0).to_string());
    m.insert("build".into(), if cfg!(debug_assertions) { "debug" } else { "optimized" }.into());
    m.insert("bench_exe".into(), std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());
    if let Some(e) = &o.exe {
        m.insert("app_exe".into(), e.display().to_string());
    }
    m
}

/// A suite that panics loses its own cells only.
fn guarded(name: &str, rec: &Rec, f: impl FnOnce()) {
    eprintln!("suite {name}");
    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
        rec.note(format!("{name}: the suite panicked: {why}"));
    }
}

/// One process: the suites asked for, in a fixed order, the host last (it ends the link).
fn child(o: &Opts, json: &PathBuf) -> i32 {
    let dir = rig::isolate(o);
    // an access violation or a panic leaves a line in the profile's logs\crash.log
    tetherly_core::win::install_crash_handler();
    let rec = Rec::default();
    let has = |s: &str| o.suites.iter().any(|x| x == s);
    let owner = format!("latency-bench-{}", std::process::id());
    // the app and the host's features are a running Tetherly; a saturated CPU spoils anyone
    // else's measurement the same way, so those runs take the lock too
    let heavy = has("contention") || o.load == "cpu" || o.load == "all";
    let lock = if has("host") || has("app") || heavy {
        match AppLock::acquire(o.lock.as_deref(), &owner) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("{e}");
                return 3;
            }
        }
    } else {
        None
    };
    if has("app") {
        guarded("app", &rec, || apprun::run(&rec, o));
    } else {
        match Rig::up(dir.clone(), &rec) {
            Ok(rig) => {
                let since = std::time::Instant::now();
                if has("link") {
                    guarded("link (during the speed test)", &rec, || cable::during_speed_test(&rig, &rec));
                }
                rig.wait_speed_test(&rec, since);
                {
                    let load = Load::start(&o.load, &rig);
                    if load.what != "none" {
                        rec.note(format!("base suites ran under load \"{}\"", load.what));
                    }
                    type Suite = fn(&Rig, &Rec, &Opts);
                    let base: [(&str, Suite); 7] =
                        [("link", cable::link), ("files", cable::files), ("photos", cable::photos), ("contacts", cable::contacts), ("clipboard", cable::clipboard), ("status", cable::status), ("media", cable::media)];
                    for (name, f) in base {
                        if has(name) {
                            rig.quiet();
                            guarded(name, &rec, || f(&rig, &rec, o));
                        }
                    }
                    if has("cpu") {
                        guarded("cpu", &rec, || cpu::run(&rec, o));
                    }
                }
                let stress: [(&str, fn(&Rig, &Rec, &Opts)); 3] = [("storm", cable::storm), ("shaped", cable::shaped), ("contention", cable::contention)];
                for (name, f) in stress {
                    if has(name) {
                        guarded(name, &rec, || f(&rig, &rec, o));
                        rig.reset_shape();
                        rig.settle();
                    }
                }
                if has("host") {
                    if let Some(l) = &lock {
                        l.touch(&owner);
                    }
                    guarded("host", &rec, || hostrun::run(&rig, &rec, o));
                }
                rec.val("mock", "cable stalls injected", "count", rig.m.stats.snapshot().stalls as f64);
                rec.val("mock", "carrier cuts injected", "count", rig.m.stats.snapshot().cuts as f64);
                rig.m.stop();
            }
            Err(e) => rec.note(e),
        }
    }
    drop(lock);
    let r = rec.finish(meta(o));
    let ok = std::fs::write(json, serde_json::to_vec(&r).unwrap_or_default()).is_ok();
    let _ = std::fs::remove_dir_all(&dir);
    if ok { 0 } else { 1 }
}

fn spawn_child(o: &Opts, suites: &[String], round: usize) -> Option<Results> {
    let me = std::env::current_exe().ok()?;
    let json = std::env::temp_dir().join(format!("latency-bench-{}-{round}-{}.json", std::process::id(), suites.first().map(String::as_str).unwrap_or("x")));
    let mut c = std::process::Command::new(me);
    c.args(["run", "--child", "--suite", &suites.join(","), "--profile", &o.profile, "--scale", &o.scale.to_string(), "--load", &o.load]);
    c.args(["--app-runs", &o.app_runs.to_string(), "--app-idle", &o.app_idle_s.to_string(), "--rows", &o.rows.join(","), "--host-hold", &o.host_hold_s.to_string(), "--big-mb", &o.big_mb.to_string()]);
    if let Some(e) = &o.exe {
        c.arg("--exe").arg(e);
    }
    if let Some(l) = &o.lock {
        c.arg("--lock").arg(l);
    }
    c.arg("--json").arg(&json);
    let st = c.status().ok()?;
    let r = stat::load(&json);
    let _ = std::fs::remove_file(&json);
    match r {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("round {round} ({}) gave no result: {st:?} {e}", suites.join(","));
            // the child's crash handler names the exception and the thread
            let logs = std::env::temp_dir().join("tetherly-latency-bench");
            for d in std::fs::read_dir(logs).into_iter().flatten().flatten() {
                if let Ok(t) = std::fs::read_to_string(d.path().join("Local/Tetherly/logs/crash.log")) {
                    eprintln!("crash log of {}: {}", d.file_name().to_string_lossy(), t.trim());
                    let _ = std::fs::remove_dir_all(d.path());
                }
            }
            None
        }
    }
}

fn run(o: &Opts) -> i32 {
    let (app, rest): (Vec<String>, Vec<String>) = o.suites.iter().cloned().partition(|s| s == "app");
    let mut rounds = Vec::new();
    if !rest.is_empty() {
        for r in 0..o.rounds.max(1) {
            eprintln!("round {} of {}: {}", r + 1, o.rounds.max(1), rest.join(","));
            rounds.extend(spawn_child(o, &rest, r));
        }
    }
    if !app.is_empty() {
        eprintln!("app suite: {} runs", o.app_runs);
        rounds.extend(spawn_child(o, &app, 0));
    }
    if rounds.is_empty() {
        eprintln!("no round gave a result");
        return 1;
    }
    let mut all = stat::merge(rounds);
    all.meta = meta(o);
    match stat::save(&all, &o.out, &o.label) {
        Ok(p) => {
            println!("{}", stat::table(&all));
            println!("\nresult: {}", p.display());
            0
        }
        Err(e) => {
            eprintln!("{}: {e}", o.out.display());
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("run") => {
            let (o, json) = parse(&args[1..]);
            match (o.child, json) {
                (true, Some(j)) => child(&o, &j),
                _ => run(&o),
            }
        }
        Some("compare") => {
            let (Some(a), Some(b)) = (args.get(1), args.get(2)) else { usage() };
            let (mut band, mut floor) = (0.25, 100.0);
            let mut it = args[3..].iter();
            while let Some(k) = it.next() {
                let v: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
                match k.as_str() {
                    "--band" => band = v,
                    "--floor" => floor = v,
                    _ => usage(),
                }
            }
            match (stat::load(a.as_ref()), stat::load(b.as_ref())) {
                (Ok(base), Ok(new)) => {
                    let worse = stat::compare(&base, &new, band, floor);
                    if worse.is_empty() {
                        println!("\nnothing got worse beyond {:.0}% plus {floor}", band * 100.0);
                        0
                    } else {
                        println!("\nworse beyond {:.0}% plus {floor}:", band * 100.0);
                        for w in &worse {
                            println!("- {w}");
                        }
                        1
                    }
                }
                (a, b) => {
                    eprintln!("{}", a.err().or(b.err()).unwrap_or_default());
                    2
                }
            }
        }
        // the host suite's pass over the mounted drive, from outside the serving process
        Some("drive") => {
            let Some(root) = args.get(1) else { usage() };
            let (mut scale, mut json) = (1.0, None);
            let mut it = args[2..].iter();
            while let Some(k) = it.next() {
                match k.as_str() {
                    "--scale" => scale = it.next().and_then(|v| v.parse().ok()).unwrap_or(1.0),
                    "--json" => json = it.next().map(PathBuf::from),
                    _ => usage(),
                }
            }
            let r = hostrun::drive_pass(root.as_ref(), scale);
            match json {
                Some(j) => std::fs::write(j, serde_json::to_vec(&r).unwrap_or_default()).map(|_| 0).unwrap_or(1),
                None => {
                    println!("{}", stat::table(&r));
                    0
                }
            }
        }
        Some("list") => {
            println!("base:    {}", BASE.join(", "));
            println!("stress:  {}", STRESS.join(", "));
            println!("locked:  {} (start features or the app; take the app lock)", LOCKED.join(", "));
            println!("host rows by default: {ROWS}");
            0
        }
        _ => usage(),
    };
    std::process::exit(code);
}
