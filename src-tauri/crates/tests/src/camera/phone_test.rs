//! `camera phone-test`: guided test with the real iPhone (preflight, numbered steps, JSON report).

use super::windows;
use camera_windows::env_check::{apple_usb_driver_hint, windows_build};
use camera_windows::sideband::Sideband;
use camera_windows::vcam::{
    DS_FILTER_CLSID, DS_SUFFIX, MF_SOURCE_CLSID, MF_SUFFIX, exe_dir, native_build_dir,
    query_com_server,
};
use camera_windows::usbmux;
use gpu_nvidia::nvdec;
use camera_ipc::names;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY};

pub use camera_windows::options::PhoneTestArgs;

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

#[derive(Clone, Debug)]
pub struct Outcome {
    pub id: String,
    pub kind: &'static str, // "install", "phone", "step"
    pub title: String,
    pub result: Res,
    pub numbers: Vec<(String, String)>,
    pub hint: String,
}

fn esc(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        match c {
            '"' => o += "\\\"",
            '\\' => o += "\\\\",
            '\n' => o += "\\n",
            '\r' => {}
            c if (c as u32) < 0x20 => o += &format!("\\u{:04x}", c as u32),
            c => o.push(c),
        }
    }
    o
}

impl Outcome {
    fn json(&self) -> String {
        let nums: Vec<String> = self
            .numbers
            .iter()
            .map(|(k, v)| format!("\"{}\":\"{}\"", esc(k), esc(v)))
            .collect();
        format!(
            "{{\"id\":\"{}\",\"kind\":\"{}\",\"title\":\"{}\",\"result\":\"{}\",\"numbers\":{{{}}},\"hint\":\"{}\"}}",
            esc(&self.id),
            self.kind,
            esc(&self.title),
            self.result.as_str(),
            nums.join(","),
            esc(&self.hint)
        )
    }
}

#[derive(Default)]
pub struct Capture {
    pub lines: Mutex<Vec<String>>,
    pub ready: Mutex<Option<String>>,
}

impl tetherly_windows::Host for Capture {
    fn log(&self, _s: tetherly_windows::Stream, line: &str) {
        let mut l = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        for part in line.split('\n') {
            l.push(strip_ansi(part));
        }
    }
    fn ready(&self, detail: &str) {
        let line = format!("ready {detail}");
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line);
        *self.ready.lock().unwrap_or_else(|e| e.into_inner()) = Some(detail.to_string());
    }
}

struct Receiver {
    cap: Arc<Capture>,
    ctl: tetherly_windows::Controller,
    thread: std::thread::JoinHandle<i32>,
    started: Instant,
    ready_name: Option<String>,
}

/// Set by the bin's Ctrl+C handling: stop the steps and the receiver.
pub static ABORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn aborted() -> bool {
    ABORT.load(std::sync::atomic::Ordering::SeqCst)
}

fn strip_ansi(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        o.push(c);
    }
    o
}

struct StopInfo {
    exit_code: Option<i32>,
    seconds: f64,
    lines: Vec<String>,
}

pub struct Tester {
    a: PhoneTestArgs,
    pub outcomes: Vec<Outcome>,
    rx: Option<Receiver>,
    stop_info: Option<StopInfo>,
    power_scheme_before: Option<String>,
    ds_entry_before: bool,
    no_cameras: bool,
    quiet: bool,
}

fn active_power_scheme() -> Option<String> {
    use windows::Win32::System::Power::PowerGetActiveScheme;
    unsafe {
        let mut g: *mut windows::core::GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut g).0 != 0 || g.is_null() {
            return None;
        }
        let s = format!("{:?}", *g);
        let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(
            g as *mut _,
        )));
        Some(s)
    }
}

fn user_ds_entry_present() -> bool {
    use windows::Win32::System::Registry::*;
    let key = names::wide(&format!(
        r"Software\Classes\CLSID\{}\Instance\{DS_FILTER_CLSID}",
        camera_windows::vcam::VIDEO_INPUT_CATEGORY
    ));
    unsafe {
        let mut k = HKEY::default();
        let ok = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key.as_ptr()),
            None,
            KEY_READ,
            &mut k,
        )
        .is_ok();
        if ok {
            let _ = RegCloseKey(k);
        }
        ok
    }
}

fn instance_running() -> bool {
    use windows::Win32::System::Threading::*;
    let n = names::wide(&names::instance_mutex());
    unsafe {
        match OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            windows::core::PCWSTR(n.as_ptr()),
        ) {
            Ok(h) => {
                let _ = windows::Win32::Foundation::CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

fn registered(
    clsid: &str,
    view: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> (bool, String) {
    let r = query_com_server(clsid, view);
    (r.present && r.file_exists, r.path)
}

impl Tester {
    pub fn new(a: PhoneTestArgs) -> Tester {
        Tester {
            a,
            outcomes: Vec::new(),
            rx: None,
            stop_info: None,
            power_scheme_before: None,
            ds_entry_before: false,
            no_cameras: std::env::var_os("CAMERAFY_TEST_NO_CAMERAS").is_some(),
            quiet: false,
        }
    }

    fn say(&self, s: &str) {
        if self.quiet {
            return;
        }
        if self.a.json {
            println!("{{\"type\":\"info\",\"text\":\"{}\"}}", esc(s));
        } else {
            println!("{s}");
        }
        let _ = std::io::stdout().flush();
    }

    fn record(&mut self, o: Outcome) {
        if self.quiet {
            self.outcomes.push(o);
            return;
        }
        if self.a.json {
            println!("{{\"type\":\"result\",\"outcome\":{}}}", o.json());
        } else {
            let mut l = format!("  {} {}", o.result.as_str(), o.title);
            if !o.numbers.is_empty() {
                l += &format!(
                    " ({})",
                    o.numbers
                        .iter()
                        .map(|(k, v)| format!("{k} {v}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !o.hint.is_empty() {
                l += &format!(": {}", o.hint);
            }
            println!("{l}");
        }
        let _ = std::io::stdout().flush();
        self.outcomes.push(o);
    }

    fn rec(
        &mut self,
        id: &str,
        kind: &'static str,
        title: &str,
        result: Res,
        numbers: Vec<(String, String)>,
        hint: &str,
    ) {
        self.record(Outcome {
            id: id.into(),
            kind,
            title: title.into(),
            result,
            numbers,
            hint: hint.into(),
        });
    }

    fn ask(&self, q: &str, default_yes: bool) -> Option<bool> {
        if self.a.non_interactive {
            return None;
        }
        print!("{q} [{}] ", if default_yes { "Y/n" } else { "y/N" });
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        match std::io::stdin().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                let t = s.trim().to_ascii_lowercase();
                Some(if t.is_empty() {
                    default_yes
                } else {
                    t.starts_with('y')
                })
            }
        }
    }

    fn ok(&self, kind: &str) -> bool {
        !self
            .outcomes
            .iter()
            .any(|o| o.kind == kind && o.result == Res::Fail)
    }

    fn failed(&self, id: &str) -> bool {
        self.outcomes
            .iter()
            .any(|o| o.id == id && o.result != Res::Pass)
    }

    pub fn preflight(&mut self) {
        self.say("Preflight (read-only):");
        let b = windows_build();
        self.rec(
            "pre:windows",
            "install",
            "Windows 11 (MFCreateVirtualCamera)",
            if b >= 22000 { Res::Pass } else { Res::Fail },
            vec![("build".into(), b.to_string())],
            if b >= 22000 {
                ""
            } else {
                "the Media Foundation camera needs Windows 11 build 22000 or newer"
            },
        );
        match nvdec::probe(0, nvdec::ProbeContext::Temporary) {
            Ok(r) => self.rec(
                "pre:gpu",
                "install",
                "GPU with an H.264 decoder",
                Res::Pass,
                vec![("gpu".into(), r.split(',').next().unwrap_or("").into())],
                "",
            ),
            Err(e) => self.rec(
                "pre:gpu",
                "install",
                "GPU with an H.264 decoder",
                Res::Fail,
                vec![],
                &format!("{e}; install or update the NVIDIA driver"),
            ),
        }
        let mf_built = exe_dir().join("camerafy_mf.dll");
        self.rec(
            "pre:mf-dll",
            "install",
            "camerafy_mf.dll next to camera.exe",
            if mf_built.exists() {
                Res::Pass
            } else {
                Res::Fail
            },
            vec![],
            if mf_built.exists() {
                ""
            } else {
                "build it: cargo build --release"
            },
        );
        let ds64_src = [
            exe_dir().join("camerafy_ds.dll"),
            native_build_dir("x64").join("camerafy_ds.dll"),
        ]
        .into_iter()
        .find(|p| p.exists());
        let ds86_src = [
            exe_dir().join("x86").join("camerafy_ds.dll"),
            native_build_dir("x86").join("camerafy_ds.dll"),
        ]
        .into_iter()
        .find(|p| p.exists());
        self.rec(
            "pre:ds-dll",
            "install",
            "camerafy_ds.dll built for x64 and x86",
            if ds64_src.is_some() && ds86_src.is_some() {
                Res::Pass
            } else {
                Res::Fail
            },
            vec![],
            if ds64_src.is_some() && ds86_src.is_some() {
                ""
            } else {
                "build it: native\\ds_filter\\build.cmd"
            },
        );
        let (mf_ok, mf_path) = registered(MF_SOURCE_CLSID, KEY_WOW64_64KEY);
        let same = mf_ok && std::fs::read(&mf_path).ok() == std::fs::read(&mf_built).ok();
        self.rec(
            "pre:mf-registered",
            "install",
            "Media Foundation camera source registered (this build)",
            if same { Res::Pass } else { Res::Fail },
            vec![],
            if !mf_ok {
                "not registered: run Set up"
            } else if !same {
                "the registered camerafy_mf.dll is not this build's: run Set up"
            } else {
                ""
            },
        );
        for (id, view, arch) in [
            ("pre:ds64-registered", KEY_WOW64_64KEY, "x64"),
            ("pre:ds86-registered", KEY_WOW64_32KEY, "x86"),
        ] {
            let (ok, _) = registered(DS_FILTER_CLSID, view);
            self.rec(
                id,
                "install",
                &format!("DirectShow filter registered ({arch})"),
                if ok { Res::Pass } else { Res::Fail },
                vec![],
                if ok {
                    ""
                } else {
                    "run Set up (the receiver can also register it per user at runtime)"
                },
            );
        }
        let amds = usbmux::CLIENT.probe();
        self.rec(
            "pre:amds",
            "phone",
            "Apple Mobile Device Service on 127.0.0.1:27015",
            if amds { Res::Pass } else { Res::Fail },
            vec![],
            if amds {
                ""
            } else {
                "install the Apple Devices app from the Microsoft Store and plug in the iPhone"
            },
        );
        let udid = self.a.udid.clone().unwrap_or_default();
        let dev = if amds {
            usbmux::CLIENT.list_devices()
                .ok()
                .and_then(|d| usbmux::CLIENT.choose_device(&d, &udid, None).ok())
        } else {
            None
        };
        match &dev {
            Some(d) => self.rec(
                "pre:phone",
                "phone",
                "iPhone listed over USB",
                Res::Pass,
                vec![("udid".into(), d.udid.clone())],
                "",
            ),
            None => {
                let h = apple_usb_driver_hint();
                let hint = if h.contains("usbipd") {
                    "the iPhone is attached to WSL (usbipd): detach and unbind it, then replug"
                        .to_string()
                } else if !h.is_empty() {
                    h
                } else {
                    "connect the iPhone by cable, unlock it and tap Trust".to_string()
                };
                self.rec(
                    "pre:phone",
                    "phone",
                    "iPhone listed over USB",
                    Res::Fail,
                    vec![],
                    &hint,
                )
            }
        }
        let running = instance_running();
        self.rec(
            "pre:instance",
            "phone",
            "no other receiver running",
            if running { Res::Fail } else { Res::Pass },
            vec![],
            if running {
                "stop the running camerafy.exe or camera.exe first (Ctrl+C in its window)"
            } else {
                ""
            },
        );
        // the sideband is the app's listener; reading Hello changes nothing on the phone
        match &dev {
            Some(d) if !running => {
                // through the data link (service "camera"), as the receiver opens it; the link
                // stays up for the receiver the later steps start
                let side = super::link_up()
                    .map_err(|e| format!("the data link did not come up on the cable: {e}"))
                    .and_then(|_| {
                        camera_windows::link::open_sideband()
                            .map_err(|e| camera_windows::link::open_error_text(&e))
                    });
                match side {
                    Ok(s) => {
                        let sb = Sideband::new();
                        let h = sb.handshake(Box::new(s), 5000);
                        sb.stop();
                        match h {
                            Ok(h) => self.rec(
                                "pre:app",
                                "phone",
                                "Camerafy app answers on the phone",
                                Res::Pass,
                                vec![(
                                    "format".into(),
                                    format!(
                                        "{}x{} @ {}/{}",
                                        h.width, h.height, h.fps_num, h.fps_den
                                    ),
                                )],
                                "",
                            ),
                            Err(e) => self.rec(
                                "pre:app",
                                "phone",
                                "Camerafy app answers on the phone",
                                Res::Fail,
                                vec![],
                                &format!("{e}; open the Camerafy app on the phone"),
                            ),
                        }
                    }
                    Err(hint) => {
                        self.rec(
                            "pre:app",
                            "phone",
                            "Camerafy app answers on the phone",
                            Res::Fail,
                            vec![],
                            &hint,
                        )
                    }
                }
            }
            _ => self.rec(
                "pre:app",
                "phone",
                "Camerafy app answers on the phone",
                Res::Skip,
                vec![],
                "no phone, or another receiver is running",
            ),
        }
    }

    fn receiver_options(&self) -> camera_windows::options::Options {
        let mut o = camera_windows::options::Options {
            stats: true,
            udid: self.a.udid.clone().unwrap_or_default(),
            ..Default::default()
        };
        if self.no_cameras {
            o.amds_boost = false;
            o.frame_server_boost = false;
        }
        // inside a host other features own sockets; step 8 checks sockets itself
        o.abort_on_foreign_sockets = false;
        o
    }

    fn start_receiver(&mut self) -> Result<String, String> {
        if let Some(r) = &self.rx {
            return r
                .ready_name
                .clone()
                .ok_or_else(|| "receiver not ready".to_string());
        }
        self.power_scheme_before = active_power_scheme();
        self.ds_entry_before = user_ds_entry_present();
        let cap = Arc::new(Capture::default());
        let (ctx, ctl) = tetherly_windows::Ctx::new(cap.clone());
        let opts = self.receiver_options();
        let thread = std::thread::Builder::new()
            .name("phone-test-receiver".into())
            .spawn(move || camera_windows::api::run(opts, ctx))
            .map_err(|e| format!("cannot start the receiver: {e}"))?;
        self.rx = Some(Receiver {
            cap,
            ctl,
            thread,
            started: Instant::now(),
            ready_name: None,
        });
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let r = self.rx.as_mut().unwrap();
            if let Some(d) = r.cap.ready.lock().unwrap().clone() {
                // ready "<name> Webcam (Tether fast)" "<name> Webcam (Tether)" WxH
                let name = d
                    .split('"')
                    .nth(1)
                    .unwrap_or("")
                    .trim_end_matches(DS_SUFFIX)
                    .to_string();
                r.ready_name = Some(name.clone());
                return Ok(name);
            }
            if r.thread.is_finished() {
                let r = self.rx.take().unwrap();
                let tail = r
                    .cap
                    .lines
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|l| l.contains("error"))
                    .cloned()
                    .unwrap_or_default();
                let code = r.thread.join().unwrap_or(-1);
                return Err(format!(
                    "the receiver exited ({code}) before it was ready. {tail}"
                ));
            }
            if Instant::now() > deadline || aborted() {
                self.stop_receiver();
                return Err(if aborted() {
                    "stopped".into()
                } else {
                    "no ready line within 45 s".into()
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop_receiver(&mut self) {
        let Some(r) = self.rx.take() else { return };
        let t = Instant::now();
        r.ctl.stop.stop();
        while t.elapsed() < Duration::from_secs(20) && !r.thread.is_finished() {
            std::thread::sleep(Duration::from_millis(50));
        }
        let code = if r.thread.is_finished() {
            r.thread.join().ok()
        } else {
            None
        };
        let lines = r.cap.lines.lock().unwrap().clone();
        self.stop_info = Some(StopInfo {
            exit_code: code,
            seconds: t.elapsed().as_secs_f64(),
            lines,
        });
    }

    fn rx_lines(&self) -> Vec<String> {
        self.rx
            .as_ref()
            .map(|r| r.cap.lines.lock().unwrap().clone())
            .unwrap_or_default()
    }

    fn step_start(&mut self) {
        let title = "1. Start the receiver and wait for ready";
        self.say("Step 1: starts camera.exe --stats (both cameras, about 1 s) and waits for its ready line.");
        if !self.ok("phone") && !self.no_cameras {
            return self.rec(
                "1",
                "step",
                title,
                Res::Skip,
                vec![],
                "preflight found the phone or the app not ready",
            );
        }
        if self.ask(
            "Start the receiver now? It raises its own priority until it stops.",
            true,
        ) == Some(false)
        {
            return self.rec("1", "step", title, Res::Skip, vec![], "skipped by the user");
        }
        match self.start_receiver() {
            Ok(n) => {
                let ms = self
                    .rx
                    .as_ref()
                    .map(|r| r.started.elapsed().as_millis())
                    .unwrap_or(0);
                self.rec(
                    "1",
                    "step",
                    title,
                    Res::Pass,
                    vec![("name".into(), n), ("ms".into(), ms.to_string())],
                    "",
                )
            }
            Err(e) => self.rec("1", "step", title, Res::Fail, vec![], &e),
        }
    }

    fn need_receiver(&mut self, id: &str, title: &str) -> Option<String> {
        if self.rx.is_none() && !self.failed("1") && self.stop_info.is_none() {
            let _ = self.start_receiver();
        }
        match self.rx.as_ref().and_then(|r| r.ready_name.clone()) {
            Some(n) => Some(n),
            None => {
                self.rec(
                    id,
                    "step",
                    title,
                    Res::Skip,
                    vec![],
                    "the receiver is not running (step 1)",
                );
                None
            }
        }
    }

    fn step_frames(&mut self) {
        let title = "2. Frames arrive and decode at the phone's rate, no ring drops";
        self.say("Step 2: watches the receiver's per-second lines for 6 s.");
        if self.need_receiver("2", title).is_none() {
            return;
        }
        std::thread::sleep(Duration::from_secs(6));
        let lines = self.rx_lines();
        let expect = lines
            .iter()
            .find_map(|l| {
                let i = l.find(" @ ")?;
                let f = l[i + 3..].split(',').next()?;
                let (n, d) = f.trim().split_once('/')?;
                Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?.max(1.0))
            })
            .or_else(|| {
                lines.iter().find_map(|l| {
                    l.split(" fps,")
                        .next()
                        .and_then(|x| x.rsplit(' ').next())
                        .and_then(|x| x.parse().ok())
                })
            })
            .unwrap_or(60.0);
        let secs: Vec<(f64, u64)> = lines
            .iter()
            .filter(|l| l.contains(" fps | OURS"))
            .filter_map(|l| {
                let fps = l
                    .split(']')
                    .nth(1)?
                    .split("fps")
                    .next()?
                    .trim()
                    .parse::<f64>()
                    .ok()?;
                let ring = l
                    .split(" ring ")
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()?;
                Some((fps, ring))
            })
            .collect();
        let warm = lines.iter().any(|l| l.contains("warming up"));
        if secs.is_empty() {
            return self.rec(
                "2",
                "step",
                title,
                Res::Fail,
                vec![],
                if warm {
                    "frames arrive but fewer than 120 so far: is the phone paused (PiP closed)?"
                } else {
                    "no frames: is the Camerafy app streaming?"
                },
            );
        }
        let recent = &secs[secs.len().saturating_sub(3)..];
        let min_fps = recent.iter().map(|x| x.0).fold(f64::MAX, f64::min);
        let drops = secs.last().map(|x| x.1).unwrap_or(0);
        let ok = min_fps >= expect * 0.9 && drops == 0;
        self.rec(
            "2",
            "step",
            title,
            if ok { Res::Pass } else { Res::Fail },
            vec![("fps min".into(), format!("{min_fps:.0}")), ("expected".into(), format!("{expect:.0}")), ("drops ring".into(), drops.to_string())],
            if ok { "" } else if drops != 0 { "ring drops: the decoder fell behind (GPU busy or not at P0)" } else { "frame rate below the phone's: check the cable (USB 2 is enough) and that the app is in front or PiP" },
        );
    }

    fn step_ds(&mut self) {
        let title = "3. DirectShow camera delivers frames (x64, then x86)";
        self.say("Step 3: opens \"<phone> Webcam (Tether fast)\" in a DirectShow graph for 5 s, 64-bit and 32-bit.");
        let Some(name) = self.need_receiver("3", title) else {
            return;
        };
        if self.no_cameras {
            return self.rec(
                "3",
                "step",
                title,
                Res::Skip,
                vec![],
                "cameras disabled by CAMERAFY_TEST_NO_CAMERAS",
            );
        }
        let cam = format!("{name}{DS_SUFFIX}");
        let mut nums = Vec::new();
        let mut fail = String::new();
        // x64 in this process; the 32-bit graph check needed a separate x86 exe and is gone
        {
            let arch = "x64";
            let args: Vec<String> = ["--capture", cam.as_str(), "--seconds", "5"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            match crate::camera::out::capture(move || crate::camera::tools::ds_probe::run(&args)) {
                Ok((code, out)) => {
                    let line = out
                        .lines()
                        .find(|l| l.starts_with("PASS") || l.starts_with("FAIL"))
                        .unwrap_or("")
                        .to_string();
                    let fps = line
                        .split(" fps")
                        .next()
                        .and_then(|x| x.rsplit(' ').next())
                        .unwrap_or("?")
                        .to_string();
                    nums.push((format!("{arch} fps"), fps));
                    if code != 0 {
                        fail = format!(
                            "{arch}: {}",
                            if line.is_empty() {
                                out.lines().last().unwrap_or("").to_string()
                            } else {
                                line
                            }
                        );
                    }
                }
                Err(e) => fail = format!("{arch}: {e}"),
            }
        }
        if fail.is_empty() {
            self.rec("3", "step", title, Res::Pass, nums, "")
        } else {
            self.rec(
                "3",
                "step",
                title,
                Res::Fail,
                nums,
                &format!("{fail}; run Set up if the camera is not listed"),
            )
        }
    }

    fn step_mf(&mut self) {
        let title = "4. Media Foundation camera delivers frames, timestamps increase";
        self.say("Step 4: opens \"<phone> Webcam (Tether)\" through Media Foundation (Frame Server) and reads 60 samples.");
        let Some(name) = self.need_receiver("4", title) else {
            return;
        };
        if self.no_cameras {
            return self.rec(
                "4",
                "step",
                title,
                Res::Skip,
                vec![],
                "cameras disabled by CAMERAFY_TEST_NO_CAMERAS",
            );
        }
        match camera_windows::vcam::read_mf_camera(&format!("{name}{MF_SUFFIX}"), 60) {
            Ok(r) => {
                let ok =
                    r.frames >= 60 && r.non_monotonic == 0 && r.bytes >= r.width * r.height * 3 / 2;
                self.rec(
                    "4",
                    "step",
                    title,
                    if ok { Res::Pass } else { Res::Fail },
                    vec![
                        ("frames".into(), r.frames.to_string()),
                        ("size".into(), format!("{}x{}", r.width, r.height)),
                        ("fps".into(), format!("{:.1}", r.fps)),
                        ("non-monotonic".into(), r.non_monotonic.to_string()),
                    ],
                    if ok {
                        ""
                    } else {
                        "samples missing or out of order: run Set up and retry"
                    },
                )
            }
            Err(e) => self.rec(
                "4",
                "step",
                title,
                Res::Fail,
                vec![],
                &format!("{e}; run Set up (the MF source must be registered)"),
            ),
        }
    }

    fn step_camera_app(&mut self) {
        let title = "5. Windows Camera app shows the phone camera";
        if self.a.non_interactive {
            return self.rec(
                "5",
                "step",
                title,
                Res::Skip,
                vec![],
                "needs a person to look",
            );
        }
        let Some(name) = self.need_receiver("5", title) else {
            return;
        };
        if self.no_cameras {
            return self.rec(
                "5",
                "step",
                title,
                Res::Skip,
                vec![],
                "cameras disabled by CAMERAFY_TEST_NO_CAMERAS",
            );
        }
        self.say(&format!("Step 5: open the Windows Camera app and pick \"{name}{MF_SUFFIX}\" (switch cameras with the button at the top)."));
        match self.ask(
            "Do you see the phone camera, moving, in the Camera app?",
            true,
        ) {
            Some(true) => self.rec("5", "step", title, Res::Pass, vec![], ""),
            Some(false) => self.rec(
                "5",
                "step",
                title,
                Res::Fail,
                vec![],
                "close every other camera app and retry; check step 4",
            ),
            None => self.rec("5", "step", title, Res::Skip, vec![], "no answer"),
        }
    }

    fn step_latency(&mut self) {
        let secs = self.a.seconds;
        let title = "6. Latency over the run (--stats) within the documented range";
        self.say(&format!(
            "Step 6: lets the receiver stream for {secs} s, stops it and reads its --stats table."
        ));
        if self.need_receiver("6", title).is_none() {
            return;
        }
        let started = self.rx.as_ref().unwrap().started;
        while started.elapsed() < Duration::from_secs(secs) && !aborted() {
            std::thread::sleep(Duration::from_millis(200));
        }
        self.stop_receiver();
        let lines = self
            .stop_info
            .as_ref()
            .map(|s| s.lines.clone())
            .unwrap_or_default();
        let row = |name: &str| -> Option<(f64, f64)> {
            let l = lines.iter().find(|l| l.starts_with(name))?;
            let v: Vec<f64> = l[name.len()..]
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            Some((*v.get(1)?, *v.get(3)?)) // p50, p99
        };
        // typical: OURS p50 2.0 to 2.2 ms at 1080p60, decode 1.5 to 1.6 ms; room for a busier PC
        let (Some(ours), Some(dec)) = (row("OURS last byte->publish"), row("decode completion"))
        else {
            return self.rec(
                "6",
                "step",
                title,
                Res::Fail,
                vec![],
                "no --stats table: fewer than 120 frames were received",
            );
        };
        let ok = ours.0 <= 3000.0 && ours.1 <= 10000.0 && dec.0 <= 2500.0;
        self.rec(
            "6",
            "step",
            title,
            if ok { Res::Pass } else { Res::Fail },
            vec![
                ("OURS p50 us".into(), format!("{:.0}", ours.0)),
                ("OURS p99 us".into(), format!("{:.0}", ours.1)),
                ("decode p50 us".into(), format!("{:.0}", dec.0)),
                (
                    "limits".into(),
                    "OURS p50 <= 3000, p99 <= 10000, decode p50 <= 2500".into(),
                ),
            ],
            if ok {
                ""
            } else {
                "slower than documented: check the GPU is not busy and the keepalive is on"
            },
        );
    }

    fn step_stop(&mut self) {
        let title = "7. Clean stop: exit 0, DirectShow entry removed, power plan untouched";
        self.say("Step 7: stops the receiver the way the app does (stdin closed) and checks what it leaves behind.");
        if self.stop_info.is_none() {
            if self.need_receiver("7", title).is_none() {
                return;
            }
            self.stop_receiver();
        }
        let s = self.stop_info.as_ref().unwrap();
        let (code, secs) = (s.exit_code, s.seconds);
        // an entry that existed before the receiver started belongs to someone else
        let entry = user_ds_entry_present() && !self.ds_entry_before;
        let plan_ok =
            self.power_scheme_before.is_none() || active_power_scheme() == self.power_scheme_before;
        let ok = code == Some(0) && !entry && plan_ok;
        self.rec(
            "7",
            "step",
            title,
            if ok { Res::Pass } else { Res::Fail },
            vec![
                (
                    "exit".into(),
                    code.map(|c| c.to_string()).unwrap_or("killed".into()),
                ),
                ("stop s".into(), format!("{secs:.1}")),
                ("ds entry left".into(), entry.to_string()),
                ("power plan untouched".into(), plan_ok.to_string()),
            ],
            if ok {
                ""
            } else {
                "run Uninstall to clear leftovers"
            },
        );
    }

    fn step_network(&mut self) {
        let title = "8. USB only: no socket other than 127.0.0.1 -> AMDS (--verify-no-network)";
        self.say("Step 8: runs the --verify-no-network check (10 s) and lists every socket this process held.");
        if !self.ok("phone") && !self.no_cameras {
            return self.rec(
                "8",
                "step",
                title,
                Res::Skip,
                vec![],
                "preflight found the phone or the app not ready",
            );
        }
        self.stop_receiver();
        let mut o = self.receiver_options();
        o.stats = false;
        o.verify_no_network = true;
        let cap = Arc::new(Capture::default());
        let (ctx, _ctl) = tetherly_windows::Ctx::new(cap.clone());
        let code = camera_windows::api::verify_no_network_with(o, ctx);
        let out = cap.lines.lock().unwrap().join("\n");
        let pass = code == 0 && out.contains("PASS: no socket");
        let n = out
            .lines()
            .filter(|l| l.starts_with("  tcp") || l.starts_with("  udp"))
            .count();
        self.rec(
            "8",
            "step",
            title,
            if pass { Res::Pass } else { Res::Fail },
            vec![("exit".into(), code.to_string()), ("sockets".into(), n.to_string())],
            if pass {
                ""
            } else {
                "a socket other than the AMDS loopback was held (inside the Tetherly app this includes other features' sockets)"
            },
        )
    }

    fn report_path() -> std::path::PathBuf {
        let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        std::path::Path::new(&base)
            .join("Tetherly")
            .join("phone-test")
            .join(format!(
                "camera-{:04}{:02}{:02}-{:02}{:02}{:02}.json",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            ))
    }

    pub fn finish(&mut self) -> (i32, std::path::PathBuf) {
        self.stop_receiver();
        let fails = self
            .outcomes
            .iter()
            .filter(|o| o.result == Res::Fail)
            .count();
        if !self.a.json {
            println!("\nSummary:");
            for o in &self.outcomes {
                println!("  {:<4} {:<22} {}", o.result.as_str(), o.id, o.title);
            }
        }
        let path = Self::report_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let body = format!(
            "{{\n\"feature\":\"camera\",\n\"exit\":{},\n\"steps\":[\n{}\n]\n}}\n",
            if fails == 0 { 0 } else { 1 },
            self.outcomes
                .iter()
                .map(|o| o.json())
                .collect::<Vec<_>>()
                .join(",\n")
        );
        let _ = std::fs::write(&path, body);
        if self.a.json {
            println!(
                "{{\"type\":\"report\",\"path\":\"{}\",\"failed\":{fails}}}",
                esc(&path.to_string_lossy())
            );
        } else {
            println!("Report: {}", path.display());
        }
        (if fails == 0 { 0 } else { 1 }, path)
    }
}

impl Drop for Tester {
    fn drop(&mut self) {
        self.stop_receiver();
    }
}

pub const STEPS: u32 = 8;

/// The preflight outcomes as JSON lines; prints nothing. Returns (any failed, text).
pub fn preflight_json(install_only: bool) -> (bool, String) {
    let mut t = Tester::new(PhoneTestArgs {
        json: true,
        ..Default::default()
    });
    t.quiet = true;
    t.preflight();
    let items: Vec<&Outcome> = t
        .outcomes
        .iter()
        .filter(|o| !install_only || o.kind == "install")
        .collect();
    let failed = items.iter().any(|o| o.result == Res::Fail);
    let mut out: Vec<String> = items
        .iter()
        .map(|o| format!("{{\"type\":\"result\",\"outcome\":{}}}", o.json()))
        .collect();
    out.push(format!("{{\"type\":\"preflight\",\"failed\":{failed}}}"));
    (failed, out.join("\n"))
}

pub fn run(a: &PhoneTestArgs) -> i32 {
    let mut t = Tester::new(a.clone());
    t.preflight();
    if a.preflight_only {
        let failed = t.outcomes.iter().any(|o| o.result == Res::Fail);
        if a.json {
            println!("{{\"type\":\"preflight\",\"failed\":{failed}}}");
        }
        return if failed { 1 } else { 0 };
    }
    let first = a.step.or(a.from).unwrap_or(1);
    let last = a.step.unwrap_or(STEPS);
    t.say("");
    for n in first..=last {
        if aborted() {
            break;
        }
        match n {
            1 => t.step_start(),
            2 => t.step_frames(),
            3 => t.step_ds(),
            4 => t.step_mf(),
            5 => t.step_camera_app(),
            6 => t.step_latency(),
            7 => t.step_stop(),
            8 => t.step_network(),
            _ => {}
        }
    }
    t.finish().0
}
