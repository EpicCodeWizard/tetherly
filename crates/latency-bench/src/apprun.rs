//! The app suite: the real exe (tetherly.exe) as a child process against
//! the mock phone, timed from outside. Process start to the cable link and each service, to the
//! first visible window; CPU, memory and cable chatter while idle; a replug and a closed phone
//! app; and `--quit` to process exit, which is the path the tray's Close takes.

use crate::rig::{wait, Opts};
use crate::stat::Rec;
use mock_phone::{Config, MockPhone};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod win {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM};
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GetProcessHandleCount, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible};

    /// `root` and every process under it, with each one's thread count.
    pub fn tree(root: u32) -> Vec<(u32, u32)> {
        let mut all: Vec<(u32, u32, u32)> = Vec::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return vec![(root, 0)] };
            let mut pe = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    all.push((pe.th32ProcessID, pe.th32ParentProcessID, pe.cntThreads));
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        // the root stays in the list after it exits, so what it left behind is still found
        let mut out: Vec<(u32, u32)> = vec![(root, all.iter().find(|p| p.0 == root).map(|p| p.2).unwrap_or(0))];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i].0;
            for p in all.iter().filter(|p| p.1 == parent && p.0 != parent) {
                if !out.iter().any(|o| o.0 == p.0) {
                    out.push((p.0, p.2));
                }
            }
            i += 1;
        }
        out
    }

    fn open(pid: u32) -> Option<HANDLE> {
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok() }
    }

    #[derive(Default, Clone, Copy)]
    pub struct Usage {
        /// Kernel plus user time, seconds.
        pub cpu_s: f64,
        pub working_mb: f64,
        pub private_mb: f64,
        pub handles: u32,
        pub threads: u32,
        pub processes: u32,
    }

    pub fn usage(root: u32) -> Usage {
        let mut u = Usage::default();
        for (pid, threads) in tree(root) {
            let Some(h) = open(pid) else { continue };
            u.processes += 1;
            u.threads += threads;
            unsafe {
                let (mut c, mut e, mut k, mut us) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
                if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut us).is_ok() {
                    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
                    u.cpu_s += t(k) + t(us);
                }
                let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
                let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                if K32GetProcessMemoryInfo(h, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, cb).as_bool() {
                    u.working_mb += m.WorkingSetSize as f64 / 1048576.0;
                    u.private_mb += m.PrivateUsage as f64 / 1048576.0;
                }
                let mut n = 0u32;
                if GetProcessHandleCount(h, &mut n).is_ok() {
                    u.handles += n;
                }
                let _ = CloseHandle(h);
            }
        }
        u
    }

    struct Find {
        pids: Vec<u32>,
        found: bool,
    }

    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let f = &mut *(l.0 as *mut Find);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if f.pids.contains(&pid) && IsWindowVisible(h).as_bool() && GetWindowTextLengthW(h) > 0 {
            f.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }

    /// A visible top-level window with a title belongs to the process or one under it.
    pub fn window_visible(root: u32) -> bool {
        let mut f = Find { pids: tree(root).into_iter().map(|p| p.0).collect(), found: false };
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut Find as isize));
        }
        f.found
    }
}

fn pick_exe(o: &Opts) -> Option<PathBuf> {
    if let Some(e) = &o.exe {
        return e.exists().then(|| e.clone());
    }
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    Some(dir.join("tetherly.exe")).filter(|p| p.exists())
}

fn command(exe: &Path, profile: &Path, m: &MockPhone) -> std::process::Command {
    let mut c = std::process::Command::new(exe);
    c.env("APPDATA", profile.join("Roaming")).env("LOCALAPPDATA", profile.join("Local"));
    for (k, v) in m.app_env() {
        c.env(k, v);
    }
    // the mock's own settings are not the app's business
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("TETHERLY_MOCK_")) {
        c.env_remove(k);
    }
    c
}

fn fresh_profile(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    for d in ["Roaming/Tetherly", "Local/Tetherly"] {
        let _ = std::fs::create_dir_all(dir.join(d));
    }
    let _ = std::fs::write(dir.join("Roaming/Tetherly/setup.json"), r#"{"complete":true,"wired":true,"ios_app":true}"#);
    // LATENCY_BENCH_WINDOW_XY=x,y: the main window opens there (the agents' display), not on the
    // primary monitor, where somebody may be working
    if let Some((x, y)) = std::env::var("LATENCY_BENCH_WINDOW_XY").ok().and_then(|v| {
        let (x, y) = v.split_once(',')?;
        Some((x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?))
    }) {
        let place = serde_json::json!({ "x": x, "y": y, "w": 1040.0, "h": 740.0, "maximized": false, "fullscreen": false });
        let _ = std::fs::write(dir.join("Local/Tetherly/window-main.json"), place.to_string());
    }
    // LATENCY_BENCH_CARDS_OFF=files,camera: cards the app starts with turned off (an exe from
    // before the files cache followed LOCALAPPDATA must not mount the drive in a mock run)
    if let Ok(off) = std::env::var("LATENCY_BENCH_CARDS_OFF") {
        let mut cards = serde_json::json!({ "notifications": true, "media": true, "clipboard": true, "files": true, "camera": true, "microphone": true, "speaker": false });
        for c in off.split(',').map(str::trim).filter(|c| !c.is_empty()) {
            cards[c] = false.into();
        }
        let _ = std::fs::write(dir.join("Roaming/Tetherly/cards.json"), cards.to_string());
    }
}

fn unix_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1e3).unwrap_or(0.0)
}

/// The app's own account of its exit (`exit` in its connectivity.log, written by
/// `app::stop_for_exit`): each step and each row, and what is left before and after it.
fn exit_steps(profile: &Path, rec: &Rec, quit_at: f64, gone_at: f64) {
    let s = "app";
    let Ok(text) = std::fs::read_to_string(profile.join("Local/Tetherly/logs/connectivity.log")) else {
        return rec.note("app: no connectivity.log after the exit");
    };
    let line = text.lines().rev().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| v.get("exit").is_some());
    // an older line is another run's
    let Some(v) = line.filter(|v| v["ms"].as_f64().is_some_and(|at| at >= quit_at)) else {
        return rec.note("app: the exit wrote no `exit` line to connectivity.log (it did not go through stop_for_exit)");
    };
    let (e, end) = (&v["exit"], v["ms"].as_f64().unwrap_or(0.0));
    let total = e["total_ms"].as_f64().unwrap_or(0.0);
    rec.val(s, "Close, inside the app: quit signal to stop_for_exit starting", "ms", (end - total - quit_at).max(0.0));
    for (key, name) in [("link_bye_ms", "the link's bye"), ("auth_guard_ms", "the Bluetooth auth guard"), ("stop_all_ms", "stop_all"), ("driver_ms", "the driver hand-back"), ("gpu_ms", "the GPU release"), ("total_ms", "stop_for_exit in all")] {
        if let Some(x) = e[key].as_f64() {
            rec.val(s, &format!("Close, inside the app: {name}"), "ms", x);
        }
    }
    for (row, x) in e["rows_ms"].as_object().into_iter().flatten() {
        if let Some(x) = x.as_f64() {
            rec.val(s, &format!("Close, inside the app: stop of {row}"), "ms", x);
        }
    }
    rec.val(s, "Close, inside the app: stop_for_exit done to process exit", "ms", (gone_at - end).max(0.0));
}

pub fn run(rec: &Rec, o: &Opts) {
    let s = "app";
    let Some(exe) = pick_exe(o) else {
        rec.note("app: no exe (pass --exe PATH to tetherly.exe, or build it beside latency-bench.exe)");
        return;
    };
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => return rec.note(format!("app: mock config: {e}")),
    };
    // the mock only: this process brings no link of its own up, the app is the one PC
    let m = match MockPhone::start(cfg) {
        Ok(m) => m,
        Err(e) => return rec.note(format!("app: cannot start the mock phone: {e}")),
    };
    let profile = std::env::temp_dir().join("tetherly-latency-bench").join(format!("app-{}", std::process::id()));
    // no "status": on the cable the app reads lockdown, the status service is for Wi-Fi
    let services = ["clipboard", "files", "contacts", "photos", "camera", "microphone"];
    for run in 0..o.app_runs.max(1) {
        // the first run starts from nothing; the rest find their caches
        let temp = if run == 0 { "cold" } else { "warm" };
        if run == 0 {
            fresh_profile(&profile);
        }
        m.plug();
        m.set_app(true);
        let before = m.stats.snapshot();
        let opens = |name: &str| m.stats.opens_of(name);
        let base: Vec<u64> = services.iter().map(|n| opens(n)).collect();
        let speed0 = opens("_speed");
        let t0 = Instant::now();
        let mut child = match command(&exe, &profile, &m).spawn() {
            Ok(c) => c,
            Err(e) => return rec.note(format!("app: {}: {e}", exe.display())),
        };
        let pid = child.id();
        let exited = |c: &mut std::process::Child| c.try_wait().ok().flatten().is_some();
        let mark = |what: &str, ok: bool| {
            if ok {
                rec.us(s, &format!("{temp} start: process start to {what}"), t0.elapsed());
            }
            ok
        };
        let limit = Duration::from_secs(60);
        mark("the first usbmux request", wait(limit, || m.stats.snapshot().usbmux_requests > before.usbmux_requests));
        let linked = mark("the cable link's carrier", wait(limit, || m.stats.snapshot().carriers > before.carriers));
        if !linked {
            rec.note(format!("app: run {run}: the app did not connect to the mock in 60 s (exited: {})", exited(&mut child)));
            let _ = child.kill();
            let _ = child.wait();
            continue;
        }
        // the window and the services come up in any order
        let until = Instant::now() + limit;
        let mut window = false;
        let mut got = vec![false; services.len()];
        let mut speed = false;
        while Instant::now() < until && !(window && got.iter().all(|g| *g) && speed) {
            if !window && win::window_visible(pid) {
                window = mark("a visible window", true);
            }
            for (i, n) in services.iter().enumerate() {
                if !got[i] && opens(n) > base[i] {
                    got[i] = mark(&format!("the {n} channel open"), true);
                }
            }
            if !speed && opens("_speed") > speed0 {
                speed = mark("the speed test starting", true);
            }
            // a feature the mock serves but the app leaves off never opens: stop looking after a while
            if window && speed && t0.elapsed() > Duration::from_secs(25) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if !window {
            rec.note(format!("app: run {run}: no visible window in 60 s"));
        }
        let missing: Vec<&str> = services.iter().zip(&got).filter(|(_, g)| !**g).map(|(n, _)| *n).collect();
        if !missing.is_empty() {
            rec.note(format!("app: run {run}: channels never opened: {}", missing.join(", ")));
        }
        // idle: after the speed test and the first syncs
        std::thread::sleep(Duration::from_secs(o.app_idle_s));
        let (u0, s0, t) = (win::usage(pid), m.stats.snapshot(), Instant::now());
        std::thread::sleep(Duration::from_secs(o.app_idle_s.max(2)));
        let (u1, s1, dt) = (win::usage(pid), m.stats.snapshot(), t.elapsed().as_secs_f64());
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        rec.val(s, "idle: CPU of the app and its child processes, percent of one core", "pct", (u1.cpu_s - u0.cpu_s) / dt * 100.0);
        rec.val(s, "idle: CPU, percent of the whole machine", "pct", (u1.cpu_s - u0.cpu_s) / dt * 100.0 / cores);
        rec.val(s, "idle: working set, app and child processes", "MB", u1.working_mb);
        rec.val(s, "idle: private bytes, app and child processes", "MB", u1.private_mb);
        rec.val(s, "idle: threads", "count", u1.threads as f64);
        rec.val(s, "idle: handles", "count", u1.handles as f64);
        rec.val(s, "idle: processes", "count", u1.processes as f64);
        rec.val(s, "idle: usbmux requests per second", "ops/s", (s1.usbmux_requests - s0.usbmux_requests) as f64 / dt);
        rec.val(s, "idle: usbmux connects per second", "ops/s", (s1.connects - s0.connects) as f64 / dt);
        rec.val(s, "idle: cable bytes per second, both ways", "B/s", ((s1.bytes_up + s1.bytes_down) - (s0.bytes_up + s0.bytes_down)) as f64 / dt);
        // the cable out and in again
        let c0 = m.stats.snapshot().carriers;
        m.unplug();
        std::thread::sleep(Duration::from_secs(2));
        let t = Instant::now();
        let clip0 = opens("clipboard");
        m.plug();
        if wait(Duration::from_secs(40), || m.stats.snapshot().carriers > c0) {
            rec.us(s, "replug: plug-in to the app's carrier back", t.elapsed());
            if wait(Duration::from_secs(20), || opens("clipboard") > clip0) {
                rec.us(s, "replug: plug-in to the clipboard channel back", t.elapsed());
            }
        } else {
            rec.note(format!("app: run {run}: the app did not reconnect in 40 s after a replug"));
        }
        // the phone app closed: how hard the PC knocks, then how fast it is back
        std::thread::sleep(Duration::from_secs(1));
        m.set_app(false);
        std::thread::sleep(Duration::from_secs(1));
        let (k0, t) = (m.stats.snapshot(), Instant::now());
        std::thread::sleep(Duration::from_secs(5));
        let (k1, dt) = (m.stats.snapshot(), t.elapsed().as_secs_f64());
        rec.val(s, "phone app closed: usbmux connects per second", "ops/s", (k1.connects - k0.connects) as f64 / dt);
        rec.val(s, "phone app closed: usbmux requests per second", "ops/s", (k1.usbmux_requests - k0.usbmux_requests) as f64 / dt);
        let c0 = k1.carriers;
        let t = Instant::now();
        m.set_app(true);
        if wait(Duration::from_secs(40), || m.stats.snapshot().carriers > c0) {
            rec.us(s, "phone app reopened to the app's carrier back", t.elapsed());
        } else {
            rec.note(format!("app: run {run}: the app did not come back in 40 s after the phone app reopened"));
        }
        std::thread::sleep(Duration::from_secs(3));
        // Close: a second launch with --quit signals the running one, as the tray's Close does
        let t = Instant::now();
        let quit_at = unix_ms();
        let quit = command(&exe, &profile, &m).arg("--quit").status();
        // the second process alone: loading the exe is not the running app's time
        rec.ms(s, "Close: the --quit process, start to its own exit", t.elapsed());
        if !matches!(quit, Ok(st) if st.success()) {
            rec.note(format!("app: run {run}: --quit was not taken by the running instance: {quit:?}"));
        }
        let mut bye = None;
        let done = wait(Duration::from_secs(90), || {
            if bye.is_none() && m.phone.sessions() == 0 {
                bye = Some(t.elapsed());
            }
            exited(&mut child)
        });
        if done {
            rec.ms(s, "Close: quit signal to process exit", t.elapsed());
            exit_steps(&profile, rec, quit_at, unix_ms());
            if let Some(b) = bye {
                rec.ms(s, "Close: quit signal to the link's sessions gone at the phone", b);
            }
            // helper processes (`--tool` children) that outlive the app
            if wait(Duration::from_secs(20), || win::tree(pid).len() <= 1) {
                rec.ms(s, "Close: quit signal to every child process gone", t.elapsed());
            }
        } else {
            rec.note(format!("app: run {run}: the app did not exit within 90 s of --quit; killed"));
            let _ = child.kill();
        }
        let _ = child.wait();
        std::thread::sleep(Duration::from_secs(1));
    }
    m.stop();
    let _ = std::fs::remove_dir_all(&profile);
}
