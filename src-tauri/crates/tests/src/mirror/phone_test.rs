//! `screen-mirror phone-test`: a guided test with the real iPhone. `Env` hides processes,
//! devices and prompts so the whole flow runs offline against a fake.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// Thresholds: tools/regress.ps1 gates and measured values.
pub const FIRST_FRAME_S: f64 = 10.0; // start to first frame (a normal start is ~1.5 s, a stale-config cycle ~7 s)
pub const RX_P50_MAX_US: f64 = 3200.0; // regress.ps1 receiver p50 gate (native size)
pub const RX_P99_MAX_US: f64 = 7000.0; // regress.ps1 receiver p99 gate
pub const PRESENTED_MIN: f64 = 0.90; // regress.ps1: presented >= 90% of decoded
pub const MIN_FRAMES: u64 = 300; // enough frames for a percentile (10 s of motion)
pub const AUDIO_BUFFER_MAX_MS: f64 = 40.0; // PC-side buffer measured 11-28 ms
pub const AUDIO_LEVEL_MIN_DBFS: f64 = -50.0; // anything above this is sound, not silence
pub const STOP_MAX_S: f64 = 20.0; // the ingest join gives up after 20 s

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Skip,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug)]
pub struct StepResult {
    pub n: u32,
    pub name: String,
    pub outcome: Outcome,
    pub detail: String,
    pub hint: String,
    pub numbers: Vec<(String, f64)>,
}

pub trait Child {
    fn line(&mut self, timeout: Duration) -> Option<String>;
    /// Closes stdin (the supervisor's stop) and waits; returns the exit code.
    fn stop(&mut self, timeout: Duration) -> Option<i32>;
    fn wait(&mut self, timeout: Duration) -> Option<i32>;
}

#[derive(Clone, Debug, Default)]
pub struct Check {
    pub id: &'static str,
    pub ok: bool,
    pub detail: String,
    pub fix: String,
    /// Informational checks do not fail the preflight.
    pub info: bool,
}

pub trait Env {
    fn preflight(&mut self) -> Vec<Check>;
    fn muxd_running(&mut self) -> bool;
    fn phone_on_libusb0(&mut self) -> bool;
    fn start_muxd(&mut self) -> Result<Box<dyn Child>, String>;
    fn muxd_lists_phone(&mut self, timeout: Duration) -> bool;
    fn start_mirror(&mut self, args: &[&str], audio_level: bool) -> Result<Box<dyn Child>, String>;
    fn phone_in_quicktime_mode(&mut self) -> Option<bool>;
    fn usb_restore(&mut self) -> bool;
    fn ask(&mut self, question: &str) -> bool;
    fn say(&mut self, text: &str);
}

pub struct Config {
    pub step: Option<u32>,
    pub from: Option<u32>,
    pub non_interactive: bool,
    pub json: bool,
    pub preflight_only: bool,
    pub report_dir: PathBuf,
    pub udid: String,
}

pub const STEPS: [&str; 8] = [
    "csmuxd serves the phone",
    "start the mirror, first frame",
    "phone screen visible",
    "rotation (format change)",
    "latency and dropped frames over 30 s",
    "phone audio on the PC",
    "clean stop, phone leaves QuickTime mode",
    "stop csmuxd if this test started it",
];

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o += "\\\"",
            '\\' => o += "\\\\",
            '\n' => o += "\\n",
            '\r' => o += "\\r",
            '\t' => o += "\\t",
            c if (c as u32) < 0x20 => o += &format!("\\u{:04x}", c as u32),
            c => o.push(c),
        }
    }
    o + "\""
}

/// Parses the final table row of a stage: (p50, p90, p95, p99, p99.9, max, n).
pub fn parse_stage(lines: &[String], stage: &str) -> Option<[f64; 7]> {
    let l = lines.iter().rev().find(|l| l.starts_with(stage))?;
    let v: Vec<f64> = l[stage.len()..]
        .split_whitespace()
        .filter_map(|x| x.parse().ok())
        .collect();
    (v.len() >= 7).then(|| [v[0], v[1], v[2], v[3], v[4], v[5], v[6]])
}

/// "presented N, stale-skipped N, map errors N, copy errors N, flips matched N, decode errors N"
pub fn parse_summary(lines: &[String]) -> Option<[u64; 6]> {
    let l = lines.iter().rev().find(|l| l.starts_with("presented "))?;
    let v: Vec<u64> = l
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|x| x.parse().ok())
        .collect();
    (v.len() >= 6).then(|| [v[0], v[1], v[2], v[3], v[4], v[5]])
}

fn field_after(line: &str, key: &str) -> Option<f64> {
    let i = line.find(key)? + key.len();
    line[i..]
        .trim_start()
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .next()?
        .parse()
        .ok()
}

struct Runner<'a> {
    env: &'a mut dyn Env,
    cfg: &'a Config,
    results: Vec<StepResult>,
    started_muxd: Option<Box<dyn Child>>,
    mirror: Option<Box<dyn Child>>,
    mirror_lines: Vec<String>,
}

impl Runner<'_> {
    fn emit(&mut self, r: StepResult) {
        if self.cfg.json {
            let nums: Vec<String> = r
                .numbers
                .iter()
                .map(|(k, v)| format!("{}:{v}", json_str(k)))
                .collect();
            let line = format!(
                "{{\"event\":\"step\",\"step\":{},\"name\":{},\"result\":\"{}\",\"detail\":{},\"hint\":{},\"numbers\":{{{}}}}}",
                r.n,
                json_str(&r.name),
                r.outcome.as_str(),
                json_str(&r.detail),
                json_str(&r.hint),
                nums.join(",")
            );
            self.env.say(&line);
        } else {
            let mut line = format!("  {}  {}", r.outcome.as_str(), r.detail);
            if r.outcome == Outcome::Fail && !r.hint.is_empty() {
                line += &format!("\n        hint: {}", r.hint);
            }
            self.env.say(&line);
        }
        self.results.push(r);
    }

    fn intro(&mut self, n: u32, text: &str) {
        if !self.cfg.json {
            self.env
                .say(&format!("\nstep {n}: {}\n  {text}", STEPS[n as usize - 1]));
        }
    }

    fn ask(&mut self, q: &str) -> Option<bool> {
        if self.cfg.non_interactive {
            return None;
        }
        Some(self.env.ask(q))
    }

    fn res(
        n: u32,
        outcome: Outcome,
        detail: &str,
        hint: &str,
        numbers: Vec<(String, f64)>,
    ) -> StepResult {
        StepResult {
            n,
            name: STEPS[n as usize - 1].into(),
            outcome,
            detail: detail.into(),
            hint: hint.into(),
            numbers,
        }
    }

    fn read_until(
        &mut self,
        timeout: Duration,
        mut pred: impl FnMut(&str) -> bool,
    ) -> Option<String> {
        let end = Instant::now() + timeout;
        let m = self.mirror.as_mut()?;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let l = m.line(left)?;
            self.mirror_lines.push(l.clone());
            if pred(&l) {
                return Some(l);
            }
        }
    }

    fn drain_for(&mut self, d: Duration) {
        let _ = self.read_until(d, |_| false);
    }

    fn stop_mirror(&mut self) -> Option<i32> {
        let mut m = self.mirror.take()?;
        let code = m.stop(Duration::from_secs_f64(STOP_MAX_S + 5.0));
        while let Some(l) = m.line(Duration::from_millis(200)) {
            self.mirror_lines.push(l);
        }
        code
    }

    fn base_args(&self) -> Vec<String> {
        // Windowed: the steps ask questions on the console, which a fullscreen mirror would cover.
        let mut a = vec!["--stats".to_string(), "--windowed".to_string()];
        if !self.cfg.udid.is_empty() {
            a.push("--udid".into());
            a.push(self.cfg.udid.clone());
        }
        a
    }

    fn start(&mut self, extra: &[&str], audio_level: bool) -> Result<(), String> {
        self.mirror_lines.clear();
        let mut args = self.base_args();
        args.extend(extra.iter().map(|s| s.to_string()));
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        self.mirror = Some(self.env.start_mirror(&refs, audio_level)?);
        Ok(())
    }

    fn step1(&mut self) {
        self.intro(1, "csmuxd lets Camerafy and other usbmux apps share the phone while it is on the libusb0 driver.");
        if !self.env.phone_on_libusb0() {
            return self.emit(Self::res(
                1,
                Outcome::Skip,
                "phone is not on the libusb0 driver; Apple Mobile Device Service serves usbmux",
                "",
                vec![],
            ));
        }
        if !self.env.muxd_running() {
            match self.env.start_muxd() {
                Ok(c) => self.started_muxd = Some(c),
                Err(e) => {
                    return self.emit(Self::res(
                        1,
                        Outcome::Fail,
                        &format!("csmuxd did not start: {e}"),
                        "check libusb0.dll is next to tetherly.exe (Set up on the screen mirror row)",
                        vec![],
                    ));
                }
            }
        }
        let t0 = Instant::now();
        if self.env.muxd_lists_phone(Duration::from_secs(10)) {
            let s = t0.elapsed().as_secs_f64();
            self.emit(Self::res(
                1,
                Outcome::Pass,
                &format!("csmuxd lists the phone on 127.0.0.1:27016 ({s:.1} s)"),
                "",
                vec![("list_s".into(), s)],
            ));
        } else {
            self.emit(Self::res(
                1,
                Outcome::Fail,
                "csmuxd does not list the phone within 10 s",
                "unplug and replug the phone, unlock it, then rerun",
                vec![],
            ));
        }
    }

    fn step2(&mut self) {
        self.intro(2, "Starts screen-mirror in its window and waits for the first decoded frame. Keep the phone unlocked; touch the screen so it sends frames.");
        if let Err(e) = self.start(&[], false) {
            return self.emit(Self::res(
                2,
                Outcome::Fail,
                &format!("could not start screen-mirror: {e}"),
                "",
                vec![],
            ));
        }
        if self
            .read_until(Duration::from_secs(30), |l| l == "ready")
            .is_none()
        {
            self.stop_mirror();
            let last = self
                .mirror_lines
                .iter()
                .rev()
                .find(|l| l.contains("error"))
                .cloned()
                .unwrap_or_default();
            return self.emit(Self::res(
                2,
                Outcome::Fail,
                &format!("no ready line within 30 s {last}"),
                "run screen-mirror --usb-probe and Check setup",
                vec![],
            ));
        }
        let t0 = Instant::now();
        let first = self.read_until(Duration::from_secs_f64(FIRST_FRAME_S), |l| {
            field_after(l, "| shown ").is_some_and(|v| v > 0.0)
        });
        let s = t0.elapsed().as_secs_f64();
        if first.is_some() {
            self.emit(Self::res(
                2,
                Outcome::Pass,
                &format!("first frame shown {s:.1} s after ready (limit {FIRST_FRAME_S:.0} s)"),
                "",
                vec![("first_frame_s".into(), s)],
            ));
        } else {
            let stuck = self
                .mirror_lines
                .iter()
                .any(|l| l.contains("never started the session"));
            let hint = if stuck {
                "the capture service is stuck: restart the iPhone, unlock it, and rerun"
            } else {
                "unlock the phone, keep its screen on and touch it, then rerun"
            };
            self.emit(Self::res(
                2,
                Outcome::Fail,
                &format!("no frame within {FIRST_FRAME_S:.0} s"),
                hint,
                vec![],
            ));
        }
    }

    fn step3(&mut self) {
        self.intro(3, "Look at the screen-mirror window.");
        if self.mirror.is_none() {
            return self.emit(Self::res(
                3,
                Outcome::Skip,
                "the mirror is not running (step 2 did not pass)",
                "",
                vec![],
            ));
        }
        match self.ask("Do you see the phone screen in the window, and does it follow what you do on the phone?") {
            None => self.emit(Self::res(3, Outcome::Skip, "needs a person (--non-interactive)", "", vec![])),
            Some(true) => self.emit(Self::res(3, Outcome::Pass, "confirmed by you", "", vec![])),
            Some(false) => self.emit(Self::res(3, Outcome::Fail, "the window does not show the phone", "check the window is on the NVIDIA display and rerun with -v", vec![])),
        }
    }

    fn step4(&mut self) {
        self.intro(
            4,
            "Rotate the phone to landscape and back (rotation lock off, in an app that rotates).",
        );
        if self.mirror.is_none() {
            return self.emit(Self::res(
                4,
                Outcome::Skip,
                "the mirror is not running (step 2 did not pass)",
                "",
                vec![],
            ));
        }
        let is_change =
            |l: &str| l.contains("sequence (format) change") || (l.starts_with("decoder reconfigured") || l.starts_with("NVDEC reconfigured"));
        let before = self.mirror_lines.iter().filter(|l| is_change(l)).count();
        let seen = if self.cfg.non_interactive {
            self.read_until(Duration::from_secs(20), is_change)
                .is_some()
        } else {
            let ok = self.env.ask("Rotate the phone now, wait until the window follows, rotate it back. Did the picture rotate both times?");
            self.drain_for(Duration::from_millis(300));
            let changes = self.mirror_lines.iter().filter(|l| is_change(l)).count() - before;
            if !ok {
                return self.emit(Self::res(
                    4,
                    Outcome::Fail,
                    &format!("you saw no rotation ({changes} format changes counted)"),
                    "turn rotation lock off and use an app that rotates",
                    vec![("format_changes".into(), changes as f64)],
                ));
            }
            changes > 0
        };
        let changes = self.mirror_lines.iter().filter(|l| is_change(l)).count() - before;
        if seen && changes > 0 {
            self.emit(Self::res(
                4,
                Outcome::Pass,
                &format!("{changes} format change(s) handled by the decoder"),
                "",
                vec![("format_changes".into(), changes as f64)],
            ));
        } else if self.cfg.non_interactive {
            self.emit(Self::res(
                4,
                Outcome::Skip,
                "no rotation within 20 s (needs a person to rotate the phone)",
                "",
                vec![],
            ));
        } else {
            self.emit(Self::res(
                4,
                Outcome::Fail,
                "no format change reached the decoder",
                "rotate in an app that rotates, with rotation lock off",
                vec![],
            ));
        }
    }

    fn step5(&mut self) {
        self.intro(5, "Restarts the mirror fullscreen for 30 s and measures latency. Keep the phone screen changing (scroll a list or play a video). Esc ends it early.");
        if self.mirror.is_some() {
            self.stop_mirror();
        }
        // The default (fullscreen) path is the one the latency gate is about; nothing is asked.
        if let Err(e) = self.start(&["--duration", "30", "--fullscreen"], false) {
            return self.emit(Self::res(
                5,
                Outcome::Fail,
                &format!("could not start screen-mirror: {e}"),
                "",
                vec![],
            ));
        }
        let mut m = self.mirror.take().unwrap();
        let code = m.wait(Duration::from_secs(75));
        while let Some(l) = m.line(Duration::from_millis(200)) {
            self.mirror_lines.push(l);
        }
        if code.is_none() {
            m.stop(Duration::from_secs(25));
        }
        let rx = parse_stage(&self.mirror_lines, "RECEIVER last byte -> Present");
        let sum = parse_summary(&self.mirror_lines);
        let (Some(rx), Some(sum)) = (rx, sum) else {
            return self.emit(Self::res(
                5,
                Outcome::Fail,
                "the run printed no latency table",
                "make sure the phone is unlocked and its screen keeps changing",
                vec![],
            ));
        };
        let (p50, p99, n) = (rx[0], rx[3], rx[6] as u64);
        let (shown, stale, errs) = (sum[0], sum[1], sum[2] + sum[3] + sum[5]);
        let frac = if shown + stale > 0 {
            shown as f64 / (shown + stale) as f64
        } else {
            0.0
        };
        let nums = vec![
            ("receiver_p50_us".into(), p50),
            ("receiver_p99_us".into(), p99),
            ("frames".into(), n as f64),
            ("presented".into(), shown as f64),
            ("stale_skipped".into(), stale as f64),
            ("errors".into(), errs as f64),
        ];
        let detail = format!(
            "receiver p50 {p50:.0} us (<= {RX_P50_MAX_US:.0}), p99 {p99:.0} us (<= {RX_P99_MAX_US:.0}), {n} frames, presented {shown}, skipped {stale}, errors {errs}"
        );
        if n < MIN_FRAMES {
            self.emit(Self::res(
                5,
                Outcome::Fail,
                &detail,
                "too few frames: keep the phone screen changing for the whole 30 s",
                nums,
            ))
        } else if errs > 0 || frac < PRESENTED_MIN {
            self.emit(Self::res(
                5,
                Outcome::Fail,
                &detail,
                "frames were dropped or failed: rerun with -v and check the [event] lines",
                nums,
            ))
        } else if p50 > RX_P50_MAX_US || p99 > RX_P99_MAX_US {
            self.emit(Self::res(5, Outcome::Fail, &detail, "latency above the gate: check AC power and that the window is on the NVIDIA display", nums))
        } else {
            self.emit(Self::res(5, Outcome::Pass, &detail, "", nums))
        }
    }

    fn step6(&mut self) {
        self.intro(6, "Plays the phone's sound on the PC for 20 s (--audio). Play music or a video with sound on the phone.");
        if let Err(e) = self.start(&["--audio", "--duration", "20"], true) {
            return self.emit(Self::res(
                6,
                Outcome::Fail,
                &format!("could not start screen-mirror: {e}"),
                "",
                vec![],
            ));
        }
        let heard = if self.cfg.non_interactive {
            None
        } else {
            let _ = self.read_until(Duration::from_secs(30), |l| l == "ready");
            Some(self.env.ask(
                "Play sound on the phone now. Do you hear it from the PC (and not from the phone)?",
            ))
        };
        let mut m = self.mirror.take().unwrap();
        let code = m.wait(Duration::from_secs(60));
        while let Some(l) = m.line(Duration::from_millis(200)) {
            self.mirror_lines.push(l);
        }
        if code.is_none() {
            m.stop(Duration::from_secs(25));
        }
        let lines: Vec<&String> = self
            .mirror_lines
            .iter()
            .filter(|l| l.contains(" | audio "))
            .collect();
        if lines.is_empty() {
            let why = self
                .mirror_lines
                .iter()
                .find(|l| l.contains("continuing without audio"))
                .cloned()
                .unwrap_or("no audio status lines".into());
            return self.emit(Self::res(
                6,
                Outcome::Fail,
                &why,
                "check the PC's default output device",
                vec![],
            ));
        }
        let level = lines
            .iter()
            .filter_map(|l| field_after(l, "level "))
            .fold(f64::MIN, f64::max);
        let buffered = lines
            .iter()
            .filter_map(|l| {
                let i = l.find(" | audio ")? + 9;
                let mut it = l[i..].split(['+', ' ']);
                Some(it.next()?.parse::<f64>().ok()? + it.next()?.parse::<f64>().ok()?)
            })
            .fold(0.0, f64::max);
        let underruns = lines
            .iter()
            .filter_map(|l| field_after(l, "underruns "))
            .fold(0.0, f64::max);
        let nums = vec![
            ("peak_level_dbfs".into(), level),
            ("max_buffered_ms".into(), buffered),
            ("underruns".into(), underruns),
        ];
        let detail = format!(
            "peak level {level:.1} dBFS (> {AUDIO_LEVEL_MIN_DBFS:.0}), buffered up to {buffered:.1} ms (<= {AUDIO_BUFFER_MAX_MS:.0}), underruns {underruns:.0}"
        );
        let auto_ok =
            level > AUDIO_LEVEL_MIN_DBFS && buffered <= AUDIO_BUFFER_MAX_MS && underruns == 0.0;
        match heard {
            Some(false) => self.emit(Self::res(
                6,
                Outcome::Fail,
                &detail,
                "check the PC's default output and the phone's volume",
                nums,
            )),
            _ if !auto_ok => self.emit(Self::res(
                6,
                Outcome::Fail,
                &detail,
                if level <= AUDIO_LEVEL_MIN_DBFS {
                    "only silence arrived: play sound on the phone during the step"
                } else {
                    "audio buffering or underruns above the measured range"
                },
                nums,
            )),
            _ => self.emit(Self::res(6, Outcome::Pass, &detail, "", nums)),
        }
    }

    fn step7(&mut self) {
        self.intro(7, "Starts the mirror, stops it the way the Tauri app does (stdin closed) and checks the phone is back in normal mode.");
        if let Err(e) = self.start(&[], false) {
            return self.emit(Self::res(
                7,
                Outcome::Fail,
                &format!("could not start screen-mirror: {e}"),
                "",
                vec![],
            ));
        }
        let _ = self.read_until(Duration::from_secs(30), |l| {
            field_after(l, "| shown ").is_some_and(|v| v > 0.0)
        });
        let t0 = Instant::now();
        let code = self.stop_mirror();
        let s = t0.elapsed().as_secs_f64();
        let released = self
            .mirror_lines
            .iter()
            .any(|l| l.contains("device released its clocks"));
        let mut nums = vec![("stop_s".into(), s)];
        let mut restored = false;
        let mut qt = self.env.phone_in_quicktime_mode();
        if qt == Some(true) {
            let ok = self.ask("The phone is still in QuickTime mode. Send the restore request (screen-mirror --usb-restore)?").unwrap_or(true);
            if ok {
                restored = self.env.usb_restore();
                std::thread::sleep(Duration::from_secs(3));
                qt = self.env.phone_in_quicktime_mode();
            }
        }
        nums.push(("handshake_released".into(), released as u8 as f64));
        let detail = format!(
            "exit code {}, stopped in {s:.1} s, {}, phone {}",
            code.map(|c| c.to_string())
                .unwrap_or("none (killed)".into()),
            if released {
                "device released its clocks"
            } else {
                "stop handshake timed out"
            },
            match qt {
                Some(false) if restored => "back in normal mode after --usb-restore",
                Some(false) => "back in normal mode",
                Some(true) => "still in QuickTime mode",
                None => "not visible on USB",
            }
        );
        if code == Some(0) && s <= STOP_MAX_S && qt == Some(false) && !restored {
            self.emit(Self::res(7, Outcome::Pass, &detail, "", nums))
        } else {
            let hint = if qt == Some(true) {
                "restart the iPhone to clear its capture service"
            } else if restored {
                "the stop left the phone in QuickTime mode; rerun with -v and look at the shutdown lines"
            } else {
                "rerun with -v and look at the shutdown lines"
            };
            self.emit(Self::res(7, Outcome::Fail, &detail, hint, nums))
        }
    }

    fn step8(&mut self) {
        self.intro(8, "Leaves the system as it was.");
        match self.started_muxd.take() {
            None => self.emit(Self::res(
                8,
                Outcome::Skip,
                "this test did not start csmuxd",
                "",
                vec![],
            )),
            Some(mut c) => match c.stop(Duration::from_secs(10)) {
                Some(_) => self.emit(Self::res(8, Outcome::Pass, "csmuxd stopped", "", vec![])),
                None => self.emit(Self::res(
                    8,
                    Outcome::Fail,
                    "csmuxd did not stop within 10 s",
                    "stop the csmuxd row in the Tetherly window",
                    vec![],
                )),
            },
        }
    }
}

fn now_stamp() -> String {
    let t = unsafe { windows_mic::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn default_report_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("phone-test")
}

fn write_report(
    dir: &Path,
    checks: &[Check],
    results: &[StepResult],
    passed: bool,
) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let p = dir.join(format!("screen-mirror-{}.json", now_stamp()));
    let checks_j: Vec<String> = checks
        .iter()
        .map(|c| {
            format!(
                "{{\"check\":{},\"ok\":{},\"info\":{},\"detail\":{},\"fix\":{}}}",
                json_str(c.id),
                c.ok,
                c.info,
                json_str(&c.detail),
                json_str(&c.fix)
            )
        })
        .collect();
    let steps_j: Vec<String> = results
        .iter()
        .map(|r| {
            let nums: Vec<String> = r.numbers.iter().map(|(k, v)| format!("{}:{}", json_str(k), if v.is_finite() { v.to_string() } else { "null".into() })).collect();
            format!(
                "{{\"step\":{},\"name\":{},\"result\":\"{}\",\"detail\":{},\"hint\":{},\"numbers\":{{{}}}}}",
                r.n,
                json_str(&r.name),
                r.outcome.as_str(),
                json_str(&r.detail),
                json_str(&r.hint),
                nums.join(",")
            )
        })
        .collect();
    let body = format!(
        "{{\n\"feature\":\"screen-mirror\",\n\"time\":{},\n\"passed\":{passed},\n\"preflight\":[\n{}\n],\n\"steps\":[\n{}\n]\n}}\n",
        json_str(&now_stamp()),
        checks_j.join(",\n"),
        steps_j.join(",\n")
    );
    std::fs::write(&p, body).ok()?;
    Some(p)
}

pub fn run(env: &mut dyn Env, cfg: &Config) -> i32 {
    if !cfg.json {
        env.say("screen-mirror phone test\n\npreflight:");
    }
    let checks = env.preflight();
    let mut pre_ok = true;
    for c in &checks {
        if !c.ok && !c.info {
            pre_ok = false;
        }
        if cfg.json {
            env.say(&format!(
                "{{\"event\":\"check\",\"check\":{},\"ok\":{},\"info\":{},\"detail\":{},\"fix\":{}}}",
                json_str(c.id),
                c.ok,
                c.info,
                json_str(&c.detail),
                json_str(&c.fix)
            ));
        } else {
            let tag = if c.ok {
                "ok     "
            } else if c.info {
                "note   "
            } else {
                "missing"
            };
            let mut l = format!("  {tag} {:<22} {}", c.id, c.detail);
            if !c.ok && !c.fix.is_empty() {
                l += &format!("\n          -> {}", c.fix);
            }
            env.say(&l);
        }
    }
    if cfg.preflight_only {
        if cfg.json {
            env.say(&format!("{{\"event\":\"done\",\"passed\":{pre_ok}}}"));
        }
        return if pre_ok { 0 } else { 1 };
    }
    let mut r = Runner {
        env,
        cfg,
        results: Vec::new(),
        started_muxd: None,
        mirror: None,
        mirror_lines: Vec::new(),
    };
    if !pre_ok {
        if !cfg.json {
            r.env
                .say("\npreflight failed: fix the lines marked missing, then rerun.");
        }
    } else {
        let first = cfg.step.or(cfg.from).unwrap_or(1);
        let last = cfg.step.unwrap_or(STEPS.len() as u32);
        for n in first..=last {
            match n {
                1 => r.step1(),
                2 => r.step2(),
                3 => r.step3(),
                4 => r.step4(),
                5 => r.step5(),
                6 => r.step6(),
                7 => r.step7(),
                8 => r.step8(),
                _ => {}
            }
        }
        if r.mirror.is_some() {
            r.stop_mirror();
        }
        if let Some(mut c) = r.started_muxd.take() {
            let _ = c.stop(Duration::from_secs(10));
        }
    }
    let failed = !pre_ok || r.results.iter().any(|x| x.outcome == Outcome::Fail);
    let report = write_report(&cfg.report_dir, &checks, &r.results, !failed);
    if cfg.json {
        r.env.say(&format!(
            "{{\"event\":\"done\",\"passed\":{},\"report\":{}}}",
            !failed,
            json_str(
                &report
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            )
        ));
    } else {
        let mut s = String::from("\nsummary:\n");
        for x in &r.results {
            s += &format!("  {:>2}  {:<42} {}\n", x.n, x.name, x.outcome.as_str());
        }
        s += &format!(
            "\n{}",
            if failed {
                "some checks failed"
            } else {
                "all checks passed"
            }
        );
        if let Some(p) = &report {
            s += &format!("\nreport: {}", p.display());
        }
        r.env.say(&s);
    }
    if failed { 1 } else { 0 }
}


/// Line sink and y/n prompt of the guided test; `None`: the console.
pub type SayFn = Box<dyn FnMut(&str) + Send>;
pub type AskFn = Box<dyn FnMut(&str) -> bool + Send>;

/// The phone, csmuxd and the mirror, all in this process.
pub struct RealEnv {
    pub exe_dir: PathBuf,
    pub udid: String,
    pub say: Option<SayFn>,
    pub ask: Option<AskFn>,
}

struct InProcChild {
    rx: Receiver<String>,
    stop: tetherly_windows::StopToken,
    handle: Option<std::thread::JoinHandle<i32>>,
}

struct LineHost(std::sync::Mutex<std::sync::mpsc::Sender<String>>);

impl tetherly_windows::Host for LineHost {
    fn log(&self, _s: tetherly_windows::Stream, line: &str) {
        let l = line
            .replace("\x1b[33m", "")
            .replace("\x1b[31m", "")
            .replace("\x1b[0m", "");
        let _ = self.0.lock().unwrap_or_else(|e| e.into_inner()).send(l);
    }
    fn ready(&self, detail: &str) {
        let l = if detail.is_empty() {
            "ready".to_string()
        } else {
            format!("ready {detail}")
        };
        let _ = self.0.lock().unwrap_or_else(|e| e.into_inner()).send(l);
    }
}

fn spawn_in_process(
    f: impl FnOnce(tetherly_windows::Ctx) -> i32 + Send + 'static,
) -> Box<dyn Child> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (ctx, ctl) =
        tetherly_windows::Ctx::new(std::sync::Arc::new(LineHost(std::sync::Mutex::new(tx))));
    let handle = std::thread::spawn(move || f(ctx));
    Box::new(InProcChild {
        rx,
        stop: ctl.stop,
        handle: Some(handle),
    })
}

impl Child for InProcChild {
    fn line(&mut self, timeout: Duration) -> Option<String> {
        self.rx.recv_timeout(timeout).ok()
    }
    fn stop(&mut self, timeout: Duration) -> Option<i32> {
        self.stop.stop();
        self.wait(timeout)
    }
    fn wait(&mut self, timeout: Duration) -> Option<i32> {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if self.handle.as_ref().is_none_or(|h| h.is_finished()) {
                return self.handle.take().and_then(|h| h.join().ok());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for InProcChild {
    fn drop(&mut self) {
        if self.handle.is_some() {
            let _ = self.stop(Duration::from_secs(30));
        }
    }
}

impl RealEnv {
    fn phone(&self) -> Option<screen_mirror_windows::usb::probe::AppleUsbDevice> {
        let devs = screen_mirror_windows::usb::probe::find_apple_devices(true);
        if self.udid.is_empty() {
            devs.into_iter().next()
        } else {
            let want = screen_mirror_windows::usb::usbmux::flat_serial(&self.udid);
            devs.into_iter()
                .find(|d| d.serial.eq_ignore_ascii_case(&want))
        }
    }
}

pub fn preflight_checks(exe_dir: &Path, udid: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let mut push = |id: &'static str, ok: bool, detail: String, fix: &str, info: bool| {
        out.push(Check {
            id,
            ok,
            detail,
            fix: fix.into(),
            info,
        })
    };
    let pid = screen_mirror_windows::amds::listener_pid(screen_mirror_windows::usb::usbmux::port(), false);
    push(
        "usbmux 127.0.0.1:27016",
        pid != 0,
        if pid != 0 {
            format!("listening (pid {pid})")
        } else {
            "nothing listening".into()
        },
        "with the phone on libusb0 this step starts csmuxd itself; otherwise install the Apple Devices app",
        true,
    );
    let devs = screen_mirror_windows::usb::probe::find_apple_devices(true);
    let want = screen_mirror_windows::usb::usbmux::flat_serial(udid);
    let phone = devs
        .iter()
        .find(|d| want.is_empty() || d.serial.eq_ignore_ascii_case(&want));
    push(
        "phone on USB",
        phone.is_some(),
        phone
            .map(|d| format!("{} ({}, {})", d.serial, d.speed, d.service))
            .unwrap_or_else(|| "no Apple device on Windows".into()),
        "plug the phone in and unlock it; if it is attached to WSL, hand it back to Windows (usbipd detach) and replug it",
        false,
    );
    if let Some(d) = phone {
        let filters = format!("{}{}", d.upper_filters, d.lower_filters);
        push(
            "libusb0 bound to phone",
            d.service.eq_ignore_ascii_case("libusb0") && filters.is_empty(),
            format!(
                "driver '{}'{}",
                d.service,
                if filters.is_empty() {
                    String::new()
                } else {
                    format!(", filters '{filters}' (must be none)")
                }
            ),
            "run Set up (binds libusb-win32 1.4.0.2 as the phone's driver, elevated)",
            false,
        );
        let mut udid = d.serial.clone();
        if udid.len() == 24 {
            udid.insert(8, '-');
        }
        let pr = screen_mirror_windows::usb::lockdown::pair_record_path(&udid).exists();
        push(
            "pair record",
            pr,
            if pr {
                "present (not opened)".into()
            } else {
                "missing".into()
            },
            "trust this PC once with the Apple Devices app (phone on Apple's driver), then run Set up again",
            false,
        );
    }
    let dll = exe_dir.join("libusb0.dll");
    let loadable = dll.exists() && screen_mirror_windows::usb::libusb0::load().is_ok();
    push(
        "libusb0.dll",
        loadable,
        if loadable {
            format!("{} loads", dll.display())
        } else {
            format!("{} missing or not loadable", dll.display())
        },
        "run Set up (copies the bundled libusb0.dll next to the exe)",
        false,
    );
    match gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared) {
        Ok(r) => push("NVDEC", true, r.chars().take(70).collect(), "", false),
        Err(e) => push(
            "NVDEC",
            false,
            e,
            "install or update the NVIDIA driver",
            false,
        ),
    }
    push(
        "companion iOS app",
        true,
        "none needed (iOS screen capture is built in; keep the phone unlocked)".into(),
        "",
        true,
    );
    out
}

impl Env for RealEnv {
    fn preflight(&mut self) -> Vec<Check> {
        preflight_checks(&self.exe_dir, &self.udid)
    }
    fn muxd_running(&mut self) -> bool {
        screen_mirror_windows::usb::apple_device::muxd_running()
    }
    fn phone_on_libusb0(&mut self) -> bool {
        self.phone()
            .is_some_and(|d| d.service.eq_ignore_ascii_case("libusb0"))
    }
    fn start_muxd(&mut self) -> Result<Box<dyn Child>, String> {
        let mut c = spawn_in_process(|ctx| {
            screen_mirror_windows::api::muxd::run(
                screen_mirror_windows::api::muxd::Options::default(),
                ctx,
            )
        });
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            match c.line(Duration::from_millis(500)) {
                Some(l) if l == "ready" => return Ok(c),
                Some(l) if l.contains("error:") => return Err(l),
                _ => {}
            }
        }
        Err("no ready line from csmuxd".into())
    }
    fn muxd_lists_phone(&mut self, timeout: Duration) -> bool {
        let mut log = String::new();
        let serial = self.phone().map(|d| d.serial).unwrap_or_default();
        let mut ch = screen_mirror_windows::usb::csmuxd::MuxdChannel::default();
        // Connects to lockdownd only to prove the phone is listed and reachable; no session.
        let ok = ch.connect(&serial, 62078, timeout.as_millis() as u64, &mut log);
        ch.close();
        ok
    }
    fn start_mirror(&mut self, args: &[&str], audio_level: bool) -> Result<Box<dyn Child>, String> {
        let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut o = screen_mirror_windows::options::Options::from_args(&a)?;
        o.audio_level = audio_level;
        Ok(spawn_in_process(move |ctx| screen_mirror_windows::api::run(o, ctx)))
    }
    fn phone_in_quicktime_mode(&mut self) -> Option<bool> {
        for _ in 0..20 {
            if let Some(d) = self.phone() {
                if d.configs.is_empty() {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                let mut qt = false;
                for c in &d.configs {
                    screen_mirror_windows::usb::probe::describe_config(c, &mut qt);
                }
                return Some(qt);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        None
    }
    fn usb_restore(&mut self) -> bool {
        screen_mirror_windows::api::usb_restore(&self.udid).is_ok()
    }
    fn ask(&mut self, q: &str) -> bool {
        if let Some(f) = self.ask.as_mut() {
            return f(q);
        }
        loop {
            print!("  {q} [y/n] ");
            let _ = std::io::stdout().flush();
            let mut s = String::new();
            if std::io::stdin().read_line(&mut s).unwrap_or(0) == 0 {
                return false;
            }
            match s.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return true,
                "n" | "no" => return false,
                _ => {}
            }
        }
    }
    fn say(&mut self, text: &str) {
        match self.say.as_mut() {
            Some(f) => f(text),
            None => println!("{text}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeChild {
        lines: VecDeque<String>,
        code: Option<i32>,
    }

    impl Child for FakeChild {
        fn line(&mut self, _: Duration) -> Option<String> {
            self.lines.pop_front()
        }
        fn stop(&mut self, _: Duration) -> Option<i32> {
            self.code
        }
        fn wait(&mut self, _: Duration) -> Option<i32> {
            self.code
        }
    }

    fn table(p50: f64, p99: f64, n: u64, presented: u64, stale: u64, errs: u64) -> Vec<String> {
        vec![
            format!(
                "RECEIVER last byte -> Present {p50:>8.1} {:>8.1} {:>8.1} {p99:>8.1} {:>8.1} {:>8.1} {n:>8}",
                p50 + 100.0,
                p50 + 200.0,
                p99 + 50.0,
                p99 + 90.0
            ),
            format!(
                "presented {presented}, stale-skipped {stale}, map errors {errs}, copy errors 0, flips matched {presented}, decode errors 0"
            ),
        ]
    }

    struct FakeEnv {
        good: bool,
        answers: VecDeque<bool>,
        mirrors: VecDeque<Vec<String>>,
        started: Vec<Vec<String>>,
        said: Vec<String>,
        muxd_started: bool,
        qt_after_stop: bool,
        restores: u32,
    }

    impl FakeEnv {
        fn new(good: bool) -> Self {
            let mut mirrors = VecDeque::new();
            // step 2 (also used by 3 and 4)
            mirrors.push_back(vec![
                "ready".into(),
                "frames 60/s  RECEIVER p50 1000 | shown 3 stale 0".into(),
                "warning: [event] sequence (format) change (a=2778 b=1284)".into(),
                "decoder reconfigured: 2778x1284".into(),
            ]);
            // step 5
            mirrors.push_back(if good {
                table(1055.0, 2018.0, 1700, 1700, 4, 0)
            } else {
                table(5200.0, 9000.0, 1700, 1500, 300, 2)
            });
            // step 6
            mirrors.push_back(vec![
                "ready".into(),
                "audio: WASAPI shared".into(),
                format!("frames 60/s | audio 4.1+10.0 ms buffered, underruns 0, trimmed 0 ms, level {} dBFS | shown 5 stale 0", if good { "-18.5" } else { "-90.3" }),
            ]);
            // step 7
            mirrors.push_back(vec![
                "ready".into(),
                "| shown 2 stale 0".into(),
                "screen capture session stopped (device released its clocks)".into(),
            ]);
            FakeEnv {
                good,
                answers: VecDeque::new(),
                mirrors,
                started: Vec::new(),
                said: Vec::new(),
                muxd_started: false,
                qt_after_stop: !good,
                restores: 0,
            }
        }
    }

    impl Env for FakeEnv {
        fn preflight(&mut self) -> Vec<Check> {
            vec![
                Check {
                    id: "phone on USB",
                    ok: true,
                    detail: "fake".into(),
                    fix: String::new(),
                    info: false,
                },
                Check {
                    id: "NVDEC",
                    ok: true,
                    detail: "fake".into(),
                    fix: String::new(),
                    info: false,
                },
            ]
        }
        fn muxd_running(&mut self) -> bool {
            false
        }
        fn phone_on_libusb0(&mut self) -> bool {
            true
        }
        fn start_muxd(&mut self) -> Result<Box<dyn Child>, String> {
            self.muxd_started = true;
            Ok(Box::new(FakeChild {
                lines: VecDeque::new(),
                code: Some(0),
            }))
        }
        fn muxd_lists_phone(&mut self, _: Duration) -> bool {
            true
        }
        fn start_mirror(&mut self, args: &[&str], _audio: bool) -> Result<Box<dyn Child>, String> {
            self.started
                .push(args.iter().map(|s| s.to_string()).collect());
            let lines = self.mirrors.pop_front().unwrap_or_default();
            Ok(Box::new(FakeChild {
                lines: lines.into(),
                code: Some(0),
            }))
        }
        fn phone_in_quicktime_mode(&mut self) -> Option<bool> {
            Some(self.qt_after_stop && self.restores == 0 && !self.good)
        }
        fn usb_restore(&mut self) -> bool {
            self.restores += 1;
            true
        }
        fn ask(&mut self, _: &str) -> bool {
            self.answers.pop_front().unwrap_or(true)
        }
        fn say(&mut self, t: &str) {
            self.said.push(t.into());
        }
    }

    fn cfg(dir: &Path, non_interactive: bool) -> Config {
        Config {
            step: None,
            from: None,
            non_interactive,
            json: false,
            preflight_only: false,
            report_dir: dir.into(),
            udid: String::new(),
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sm-phone-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn report(dir: &Path) -> String {
        let f = std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            f.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("screen-mirror-")
        );
        std::fs::read_to_string(f).unwrap()
    }

    #[test]
    fn all_steps_pass_with_a_good_phone() {
        let d = tmp("good");
        let mut env = FakeEnv::new(true);
        let code = run(&mut env, &cfg(&d, false));
        assert_eq!(code, 0, "{:#?}", env.said);
        let r = report(&d);
        assert_eq!(r.matches("\"result\":\"PASS\"").count(), 8, "{r}");
        assert!(r.contains("\"receiver_p50_us\":1055"));
        assert!(env.muxd_started);
        assert!(
            env.started[1].contains(&"--duration".to_string())
                && env.started[2].contains(&"--audio".to_string())
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn failures_are_reported_with_hints() {
        let d = tmp("bad");
        let mut env = FakeEnv::new(false);
        env.answers = VecDeque::from(vec![true, true, true, true]);
        let code = run(&mut env, &cfg(&d, false));
        assert_eq!(code, 1);
        let r = report(&d);
        assert!(
            r.contains(
                "\"step\":5,\"name\":\"latency and dropped frames over 30 s\",\"result\":\"FAIL\""
            ),
            "{r}"
        );
        assert!(r.contains("\"step\":6,") && r.contains("only silence arrived"));
        assert!(r.contains("\"step\":7,") && env.restores == 1, "{r}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn non_interactive_skips_questions() {
        let d = tmp("ni");
        let mut env = FakeEnv::new(true);
        env.answers = VecDeque::from(vec![false, false, false]); // must never be consulted
        let code = run(&mut env, &cfg(&d, true));
        assert_eq!(code, 0);
        let r = report(&d);
        assert!(r.contains("\"step\":3,\"name\":\"phone screen visible\",\"result\":\"SKIP\""));
        assert_eq!(env.answers.len(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn single_step_and_preflight_only() {
        let d = tmp("one");
        let mut env = FakeEnv::new(true);
        let mut c = cfg(&d, true);
        c.step = Some(8);
        assert_eq!(run(&mut env, &c), 0);
        let r = report(&d);
        assert!(r.contains("\"step\":8,") && !r.contains("\"step\":1,"));
        let mut env = FakeEnv::new(true);
        c.preflight_only = true;
        assert_eq!(run(&mut env, &c), 0);
        assert!(env.started.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn parsers() {
        let t = table(1055.0, 2018.0, 7027, 7027, 3, 0);
        let rx = parse_stage(&t, "RECEIVER last byte -> Present").unwrap();
        assert_eq!((rx[0], rx[3], rx[6]), (1055.0, 2018.0, 7027.0));
        assert_eq!(parse_summary(&t).unwrap(), [7027, 3, 0, 0, 7027, 0]);
        assert_eq!(field_after("x | shown 12 stale 0", "| shown "), Some(12.0));
        assert_eq!(field_after("level -18.5 dBFS", "level "), Some(-18.5));
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }
}

pub fn check_json(c: &Check) -> String {
    format!(
        "{{\"check\":{},\"ok\":{},\"info\":{},\"detail\":{},\"fix\":{}}}",
        json_str(c.id),
        c.ok,
        c.info,
        json_str(&c.detail),
        json_str(&c.fix)
    )
}

#[derive(clap::Parser)]
#[command(
    name = "screen-mirror phone-test",
    about = "Guided test with the real iPhone attached (preflight, then numbered steps)"
)]
struct PhoneTestCli {
    #[command(flatten)]
    a: screen_mirror_windows::options::PhoneTestArgs,
}

/// `phone-test` (without the program name) on the console.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    let cli = match PhoneTestCli::try_parse_from(
        std::iter::once("phone-test".to_string()).chain(args.iter().cloned()),
    ) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    run_with(cli.a, None, None)
}

/// The guided test with every line sent to `say` and every y/n question to `ask` (`None`: the
/// console), for the window.
pub fn run_with(
    a: screen_mirror_windows::options::PhoneTestArgs,
    say: Option<SayFn>,
    ask: Option<AskFn>,
) -> i32 {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let udid = a.udid.unwrap_or_default();
    let cfg = Config {
        step: a.step,
        from: a.from,
        non_interactive: a.non_interactive,
        json: a.json,
        preflight_only: a.preflight_only,
        report_dir: default_report_dir(),
        udid: udid.clone(),
    };
    let mut env = RealEnv {
        exe_dir,
        udid,
        say,
        ask,
    };
    run(&mut env, &cfg)
}
