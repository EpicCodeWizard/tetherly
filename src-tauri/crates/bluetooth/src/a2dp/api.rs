//! In-process API: what the `bluesink` exe does, as functions a host calls on its own threads.

use crate::a2dp::engine::discovery;
use crate::a2dp::engine::error::{Error, Result};
use crate::a2dp::engine::pairing;
use crate::a2dp::engine::selector::Selector;
use crate::a2dp::engine::state::{Notice, SessionOpts};
use crate::a2dp::engine::supervisor::{Supervisor, SupervisorConfig};
use crate::a2dp::engine::{radio, winrt};
use crate::a2dp::exit::ExitCode;
use crate::a2dp::output::{DoctorStatus, StatusDevice, StreamEvent};
use crate::a2dp::{timestamp, version};
use crossbeam_channel::{bounded, Receiver};
use serde::Serialize;
use std::time::Duration;
use tetherly_windows::Ctx;

pub use crate::a2dp::engine::pairing::{PairingDecision, PairingPrompt, PromptKind};
pub use crate::a2dp::model::{DeviceRecord, RadioState};
pub use crate::a2dp::output::{DoctorCheck, StatusReport};

/// The `kind` of every event sent through `ctx.event`.
pub const EVENT_KIND: &str = "sink";

/// `listen`: enable the sink and wait for the phone to connect.
#[derive(Clone, Debug)]
pub struct Options {
    /// `AA:BB:..`, `name:<substr>` or `id:<deviceid>`; empty means every paired A2DP device.
    pub selectors: Vec<String>,
    /// Re-open a dropped stream while the device stays connected (`--no-reconnect` clears it).
    pub auto_reconnect: bool,
    /// Log lines off; only events (the exe's `--json`).
    pub json: bool,
    /// Bound for one stream open (`--timeout`). The CLI passes `None`.
    pub open_timeout: Option<Duration>,
    /// Fail with exit code 8 before `ready` when the radio is off or missing.
    pub require_radio: bool,
    /// The PC opens the stream at start and whenever the phone's link comes up. Without it the
    /// sink only waits, and an iPhone never opens it (the old `listen`).
    pub pc_opens: bool,
    /// With no selectors: stream from one phone ([`pick_phone`]) instead of every paired
    /// device, and wait for one to be paired when there is none.
    pub one_phone: bool,
    /// The saved choice for `one_phone` (a device id from [`devices`]); None or unknown: automatic.
    pub phone: Option<String>,
}

impl Default for Options {
    /// The feature: one phone, opened by the PC. No reopen when the phone itself closes the
    /// stream (the user picked another output there); a link that comes back reopens it.
    fn default() -> Self {
        Options {
            selectors: Vec::new(),
            auto_reconnect: false,
            json: false,
            open_timeout: Some(Duration::from_secs(20)),
            require_radio: true,
            pc_opens: true,
            one_phone: true,
            phone: None,
        }
    }
}

pub use crate::a2dp::engine::selector::pick_phone;
pub use crate::a2dp::engine::supervisor::SinkCommand;

/// `kind` of the row's status events: `{"device", "state", "detail"}`, state one of
/// `no_phone`, `waiting`, `connecting`, `connected`, `off`, `error`.
pub const STATUS_KIND: &str = "status";

impl Options {
    /// Parses the arguments that follow `bluesink listen` (global flags allowed).
    pub fn from_args(args: &[String]) -> std::result::Result<Options, String> {
        crate::a2dp::cli::listen_options(args)
    }
}

/// `connect <selector>`: enable the sink and open the stream from the PC side.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub selector: String,
    /// Retry a failed open this many times (`--retry`).
    pub retry: u32,
    /// Delay between retries (`--retry-delay`).
    pub retry_delay: Duration,
    /// Return right after a successful open, closing the sink (`--no-stay`, testing only).
    pub no_stay: bool,
    pub auto_reconnect: bool,
    pub json: bool,
    pub open_timeout: Option<Duration>,
    pub require_radio: bool,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        ConnectOptions {
            selector: String::new(),
            retry: 0,
            retry_delay: Duration::from_secs(2),
            no_stay: false,
            auto_reconnect: true,
            json: false,
            open_timeout: Some(Duration::from_secs(20)),
            require_radio: true,
        }
    }
}

impl ConnectOptions {
    /// Parses the arguments that follow `bluesink connect`.
    pub fn from_args(args: &[String]) -> std::result::Result<ConnectOptions, String> {
        crate::a2dp::cli::connect_options(args)
    }
}

/// `listen --headless`: blocks until `ctx.stop` or a startup failure; returns the exit code.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    run_with(opts, ctx, None)
}

/// [`run`] taking the row's commands from a std channel (forwarded to the supervisor's select).
pub fn run_commanded(opts: Options, ctx: Ctx, commands: std::sync::mpsc::Receiver<SinkCommand>) -> i32 {
    let (tx, rx) = crossbeam_channel::unbounded();
    let _ = std::thread::Builder::new().name("speaker-commands".into()).spawn(move || {
        for c in commands {
            if tx.send(c).is_err() {
                break;
            }
        }
    });
    run_with(opts, ctx, Some(rx))
}

/// [`run`] taking the row's commands ([`SinkCommand`]).
pub fn run_with(opts: Options, ctx: Ctx, commands: Option<Receiver<SinkCommand>>) -> i32 {
    let json = opts.json;
    drive(ctx, json, move |ctx, emit| {
        ensure_supported()?;
        if opts.require_radio {
            require_radio_on()?;
        }
        let one = opts.one_phone && opts.selectors.is_empty();
        let cfg = SupervisorConfig {
            session: SessionOpts {
                auto_reconnect: opts.auto_reconnect,
                ..SessionOpts::default()
            },
            watch_devices: true,
            listen_all: opts.selectors.is_empty() && !one,
            open_timeout: opts.open_timeout,
            open_on_start: opts.pc_opens,
            open_on_connect: opts.pc_opens,
            adopt_first: one,
        };
        let mut sup = Supervisor::new(cfg)?;
        sup.set_stop(ctx.stop.clone());
        if let Some(rx) = commands {
            sup.set_commands(rx);
        }

        let mut targets = resolve_targets(&opts.selectors)?;
        if one {
            targets = pick_phone(&targets, opts.phone.as_deref()).cloned().into_iter().collect();
            if targets.is_empty() {
                // the watcher adopts the phone once it is paired
                emit_status(ctx, None, "no_phone", "Pair your iPhone with this PC in Windows Bluetooth settings.");
            }
        } else if targets.is_empty() {
            return Err(Error::DeviceNotFound(
                "no paired A2DP devices to listen for".into(),
            ));
        }
        for rec in &targets {
            sup.enable_listen(rec, emit)?;
        }
        Ok(Started::Running(
            Box::new(sup),
            format!("listening on {} device(s); Ctrl-C to stop", targets.len()),
        ))
    })
}

/// `connect <selector> --headless`. `ready` follows the first successful open.
pub fn connect(opts: ConnectOptions, ctx: Ctx) -> i32 {
    let json = opts.json;
    drive(ctx, json, move |ctx, emit| {
        ensure_supported()?;
        if opts.require_radio {
            require_radio_on()?;
        }
        let sel = Selector::parse(&opts.selector)?;
        let rec = discovery::resolve(&sel, false)?;
        let cfg = SupervisorConfig {
            session: SessionOpts {
                auto_reconnect: opts.auto_reconnect,
                ..SessionOpts::default()
            },
            watch_devices: false,
            listen_all: false,
            open_timeout: opts.open_timeout,
            open_on_start: false,
            open_on_connect: false,
            adopt_first: false,
        };
        let mut sup = Supervisor::new(cfg)?;
        sup.set_stop(ctx.stop.clone());
        sup.connect(&rec, opts.retry, opts.retry_delay, emit)?;

        if opts.no_stay {
            if !json {
                ctx.out(&format!(
                    "opened stream to '{}' (exiting; the sink closes on exit: testing only).",
                    rec.name
                ));
            }
            sup.shutdown();
            return Ok(Started::Done(ExitCode::Ok));
        }
        Ok(Started::Running(
            Box::new(sup),
            format!("connected to '{}'; Ctrl-C to stop", rec.name),
        ))
    })
}

/// `devices [--all]`.
pub fn devices(all: bool) -> std::result::Result<Vec<DeviceRecord>, String> {
    on_mta(move || {
        ensure_supported()?;
        discovery::enumerate(all)
    })
}

/// `status`.
pub fn status() -> std::result::Result<StatusReport, String> {
    on_mta(|| {
        ensure_supported()?;
        status_report()
    })
}

/// What `doctor` found. `exit_code` is what the exe exits with (0, 7 or 8).
#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub os_build: Option<u32>,
    pub radio: String,
    pub radio_name: String,
    pub checks: Vec<DoctorCheck>,
    pub exit_code: i32,
}

/// `doctor`.
pub fn doctor() -> std::result::Result<DoctorReport, String> {
    on_mta(|| Ok(doctor_report()))
}

#[derive(Clone, Debug, Serialize)]
pub struct RadioInfo {
    pub state: RadioState,
    pub name: Option<String>,
}

/// `radio`.
pub fn radio() -> std::result::Result<RadioInfo, String> {
    on_mta(|| {
        ensure_supported()?;
        radio_info()
    })
}

/// Non-interactive `pair`.
#[derive(Clone, Debug)]
pub struct PairOptions {
    /// Seconds to scan for the device if Windows does not know it yet (`--scan-secs`).
    pub scan_secs: u64,
    /// Accept confirm and PIN-match ceremonies (`--yes`); otherwise they are rejected.
    pub accept: bool,
    /// PIN for ProvidePin ceremonies (`--pin`); without it they are rejected.
    pub pin: Option<String>,
}

impl Default for PairOptions {
    fn default() -> Self {
        PairOptions { scan_secs: 15, accept: false, pin: None }
    }
}

/// `pair <selector> --yes [--pin]`. Returns the paired device's name.
pub fn pair(selector: &str, opts: PairOptions) -> std::result::Result<String, String> {
    let PairOptions { scan_secs, accept, pin } = opts;
    pair_with(selector, scan_secs, move |p: PairingPrompt| match p.kind {
        PromptKind::ConfirmOnly | PromptKind::ConfirmPinMatch => {
            if accept {
                PairingDecision::Accept
            } else {
                PairingDecision::Reject
            }
        }
        PromptKind::ProvidePin => match pin.clone() {
            Some(p) => PairingDecision::AcceptWithPin(p),
            None => PairingDecision::Reject,
        },
        PromptKind::DisplayPin => PairingDecision::Accept,
        PromptKind::Other => PairingDecision::Reject,
    })
}

/// `pair` with the host answering each ceremony. `decide` runs on a WinRT thread.
pub fn pair_with<F>(selector: &str, scan_secs: u64, decide: F) -> std::result::Result<String, String>
where
    F: Fn(PairingPrompt) -> PairingDecision + Send + Sync + 'static,
{
    let selector = selector.to_string();
    on_mta(move || {
        ensure_supported()?;
        pair_device(&selector, scan_secs, decide)
    })
}

/// `unpair <selector>`. Returns the device's name.
pub fn unpair(selector: &str) -> std::result::Result<String, String> {
    let selector = selector.to_string();
    on_mta(move || {
        ensure_supported()?;
        unpair_device(&selector)
    })
}

/// Gate: OS build >= 19041 and the A2DP sink API present (exit code 7).
pub(crate) fn ensure_supported() -> Result<()> {
    if let Some(build) = winrt::os_build() {
        if build < winrt::MIN_OS_BUILD {
            return Err(Error::Unsupported(format!(
                "OS build {build} < {} (Windows 10 2004)",
                winrt::MIN_OS_BUILD
            )));
        }
    }
    if !winrt::a2dp_sink_api_present() {
        return Err(Error::Unsupported(
            "AudioPlaybackConnection API not present on this OS".into(),
        ));
    }
    Ok(())
}

fn require_radio_on() -> Result<()> {
    match radio::state()? {
        RadioState::Absent => Err(Error::NoRadio),
        RadioState::Off | RadioState::Disabled => Err(Error::RadioOff),
        _ => Ok(()),
    }
}

/// Explicit selectors, or (empty) all paired A2DP devices.
fn resolve_targets(selectors: &[String]) -> Result<Vec<DeviceRecord>> {
    if selectors.is_empty() {
        let devs = discovery::enumerate_a2dp()?;
        return Ok(devs.into_iter().filter(|d| d.paired).collect());
    }
    let devices = discovery::enumerate(true)?;
    let mut out = Vec::new();
    for s in selectors {
        let sel = Selector::parse(s)?;
        out.push(sel.resolve(&devices)?.clone());
    }
    Ok(out)
}

pub(crate) fn status_report() -> Result<StatusReport> {
    let devices = discovery::enumerate_a2dp()?;
    let paired: Vec<&DeviceRecord> = devices.iter().filter(|d| d.paired).collect();
    Ok(StatusReport {
        os_build: winrt::os_build().unwrap_or(0),
        radio: radio::state().unwrap_or(RadioState::Unknown),
        default_render: discovery::default_render_name(),
        paired_a2dp_count: paired.len(),
        devices: paired
            .iter()
            .map(|d| StatusDevice {
                name: d.name.clone(),
                address: d.address_display(),
                connected: d.connected,
                session_state: None, // one-shot: we own no live sessions
            })
            .collect(),
        version: version(),
    })
}

pub(crate) fn radio_info() -> Result<RadioInfo> {
    Ok(RadioInfo { state: radio::state()?, name: radio::name().ok().flatten() })
}

pub(crate) fn doctor_report() -> DoctorReport {
    let mut checks = Vec::new();

    let build = winrt::os_build();
    checks.push(match build {
        Some(b) if b >= winrt::MIN_OS_BUILD => DoctorCheck {
            name: "OS build".into(),
            status: DoctorStatus::Pass,
            detail: format!("{b} (>= {})", winrt::MIN_OS_BUILD),
        },
        Some(b) => DoctorCheck {
            name: "OS build".into(),
            status: DoctorStatus::Fail,
            detail: format!("{b} < {} (Windows 10 2004 required)", winrt::MIN_OS_BUILD),
        },
        None => DoctorCheck {
            name: "OS build".into(),
            status: DoctorStatus::Warn,
            detail: "could not determine build".into(),
        },
    });

    let api = winrt::a2dp_sink_api_present();
    checks.push(DoctorCheck {
        name: "A2DP sink API".into(),
        status: if api { DoctorStatus::Pass } else { DoctorStatus::Fail },
        detail: winrt::AUDIO_PLAYBACK_CONNECTION_TYPE.into(),
    });

    let radio_state = radio::state().unwrap_or(RadioState::Unknown);
    let radio_name = radio::name()
        .ok()
        .flatten()
        .unwrap_or_else(|| "(unknown)".into());
    checks.push(match radio_state {
        RadioState::On => DoctorCheck {
            name: "Bluetooth radio".into(),
            status: DoctorStatus::Pass,
            detail: format!("on ({radio_name})"),
        },
        RadioState::Absent => DoctorCheck {
            name: "Bluetooth radio".into(),
            status: DoctorStatus::Fail,
            detail: "no Bluetooth radio found".into(),
        },
        other => DoctorCheck {
            name: "Bluetooth radio".into(),
            status: DoctorStatus::Fail,
            detail: format!("{other} ({radio_name})"),
        },
    });

    let render = discovery::default_render_name();
    checks.push(match &render {
        Some(n) => DoctorCheck {
            name: "Default audio output".into(),
            status: DoctorStatus::Pass,
            detail: n.clone(),
        },
        None => DoctorCheck {
            name: "Default audio output".into(),
            status: DoctorStatus::Warn,
            detail: "no default render endpoint".into(),
        },
    });

    // not readable programmatically
    checks.push(DoctorCheck {
        name: "Discoverability".into(),
        status: DoctorStatus::Warn,
        detail: "ensure Settings > Bluetooth > 'devices can find this PC' if pairing FROM a phone"
            .into(),
    });

    // worst failure wins
    let os_or_api_fail = checks.iter().any(|c| {
        c.status == DoctorStatus::Fail && (c.name == "OS build" || c.name == "A2DP sink API")
    });
    let radio_fail = matches!(
        radio_state,
        RadioState::Absent | RadioState::Off | RadioState::Disabled
    );
    let exit_code = if os_or_api_fail {
        ExitCode::Unsupported
    } else if radio_fail {
        ExitCode::RadioOff
    } else {
        ExitCode::Ok
    };

    DoctorReport {
        version: version(),
        os_build: build,
        radio: radio_state.to_string(),
        radio_name,
        checks,
        exit_code: exit_code.code(),
    }
}

pub(crate) fn pair_device<F>(selector: &str, scan_secs: u64, decide: F) -> Result<String>
where
    F: Fn(PairingPrompt) -> PairingDecision + Send + Sync + 'static,
{
    let sel = Selector::parse(selector)?;
    let di = discovery::find_for_pairing(&sel, scan_secs)?;
    pairing::pair_device(&di, decide)?;
    Ok(di.Name().map(|h| h.to_string()).unwrap_or_default())
}

pub(crate) fn unpair_device(selector: &str) -> Result<String> {
    let sel = Selector::parse(selector)?;
    let rec = discovery::resolve(&sel, true)?;
    let di = discovery::device_info_for(&rec.id)?;
    pairing::unpair_device(&di)?;
    Ok(rec.name)
}

/// What a running mode needs from its engine; the supervisor in production.
pub(crate) trait Running {
    fn run_until(&mut self, stop: &Receiver<()>, emit: &mut dyn FnMut(&str, &Notice)) -> ExitCode;
}

impl Running for Supervisor {
    fn run_until(&mut self, stop: &Receiver<()>, emit: &mut dyn FnMut(&str, &Notice)) -> ExitCode {
        self.run(stop, emit)
    }
}

pub(crate) enum Started {
    /// Up: `ready` is reported, then the loop runs. The text is the startup log line.
    Running(Box<dyn Running>, String),
    /// Finished during startup with this code (`--no-stay`).
    Done(ExitCode),
}

type Emit<'a> = &'a mut dyn FnMut(&str, &Notice);

/// Runs one mode on its own MTA thread and joins it; a panic becomes exit code 1.
pub(crate) fn drive<F>(ctx: Ctx, json: bool, start: F) -> i32
where
    F: FnOnce(&Ctx, Emit) -> Result<Started> + Send + 'static,
{
    let (stop_tx, stop_rx) = bounded::<()>(1);
    ctx.stop.on_stop(move || {
        let _ = stop_tx.try_send(());
    });

    let worker_ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("bluesink-sink".into())
        .spawn(move || {
            let ctx = worker_ctx;
            let _apartment = match winrt::init_mta() {
                Ok(a) => a,
                Err(e) => return report_error(&ctx, json, &e),
            };
            let emit_ctx = ctx.clone();
            let mut emit = move |name: &str, n: &Notice| emit_notice(&emit_ctx, json, name, n);
            match start(&ctx, &mut emit) {
                Err(e) => report_error(&ctx, json, &e),
                Ok(Started::Done(code)) => code.code(),
                Ok(Started::Running(mut engine, line)) => {
                    if !ctx.stop.is_stopped() {
                        if !json {
                            ctx.err(&line);
                        }
                        ctx.ready("");
                    }
                    let code = engine.run_until(&stop_rx, &mut emit);
                    drop(engine);
                    code.code()
                }
            }
        });
    let handle = match spawned {
        Ok(h) => h,
        Err(e) => {
            ctx.err(&format!("error: could not start the sink thread: {e}"));
            return ExitCode::Generic.code();
        }
    };
    match handle.join() {
        Ok(code) => code,
        Err(p) => {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            ctx.err(&format!("error: sink thread panicked: {msg}"));
            ExitCode::Generic.code()
        }
    }
}

fn report_error(ctx: &Ctx, json: bool, e: &Error) -> i32 {
    let ev = StreamEvent::Error {
        device: None,
        message: e.to_string(),
        ts: timestamp::now_rfc3339(),
    };
    ctx.event(EVENT_KIND, &ev.to_ndjson());
    if !json {
        ctx.err(&format!("error: {e}"));
    }
    e.exit_code().code()
}

/// Every notice becomes an event; without `json` also a human log line.
fn emit_notice(ctx: &Ctx, json: bool, name: &str, n: &Notice) {
    let ts = timestamp::now_rfc3339();
    if !json {
        let short = &ts[11..19]; // HH:MM:SS
        match n {
            Notice::Opened => ctx.out(&format!("[{short}] {name}: stream Opened")),
            Notice::Closed => ctx.out(&format!("[{short}] {name}: stream Closed")),
            Notice::Listening => ctx.out(&format!("[{short}] {name}: listening")),
            Notice::Opening => ctx.out(&format!("[{short}] {name}: opening the stream")),
            Notice::OpenFailed(m) => ctx.out(&format!("[{short}] {name}: not opened; {m}")),
            Notice::Idle => ctx.out(&format!("[{short}] {name}: idle")),
            Notice::Faulted(m) => ctx.err(&format!("[{short}] {name}: fault; {m}")),
        }
    }
    let state = |s: &str| StreamEvent::State {
        device: name.into(),
        state: s.into(),
        ts: ts.clone(),
    };
    let ev = match n {
        Notice::Opened => state("Opened"),
        Notice::Closed => state("Closed"),
        Notice::Listening => state("Listening"),
        Notice::Opening => state("Opening"),
        Notice::OpenFailed(m) => StreamEvent::Error {
            device: Some(name.into()),
            message: m.clone(),
            ts: ts.clone(),
        },
        Notice::Idle => state("Idle"),
        Notice::Faulted(m) => StreamEvent::Error {
            device: Some(name.into()),
            message: m.clone(),
            ts: ts.clone(),
        },
    };
    ctx.event(EVENT_KIND, &ev.to_ndjson());
    let (st, detail) = row_status(n);
    emit_status(ctx, Some(name), st, &detail);
}

/// The row's state for a notice.
pub fn row_status(n: &Notice) -> (&'static str, String) {
    match n {
        Notice::Listening | Notice::Closed => ("waiting", String::new()),
        Notice::Opening => ("connecting", String::new()),
        Notice::OpenFailed(m) => ("waiting", m.clone()),
        Notice::Opened => ("connected", String::new()),
        Notice::Idle => ("off", String::new()),
        Notice::Faulted(m) => ("error", m.clone()),
    }
}

fn emit_status(ctx: &Ctx, device: Option<&str>, state: &str, detail: &str) {
    let v = serde_json::json!({ "device": device, "state": state, "detail": detail });
    ctx.event(STATUS_KIND, &v.to_string());
}

/// Runs a one-shot on a fresh MTA thread so the caller's apartment does not matter.
fn on_mta<T, F>(f: F) -> std::result::Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    std::thread::Builder::new()
        .name("bluesink-call".into())
        .spawn(move || {
            let _apartment = winrt::init_mta()?;
            f()
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "bluesink worker panicked".to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use tetherly_windows::{Host, Stream};

    #[derive(Default)]
    struct Capture {
        lines: Mutex<Vec<String>>,
    }

    impl Host for Capture {
        fn log(&self, s: Stream, line: &str) {
            let tag = if s == Stream::Out { "out" } else { "err" };
            self.lines.lock().unwrap().push(format!("{tag} {line}"));
        }
        fn ready(&self, detail: &str) {
            self.lines.lock().unwrap().push(format!("ready {detail}").trim_end().to_string());
        }
        fn event(&self, kind: &str, json: &str) {
            self.lines.lock().unwrap().push(format!("event {kind} {json}"));
        }
    }

    impl Capture {
        fn has(&self, prefix: &str) -> bool {
            self.lines.lock().unwrap().iter().any(|l| l.starts_with(prefix))
        }
        fn wait_for(&self, prefix: &str) -> bool {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                if self.has(prefix) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    /// Stands in for the supervisor: reports one state change, then waits for stop.
    struct Fake {
        closed: Arc<Mutex<u32>>,
    }

    impl Running for Fake {
        fn run_until(&mut self, stop: &Receiver<()>, emit: &mut dyn FnMut(&str, &Notice)) -> ExitCode {
            emit("Phone", &Notice::Opened);
            let _ = stop.recv();
            *self.closed.lock().unwrap() += 1;
            ExitCode::Interrupted
        }
    }

    fn start_fake(json: bool, closed: Arc<Mutex<u32>>) -> (Arc<Capture>, tetherly_windows::Controller, std::thread::JoinHandle<i32>) {
        let cap = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(cap.clone());
        let h = std::thread::spawn(move || {
            drive(ctx, json, move |_ctx, emit| {
                emit("Phone", &Notice::Listening);
                Ok(Started::Running(Box::new(Fake { closed }), "listening on 1 device(s); Ctrl-C to stop".into()))
            })
        });
        (cap, ctl, h)
    }

    #[test]
    fn start_ready_stop_start_again() {
        let closed = Arc::new(Mutex::new(0));
        for round in 1..=2 {
            let (cap, ctl, h) = start_fake(false, closed.clone());
            assert!(cap.wait_for("ready"), "round {round}: no ready");
            assert!(cap.wait_for("event sink {\"event\":\"state\",\"device\":\"Phone\",\"state\":\"Opened\""));
            assert!(cap.has("out ["), "human lines when json is off");
            ctl.stop.stop();
            assert_eq!(h.join().unwrap(), 130);
            assert_eq!(*closed.lock().unwrap(), round);
        }
    }

    #[test]
    fn json_mode_sends_events_only() {
        let (cap, ctl, h) = start_fake(true, Arc::new(Mutex::new(0)));
        assert!(cap.wait_for("ready"));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 130);
        assert!(!cap.has("out "));
        assert!(!cap.has("err "));
        assert!(cap.has("event sink {\"event\":\"state\""));
    }

    #[test]
    fn stop_during_startup_skips_ready() {
        let cap = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(cap.clone());
        let started = Arc::new(std::sync::Barrier::new(2));
        let s2 = started.clone();
        let h = std::thread::spawn(move || {
            drive(ctx, false, move |ctx, _emit| {
                s2.wait();
                // Stands in for a pending open that a stop cancels.
                ctx.stop.wait(Duration::from_secs(5));
                Err(Error::Interrupted)
            })
        });
        started.wait();
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 130);
        assert!(!cap.has("ready"));
    }

    #[test]
    fn startup_error_returns_its_exit_code() {
        let cap = Arc::new(Capture::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let code = drive(ctx, false, |_ctx, _emit| Err(Error::RadioOff));
        assert_eq!(code, 8);
        assert!(cap.has("err error: bluetooth radio is off"));
        assert!(cap.has("event sink {\"event\":\"error\""));
        assert!(!cap.has("ready"));
    }

    #[test]
    fn notices_map_to_row_states() {
        assert_eq!(row_status(&Notice::Opened).0, "connected");
        assert_eq!(row_status(&Notice::Opening).0, "connecting");
        assert_eq!(row_status(&Notice::Listening).0, "waiting");
        assert_eq!(row_status(&Notice::OpenFailed("x".into())), ("waiting", "x".to_string()));
        assert_eq!(row_status(&Notice::Faulted("y".into())).0, "error");
    }

    #[test]
    fn notices_also_send_row_status() {
        let (cap, ctl, h) = start_fake(true, Arc::new(Mutex::new(0)));
        assert!(cap.wait_for("event status {\"detail\":\"\",\"device\":\"Phone\",\"state\":\"connected\"}"));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 130);
    }

    #[test]
    fn worker_panic_is_an_error_not_a_hang() {
        let cap = Arc::new(Capture::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let code = drive(ctx, false, |_ctx, _emit| -> Result<Started> { panic!("boom") });
        assert_eq!(code, 1);
        assert!(cap.has("err error: sink thread panicked: boom"));
    }

    #[test]
    fn defaults_fix_the_known_gaps() {
        let o = Options::default();
        assert_eq!(o.open_timeout, Some(Duration::from_secs(20)));
        assert!(o.require_radio && !o.json);
        // an iPhone never opens the stream itself: the PC must, for one phone
        assert!(o.pc_opens && o.one_phone);
        // reopening after the phone closed it would take the audio back from the user's choice
        assert!(!o.auto_reconnect);
        let c = ConnectOptions::default();
        assert_eq!(c.retry_delay, Duration::from_secs(2));
    }

    #[test]
    fn from_args_parses_listen_and_connect() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = Options::from_args(&a(&["--headless", "name:iPhone", "--no-reconnect", "--timeout", "7"])).unwrap();
        assert_eq!(o.selectors, vec!["name:iPhone".to_string()]);
        assert!(!o.auto_reconnect);
        assert_eq!(o.open_timeout, Some(Duration::from_secs(7)));
        assert!(!o.pc_opens && !o.one_phone, "the exe's listen only waits");
        let c = ConnectOptions::from_args(&a(&["name:iPhone", "--retry", "3", "--json"])).unwrap();
        assert_eq!((c.selector.as_str(), c.retry, c.json), ("name:iPhone", 3, true));
        assert!(Options::from_args(&a(&["--bogus"])).is_err());
    }
}
