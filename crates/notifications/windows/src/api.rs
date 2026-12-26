//! Typed in-process entry points, called by the Tetherly host.

use crate::cli::Cli;
use crate::error::ExitCode;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use tetherly_windows::Ctx;

/// Clean shutdown.
pub const EXIT_OK: i32 = 0;
/// Configuration, usage or other non-Bluetooth failure.
pub const EXIT_USAGE: i32 = 1;
/// A launch preflight check failed (radio off, no adapter, ...).
pub const EXIT_PREFLIGHT: i32 = 3;
/// Another ancs-bridge holds the single-instance mutex. The exe reports 1.
pub const EXIT_ALREADY_RUNNING: i32 = 6;

/// Everything the CLI could set for the long-running mode.
#[derive(Clone, Debug)]
pub struct Options {
    /// Show toasts. ANCS stays subscribed either way; it carries the AMS link.
    pub notifications: bool,
    /// Bridge now-playing to the media flyout (`--no-media` clears it).
    pub media: bool,
    /// NDJSON events through `ctx.event` instead of human lines (`--json`).
    pub json: bool,
    /// `--replay`
    pub replay: bool,
    /// `--quiet-modify`
    pub quiet_modify: bool,
    /// `--dismiss-negative`
    pub dismiss_negative: bool,
    /// `--show-silent`
    pub show_silent: bool,
    /// `--allow-app`
    pub allow_app: Vec<String>,
    /// `--deny-app`
    pub deny_app: Vec<String>,
    /// `--allow-category`
    pub allow_category: Vec<String>,
    /// `--deny-category`
    pub deny_category: Vec<String>,
    /// `--max-title-len`
    pub max_title_len: Option<u16>,
    /// `--max-subtitle-len`
    pub max_subtitle_len: Option<u16>,
    /// `--max-message-len`
    pub max_message_len: Option<u16>,
    /// `--redact`
    pub redact: bool,
    /// `--config` (default `%APPDATA%\ancs-bridge\config.toml`)
    pub config: Option<PathBuf>,
    /// `--icon-map`
    pub icon_map: Option<PathBuf>,
    /// Fetch missing app icons from the iTunes lookup API.
    pub icon_fetch: bool,
    /// `--icon-corner-percent`
    pub icon_corner_percent: Option<u8>,
    /// `--group-by-app`
    pub group_by_app: bool,
    /// Seek by measured skips on timeline drags (`--no-seek` clears it).
    pub seek: bool,
    /// `--conn-params` (always | playing | off; None = always)
    pub conn_params: Option<String>,
    /// `--icon-wait-ms` (None = 5000): the first toast from a new app waits for its icon.
    pub icon_wait_ms: Option<u32>,
    /// `--presenter` (toast | overlay; None = toast)
    pub presenter: Option<String>,
    /// `--overlay-timeout-ms` (None = 5000)
    pub overlay_timeout_ms: Option<u32>,
    /// `--overlay-over-fullscreen`
    pub overlay_over_fullscreen: bool,
    /// `--overlay-click-through`
    pub overlay_click_through: bool,
    /// Thread priority and power throttling tuning.
    pub thread_tuning: bool,
    /// Remember app names between runs (`--no-app-name-cache` clears it).
    pub app_name_cache: bool,
    /// `--latency-report`
    pub latency_report: bool,
    /// `--ams-record`
    pub ams_record: Option<PathBuf>,
    /// `--ams-bench`
    pub ams_bench: Option<u32>,
    /// `-v` count; ignored in the host, which owns tracing.
    pub verbose: u8,
    /// Prompt for the pairing code on stderr; when false a `pin` event is sent.
    pub console_pin_prompt: bool,
    /// `--unpair`: remove the bond and return instead of running.
    pub unpair: bool,
    /// The bonded phone's BLE device id (`BluetoothLE#BluetoothLE<pc>-<phone>`), opened with
    /// no search. `None`: the phone setup bonded this process, else the one ANCS last ran on,
    /// else a search.
    pub device_id: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            notifications: true,
            media: true,
            json: false,
            replay: false,
            quiet_modify: false,
            dismiss_negative: false,
            show_silent: false,
            allow_app: Vec::new(),
            deny_app: Vec::new(),
            allow_category: Vec::new(),
            deny_category: Vec::new(),
            max_title_len: None,
            max_subtitle_len: None,
            max_message_len: None,
            redact: false,
            config: None,
            icon_map: None,
            icon_fetch: true,
            icon_corner_percent: None,
            group_by_app: false,
            seek: true,
            conn_params: None,
            icon_wait_ms: None,
            presenter: None,
            overlay_timeout_ms: None,
            overlay_over_fullscreen: false,
            overlay_click_through: false,
            thread_tuning: true,
            app_name_cache: true,
            latency_report: false,
            ams_record: None,
            ams_bench: None,
            verbose: 0,
            console_pin_prompt: false,
            unpair: false,
            device_id: None,
        }
    }
}

impl Options {
    /// Parse the exe's flags (without the program name).
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        use clap::Parser;
        let argv = std::iter::once("ancs-bridge".to_string()).chain(args.iter().cloned());
        Cli::try_parse_from(argv)
            .map(|c| Options::from_cli(&c))
            .map_err(|e| e.to_string())
    }

    /// The exe's flags without `--headless`, console pin prompt on.
    pub fn from_cli(c: &Cli) -> Options {
        Options {
            notifications: !c.no_notifications,
            media: !c.no_media,
            json: c.json,
            replay: c.replay,
            quiet_modify: c.quiet_modify,
            dismiss_negative: c.dismiss_negative,
            show_silent: c.show_silent,
            allow_app: c.allow_app.clone(),
            deny_app: c.deny_app.clone(),
            allow_category: c.allow_category.clone(),
            deny_category: c.deny_category.clone(),
            max_title_len: c.max_title_len,
            max_subtitle_len: c.max_subtitle_len,
            max_message_len: c.max_message_len,
            redact: c.redact,
            config: c.config.clone(),
            icon_map: c.icon_map.clone(),
            icon_fetch: !c.no_icon_fetch,
            icon_corner_percent: c.icon_corner_percent,
            group_by_app: c.group_by_app,
            seek: !c.no_seek,
            conn_params: c.conn_params.clone(),
            icon_wait_ms: c.icon_wait_ms,
            presenter: c.presenter.clone(),
            overlay_timeout_ms: c.overlay_timeout_ms,
            overlay_over_fullscreen: c.overlay_over_fullscreen,
            overlay_click_through: c.overlay_click_through,
            thread_tuning: !c.no_thread_tuning,
            app_name_cache: !c.no_app_name_cache,
            latency_report: c.latency_report,
            ams_record: c.ams_record.clone(),
            ams_bench: c.ams_bench,
            verbose: c.verbose,
            console_pin_prompt: true,
            unpair: c.unpair,
            device_id: None,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn to_cli(&self) -> Cli {
        Cli {
            json: self.json,
            replay: self.replay,
            quiet_modify: self.quiet_modify,
            dismiss_negative: self.dismiss_negative,
            show_silent: self.show_silent,
            allow_app: self.allow_app.clone(),
            deny_app: self.deny_app.clone(),
            allow_category: self.allow_category.clone(),
            deny_category: self.deny_category.clone(),
            max_title_len: self.max_title_len,
            max_subtitle_len: self.max_subtitle_len,
            max_message_len: self.max_message_len,
            redact: self.redact,
            config: self.config.clone(),
            icon_map: self.icon_map.clone(),
            no_icon_fetch: !self.icon_fetch,
            icon_corner_percent: self.icon_corner_percent,
            group_by_app: self.group_by_app,
            no_media: !self.media,
            no_notifications: !self.notifications,
            headless: false,
            no_seek: !self.seek,
            conn_params: self.conn_params.clone(),
            icon_wait_ms: self.icon_wait_ms,
            presenter: self.presenter.clone(),
            overlay_timeout_ms: self.overlay_timeout_ms,
            overlay_over_fullscreen: self.overlay_over_fullscreen,
            overlay_click_through: self.overlay_click_through,
            no_thread_tuning: !self.thread_tuning,
            no_app_name_cache: !self.app_name_cache,
            latency_report: self.latency_report,
            ams_record: self.ams_record.clone(),
            ams_bench: self.ams_bench,
            unpair: self.unpair,
            verbose: self.verbose,
        }
    }
}

/// Commands accepted while running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// The pairing code shown matches the phone: accept the bond.
    AcceptPin,
    /// Reject the pairing code shown.
    RejectPin,
}

static INCOMING_CALL: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// Where a ringing call's ANCS title (the caller as the iPhone shows it) goes, so the call screen
/// can name the caller before the Hands-Free link does (the host passes the phone crate's hint;
/// this crate does not depend on phone).
pub fn set_incoming_call_hook(f: fn(&str)) {
    let _ = INCOMING_CALL.set(f);
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn incoming_call(title: &str) {
    if let Some(f) = INCOMING_CALL.get() {
        f(title);
    }
}

/// Runs until `ctx.stop`. Pairing codes are rejected; a Settings-made bond works.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let (_tx, rx) = std::sync::mpsc::channel();
    drop(_tx);
    run_with(opts, ctx, rx)
}

/// [`run`] with a command channel for the pairing confirmation.
#[cfg(windows)]
pub fn run_with(opts: Options, ctx: Ctx, commands: Receiver<Command>) -> i32 {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let _sink = crate::console::install(ctx.clone());

    let (pin_tx, pin_rx) = std::sync::mpsc::channel::<bool>();
    let done = Arc::new(AtomicBool::new(false));
    let fwd_done = done.clone();
    let forwarder = std::thread::Builder::new()
        .name("ancs-commands".into())
        .spawn(move || {
            use std::sync::mpsc::RecvTimeoutError;
            while !fwd_done.load(Ordering::SeqCst) {
                match commands.recv_timeout(Duration::from_millis(100)) {
                    Ok(Command::AcceptPin) => {
                        let _ = pin_tx.send(true);
                    }
                    Ok(Command::RejectPin) => {
                        let _ = pin_tx.send(false);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

    let pin = crate::app::PinSource {
        console_prompt: opts.console_pin_prompt,
        decisions: Arc::new(Mutex::new(pin_rx)),
    };
    let cli = opts.to_cli();
    let device = opts.device_id.clone();
    let stop = ctx.stop.clone();
    let worker = std::thread::Builder::new()
        .name("ancs-bridge".into())
        .spawn(move || match crate::app::run(cli, pin, stop, device) {
            Ok(code) => code.code(),
            Err(e) => {
                crate::console::err(&format!("error: {e}"));
                e.exit_code().code()
            }
        });
    let code = match worker {
        Ok(h) => h.join().unwrap_or_else(|_| {
            crate::console::err("error: the ancs-bridge worker panicked");
            ExitCode::Usage.code()
        }),
        Err(e) => {
            crate::console::err(&format!("error: cannot start the worker thread: {e}"));
            ExitCode::Usage.code()
        }
    };

    done.store(true, Ordering::SeqCst);
    if let Ok(f) = forwarder {
        let _ = f.join();
    }
    code
}

#[cfg(not(windows))]
pub fn run_with(_opts: Options, ctx: Ctx, _commands: Receiver<Command>) -> i32 {
    ctx.err(
        "ancs-bridge only runs on Windows 10 1809+/Windows 11 (it uses the WinRT Bluetooth peripheral role).",
    );
    ExitCode::Preflight.code()
}

/// Remove the Windows-side bonds and return the exe's message. No mutex needed.
#[cfg(windows)]
pub fn unpair() -> Result<String, String> {
    std::thread::Builder::new()
        .name("ancs-unpair".into())
        .spawn(|| {
            crate::win::util::init_mta().map_err(|e| e.to_string())?;
            let _com = crate::app::ComGuard;
            match crate::win::pairing::unpair_all_bonded() {
                Ok(0) => Ok(crate::app::unpair_none().to_string()),
                Ok(n) => Ok(crate::app::unpair_removed(n)),
                Err(e) => Err(e.to_string()),
            }
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "the unpair thread panicked".to_string())?
}

#[cfg(not(windows))]
pub fn unpair() -> Result<String, String> {
    Err("ancs-bridge only runs on Windows".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tetherly_windows::{Host, Stream};

    // Tests that install the console sink run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[derive(Default)]
    struct Capture(Mutex<Vec<String>>);
    impl Host for Capture {
        fn log(&self, s: Stream, line: &str) {
            let tag = if s == Stream::Out { "out" } else { "err" };
            self.0.lock().unwrap().push(format!("{tag} {line}"));
        }
        fn ready(&self, detail: &str) {
            self.0.lock().unwrap().push(format!("ready {detail}"));
        }
        fn event(&self, kind: &str, json: &str) {
            self.0.lock().unwrap().push(format!("event {kind} {json}"));
        }
    }

    fn empty_config() -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("ancs-bridge-api-test-{}.toml", std::process::id()));
        std::fs::write(&p, "").unwrap();
        p
    }

    #[test]
    fn options_default_and_from_args() {
        let d = Options::default();
        assert!(d.notifications && d.media && d.icon_fetch && d.seek);
        assert!(!d.console_pin_prompt);
        let o = Options::from_args(&["--no-media".into(), "--json".into()]).unwrap();
        assert!(!o.media && o.notifications && o.json && o.console_pin_prompt);
        let o = Options::from_args(&["--no-notifications".into()]).unwrap();
        assert!(!o.notifications && o.media);
        assert!(Options::from_args(&["--bogus".into()]).is_err());
        let c = o.to_cli();
        assert!(c.no_notifications && !c.no_media && !c.headless);
    }

    // one test so the named mutex isn't contended; stop is requested up front,
    // so a run returns before preflight or any Bluetooth call
    #[test]
    fn runs_twice_in_one_process_and_reports_already_running() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let config = empty_config();
        let opts = Options {
            config: Some(config.clone()),
            media: false,
            ..Options::default()
        };
        for _ in 0..2 {
            let cap = Arc::new(Capture::default());
            let (ctx, ctl) = Ctx::new(cap.clone());
            ctl.stop.stop();
            let code = run(opts.clone(), ctx);
            assert_eq!(code, EXIT_OK, "{:?}", cap.0.lock().unwrap());
            assert!(!cap.0.lock().unwrap().iter().any(|l| l.starts_with("ready")));
        }

        let held = crate::app::InstanceGuard::acquire().expect("mutex free after the runs");
        let cap = Arc::new(Capture::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        assert_eq!(run(opts.clone(), ctx), EXIT_ALREADY_RUNNING);
        assert!(cap
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("already running")));
        drop(held);
        assert_eq!(ExitCode::exe_code(EXIT_ALREADY_RUNNING), EXIT_USAGE);

        // Released again: another run gets past the mutex.
        let (ctx, ctl) = Ctx::new(Arc::new(Capture::default()));
        ctl.stop.stop();
        assert_ne!(run(opts, ctx), EXIT_ALREADY_RUNNING);
        let _ = std::fs::remove_file(config);
    }

    #[test]
    fn pin_waits_for_a_command_and_stop_rejects() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use crate::app::{confirm_pin, PinSource};
        let cap = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(cap.clone());
        let _sink = crate::console::install(ctx.clone());

        let (tx, rx) = std::sync::mpsc::channel();
        let pin = PinSource {
            console_prompt: false,
            decisions: Arc::new(Mutex::new(rx)),
        };
        // A stale answer from before the code was shown is dropped.
        tx.send(true).unwrap();
        let t = {
            let (pin, stop) = (pin.clone(), ctx.stop.clone());
            std::thread::spawn(move || confirm_pin(&pin, &stop, "123456"))
        };
        // answer only once the code is shown, else it can be drained as stale and hang
        let shown = std::time::Instant::now();
        while !cap
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("\"pin\":\"123456\""))
        {
            assert!(shown.elapsed() < std::time::Duration::from_secs(30));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        tx.send(false).unwrap();
        assert!(!t.join().unwrap());
        tx.send(true).unwrap();
        tx.send(true).unwrap();
        let t = {
            let (pin, stop) = (pin.clone(), ctx.stop.clone());
            std::thread::spawn(move || confirm_pin(&pin, &stop, "654321"))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        ctl.stop.stop();
        assert!(!t.join().unwrap());
        let lines = cap.0.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("\"pin\":\"123456\"")));
    }
}
