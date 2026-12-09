//! `microphone phone-test`: preflight checks, then one PASS / FAIL / SKIP step per hardware path
//! with the real iPhone; a JSON report goes to %LOCALAPPDATA%\Tetherly\phone-test.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_mic::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows_mic::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows_mic::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SAM_FLAGS,
    RegCloseKey, RegOpenKeyExW,
};
use windows_mic::Win32::System::Registry::{KEY_WOW64_32KEY as V32, KEY_WOW64_64KEY as V64};
use windows_mic::Win32::System::SystemInformation::GetLocalTime;
use windows_mic::core::PCWSTR;

use microphone_windows::console::wide;
use microphone_windows::ipc::{self, RegionHeader};
use microphone_windows::options::PhoneTestArgs;
use microphone_windows::preflight::{Check, install_checks, phone_checks};
use microphone_windows::{ids, measure_usb, tuning, usbip, usbmux};

/// Thresholds, with what was measured on the development PC.
pub const MAX_OURS_P99_US: f64 = 100.0; // recv->publish p99 was 1.5 us
pub const MAX_DS_P99_US: f64 = 1000.0; // publish->DS delivered p99 was 70 to 114 us
pub const MAX_CAPTURE_PUB_P50_US: f64 = 5000.0; // real phone capture->publish was 2.9 to 3.0 ms
pub const MAX_HW_WRITTEN_P50_US: f64 = 10000.0; // publish->RET_SUBMIT p50 about 5 ms
pub const MIN_SPEECH_DBFS: f64 = -45.0; // room audio through the phone was -44.7 dB mean
pub const MAX_GAP_MS: f64 = 150.0;

const STEPS: [&str; 6] = [
    "Start both microphones",
    "DirectShow microphone (Tether fast) delivers audio",
    "USB microphone (Tether) delivers audio",
    "Stop and latency percentiles",
    "Clean stop",
    "USB only (--verify-no-network)",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Res {
    Pass,
    Fail,
    Skip,
}

impl Res {
    fn as_str(self) -> &'static str {
        match self {
            Res::Pass => "PASS",
            Res::Fail => "FAIL",
            Res::Skip => "SKIP",
        }
    }
}


/// Where a phone test started by the window sends its lines; None on a console.
static SINK: Mutex<Option<tetherly_windows::Ctx>> = Mutex::new(None);

pub struct SinkGuard(Option<tetherly_windows::Ctx>);

impl Drop for SinkGuard {
    fn drop(&mut self) {
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = self.0.take();
    }
}

/// Lines, events and answers through `ctx` until the guard drops.
pub fn set_sink(ctx: Option<tetherly_windows::Ctx>) -> SinkGuard {
    SinkGuard(std::mem::replace(
        &mut *SINK.lock().unwrap_or_else(|e| e.into_inner()),
        ctx,
    ))
}

fn sink() -> Option<tetherly_windows::Ctx> {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The next line the host sends; empty when it stops the test.
fn sink_answer(ctx: &tetherly_windows::Ctx) -> String {
    loop {
        if let Some(l) = ctx.recv_line(Duration::from_millis(200)) {
            return l;
        }
        if ctx.stop.is_stopped() {
            return String::new();
        }
    }
}

struct Out {
    json: bool,
}

impl Out {
    fn say(&self, s: &str) {
        if let Some(c) = sink() {
            for l in s.split('\n') {
                c.out(l);
            }
        } else if self.json {
            eprintln!("{s}");
        } else {
            println!("{s}");
        }
    }
    fn event(&self, v: Value) {
        if let Some(c) = sink() {
            c.event("phone-test", &v.to_string());
        } else if self.json {
            println!("{v}");
            let _ = std::io::stdout().flush();
        }
    }
}

fn ask(question: &str) -> bool {
    if let Some(c) = sink() {
        c.out(&format!("{question} (y/n)"));
        return sink_answer(&c).trim().eq_ignore_ascii_case("y");
    }
    print!("{question} (y/n) ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().eq_ignore_ascii_case("y")
}

fn wait_enter(text: &str) {
    if let Some(c) = sink() {
        c.out(text);
        sink_answer(&c);
        return;
    }
    print!("{text} ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
}

/// Ctrl+C in the exe or the host's stop; ends the test after the current step.
pub static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

struct CaptureHost {
    lines: Lines,
}

impl tetherly_windows::Host for CaptureHost {
    fn log(&self, _s: tetherly_windows::Stream, line: &str) {
        let mut l = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        for part in line.split('\n') {
            l.push(strip_ansi(part));
        }
    }
    fn ready(&self, detail: &str) {
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("ready {detail}"));
    }
}

/// The receiver in this process, stopped through its stop token as the host app does.
struct Session {
    thread: Option<std::thread::JoinHandle<i32>>,
    ctl: tetherly_windows::Controller,
    lines: Lines,
    started: Instant,
    scheme_before: Option<windows_mic::core::GUID>,
    sw_name: String,
    hw_name: String,
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn receiver_options(a: &PhoneTestArgs) -> microphone_windows::options::Options {
    let mut o = microphone_windows::options::Options {
        name_override: a.name.clone().unwrap_or_default(),
        udid: a.udid.clone().unwrap_or_default(),
        no_sw: a.no_sw,
        no_hw: a.no_hw,
        usbmux_port: usbmux::port(),
        ..Default::default()
    };
    if a.no_boost {
        o.mmcss = false;
        o.pin_cpus = false;
        o.amds_boost = false;
    }
    o
}

fn start_receiver(
    o: microphone_windows::options::Options,
) -> (
    std::thread::JoinHandle<i32>,
    tetherly_windows::Controller,
    Lines,
) {
    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let (ctx, ctl) = tetherly_windows::Ctx::new(Arc::new(CaptureHost {
        lines: lines.clone(),
    }));
    let t =
        std::thread::spawn(move || microphone_windows::app::run_mode(&o, microphone_windows::app::Mode::Receiver, Some(ctx)));
    (t, ctl, lines)
}

fn quoted_after(line: &str, key: &str) -> String {
    line.split_once(&format!("{key}=\""))
        .and_then(|(_, r)| r.split_once('"'))
        .map(|(v, _)| v.to_string())
        .unwrap_or_default()
}

impl Session {
    fn start(a: &PhoneTestArgs) -> Result<Session, String> {
        let scheme_before = tuning::active_scheme();
        let mut o = receiver_options(a);
        o.stats = true;
        let (thread, ctl, lines) = start_receiver(o);
        let t = Instant::now();
        loop {
            if let Some(r) = lines
                .lock()
                .unwrap()
                .iter()
                .find(|l| l.starts_with("ready"))
            {
                let (sw, hw) = (quoted_after(r, "sw"), quoted_after(r, "hw"));
                return Ok(Session {
                    thread: Some(thread),
                    ctl,
                    lines: lines.clone(),
                    started: Instant::now(),
                    scheme_before,
                    sw_name: sw,
                    hw_name: hw,
                });
            }
            if thread.is_finished() {
                let code = thread.join().unwrap_or(-1);
                let tail = lines
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|l| l.contains("error"))
                    .cloned()
                    .unwrap_or_default();
                return Err(format!(
                    "the receiver exited ({code}) before it was ready: {tail}"
                ));
            }
            if t.elapsed() > Duration::from_secs(40) || stopping() {
                ctl.stop.stop();
                let _ = thread.join();
                return Err("the receiver was not ready within 40 s".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(mut self) -> Stopped {
        let t = Instant::now();
        self.ctl.stop.stop();
        let code = self.thread.take().and_then(|th| th.join().ok());
        let secs = t.elapsed().as_secs_f64();
        let lines = self.lines.lock().unwrap().clone();
        (code, secs, lines, self.scheme_before)
    }
}

/// (writeFrame, catch-ups, overruns) summed over readers.
fn section_counters() -> Option<(u64, u64, u32)> {
    let n = wide(ipc::SECTION_NAME);
    unsafe {
        let s = OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(n.as_ptr())).ok()?;
        let v = MapViewOfFile(s, FILE_MAP_READ, 0, 0, ipc::HEADER_BYTES);
        let r = if v.Value.is_null() {
            None
        } else {
            let h = &*(v.Value as *const RegionHeader);
            let bad: u64 = h
                .readers
                .iter()
                .map(|r| r.catch_ups.load(Ordering::SeqCst) + r.overruns.load(Ordering::SeqCst))
                .sum();
            let out = Some((
                h.write_frame.load(Ordering::SeqCst),
                bad,
                h.sample_rate.load(Ordering::SeqCst),
            ));
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: v.Value });
            out
        };
        let _ = CloseHandle(s);
        r
    }
}

fn reg_key_exists(path: &str, view: REG_SAM_FLAGS) -> bool {
    let w = wide(path);
    let mut k = HKEY::default();
    unsafe {
        let ok = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(w.as_ptr()),
            None,
            KEY_READ | view,
            &mut k,
        ) == ERROR_SUCCESS;
        if ok {
            let _ = RegCloseKey(k);
        }
        ok
    }
}

/// (p50, p99) in us from the --stats table.
pub fn stats_row(lines: &[String], stage: &str) -> Option<(f64, f64)> {
    let l = lines.iter().find(|l| l.starts_with(stage))?;
    let nums: Vec<f64> = l[stage.len()..]
        .split_whitespace()
        .filter_map(|x| x.parse().ok())
        .collect();
    (nums.len() >= 7).then(|| (nums[1], nums[3]))
}

type Lines = Arc<Mutex<Vec<String>>>;
/// Exit code, seconds to stop, its output, the power scheme before it started.
type Stopped = (Option<i32>, f64, Vec<String>, Option<windows_mic::core::GUID>);
/// rate, frames, longest gap ms, rms dBFS, discontinuities
type Captured = (u32, u64, f64, f64, u32);

struct StepResult {
    n: u32,
    name: &'static str,
    res: Res,
    hint: String,
    numbers: Value,
}

struct Runner<'a> {
    a: &'a PhoneTestArgs,
    out: Out,
    interactive: bool,
    session: Option<Session>,
    stopped: Option<Stopped>,
    results: Vec<StepResult>,
}

impl Runner<'_> {
    fn record(&mut self, n: u32, res: Res, hint: &str, numbers: Value) {
        let name = STEPS[(n - 1) as usize];
        let tail = if hint.is_empty() {
            String::new()
        } else {
            format!(": {hint}")
        };
        self.out.say(&format!("  {} {name}{tail}", res.as_str()));
        self.out.event(json!({"type": "step", "step": n, "name": name, "result": res.as_str(), "hint": hint, "numbers": numbers}));
        self.results.push(StepResult {
            n,
            name,
            res,
            hint: hint.into(),
            numbers,
        });
    }

    fn ensure_session(&mut self) -> Result<(), String> {
        if self.session.is_none() {
            self.session = Some(Session::start(self.a)?);
            self.stopped = None;
        }
        Ok(())
    }

    fn stop_session(&mut self) {
        if let Some(s) = self.session.take() {
            self.stopped = Some(s.stop());
        }
    }

    fn audio_step(
        &mut self,
        n: u32,
        what: &str,
        capture: &dyn Fn(f64) -> Result<Captured, String>,
    ) {
        let secs = self.a.seconds;
        if self.interactive {
            wait_enter(&format!(
                "Speak into the phone for {secs:.0} s after you press Enter."
            ));
        } else {
            self.out
                .say(&format!("  capturing {secs:.0} s from {what}"));
        }
        let before = section_counters();
        let r = capture(secs);
        let after = section_counters();
        let (rate, frames, gap, rms, disc) = match r {
            Ok(x) => x,
            Err(e) => return self.record(n, Res::Fail, &e, json!({})),
        };
        let published = match (before, after) {
            (Some(b), Some(a)) => a.0.saturating_sub(b.0),
            _ => 0,
        };
        let src_rate = after.map(|a| a.2).unwrap_or(48000).max(1);
        let reader_trouble = match (before, after) {
            (Some(b), Some(a)) => a.1.saturating_sub(b.1),
            _ => 0,
        };
        let expected = rate as f64 * secs;
        let nums = json!({
            "frames": frames, "expected_frames": expected.round(), "max_gap_ms": (gap * 10.0).round() / 10.0,
            "rms_dbfs": (rms * 10.0).round() / 10.0, "discontinuities": disc, "phone_frames": published,
            "reader_catch_ups_overruns": reader_trouble
        });
        self.out.say(&format!(
            "  {frames} frames ({:.0} expected), longest gap {gap:.1} ms, level {rms:.1} dBFS, phone frames {published}",
            expected
        ));
        if (published as f64) < 0.9 * src_rate as f64 * secs {
            return self.record(
                n,
                Res::Fail,
                "the phone did not stream during the capture (is the app capturing?)",
                nums,
            );
        }
        if (frames as f64) < 0.9 * expected || gap > MAX_GAP_MS || disc > 0 || reader_trouble > 0 {
            return self.record(
                n,
                Res::Fail,
                "audio had breaks (see the numbers); rerun with --stats to see where",
                nums,
            );
        }
        if self.interactive {
            if !ask("Did you speak the whole time?") {
                return self.record(
                    n,
                    Res::Pass,
                    "continuous; level not judged (no speech)",
                    nums,
                );
            }
            if rms < MIN_SPEECH_DBFS {
                return self.record(n, Res::Fail, &format!("level {rms:.1} dBFS is below {MIN_SPEECH_DBFS} dBFS while speaking; check the phone's input and mute"), nums);
            }
        }
        self.record(n, Res::Pass, "", nums)
    }

    fn step(&mut self, n: u32) {
        let name = STEPS[(n - 1) as usize];
        self.out.say(&format!("\n{n}. {name}"));
        match n {
            1 => {
                self.out.say("  Starts the receiver: the DirectShow entry for you, the USB microphone through the attach task, and HIGH priority, all undone at the end.");
                if self.interactive && !ask("Start both microphones now?") {
                    return self.record(n, Res::Skip, "not started (you said no)", json!({}));
                }
                let t = Instant::now();
                match self.ensure_session() {
                    Ok(()) => {
                        let s = self.session.as_ref().unwrap();
                        let (sw, hw) = (s.sw_name.clone(), s.hw_name.clone());
                        let nums = json!({"ready_s": (t.elapsed().as_secs_f64() * 10.0).round() / 10.0, "sw": sw, "hw": hw});
                        if (!self.a.no_sw && sw.is_empty()) || (!self.a.no_hw && hw.is_empty()) {
                            let which = if !self.a.no_sw && sw.is_empty() {
                                "DirectShow"
                            } else {
                                "USB"
                            };
                            self.record(n, Res::Fail, &format!("the {which} microphone did not come up; run Check setup"), nums);
                        } else {
                            self.out.say(&format!("  ready: sw \"{sw}\", hw \"{hw}\""));
                            self.record(n, Res::Pass, "", nums);
                        }
                    }
                    Err(e) => self.record(n, Res::Fail, &e, json!({})),
                }
            }
            2 => {
                if self.a.no_sw {
                    return self.record(n, Res::Skip, "--no-sw", json!({}));
                }
                if self.interactive
                    && self.session.is_none()
                    && !ask("This starts both microphones. Continue?")
                {
                    return self.record(n, Res::Skip, "not started (you said no)", json!({}));
                }
                if let Err(e) = self.ensure_session() {
                    return self.record(n, Res::Fail, &e, json!({}));
                }
                let name = self.session.as_ref().unwrap().sw_name.clone();
                if name.is_empty() {
                    return self.record(
                        n,
                        Res::Fail,
                        "the DirectShow microphone is not up (step 1)",
                        json!({}),
                    );
                }
                self.out.say(&format!(
                    "  Records from \"{name}\" through a DirectShow graph, as ffmpeg or OBS do."
                ));
                self.audio_step(n, &name, &|secs| {
                    // the DirectShow graph in this process (was ds_loopback.exe --name)
                    let (_, s) = microphone_windows::ds_check::loopback_name(&name, secs);
                    let field = |k: &str| {
                        s.split_whitespace()
                            .skip_while(|w| *w != k)
                            .nth(1)
                            .and_then(|v| v.parse::<f64>().ok())
                    };
                    match (
                        field("rate"),
                        field("frames"),
                        field("maxgap_ms"),
                        field("rms_dbfs"),
                    ) {
                        (Some(r), Some(f), Some(g), Some(l)) => Ok((r as u32, f as u64, g, l, 0)),
                        _ => Err(format!("capture failed: {}", s.trim())),
                    }
                });
            }
            3 => {
                if self.a.no_hw {
                    return self.record(n, Res::Skip, "--no-hw", json!({}));
                }
                if self.interactive
                    && self.session.is_none()
                    && !ask("This starts both microphones. Continue?")
                {
                    return self.record(n, Res::Skip, "not started (you said no)", json!({}));
                }
                if let Err(e) = self.ensure_session() {
                    return self.record(n, Res::Fail, &e, json!({}));
                }
                let name = self.session.as_ref().unwrap().hw_name.clone();
                if name.is_empty() {
                    return self.record(
                        n,
                        Res::Fail,
                        "the USB microphone is not up (step 1); run Check setup",
                        json!({}),
                    );
                }
                self.out.say(&format!("  Waits for Windows to create \"{name}\", then records from it with WASAPI as Chrome does."));
                let t = Instant::now();
                let mut dev = None;
                while t.elapsed() < Duration::from_secs(20) && dev.is_none() {
                    dev = measure_usb::find_capture(&name);
                    if dev.is_none() {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                let Some(dev) = dev else {
                    return self.record(n, Res::Fail, "Windows did not create the endpoint within 20 s; check usbip-win2 (usbip port) and the attach task", json!({}));
                };
                self.out.say(&format!(
                    "  endpoint appeared after {:.1} s",
                    t.elapsed().as_secs_f64()
                ));
                self.audio_step(n, &name, &|secs| {
                    measure_usb::capture_level(&dev, secs).map(|l| {
                        (
                            l.rate,
                            l.frames,
                            l.max_gap_ms,
                            l.rms_dbfs,
                            l.discontinuities,
                        )
                    })
                });
            }
            4 => {
                self.out.say("  Stops the receiver (closes its stdin, as the app does) and checks its latency table against the reference numbers.");
                if self.session.is_none() && self.stopped.is_none() {
                    if self.interactive
                        && !ask("This starts both microphones for a few seconds. Continue?")
                    {
                        return self.record(n, Res::Skip, "not started (you said no)", json!({}));
                    }
                    if let Err(e) = self.ensure_session() {
                        return self.record(n, Res::Fail, &e, json!({}));
                    }
                }
                if let Some(s) = &self.session {
                    let left = Duration::from_secs(4).saturating_sub(s.started.elapsed());
                    if !left.is_zero() {
                        self.out.say("  collecting a few seconds of packets first");
                        std::thread::sleep(left);
                    }
                }
                self.stop_session();
                let (code, secs, lines, _) = self.stopped.clone().unwrap();
                let ours = stats_row(&lines, "OURS recv->publish");
                let ds = stats_row(&lines, "publish->DS delivered");
                let cap = stats_row(&lines, "CAPTURE->publish (abs)");
                let hw = stats_row(&lines, "publish->hw written");
                let nums = json!({
                    "exit_code": code, "stop_s": (secs * 100.0).round() / 100.0,
                    "ours_p50_us": ours.map(|x| x.0), "ours_p99_us": ours.map(|x| x.1),
                    "ds_p50_us": ds.map(|x| x.0), "ds_p99_us": ds.map(|x| x.1),
                    "capture_publish_p50_us": cap.map(|x| x.0), "hw_written_p50_us": hw.map(|x| x.0),
                    "thresholds": {"ours_p99_us": MAX_OURS_P99_US, "ds_p99_us": MAX_DS_P99_US,
                                   "capture_publish_p50_us": MAX_CAPTURE_PUB_P50_US, "hw_written_p50_us": MAX_HW_WRITTEN_P50_US}
                });
                for (label, v) in [
                    ("recv->publish", ours),
                    ("publish->DS", ds),
                    ("capture->publish", cap),
                    ("publish->USB transfer", hw),
                ] {
                    if let Some((p50, p99)) = v {
                        self.out
                            .say(&format!("  {label}: p50 {p50:.1} us, p99 {p99:.1} us"));
                    }
                }
                let Some((_, ours_p99)) = ours else {
                    return self.record(
                        n,
                        Res::Fail,
                        "no latency table: fewer than 200 packets arrived after warm-up",
                        nums,
                    );
                };
                let mut bad = Vec::new();
                if ours_p99 > MAX_OURS_P99_US {
                    bad.push(format!(
                        "recv->publish p99 {ours_p99:.0} us > {MAX_OURS_P99_US} us"
                    ));
                }
                if let Some((_, p99)) = ds.filter(|x| x.1 > MAX_DS_P99_US) {
                    bad.push(format!("publish->DS p99 {p99:.0} us > {MAX_DS_P99_US} us"));
                }
                if let Some((p50, _)) = cap.filter(|x| x.0 > MAX_CAPTURE_PUB_P50_US) {
                    bad.push(format!(
                        "capture->publish p50 {p50:.0} us > {MAX_CAPTURE_PUB_P50_US} us"
                    ));
                }
                if let Some((p50, _)) = hw.filter(|x| x.0 > MAX_HW_WRITTEN_P50_US) {
                    bad.push(format!(
                        "publish->USB p50 {p50:.0} us > {MAX_HW_WRITTEN_P50_US} us"
                    ));
                }
                if code != Some(0) {
                    bad.push(format!("the receiver exited with {code:?}"));
                }
                if bad.is_empty() {
                    self.record(n, Res::Pass, "", nums)
                } else {
                    self.record(n, Res::Fail, &bad.join("; "), nums)
                }
            }
            5 => {
                self.out.say("  Checks that stopping left nothing behind: USB microphone detached, DirectShow entry removed, power plan untouched.");
                if self.session.is_some() {
                    self.stop_session();
                }
                let Some((code, secs, _, scheme_before)) = self.stopped.clone() else {
                    return self.record(
                        n,
                        Res::Skip,
                        "the receiver was not started in this run (run step 1 or all steps)",
                        json!({}),
                    );
                };
                let mut bad = Vec::new();
                if code != Some(0) || secs > 10.0 {
                    bad.push(format!("exit {code:?} after {secs:.1} s"));
                }
                let usbip_exe = usbip::usbip_exe();
                let still_attached = std::path::Path::new(&usbip_exe).exists()
                    && usbip::port_for(&usbip::capture(&usbip_exe, &["port"]), usbip::PORT)
                        .is_some();
                if still_attached {
                    bad.push("the USB microphone is still attached (usbip port)".into());
                }
                let inst = format!(
                    "Software\\Classes\\CLSID\\{}\\Instance\\{}",
                    ids::AUDIO_INPUT_CATEGORY_STR,
                    ids::DS_FILTER_CLSID_STR
                );
                let ds_left = reg_key_exists(&inst, V64) || reg_key_exists(&inst, V32);
                if ds_left {
                    bad.push("the per-user DirectShow entry is still registered".into());
                }
                let scheme_after = tuning::active_scheme();
                let plan_ok = scheme_before == scheme_after;
                if !plan_ok {
                    bad.push("the power plan changed during the run".into());
                }
                let nums = json!({"exit_code": code, "stop_s": (secs * 100.0).round() / 100.0, "usb_attached": still_attached,
                                  "ds_entry_left": ds_left, "power_plan_untouched": plan_ok});
                if bad.is_empty() {
                    self.record(n, Res::Pass, "", nums)
                } else {
                    self.record(n, Res::Fail, &bad.join("; "), nums)
                }
            }
            6 => {
                self.out.say("  Runs the receiver for 10 s and lists every socket it held: only loopback to usbmuxd and the USB microphone's own server are allowed.");
                self.stop_session();
                if self.interactive && !ask("This starts both microphones for 10 s. Continue?") {
                    return self.record(n, Res::Skip, "not started (you said no)", json!({}));
                }
                let mut o = receiver_options(self.a);
                o.verify_no_network = true;
                let (thread, ctl, lines) = start_receiver(o);
                let t = Instant::now();
                while !thread.is_finished() {
                    if t.elapsed() > Duration::from_secs(60) || stopping() {
                        ctl.stop.stop();
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let code = thread.join().ok();
                let lines = lines.lock().unwrap().clone();
                let pass = lines.iter().any(|l| l.starts_with("PASS: no socket"));
                let viol: Vec<String> = lines
                    .iter()
                    .skip_while(|l| !l.contains("FAIL: violations"))
                    .skip(1)
                    .take(3)
                    .cloned()
                    .collect();
                let nums = json!({"exit_code": code, "violations": viol});
                if code == Some(0) && pass {
                    self.record(n, Res::Pass, "", nums)
                } else {
                    self.record(n, Res::Fail, "a socket other than loopback to usbmuxd was held (see the report); inside the app the check sees every feature's sockets, so run microphone.exe phone-test --step 6", nums)
                }
            }
            _ => {}
        }
    }
}

fn local_stamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn report_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("Tetherly").join("phone-test")
}

fn print_checks(out: &Out, checks: &[Check]) {
    for c in checks {
        let tag = if c.ok {
            "ok"
        } else if c.required {
            "missing"
        } else {
            "missing (optional)"
        };
        let hint = if c.ok || c.hint.is_empty() {
            String::new()
        } else {
            format!(". Do this: {}", c.hint)
        };
        out.say(&format!("  [{tag}] {}: {}{hint}", c.name, c.detail));
        out.event(json!({"type": "check", "group": c.group, "name": c.name, "ok": c.ok, "required": c.required, "detail": c.detail, "hint": c.hint}));
    }
}

/// Set by the offline tests: they bring their own link (the data link's fake phone), and a real
/// bring-up would go to usbmuxd and the cable.
pub static NO_LINK_SETUP: AtomicBool = AtomicBool::new(false);

/// The receiver talks only through the data link, and this process has its own: bring the cable
/// transport up, as the app's onboarding does, unless a transport is up already.
fn link_up() -> Result<(), String> {
    let link = datalink::Link::global();
    if link.active().is_some() || NO_LINK_SETUP.load(Ordering::SeqCst) {
        return Ok(());
    }
    link.runtime().block_on(datalink::setup::connect_wired()).map(|_| ())
}

pub fn run(a: &PhoneTestArgs) -> i32 {
    STOP.store(false, Ordering::SeqCst);
    let out = Out { json: a.json };
    let interactive = !a.non_interactive;
    out.say("microphone phone test");
    out.say("\nPreflight (read-only)");
    let mut checks = install_checks(!a.no_sw, !a.no_hw);
    let mut phone = None;
    if !a.install_only {
        if let Err(e) = link_up() {
            out.say(&format!("  the data link did not come up on the cable: {e}"));
        }
        let (pc, p) = phone_checks(a.udid.as_deref().unwrap_or(""));
        checks = pc.into_iter().chain(checks).collect();
        phone = p;
    }
    print_checks(&out, &checks);
    let pre_ok = checks.iter().all(|c| c.ok || !c.required);
    if a.preflight_only {
        out.event(json!({"type": "summary", "preflight_ok": pre_ok}));
        return if pre_ok { 0 } else { 1 };
    }
    let mut r = Runner {
        a,
        out,
        interactive,
        session: None,
        stopped: None,
        results: Vec::new(),
    };
    let selected: Vec<u32> = (1..=STEPS.len() as u32)
        .filter(|n| a.step.is_none_or(|s| s == *n) && a.from.is_none_or(|f| *n >= f))
        .collect();
    if let Some((dev, hello)) = &phone {
        r.out.say(&format!(
            "\nPhone {} over {} (\"{}\"); open the microphone in Tetherly on the phone and keep it in front.",
            dev.id, dev.transport, hello.device_name
        ));
    }
    for n in selected {
        if stopping() {
            r.record(n, Res::Skip, "stopped", json!({}));
            continue;
        }
        if !pre_ok {
            r.out.say(&format!("\n{n}. {}", STEPS[(n - 1) as usize]));
            r.record(n, Res::Skip, "preflight failed (see above)", json!({}));
            continue;
        }
        r.step(n);
    }
    r.stop_session();

    let failed_checks: Vec<&Check> = checks.iter().filter(|c| !c.ok && c.required).collect();
    r.out.say("\nSummary");
    r.out
        .say(&format!("  {:<4} {:<52} {}", "step", "name", "result"));
    for s in &r.results {
        r.out.say(&format!(
            "  {:<4} {:<52} {}{}",
            s.n,
            s.name,
            s.res.as_str(),
            if s.hint.is_empty() {
                String::new()
            } else {
                format!("  ({})", s.hint)
            }
        ));
    }
    let failed = r.results.iter().filter(|s| s.res == Res::Fail).count() + failed_checks.len();
    let report = json!({
        "feature": "microphone",
        "time": local_stamp(),
        "preflight": checks.iter().map(|c| json!({"group": c.group, "name": c.name, "ok": c.ok, "required": c.required, "detail": c.detail, "hint": c.hint})).collect::<Vec<_>>(),
        "steps": r.results.iter().map(|s| json!({"step": s.n, "name": s.name, "result": s.res.as_str(), "hint": s.hint, "numbers": s.numbers})).collect::<Vec<_>>(),
        "failed": failed,
    });
    let dir = report_dir();
    let path = dir.join(format!("microphone-{}.json", local_stamp()));
    let written = std::fs::create_dir_all(&dir).and_then(|_| {
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        )
    });
    match written {
        Ok(()) => r.out.say(&format!("\nReport: {}", path.display())),
        Err(e) => r.out.say(&format!("\nReport not written ({e})")),
    }
    r.out
        .event(json!({"type": "summary", "failed": failed, "report": path.display().to_string()}));
    if failed == 0 { 0 } else { 1 }
}
