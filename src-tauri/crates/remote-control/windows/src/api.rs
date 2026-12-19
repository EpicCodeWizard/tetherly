//! In-process API: what the `blehid` exe does, as functions a host calls on its own threads.

use crate::cli::RunArgs;
use crate::config::{Config, Easing, HiresScroll, Mode};

/// Options for `run`. Fields left at their default keep the saved config's value.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Base config. `None`: load the saved one.
    pub config: Option<Config>,
    /// Preferred target by address or name (`--target`).
    pub target: Option<String>,
    /// `--mode`. `None`: exclusive for hotkey starts with `status_line`, else shared.
    pub mode: Option<Mode>,
    /// Capture toggle hotkey, e.g. "Ctrl+Alt+F12" (`--hotkey`).
    pub hotkey: Option<String>,
    /// Advertised device name (`--name`).
    pub name: Option<String>,
    pub no_mouse: bool,
    pub no_keyboard: bool,
    /// Start forwarding as soon as the target connects (`--auto-start`).
    pub auto_start: bool,
    pub maintain_link: bool,
    pub shift_as_fn: bool,
    pub scroll_step: Option<i32>,
    pub pan_step: Option<i32>,
    /// F1/F12 swipe magnitude (`--sidescroll`).
    pub sidescroll: Option<i32>,
    pub sidescroll_speed: Option<f32>,
    pub sidescroll_easing: Option<Easing>,
    /// Shift+F1/F12 scroll magnitude (`--scroll`).
    pub scroll: Option<i32>,
    pub scroll_speed: Option<f32>,
    pub scroll_easing: Option<Easing>,
    pub consumer: bool,
    pub touch: bool,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    /// `--hires-scroll`. `None` keeps the config's (auto by default).
    pub hires_scroll: Option<HiresScroll>,
    /// `--no-fast-link`.
    pub no_fast_link: bool,
    /// `--notify-credits` (1 to 4).
    pub notify_credits: Option<u8>,
    /// `--no-tuning`.
    pub no_tuning: bool,
    /// Send `hid-status` snapshots every 400 ms (off with `--headless`).
    pub status_line: bool,
}

impl Options {
    /// Parses the arguments that follow `blehid run`.
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        use clap::Parser;
        let argv = ["blehid", "run"].into_iter().map(String::from).chain(args.iter().cloned());
        let cli = crate::cli::Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
        match cli.command {
            Some(crate::cli::Command::Run(a)) => Ok(Options::from(&a)),
            _ => Err("not a run command".into()),
        }
    }

    /// These options over `cfg`; the saved `mode` is never used (see [`Options::mode`]).
    pub fn apply(&self, mut cfg: Config) -> Config {
        cfg.mode = self.effective_mode();
        if let Some(name) = &self.name {
            cfg.device_name = name.clone();
        }
        if let Some(hk) = &self.hotkey {
            cfg.hotkey = hk.clone();
        }
        if self.no_mouse {
            cfg.mouse = false;
        }
        if self.no_keyboard {
            cfg.keyboard = false;
        }
        if self.auto_start {
            cfg.auto_start = true;
        }
        if self.maintain_link {
            cfg.maintain_link = true;
        }
        if self.shift_as_fn {
            cfg.shift_as_fn = true;
        }
        if let Some(v) = self.scroll_step {
            cfg.scroll_step = v.max(1);
        }
        if let Some(v) = self.pan_step {
            cfg.pan_step = v.max(1);
        }
        if let Some(v) = self.sidescroll {
            cfg.sidescroll_units = v.max(1);
        }
        if let Some(v) = self.sidescroll_speed {
            cfg.sidescroll_speed = v.clamp(0.02, 127.0);
        }
        if let Some(e) = self.sidescroll_easing {
            cfg.sidescroll_easing = e;
        }
        if let Some(v) = self.scroll {
            cfg.scroll_units = v.max(1);
        }
        if let Some(v) = self.scroll_speed {
            cfg.scroll_speed = v.clamp(0.02, 127.0);
        }
        if let Some(e) = self.scroll_easing {
            cfg.scroll_easing = e;
        }
        if self.consumer {
            cfg.consumer = true;
        }
        if self.touch {
            cfg.touch = true;
        }
        if self.target.is_some() {
            cfg.last_target = self.target.clone();
        }
        if let Some(vid) = self.vid {
            cfg.vid = vid;
        }
        if let Some(pid) = self.pid {
            cfg.pid = pid;
        }
        if let Some(h) = self.hires_scroll {
            cfg.hires_scroll = h;
        }
        if self.no_fast_link {
            cfg.fast_link = false;
        }
        if let Some(n) = self.notify_credits {
            cfg.notify_credits = n.clamp(1, 4);
        }
        if self.no_tuning {
            cfg.tuning = false;
        }
        cfg
    }

    /// The capture mode for forwarding started by the hotkey or a command.
    pub fn effective_mode(&self) -> Mode {
        match self.mode {
            Some(m) => m,
            None if self.status_line => Mode::Exclusive,
            None => Mode::Shared,
        }
    }

    /// Only then may an automatic start take the PC's input exclusively.
    pub fn exclusive_requested(&self) -> bool {
        self.mode == Some(Mode::Exclusive)
    }
}

impl From<&RunArgs> for Options {
    fn from(a: &RunArgs) -> Self {
        Options {
            config: None,
            target: a.target.clone(),
            mode: a.mode.map(Into::into),
            hotkey: a.hotkey.clone(),
            name: a.name.clone(),
            no_mouse: a.no_mouse,
            no_keyboard: a.no_keyboard,
            auto_start: a.auto_start,
            maintain_link: a.maintain_link,
            shift_as_fn: a.shift_as_fn,
            scroll_step: a.scroll_step,
            pan_step: a.pan_step,
            sidescroll: a.sidescroll,
            sidescroll_speed: a.sidescroll_speed,
            sidescroll_easing: a.sidescroll_easing,
            scroll: a.scroll,
            scroll_speed: a.scroll_speed,
            scroll_easing: a.scroll_easing,
            consumer: a.consumer,
            touch: a.touch,
            vid: a.vid,
            pid: a.pid,
            hires_scroll: a.hires_scroll,
            no_fast_link: a.no_fast_link,
            notify_credits: a.notify_credits,
            no_tuning: a.no_tuning,
            status_line: !a.headless,
        }
    }
}

/// What the capture hotkey does, as typed commands for `run_with`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Start forwarding (no-op if already on).
    StartForwarding,
    /// Stop forwarding and release every key and button on the target (no-op if off).
    StopForwarding,
    /// Exactly the hotkey.
    Toggle,
    /// Take the PC's keyboard and mouse exclusively (the mirror window's pointer lock), now or as
    /// soon as the phone connects; holding Escape for a second lets go.
    Lock,
}

#[cfg(windows)]
pub use self::windows_api::*;
#[cfg(windows)]
pub use crate::coordinator::{set_listener, Listener};
#[cfg(windows)]
pub use crate::capture::{release_now, resync_now};

#[cfg(windows)]
mod windows_api {
    use super::{Command, Options};
    use crate::ble;
    use crate::config::Config;
    use crate::coordinator::{self, Platform, Real};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::sync::Arc;
    use std::time::Duration;
    use tetherly_windows::Ctx;
    use tokio::sync::mpsc::unbounded_channel;

    pub use crate::coordinator::{EVENT_KIND, STATUS_KIND};

    /// Blocks until `ctx.stop` fires or startup fails. 0, or 1 after logging `error: ...`.
    pub fn run(opts: Options, ctx: Ctx) -> i32 {
        let (_tx, rx) = std::sync::mpsc::channel();
        run_with(opts, ctx, rx)
    }

    /// `run` that also takes [`Command`]s, the hotkey's actions, while it runs.
    pub fn run_with(opts: Options, ctx: Ctx, commands: Receiver<Command>) -> i32 {
        run_on(Real, opts, ctx, commands)
    }

    pub(crate) fn run_on<P>(platform: P, opts: Options, ctx: Ctx, commands: Receiver<Command>) -> i32
    where
        P: Platform + Send + 'static,
    {
        let worker_ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("blehid-main".into()).spawn(move || {
            let ctx = worker_ctx;
            let base = opts.config.clone().unwrap_or_else(Config::load);
            let config = opts.apply(base);
            let headless = !opts.status_line;
            let exclusive_requested = opts.exclusive_requested();

            // one task; WinRT and capture have their own threads
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| anyhow::Error::from(e).context("building tokio runtime"))?;

            let (stop_tx, stop_rx) = unbounded_channel::<()>();
            ctx.stop.on_stop(move || {
                let _ = stop_tx.send(());
            });

            let (cmd_tx, cmd_rx) = unbounded_channel::<Command>();
            let done = Arc::new(AtomicBool::new(false));
            let bridge_done = done.clone();
            let bridge = std::thread::Builder::new()
                .name("blehid-commands".into())
                .spawn(move || loop {
                    match commands.recv_timeout(Duration::from_millis(50)) {
                        Ok(c) => {
                            if cmd_tx.send(c).is_err() {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if bridge_done.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                })
                .map_err(anyhow::Error::from)?;

            let result = runtime.block_on(coordinator::run(&platform, config, headless, exclusive_requested, &ctx, stop_rx, cmd_rx));
            done.store(true, Ordering::SeqCst);
            drop(runtime);
            let _ = bridge.join();
            result.map_err(anyhow::Error::from)
        });
        let handle = match spawned {
            Ok(h) => h,
            Err(e) => {
                ctx.err(&format!("error: {e}"));
                return 1;
            }
        };
        match handle.join() {
            Ok(Ok(())) => 0,
            Ok(Err(e)) => {
                ctx.err(&format!("error: {e:#}"));
                1
            }
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                ctx.err(&format!("error: blehid thread panicked: {msg}"));
                1
            }
        }
    }

    pub use bluetooth::hid::TargetInfo;

    fn err_text(e: crate::error::BleHidError) -> String {
        format!("{:#}", anyhow::Error::from(e))
    }

    /// `list`.
    pub fn list() -> Result<Vec<TargetInfo>, String> {
        let targets = ble::on_winrt(ble::targets::list_targets).map_err(err_text)?;
        Ok(targets.iter().map(TargetInfo::from).collect())
    }

    /// `unpair <target>` (address, name or id).
    pub fn unpair(target: &str) -> Result<(), String> {
        let target = target.to_string();
        ble::on_winrt(move || ble::targets::unpair(&target)).map_err(err_text)
    }

    pub use bluetooth::hid::{AdapterReport, DoctorReport};

    /// `doctor`. Briefly advertises as the HID peripheral (the smoke test).
    pub fn doctor() -> Result<DoctorReport, String> {
        Ok(crate::doctor::report(&Config::load().gatt()))
    }

    /// The active HID report map (`doctor --dump-report-map`).
    pub fn report_map() -> Vec<u8> {
        Config::load().report_map()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::ble::{Ack, GattEvent, LinkInfo, Target};
    use crate::capture::{CaptureOpts, CaptureSignal, SignalRx, SignalTx};
    use crate::config::Mode;
    use crate::coordinator::{CaptureCtl, Link, Platform};
    use crate::error::{BleHidError, Result};
    use crate::hid::events::{InputEvent, KeyId};
    use crate::hid::EncodedReport;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tetherly_windows::{Ctx, Host, Stream};
    use tokio::sync::mpsc::UnboundedSender;

    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    impl Host for Log {
        fn log(&self, s: Stream, line: &str) {
            let tag = if s == Stream::Out { "out" } else { "err" };
            self.0.lock().unwrap().push(format!("{tag} {line}"));
        }
        fn ready(&self, _detail: &str) {
            self.0.lock().unwrap().push("ready".into());
        }
        fn event(&self, kind: &str, json: &str) {
            self.0.lock().unwrap().push(format!("event {kind} {json}"));
        }
    }

    impl Log {
        fn count(&self, needle: &str) -> usize {
            self.0.lock().unwrap().iter().filter(|l| l.contains(needle)).count()
        }
        fn wait_for(&self, needle: &str, n: usize) -> bool {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                if self.count(needle) >= n {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    /// Shared view into what the fake peripheral and capture saw.
    #[derive(Default)]
    struct Seen {
        reports: Mutex<Vec<EncodedReport>>,
        server_stopped: AtomicBool,
        capture_stopped: AtomicBool,
        gatt: Mutex<Option<UnboundedSender<GattEvent>>>,
        input: Mutex<Option<SignalTx>>,
        exclusive: AtomicBool,
        saved_target: Mutex<Option<String>>,
    }

    impl Seen {
        fn send(&self, sig: CaptureSignal) {
            assert!(self.input.lock().unwrap().as_mut().unwrap().push(sig));
        }
        fn input(&self, ev: InputEvent) {
            self.send(CaptureSignal::Input(ev, Instant::now()));
        }
        fn gatt(&self, ev: GattEvent) {
            self.gatt.lock().unwrap().as_ref().unwrap().send(ev).unwrap();
        }
    }

    struct FakeLink(Arc<Seen>, UnboundedSender<Ack>);
    impl Link for FakeLink {
        fn notify(&self, r: EncodedReport) {
            self.0.reports.lock().unwrap().push(r);
            let _ = self.1.send(Ack { notify_us: 300 });
        }
        fn stop(self) {
            self.0.server_stopped.store(true, Ordering::SeqCst);
        }
    }

    struct FakeCapture(Arc<Seen>, AtomicBool);
    impl CaptureCtl for FakeCapture {
        fn set_capture(&self, on: bool) {
            self.1.store(on, Ordering::SeqCst);
        }
        fn is_capturing(&self) -> bool {
            self.1.load(Ordering::SeqCst)
        }
        fn set_exclusive(&self, on: bool) {
            self.0.exclusive.store(on, Ordering::SeqCst);
        }
        fn is_exclusive(&self) -> bool {
            self.0.exclusive.load(Ordering::SeqCst)
        }
        fn stop(self) {
            self.0.capture_stopped.store(true, Ordering::SeqCst);
        }
    }

    struct Fake {
        seen: Arc<Seen>,
        panic_on_capture: bool,
    }

    impl Platform for Fake {
        type Server = FakeLink;
        type Cap = FakeCapture;
        fn adapter_name(&self) -> Result<String> {
            Ok("Fake radio".into())
        }
        fn pick_target(&self, _preferred: Option<String>) -> Option<Target> {
            None
        }
        fn save_last_target(&self, name: &str) {
            *self.seen.saved_target.lock().unwrap() = Some(name.into());
        }
        fn start_server(
            &self,
            _config: crate::config::Config,
            _map: Vec<u8>,
            events: UnboundedSender<GattEvent>,
            _maintain: Option<String>,
            ack_tx: UnboundedSender<Ack>,
        ) -> Result<FakeLink> {
            *self.seen.gatt.lock().unwrap() = Some(events);
            Ok(FakeLink(self.seen.clone(), ack_tx))
        }
        fn start_capture(&self, _opts: CaptureOpts) -> Result<(FakeCapture, SignalRx)> {
            if self.panic_on_capture {
                panic!("capture blew up");
            }
            let (tx, rx) = crate::signal::channel();
            *self.seen.input.lock().unwrap() = Some(tx);
            Ok((FakeCapture(self.seen.clone(), AtomicBool::new(false)), rx))
        }
    }

    fn opts() -> Options {
        Options { config: Some(crate::config::Config::default()), ..Options::default() }
    }

    #[test]
    fn start_forward_stop_releases_then_start_again() {
        for _round in 0..2 {
            let seen = Arc::new(Seen::default());
            let log = Arc::new(Log::default());
            let (ctx, ctl) = Ctx::new(log.clone());
            let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
            let fake = Fake { seen: seen.clone(), panic_on_capture: false };
            let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));

            assert!(log.wait_for("ready", 1));
            assert_eq!(log.count(r#"event hid {"event":"advertising""#), 1);

            seen.gatt(GattEvent::SubscribersChanged(1));
            assert!(log.wait_for(r#""event":"connected""#, 1));

            cmd_tx.send(Command::StartForwarding).unwrap();
            assert!(log.wait_for(r#"{"event":"forwarding","on":true}"#, 1));
            let key = KeyId::new(0x41, false); // A
            seen.input(InputEvent::KeyDown(key));
            let until = Instant::now() + Duration::from_secs(5);
            while seen.reports.lock().unwrap().iter().all(|r| r.payload.iter().all(|b| *b == 0)) {
                assert!(Instant::now() < until, "key report never sent");
                std::thread::sleep(Duration::from_millis(5));
            }

            ctl.stop.stop();
            assert_eq!(h.join().unwrap(), 0);
            assert!(seen.server_stopped.load(Ordering::SeqCst));
            assert!(seen.capture_stopped.load(Ordering::SeqCst));
            assert_eq!(log.count(r#"{"event":"forwarding","on":false}"#), 1);
            // The last keyboard report sent is all keys up.
            let reports = seen.reports.lock().unwrap();
            let last_kbd = reports.iter().rev().find(|r| r.report_id == crate::hid::usage::REPORT_ID_KEYBOARD).unwrap();
            assert!(last_kbd.payload.iter().all(|b| *b == 0), "keys left down: {:?}", last_kbd.payload);
        }
    }

    #[test]
    fn stop_while_waiting_for_the_phone() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let fake = Fake { seen: seen.clone(), panic_on_capture: false };
        let h = std::thread::spawn(move || run(fake, ctx));
        fn run(fake: Fake, ctx: Ctx) -> i32 {
            let (_tx, rx) = std::sync::mpsc::channel();
            run_on(fake, opts(), ctx, rx)
        }
        assert!(log.wait_for("ready", 1));
        let t = Instant::now();
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(seen.server_stopped.load(Ordering::SeqCst));
        assert_eq!(log.count(r#""event":"forwarding""#), 0);
    }

    #[test]
    fn toggle_and_stop_commands_flip_forwarding() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let fake = Fake { seen, panic_on_capture: false };
        let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));
        assert!(log.wait_for("ready", 1));
        cmd_tx.send(Command::Toggle).unwrap();
        assert!(log.wait_for(r#""on":true"#, 1));
        cmd_tx.send(Command::StartForwarding).unwrap(); // already on: no event
        cmd_tx.send(Command::StopForwarding).unwrap();
        assert!(log.wait_for(r#""on":false"#, 1));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert_eq!(log.count(r#""on":true"#), 1);
        assert_eq!(log.count(r#""on":false"#), 1);
    }

    #[test]
    fn lock_waits_for_the_phone_then_takes_input_and_hold_lets_go() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let fake = Fake { seen: seen.clone(), panic_on_capture: false };
        let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));
        assert!(log.wait_for("ready", 1));
        cmd_tx.send(Command::Lock).unwrap();
        assert!(log.wait_for(r#"{"event":"lock-pending"}"#, 1));
        assert!(!seen.exclusive.load(Ordering::SeqCst), "nothing taken before the phone connects");
        seen.gatt(GattEvent::SubscribersChanged(1));
        assert!(log.wait_for(r#""exclusive":true"#, 1));
        assert!(seen.exclusive.load(Ordering::SeqCst));
        seen.send(CaptureSignal::Escape);
        assert!(log.wait_for(r#"{"event":"forwarding","on":false}"#, 1));
        assert!(!seen.exclusive.load(Ordering::SeqCst));
        // a reconnect after the escape does not take input again
        seen.gatt(GattEvent::SubscribersChanged(0));
        seen.gatt(GattEvent::SubscribersChanged(1));
        assert!(log.wait_for(r#""event":"connected""#, 2));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert_eq!(log.count(r#""exclusive":true"#), 1);
    }

    /// The hold press and keys held at the escape are released on the phone at once, and the
    /// window always hears forwarding is off, even when the capture layer already let go.
    #[test]
    fn escape_releases_the_held_button_and_keys_and_always_unlocks() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let fake = Fake { seen: seen.clone(), panic_on_capture: false };
        let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));
        assert!(log.wait_for("ready", 1));
        seen.gatt(GattEvent::SubscribersChanged(1));
        cmd_tx.send(Command::Lock).unwrap();
        assert!(log.wait_for(r#""exclusive":true"#, 1));
        seen.input(InputEvent::KeyDown(crate::hid::events::KeyId::new(0x41, false)));
        seen.input(InputEvent::MouseButtonDown(crate::hid::events::MouseButton::Left));
        let t = Instant::now();
        while seen.reports.lock().unwrap().iter().all(|r| r.report_id != crate::hid::usage::REPORT_ID_MOUSE) {
            assert!(t.elapsed() < Duration::from_secs(1), "the press goes out without delay");
            std::thread::sleep(Duration::from_millis(2));
        }
        seen.send(CaptureSignal::Escape);
        assert!(log.wait_for(r#"{"event":"forwarding","on":false}"#, 1));
        assert!(!seen.exclusive.load(Ordering::SeqCst));
        {
            let reports = seen.reports.lock().unwrap();
            let last = |id| reports.iter().rev().find(|r| r.report_id == id).unwrap().payload.clone();
            assert_eq!(last(crate::hid::usage::REPORT_ID_MOUSE)[0], 0, "button released");
            assert_eq!(last(crate::hid::usage::REPORT_ID_KEYBOARD), vec![0; 8], "keys released");
        }
        // a second escape (capture already off) still tells the window
        seen.send(CaptureSignal::Escape);
        let t = Instant::now();
        while log.count(r#"{"event":"forwarding","on":false}"#) < 2 {
            assert!(t.elapsed() < Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(2));
        }
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }

    #[test]
    fn worker_panic_returns_an_error() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, _ctl) = Ctx::new(log.clone());
        let (_tx, rx) = std::sync::mpsc::channel();
        let fake = Fake { seen, panic_on_capture: true };
        assert_eq!(run_on(fake, opts(), ctx, rx), 1);
        assert_eq!(log.count("err error: blehid thread panicked: capture blew up"), 1);
        assert_eq!(log.count("ready"), 0);
    }

    #[test]
    fn startup_error_is_reported_like_the_exe() {
        struct NoAdapter;
        impl Platform for NoAdapter {
            type Server = FakeLink;
            type Cap = FakeCapture;
            fn adapter_name(&self) -> Result<String> {
                Err(BleHidError::NoAdapter)
            }
            fn pick_target(&self, _p: Option<String>) -> Option<Target> {
                None
            }
            fn save_last_target(&self, _n: &str) {}
            fn start_server(
                &self,
                _c: crate::config::Config,
                _m: Vec<u8>,
                _e: UnboundedSender<GattEvent>,
                _d: Option<String>,
                _a: UnboundedSender<Ack>,
            ) -> Result<FakeLink> {
                unreachable!()
            }
            fn start_capture(&self, _o: CaptureOpts) -> Result<(FakeCapture, SignalRx)> {
                unreachable!()
            }
        }
        let log = Arc::new(Log::default());
        let (ctx, _ctl) = Ctx::new(log.clone());
        let (_tx, rx) = std::sync::mpsc::channel();
        assert_eq!(run_on(NoAdapter, opts(), ctx, rx), 1);
        assert_eq!(log.count("err error: no Bluetooth adapter found or the radio is powered off"), 1);
    }

    /// The real hooks and message-only window: installed, removed, installed again.
    /// Capture stays off, so no input is swallowed or forwarded.
    #[test]
    #[ignore = "installs the real low-level input hooks"]
    fn real_capture_installs_and_removes_twice() {
        use crate::capture::Capture;
        use crate::config::Hotkey;
        for _ in 0..2 {
            let (cap, _rx) = Capture::start(CaptureOpts {
                hotkey: Hotkey::parse("Ctrl+Alt+F12").unwrap(),
                exclusive: false,
            })
            .expect("capture start");
            assert!(!cap.is_capturing());
            cap.stop();
        }
    }

    #[test]
    fn options_from_args_match_the_cli() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = Options::from_args(&a(&["--headless", "--auto-start", "--target", "iPhone", "--scroll-speed", "500"])).unwrap();
        assert!(o.auto_start && !o.status_line);
        // no --mode means shared for a headless run, whatever the saved config says
        assert_eq!(o.mode, None);
        assert!(!o.exclusive_requested());
        let cfg = o.apply(crate::config::Config { mode: Mode::Exclusive, ..crate::config::Config::default() });
        assert_eq!(cfg.mode, Mode::Shared);
        assert_eq!(cfg.last_target.as_deref(), Some("iPhone"));
        assert_eq!(cfg.scroll_speed, 127.0);
        assert!(Options::from_args(&a(&["--nope"])).is_err());

        let o = Options::from_args(&a(&["--headless", "--mode", "exclusive", "--hires-scroll", "off", "--no-fast-link", "--notify-credits", "2"])).unwrap();
        assert!(o.exclusive_requested());
        let cfg = o.apply(crate::config::Config::default());
        assert_eq!(cfg.mode, Mode::Exclusive);
        assert_eq!(cfg.hires_scroll, crate::config::HiresScroll::Off);
        assert!(!cfg.fast_link);
        assert_eq!(cfg.notify_credits, 2);
        assert!(Options::from_args(&a(&["--notify-credits", "9"])).is_err());

        // Interactive run without --mode: the hotkey still takes exclusive control.
        let o = Options::from_args(&a(&[])).unwrap();
        assert_eq!(o.effective_mode(), Mode::Exclusive);
        assert!(!o.exclusive_requested());
        // In-process default: shared.
        assert_eq!(Options::default().effective_mode(), Mode::Shared);
    }

    fn wait_reports(seen: &Seen, pred: impl Fn(&[EncodedReport]) -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !pred(&seen.reports.lock().unwrap()) {
            assert!(Instant::now() < until, "reports never matched: {:?}", seen.reports.lock().unwrap());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Auto start shares input on connect even if the saved config says exclusive;
    /// only `--mode exclusive` in the same run takes it over.
    #[test]
    fn auto_start_is_shared_unless_exclusive_was_asked_for() {
        for (args, want_exclusive) in [
            (vec!["--headless", "--auto-start"], false),
            (vec!["--headless"], false),
            (vec!["--headless", "--auto-start", "--mode", "exclusive"], true),
        ] {
            let seen = Arc::new(Seen::default());
            let log = Arc::new(Log::default());
            let (ctx, ctl) = Ctx::new(log.clone());
            let (_tx, rx) = std::sync::mpsc::channel();
            let mut o = Options::from_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
            o.config = Some(crate::config::Config { auto_start: true, mode: Mode::Exclusive, ..crate::config::Config::default() });
            let fake = Fake { seen: seen.clone(), panic_on_capture: false };
            let h = std::thread::spawn(move || run_on(fake, o, ctx, rx));
            assert!(log.wait_for("ready", 1));
            seen.gatt(GattEvent::SubscribersChanged(2));
            assert!(log.wait_for(r#"{"event":"forwarding","on":true}"#, 1), "{args:?}");
            assert_eq!(seen.exclusive.load(Ordering::SeqCst), want_exclusive, "{args:?}");
            ctl.stop.stop();
            assert_eq!(h.join().unwrap(), 0);
            assert!(!seen.exclusive.load(Ordering::SeqCst), "exclusive left on after stop");
        }
    }

    /// Space down/up reaches the link as usage 0x2C then all-clear, and a latency event follows.
    #[test]
    fn space_bar_and_latency_event() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let fake = Fake { seen: seen.clone(), panic_on_capture: false };
        let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));
        assert!(log.wait_for("ready", 1));
        seen.gatt(GattEvent::SubscribersChanged(1));
        cmd_tx.send(Command::StartForwarding).unwrap();
        assert!(log.wait_for(r#""on":true"#, 1));
        let space = KeyId::new(0x20, false);
        seen.input(InputEvent::KeyDown(space));
        seen.input(InputEvent::KeyUp(space));
        wait_reports(&seen, |r| {
            let kbd: Vec<_> = r.iter().filter(|r| r.report_id == crate::hid::usage::REPORT_ID_KEYBOARD).collect();
            kbd.len() >= 2 && kbd[kbd.len() - 2].payload == [0, 0, 0x2C, 0, 0, 0, 0, 0] && kbd[kbd.len() - 1].payload == [0; 8]
        });
        assert!(log.wait_for(r#""name":"input to notify call""#, 1));
        assert!(log.wait_for(r#""name":"notify call""#, 1));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }

    /// The phone writes the scroll resolution feature: wheel units become 8x
    /// finer; disconnect puts them back.
    #[test]
    fn host_enabled_multiplier_scales_the_wheel() {
        let seen = Arc::new(Seen::default());
        let log = Arc::new(Log::default());
        let (ctx, ctl) = Ctx::new(log.clone());
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let fake = Fake { seen: seen.clone(), panic_on_capture: false };
        let h = std::thread::spawn(move || run_on(fake, opts(), ctx, cmd_rx));
        assert!(log.wait_for("ready", 1));
        seen.gatt(GattEvent::SubscribersChanged(1));
        cmd_tx.send(Command::StartForwarding).unwrap();
        assert!(log.wait_for(r#""on":true"#, 1));
        // Default step 80: one 120 notch is 1 unit, remainder 40.
        seen.input(InputEvent::WheelDelta(120));
        wait_reports(&seen, |r| r.iter().any(|r| r.report_id == crate::hid::usage::REPORT_ID_MOUSE && r.payload[5] == 1));
        seen.gatt(GattEvent::ScrollResolution { wheel: true, pan: true });
        assert!(log.wait_for("Smooth scrolling: wheel 8x, pan 8x", 1));
        seen.input(InputEvent::WheelDelta(40)); // 40 * 8 / 80 = 4 fine units
        wait_reports(&seen, |r| r.iter().any(|r| r.report_id == crate::hid::usage::REPORT_ID_MOUSE && r.payload[5] == 4));
        seen.gatt(GattEvent::Link(LinkInfo::Params { interval_us: 15_000, latency: 0, timeout_ms: 2000 }));
        assert!(log.wait_for("Link interval 15 ms", 1));
        // key order depends on whether serde_json's preserve_order is unified in
        assert!(log.wait_for(r#""event":"connection interval""#, 1));
        assert!(log.wait_for(r#""interval_us":15000"#, 1));
        // Same parameters again: no second event.
        seen.gatt(GattEvent::Link(LinkInfo::Params { interval_us: 15_000, latency: 0, timeout_ms: 2000 }));
        seen.gatt(GattEvent::Link(LinkInfo::Params { interval_us: 11_250, latency: 0, timeout_ms: 2000 }));
        assert!(log.wait_for("Link interval 11.25 ms", 1));
        assert_eq!(log.count("Link interval 15 ms"), 1);
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }
}
