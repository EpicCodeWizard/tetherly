//! In-process API: the built-in hands-free console as a library call, driven by
//! typed [`Command`]s or by text lines from the `Ctx`.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tetherly_windows::Ctx;

use crate::builtin::BuiltinBackend;
use crate::command::{self, Context};
use crate::prompt::{Phase, PromptState};

pub use crate::command::RhAction;

/// Another `run` is active in this process (the console state is per process).
pub const EXIT_ALREADY_RUNNING: i32 = 3;
/// A worker panicked; the run was torn down.
pub const EXIT_INTERNAL: i32 = 1;

const POLL: Duration = Duration::from_millis(50);

/// Long-running console options.
#[derive(Clone, Debug)]
pub struct Options {
    /// Phone to connect to (`--device`); ignored by the RFCOMM backend.
    pub device: Option<String>,
    /// Echo the raw AG AT stream (`<< ...`).
    pub at_echo: bool,
    /// Hang up an active or ringing call when stopped through `ctx.stop`.
    pub hangup_on_stop: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            device: None,
            at_echo: true,
            hangup_on_stop: false,
        }
    }
}

impl Options {
    /// Options from an `hfpcli` console command line, without the program name.
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        use clap::Parser;
        let argv = std::iter::once("hfpcli".to_string()).chain(args.iter().cloned());
        let cli = crate::cli::Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
        match cli.command {
            None | Some(crate::cli::TopSub::Dial { .. }) => {}
            Some(other) => return Err(format!("not a console command: {other:?}")),
        }
        Ok(Options {
            device: cli.device,
            ..Options::default()
        })
    }
}

/// Every console command, typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Connect(Option<String>),
    Disconnect,
    Status,
    Dial(String),
    DialLast,
    Answer,
    Reject,
    Hangup(Option<u8>),
    Hold,
    Resume,
    Swap,
    AcceptWaiting,
    RejectWaiting,
    EndAndAccept,
    Merge,
    TransferCalls,
    Private(u8),
    Rh(RhAction),
    Dtmf(String),
    Calls,
    At(String),
    AtEcho(bool),
    /// One console line, parsed with the live call state; `quit` hangs up and ends.
    Line(String),
}

impl From<Command> for command::Command {
    fn from(c: Command) -> Self {
        use command::Command as C;
        match c {
            Command::Connect(d) => C::Connect(d),
            Command::Disconnect => C::Disconnect,
            Command::Status => C::Status,
            Command::Dial(n) => C::Dial(crate::number::normalize(&n)),
            Command::DialLast => C::DialLast,
            Command::Answer => C::Answer,
            Command::Reject => C::Reject,
            Command::Hangup(i) => C::Hangup(i.map(u32::from)),
            Command::Hold => C::Hold,
            Command::Resume => C::Resume,
            Command::Swap => C::Swap,
            Command::AcceptWaiting => C::AcceptWaiting,
            Command::RejectWaiting => C::RejectWaiting,
            Command::EndAndAccept => C::EndAndAccept,
            Command::Merge => C::Merge,
            Command::TransferCalls => C::TransferCalls,
            Command::Private(i) => C::Private(u32::from(i)),
            Command::Rh(a) => C::Rh(a),
            Command::Dtmf(d) => C::Dtmf(d),
            Command::Calls => C::Calls,
            Command::At(raw) => C::At(raw),
            Command::AtEcho(true) => C::Log(command::LogArg::AtOn),
            Command::AtEcho(false) => C::Log(command::LogArg::AtOff),
            Command::Line(l) => command::parse(&l, Context::default()).unwrap_or(C::Empty),
        }
    }
}

/// [`run_with`] with no typed commands (text lines from the `Ctx` still work).
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let (tx, rx) = std::sync::mpsc::channel();
    let code = run_with(opts, ctx, rx);
    drop(tx);
    code
}

/// Runs until `ctx.stop`, a `quit` line, or all senders drop (queued commands run first).
/// Returns 0, [`EXIT_ALREADY_RUNNING`] or [`EXIT_INTERNAL`].
pub fn run_with(opts: Options, ctx: Ctx, commands: Receiver<Command>) -> i32 {
    #[cfg(all(windows, feature = "builtin"))]
    {
        let _apartment = crate::builtin::winrt::Apartment::mta_or_unowned();
        let backend = crate::builtin::bthf::BtHfBackend::new();
        run_with_backend(opts, ctx, commands, backend)
    }
    #[cfg(not(all(windows, feature = "builtin")))]
    {
        run_with_backend(
            opts,
            ctx,
            commands,
            crate::builtin::NullBuiltinBackend::new(),
        )
    }
}

static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// [`run_with`] over any backend (tests use the simulated one).
pub fn run_with_backend<B: BuiltinBackend>(
    opts: Options,
    ctx: Ctx,
    commands: Receiver<Command>,
    backend: B,
) -> i32 {
    if RUNNING.swap(true, Ordering::SeqCst) {
        ctx.err("hfpcli is already running in this process.");
        return EXIT_ALREADY_RUNNING;
    }
    let _running = RunningGuard;
    let _sink = crate::out::set(ctx.clone());
    if let Some(interrupt) = backend.interrupter() {
        ctx.stop.on_stop(interrupt);
    }
    let body_ctx = ctx.clone();
    match std::panic::catch_unwind(AssertUnwindSafe(move || {
        console(&opts, &body_ctx, &commands, backend)
    })) {
        Ok(code) => code,
        Err(_) => {
            ctx.err("hfpcli: internal error, call control stopped.");
            EXIT_INTERNAL
        }
    }
}

fn console<B: BuiltinBackend>(
    opts: &Options,
    ctx: &Ctx,
    commands: &Receiver<Command>,
    mut backend: B,
) -> i32 {
    ctx.out(
        "hfpcli: built-in Bluetooth. Connecting…\n\
         Type 'help' for commands, 'quit' to exit.",
    );
    if !opts.at_echo {
        let _ = backend.handle(command::Command::Log(command::LogArg::AtOff));
    }
    // shared with the backend's thread, which reports its own changes at once; every check
    // reads the state under this lock, so an older state never goes out after a newer one
    let state = Arc::new(Mutex::new(Tracker::default()));
    let check = |backend: &B| state.lock().unwrap_or_else(|e| e.into_inner()).check(ctx, &backend.prompt());
    if let Some(read) = backend.prompt_reader() {
        let (state, ctx) = (state.clone(), ctx.clone());
        backend.on_change(Arc::new(move || {
            let mut t = state.lock().unwrap_or_else(|e| e.into_inner());
            t.check(&ctx, &read());
        }));
    }
    if !ctx.stop.is_stopped() {
        for l in backend.connect(opts.device.as_deref()) {
            ctx.out(&l);
        }
        check(&backend);
    }

    let mut quit = false;
    while !ctx.stop.is_stopped() && !quit {
        match commands.recv_timeout(POLL) {
            Ok(Command::Line(line)) => text_line(ctx, &mut backend, &line),
            Ok(c) => exec(ctx, &mut backend, c.into()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        quit = backend.should_quit();
        while !quit {
            let Some(line) = ctx.recv_line(Duration::ZERO) else {
                break;
            };
            text_line(ctx, &mut backend, &line);
            check(&backend);
            quit = backend.should_quit();
        }
        check(&backend);
    }

    if !quit && opts.hangup_on_stop && call_up(&backend.prompt()) {
        exec(ctx, &mut backend, command::Command::Hangup(None));
    }
    drop(backend);
    state.lock().unwrap_or_else(|e| e.into_inner()).ended(ctx);
    0
}

fn call_up(p: &PromptState) -> bool {
    matches!(p.phase, Phase::InCall | Phase::Ringing)
}

fn exec<B: BuiltinBackend>(ctx: &Ctx, backend: &mut B, cmd: command::Command) {
    for l in backend.handle(cmd) {
        ctx.out(&l);
    }
}

fn text_line<B: BuiltinBackend>(ctx: &Ctx, backend: &mut B, line: &str) {
    let pctx = Context {
        call_active: backend.call_active(),
    };
    match command::parse(line, pctx) {
        Ok(cmd) => exec(ctx, backend, cmd),
        Err(e) => ctx.out(&e),
    }
}

/// Sends `ready` once the SLC is first up and a `call` event on every change.
#[derive(Default)]
struct Tracker {
    ready: bool,
    last: Option<(Phase, Option<String>, usize)>,
}

impl Tracker {
    fn check(&mut self, ctx: &Ctx, p: &PromptState) {
        if !self.ready && p.phase != Phase::Disconnected {
            self.ready = true;
            ctx.ready("");
        }
        let now = (p.phase, p.ringing_number.clone(), p.held);
        if self.last.as_ref() != Some(&now) {
            ctx.event("call", &call_json(p));
            self.last = Some(now);
        }
    }

    fn ended(&mut self, ctx: &Ctx) {
        if matches!(&self.last, Some((phase, ..)) if *phase != Phase::Disconnected) {
            ctx.event("call", &call_json(&PromptState::default()));
        }
    }
}

/// `{"phase":..,"number":..,"held":..}` for one prompt state.
pub fn call_json(p: &PromptState) -> String {
    let phase = match p.phase {
        Phase::Disconnected => "disconnected",
        Phase::Connecting => "connecting",
        Phase::Idle => "idle",
        Phase::Ringing => "ringing",
        Phase::InCall => "in-call",
    };
    let name = p.ringing_number.as_deref().and_then(|n| CALLER_NAME.get().and_then(|f| f(n)));
    serde_json::json!({
        "phase": phase,
        "number": p.ringing_number,
        "name": name,
        "held": p.held,
    })
    .to_string()
}

static CALLER_NAME: std::sync::OnceLock<fn(&str) -> Option<String>> = std::sync::OnceLock::new();

/// How a caller's number becomes a name in `call` events (the host passes the contacts
/// lookup; this crate does not depend on contacts).
pub fn set_caller_name(f: fn(&str) -> Option<String>) {
    let _ = CALLER_NAME.set(f);
}

/// The pairing steps `hfpcli pair` prints (pairing is done by Windows).
pub fn pair_guide() -> String {
    "Pairing (built-in mode) is done by Windows:\n\
     1. Open Settings > Bluetooth & devices > Add device > Bluetooth.\n\
     2. Select your iPhone and confirm the 6-digit code on both screens.\n\
     3. On the paired device, enable phone/hands-free access if prompted.\n\
     Then run `hfpcli` (no arguments) to connect and control calls."
        .to_string()
}

/// The line `hfpcli status` prints.
pub fn status() -> Result<String, String> {
    Ok(if crate::builtin::available() {
        "built-in stack available; connect and query PhoneLine for live status.".to_string()
    } else {
        "built-in status is available on a Windows `--features builtin` build. \
         This build reports capabilities only (see `hfpcli --help`)."
            .to_string()
    })
}

/// A paired phone that exposes Hands-Free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// Paired Hands-Free phones (`hfpcli devices`).
pub fn devices() -> Result<Vec<Device>, String> {
    #[cfg(all(windows, feature = "builtin"))]
    {
        let _apartment = crate::builtin::winrt::Apartment::mta_or_unowned();
        crate::builtin::phoneline::list_transport_devices()
            .map(|l| {
                l.into_iter()
                    .map(|(id, name)| Device { id, name })
                    .collect()
            })
            .map_err(|e| e.to_string())
    }
    #[cfg(not(all(windows, feature = "builtin")))]
    Err("listing paired Hands-Free phones needs a Windows `--features builtin` build".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::NullBuiltinBackend;
    use std::sync::{mpsc, Arc, Mutex};
    use tetherly_windows::{Host, Stream};

    // Runs share the per-process RUNNING flag, so these tests take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[derive(Default)]
    struct Cap(Mutex<Vec<String>>);
    impl Host for Cap {
        fn log(&self, _s: Stream, line: &str) {
            self.0.lock().unwrap().push(line.to_string());
        }
        fn ready(&self, d: &str) {
            self.0.lock().unwrap().push(format!("ready{d}"));
        }
        fn event(&self, kind: &str, json: &str) {
            self.0.lock().unwrap().push(format!("{kind} {json}"));
        }
    }
    impl Cap {
        fn has(&self, s: &str) -> bool {
            self.0.lock().unwrap().iter().any(|l| l.contains(s))
        }
        fn wait_for(&self, s: &str) -> bool {
            for _ in 0..200 {
                if self.has(s) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }
    }

    /// Never connects, like a phone that is out of range.
    #[derive(Default)]
    struct Unreachable(NullBuiltinBackend);
    impl BuiltinBackend for Unreachable {
        fn connect(&mut self, _d: Option<&str>) -> Vec<String> {
            vec!["no paired iPhone found".into()]
        }
        fn handle(&mut self, c: command::Command) -> Vec<String> {
            match c {
                command::Command::Connect(d) => self.connect(d.as_deref()),
                other => self.0.handle(other),
            }
        }
        fn prompt(&self) -> PromptState {
            PromptState::default()
        }
        fn should_quit(&self) -> bool {
            self.0.should_quit()
        }
    }

    fn start<B: BuiltinBackend + Send + 'static>(
        opts: Options,
        backend: B,
    ) -> (
        Arc<Cap>,
        tetherly_windows::Controller,
        mpsc::Sender<Command>,
        std::thread::JoinHandle<i32>,
    ) {
        let cap = Arc::new(Cap::default());
        let (ctx, ctl) = Ctx::new(cap.clone());
        let (tx, rx) = mpsc::channel();
        let h = std::thread::spawn(move || run_with_backend(opts, ctx, rx, backend));
        (cap, ctl, tx, h)
    }

    #[test]
    fn start_ready_commands_stop_then_start_again() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for round in 0..2 {
            let (cap, ctl, tx, h) = start(Options::default(), NullBuiltinBackend::new());
            assert!(cap.wait_for("ready"), "round {round}: no ready");
            tx.send(Command::Dial("+1 555 123 4567".into())).unwrap();
            assert!(cap.wait_for(r#""phase":"in-call""#));
            ctl.stop.stop();
            assert_eq!(h.join().unwrap(), 0);
            let lines = cap.0.lock().unwrap().clone();
            assert_eq!(lines.iter().filter(|l| *l == "ready").count(), 1);
            assert!(
                !lines.iter().any(|l| l.contains("PhoneCall.End")),
                "stop must not hang up by default"
            );
            assert!(lines.last().unwrap().contains(r#""phase":"disconnected""#));
        }
    }

    #[test]
    fn hangup_on_stop_ends_the_call() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let opts = Options {
            hangup_on_stop: true,
            ..Options::default()
        };
        let (cap, ctl, tx, h) = start(opts, NullBuiltinBackend::new());
        assert!(cap.wait_for("ready"));
        tx.send(Command::Dial("+15551234567".into())).unwrap();
        assert!(cap.wait_for(r#""phase":"in-call""#));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert!(cap.has("PhoneCall.End"));
    }

    #[test]
    fn text_lines_parse_like_the_console_and_quit_ends_the_run() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cap, ctl, _tx, h) = start(Options::default(), NullBuiltinBackend::new());
        assert!(cap.wait_for("ready"));
        ctl.send_line("answer");
        ctl.send_line("merge");
        ctl.send_line("quit");
        assert_eq!(h.join().unwrap(), 0);
        assert!(cap.has("[PhoneLine] PhoneCall.AcceptIncoming"));
        assert!(cap.has("[RFCOMM-AT] AT+CHLD=3"));
        assert!(cap.has("bye"));
    }

    #[test]
    fn dropping_the_sender_runs_queued_commands_then_stops() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cap, _ctl, tx, h) = start(Options::default(), NullBuiltinBackend::new());
        tx.send(Command::Line("answer".into())).unwrap();
        tx.send(Command::Line("12".into())).unwrap();
        drop(tx);
        assert_eq!(h.join().unwrap(), 0);
        assert!(cap.has("[PhoneLine] PhoneCall.SendDtmfKey"));
        assert!(!cap.has("bye"));
    }

    #[test]
    fn stop_while_waiting_for_the_phone() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cap, ctl, _tx, h) = start(Options::default(), Unreachable::default());
        assert!(cap.wait_for("no paired iPhone found"));
        let t = std::time::Instant::now();
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(!cap.has("ready"));
    }

    #[test]
    fn second_run_in_the_same_process_is_refused() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cap, ctl, _tx, h) = start(Options::default(), NullBuiltinBackend::new());
        assert!(cap.wait_for("ready"));
        let cap2 = Arc::new(Cap::default());
        let (ctx2, _ctl2) = Ctx::new(cap2.clone());
        let (_tx2, rx2) = mpsc::channel();
        let code = run_with_backend(Options::default(), ctx2, rx2, NullBuiltinBackend::new());
        assert_eq!(code, EXIT_ALREADY_RUNNING);
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }

    /// A phone that rings on its own: the state changes on the backend's thread, like the RFCOMM
    /// reader's +CIEV and RING.
    #[derive(Default)]
    struct Rings {
        prompt: Arc<Mutex<PromptState>>,
        changed: Option<Arc<dyn Fn() + Send + Sync>>,
        quit: bool,
    }
    impl BuiltinBackend for Rings {
        fn connect(&mut self, _d: Option<&str>) -> Vec<String> {
            self.prompt.lock().unwrap().phase = Phase::Idle;
            let (prompt, changed) = (self.prompt.clone(), self.changed.clone().expect("on_change before connect"));
            std::thread::Builder::new()
                .name("phone-reader".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(50));
                    {
                        let mut p = prompt.lock().unwrap();
                        p.phase = Phase::Ringing;
                        p.ringing_number = Some("+15551234567".into());
                    }
                    changed();
                })
                .unwrap();
            vec!["connected".into()]
        }
        fn handle(&mut self, c: command::Command) -> Vec<String> {
            if c == command::Command::Quit {
                self.quit = true;
            }
            vec![]
        }
        fn prompt(&self) -> PromptState {
            self.prompt.lock().unwrap().clone()
        }
        fn should_quit(&self) -> bool {
            self.quit
        }
        fn prompt_reader(&self) -> Option<Arc<dyn Fn() -> PromptState + Send + Sync>> {
            let p = self.prompt.clone();
            Some(Arc::new(move || p.lock().unwrap().clone()))
        }
        fn on_change(&mut self, f: Arc<dyn Fn() + Send + Sync>) {
            self.changed = Some(f);
        }
    }

    #[test]
    fn a_ring_goes_out_from_the_backend_thread_without_waiting_for_the_poll() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        #[derive(Default)]
        struct Threads(Mutex<Vec<(String, Option<String>)>>);
        impl Host for Threads {
            fn log(&self, _s: Stream, _l: &str) {}
            fn ready(&self, _d: &str) {}
            fn event(&self, kind: &str, json: &str) {
                let t = std::thread::current().name().map(str::to_string);
                self.0.lock().unwrap().push((format!("{kind} {json}"), t));
            }
        }
        let host = Arc::new(Threads::default());
        let (ctx, ctl) = Ctx::new(host.clone());
        let (_tx, rx) = mpsc::channel();
        let h = std::thread::spawn(move || run_with_backend(Options::default(), ctx, rx, Rings::default()));
        let mut ring = None;
        for _ in 0..500 {
            ring = host.0.lock().unwrap().iter().find(|(e, _)| e.contains(r#""phase":"ringing""#)).cloned();
            if ring.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (event, thread) = ring.expect("the ring was reported");
        assert!(event.contains("+15551234567"));
        assert_eq!(thread.as_deref(), Some("phone-reader"), "sent by the backend's thread, not the poll");
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
        let rings = host.0.lock().unwrap().iter().filter(|(e, _)| e.contains(r#""phase":"ringing""#)).count();
        assert_eq!(rings, 1, "the console's own check does not repeat it");
    }

    #[test]
    fn options_from_args() {
        let o = Options::from_args(&["--headless".into()]).unwrap();
        assert!(o.at_echo && !o.hangup_on_stop);
        assert!(Options::from_args(&["--advertise-audio".into()]).is_err(), "call audio stays on the phone");
        assert!(Options::from_args(&["devices".into()]).is_err());
    }

    #[test]
    fn typed_commands_map_to_console_commands() {
        assert_eq!(
            command::Command::from(Command::Hangup(Some(2))),
            command::Command::Hangup(Some(2))
        );
        assert_eq!(
            command::Command::from(Command::AtEcho(false)),
            command::Command::Log(command::LogArg::AtOff)
        );
    }
}
