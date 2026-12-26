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
    // the background retry, forever: a failed connect or a dropped channel comes back on its own,
    // one attempt at a time, 5 s after a drop and backing off to 30 s while connects fail (each
    // one may page the phone); a kick (the phone back on LE, radio on, Repair) retries at once
    let mut pace = bluetooth::retry::Backoff::default();
    if !ctx.stop.is_stopped() {
        for l in backend.connect(opts.device.as_deref()) {
            ctx.out(&l);
        }
        pace.tried(backend.connected(), std::time::Instant::now());
        check(&backend);
    }

    let mut quit = false;
    // an in-call with no call listed: when it started, and the AT+CLCC retries sent since
    let mut unlisted: Option<(std::time::Instant, u32)> = None;
    while !ctx.stop.is_stopped() && !quit {
        if !backend.connected() && backend.may_retry() && pace.due(std::time::Instant::now()) {
            for l in backend.retry() {
                ctx.out(&l);
            }
            let up = backend.connected();
            pace.tried(up, std::time::Instant::now());
            if !up && pace.fails() > 1 {
                bluetooth::btlog::log(serde_json::json!({ "hfp": "backoff", "fails": pace.fails(), "next_s": pace.wait().as_secs() }));
            }
            check(&backend);
        }
        match commands.recv_timeout(POLL) {
            Ok(Command::Line(line)) => text_line(ctx, &mut backend, &line),
            Ok(c) => {
                let c: command::Command = c.into();
                if let command::Command::Dial(n) = &c {
                    state.lock().unwrap_or_else(|e| e.into_inner()).dialing(n);
                }
                exec(ctx, &mut backend, c)
            }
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
        let p = backend.prompt();
        if p.phase == Phase::InCall && listed_calls(&p) == 0 {
            let (since, sent) = unlisted.get_or_insert((std::time::Instant::now(), 0));
            if clcc_retry_due(since.elapsed(), *sent) {
                *sent += 1;
                backend.refresh_calls();
            }
        } else {
            unlisted = None;
        }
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

/// A call stays on screen this long through a dropped Hands-Free link: the phone keeps the call,
/// and the reconnect's `AT+CIND?` and `AT+CLCC` bring the same call back, so the window neither
/// closes nor restarts its timer. Past this the drop goes out as it is.
pub const CALL_GRACE: Duration = Duration::from_secs(20);

/// Pure: a link-down state is held back (not sent) because a call was up when the link dropped,
/// `lost_for` ago. Only a mid-call drop is held: when the phone had already ended the call
/// (`ended`: its call indicators read 0, see [`PromptState::ending`]) the screen closes at once.
pub fn hold_through_drop(call_was_up: bool, ended: bool, phase: Phase, lost_for: Duration) -> bool {
    call_was_up
        && !ended
        && matches!(phase, Phase::Disconnected | Phase::Connecting)
        && lost_for < CALL_GRACE
}

/// Right after a call ends the phone can raise its call indicator for a moment with nothing on
/// its call list (seen 1.2 s after an end, for 0.5 s). For this long after an end, an in-call
/// with no call listed stays off screen.
pub const REENTRY_WINDOW: Duration = Duration::from_secs(3);
/// An in-call with no call listed asks for the list again this often, up to [`CLCC_RETRY_FOR`].
pub const CLCC_RETRY_EVERY: Duration = Duration::from_millis(400);
pub const CLCC_RETRY_FOR: Duration = Duration::from_secs(2);

/// The two numbers are the same line (trailing digits). An empty or too short number matches
/// nothing.
pub fn same_number(a: &str, b: &str) -> bool {
    use crate::pbap::index::number_key;
    matches!((number_key(a), number_key(b)), (Some(x), Some(y)) if x == y)
}

/// `n` is one of the phone's own numbers.
pub fn is_own_number(n: &str, own: &[String]) -> bool {
    own.iter().any(|o| same_number(n, o))
}

/// Calls on the phone's list with someone else on the other end.
pub fn listed_calls(p: &PromptState) -> usize {
    p.calls.iter().filter(|c| !is_own_number(&c.number, &p.own_numbers)).count()
}

/// Pure: an in-call is kept off screen. Only within [`REENTRY_WINDOW`] of an end (`since_end`)
/// and only while the call list names no other party; past the window it shows as it is.
pub fn hold_reentry(phase: Phase, listed: usize, since_end: Option<Duration>) -> bool {
    phase == Phase::InCall && listed == 0 && since_end.is_some_and(|d| d < REENTRY_WINDOW)
}

/// Pure: the next `AT+CLCC` retry for an in-call with no call listed, `up_for` after it began,
/// `sent` retries so far.
pub fn clcc_retry_due(up_for: Duration, sent: u32) -> bool {
    let at = CLCC_RETRY_EVERY * (sent + 1);
    at <= CLCC_RETRY_FOR && up_for >= at
}

/// Pure: the other party's number as the call screen gets it: the phone's own number is never
/// the other party, so it goes out empty.
pub fn party_number<'a>(n: &'a str, own: &[String]) -> &'a str {
    if is_own_number(n, own) {
        ""
    } else {
        n
    }
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Disconnected => "disconnected",
        Phase::Connecting => "connecting",
        Phase::Idle => "idle",
        Phase::Ringing => "ringing",
        Phase::InCall => "in-call",
    }
}

/// When each call went active (Unix ms), so the call screen's timer counts from the call and
/// not from whenever its name, number or list arrived. Keyed by the phone's call index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallClock {
    lines: std::collections::BTreeMap<u32, u64>,
    /// An active in-call the phone has not listed yet; the first listed call takes this start.
    unlisted: Option<u64>,
}

impl CallClock {
    /// Pure: brings the starts up to date with `p`, `now` being Unix ms.
    pub fn update(&mut self, p: &PromptState, now: u64) {
        use crate::profile::CallState;
        if !call_up(p) {
            *self = CallClock::default();
            return;
        }
        // a call that left the list is over; an empty list mid-call is a gap, not an end
        if !p.calls.is_empty() {
            self.lines.retain(|idx, _| p.calls.iter().any(|c| c.idx == *idx));
        }
        if p.phase == Phase::InCall && p.calls.is_empty() && p.setup == 0 && self.lines.is_empty() {
            self.unlisted.get_or_insert(now);
        }
        for c in &p.calls {
            if matches!(c.state, CallState::Active | CallState::Held) && !self.lines.contains_key(&c.idx) {
                let at = if self.lines.is_empty() { self.unlisted.take().unwrap_or(now) } else { now };
                self.lines.insert(c.idx, at);
            }
        }
        if !self.lines.is_empty() {
            self.unlisted = None;
        }
    }

    pub fn line(&self, idx: u32) -> Option<u64> {
        self.lines.get(&idx).copied()
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Sends `ready` once the SLC is first up and a `call` event on every change.
#[derive(Default)]
struct Tracker {
    ready: bool,
    last: Option<(Phase, Option<String>, usize, u8, Vec<crate::profile::Call>)>,
    clock: CallClock,
    /// The clock as last sent.
    sent_clock: CallClock,
    /// When the link dropped while a call was on screen.
    lost: Option<std::time::Instant>,
    /// The phone had ended the call when the link dropped: no grace.
    lost_after_end: bool,
    /// When the last call left the screen.
    ended_at: Option<std::time::Instant>,
    /// An in-call is being kept off screen (see [`hold_reentry`]); logged once.
    holding: bool,
    /// Names and numbers known before the phone's own lists say them, for the call on screen.
    extras: CallExtras,
    /// A number this PC just dialed, and when; it becomes the outgoing call's number.
    dialed: Option<(String, std::time::Instant)>,
    /// The `call` JSON as last sent: a name arriving on its own goes out too.
    sent_json: String,
}

/// A dial from this PC or an ANCS ringing call this fresh belongs to the call that comes up.
pub const EARLY_FOR: Duration = Duration::from_secs(15);

/// What the call screen can show before the phone's `+CLIP` / `+CLCC` names the party: the
/// caller name iOS showed for the ringing call (ANCS), bound to that call's number once known,
/// and the number this PC dialed. Both last until the call ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallExtras {
    /// (name, number key of the party it names, or None while the ringing number is unknown).
    pub hints: Vec<(String, Option<String>)>,
    pub dialed: Option<String>,
}

impl CallExtras {
    /// Pure: brings these up to date with `p`; `hint` is a fresh ANCS caller name (taken), `dialed`
    /// a fresh dial from this PC (taken).
    pub fn update(&mut self, p: &PromptState, hint: impl FnOnce() -> Option<String>, dialed: impl FnOnce() -> Option<String>) {
        use crate::pbap::index::number_key;
        if !call_up(p) {
            *self = CallExtras::default();
            return;
        }
        if let Some(n) = ringing_party(p) {
            if let Some(name) = hint() {
                self.hints.push((name, None));
            }
            let key = number_key(party_number(n, &p.own_numbers));
            if key.is_some() {
                for h in self.hints.iter_mut().filter(|h| h.1.is_none()) {
                    h.1 = key.clone();
                }
            }
        }
        // an answered call can also be in-call with no list: a dial never names a call that rang
        let rang = !self.hints.is_empty() || p.ringing_number.is_some();
        let outgoing = p.setup >= 2 || (p.phase == Phase::InCall && p.calls.is_empty() && !rang);
        if self.dialed.is_none() && outgoing {
            self.dialed = dialed();
        }
    }

    /// The name a hint gives `number` (`""`: the ringing party whose number is not known yet).
    fn hint_for(&self, number: &str) -> Option<String> {
        use crate::pbap::index::number_key;
        let key = number_key(number);
        self.hints.iter().find(|h| h.1 == key).map(|h| h.0.clone())
    }
}

/// The number of the party ringing this PC's phone (`""` while it is not known), if one is.
fn ringing_party(p: &PromptState) -> Option<&str> {
    use crate::profile::CallState;
    if let Some(c) = p.calls.iter().find(|c| matches!(c.state, CallState::Incoming | CallState::Waiting)) {
        return Some(&c.number);
    }
    (p.phase == Phase::Ringing).then(|| p.ringing_number.as_deref().unwrap_or(""))
}

/// The caller name iOS showed for a ringing call (its ANCS incoming-call title), and when.
static CALLER_HINT: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);

/// ANCS saw a ringing call titled `title` (what the iPhone shows: the contact's name, or the
/// number). A title with no letters is a number, not a name, and is ignored. ANCS reaches the PC
/// before the Hands-Free ring, so the call screen gets the name with the call's first event.
pub fn hint_incoming_caller(title: &str) {
    let t = title.trim();
    if !t.chars().any(char::is_alphabetic) {
        return;
    }
    *CALLER_HINT.lock().unwrap_or_else(|e| e.into_inner()) = Some((t.to_string(), std::time::Instant::now()));
}

fn take_hint() -> Option<String> {
    let (name, at) = CALLER_HINT.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    (at.elapsed() < EARLY_FOR).then_some(name)
}

impl Tracker {
    /// This PC dialed `number`: the outgoing call shows it (and its name) before the phone's list,
    /// which the audio guard's link release delays by about 5 s.
    fn dialing(&mut self, number: &str) {
        if !number.is_empty() {
            self.dialed = Some((number.to_string(), std::time::Instant::now()));
        }
    }

    fn check(&mut self, ctx: &Ctx, p: &PromptState) {
        if !self.ready && p.phase != Phase::Disconnected {
            self.ready = true;
            ctx.ready("");
        }
        let was = self.last.as_ref().map(|l| l.0);
        let call_was_up = matches!(was, Some(Phase::InCall | Phase::Ringing));
        let down = matches!(p.phase, Phase::Disconnected | Phase::Connecting);
        if down && call_was_up {
            let since = match self.lost {
                Some(t) => t,
                None => {
                    self.lost_after_end = p.ending;
                    if p.ending {
                        bluetooth::btlog::log(serde_json::json!({ "svc": "call", "up": false, "note": "the Hands-Free link dropped after the phone ended the call: the call leaves the screen" }));
                    } else {
                        bluetooth::btlog::log(serde_json::json!({ "svc": "call", "up": true, "note": "the Hands-Free link dropped during the call: the call stays on screen", "grace_s": CALL_GRACE.as_secs() }));
                    }
                    *self.lost.insert(std::time::Instant::now())
                }
            };
            if hold_through_drop(call_was_up, self.lost_after_end, p.phase, since.elapsed()) {
                return;
            }
            // the link stays down for the whole call (call audio stays on the phone); the checks
            // between keep seeing the call
            if p.call_seen && !self.lost_after_end {
                return;
            }
            if !self.lost_after_end {
                bluetooth::btlog::log(serde_json::json!({ "svc": "call", "up": false, "note": "the link stayed down past the grace: the call leaves the screen" }));
            }
        } else if !down {
            if let Some(t) = self.lost.take() {
                bluetooth::btlog::log(serde_json::json!({ "svc": "call", "note": "the Hands-Free link is back", "after_ms": t.elapsed().as_millis() as u64, "phase": phase_name(p.phase) }));
            }
        }
        let since_end = self.ended_at.map(|t| t.elapsed());
        if hold_reentry(p.phase, listed_calls(p), since_end) {
            if !self.holding {
                self.holding = true;
                bluetooth::btlog::log(serde_json::json!({
                    "svc": "call", "note": "in-call right after an end with no call listed: kept off screen",
                    "since_end_ms": since_end.map(|d| d.as_millis() as u64), "calls": p.calls.len(),
                }));
            }
            return;
        }
        self.holding = false;
        self.clock.update(p, unix_ms());
        let dialed = &mut self.dialed;
        self.extras.update(p, take_hint, || {
            dialed.take().filter(|(_, at)| at.elapsed() < EARLY_FOR).map(|(n, _)| n)
        });
        let json = call_json_with(p, &self.clock, &self.extras, &caller_name);
        let now = (p.phase, p.ringing_number.clone(), p.held, p.setup, p.calls.clone());
        if self.last.as_ref() != Some(&now) || self.sent_clock != self.clock || self.sent_json != json {
            if call_was_up && !call_up(p) {
                self.ended_at = Some(std::time::Instant::now());
            } else if call_up(p) {
                self.ended_at = None;
            }
            ctx.event("call", &json);
            self.sent_clock = self.clock.clone();
            self.sent_json = json;
            if was != Some(p.phase) {
                bluetooth::btlog::log(serde_json::json!({
                    "svc": "call", "phase": phase_name(p.phase), "was": was.map(phase_name), "calls": p.calls.len(), "held": p.held,
                }));
            }
            self.last = Some(now);
        }
        if down && !call_was_up {
            self.lost = None;
        }
    }

    fn ended(&mut self, ctx: &Ctx) {
        if matches!(&self.last, Some((phase, ..)) if *phase != Phase::Disconnected) {
            ctx.event("call", &call_json(&PromptState::default()));
        }
    }
}

/// [`call_json_at`] with no call starts known.
pub fn call_json(p: &PromptState) -> String {
    call_json_at(p, &CallClock::default())
}

/// `{"phase","number","name","held","setup","canMerge","canSwap","since","calls":[{"idx","dir",
/// "state","mpty","number","name","since"}]}` for one prompt state. `since` is when the call went
/// active (Unix ms), or null; the top-level one is for an in-call the phone has not listed yet.
pub fn call_json_at(p: &PromptState, clock: &CallClock) -> String {
    call_json_with(p, clock, &CallExtras::default(), &caller_name)
}

/// The name for a number: the app's contacts (host lookup), then the phone's PBAP cards.
/// Both are in memory, so the call's first event carries it.
fn caller_name(n: &str) -> Option<String> {
    CALLER_NAME.get().and_then(|f| f(n)).or_else(|| crate::pbap::name_for_number(n))
}

/// [`call_json_at`] with `extras` and the name lookup `resolve`. A party's name: `resolve`, then
/// the phone's `+CLIP` name, then the ANCS caller name; an outgoing call the phone has not listed
/// yet takes the number this PC dialed.
pub fn call_json_with(p: &PromptState, clock: &CallClock, extras: &CallExtras, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    use crate::profile::{CallState, Direction};
    let own = &p.own_numbers;
    let clip = |n: &str| {
        let rn = p.ringing_number.as_deref()?;
        (n.is_empty() || same_number(n, rn)).then(|| p.ringing_name.clone()).flatten()
    };
    let lookup = |n: &str| {
        let found = if n.is_empty() { None } else { resolve(n) };
        found.or_else(|| clip(n)).or_else(|| extras.hint_for(n))
    };
    let dialed = extras.dialed.as_deref().map(|n| party_number(n, own)).filter(|n| !n.is_empty());
    let calls: Vec<serde_json::Value> = p
        .calls
        .iter()
        .map(|c| {
            let mut number = party_number(&c.number, own);
            if number.is_empty() && c.dir == Direction::Outgoing && p.calls.len() == 1 {
                number = dialed.unwrap_or("");
            }
            serde_json::json!({
                "idx": c.idx,
                "dir": if c.dir == Direction::Incoming { "in" } else { "out" },
                "state": match c.state {
                    CallState::Active => "active",
                    CallState::Held => "held",
                    CallState::Dialing => "dialing",
                    CallState::Alerting => "alerting",
                    CallState::Incoming => "incoming",
                    CallState::Waiting => "waiting",
                },
                "mpty": c.multiparty,
                "number": number,
                "name": lookup(number),
                "since": clock.line(c.idx),
            })
        })
        .collect();
    let phase = phase_name(p.phase);
    let mut number = p.ringing_number.as_deref().map(|n| party_number(n, own)).filter(|n| !n.is_empty());
    if number.is_none() && p.phase == Phase::InCall && p.calls.is_empty() {
        number = dialed;
    }
    // a ringing call can be named before its number arrives
    let name = match number {
        Some(n) => lookup(n),
        None if p.phase == Phase::Ringing => lookup(""),
        None => None,
    };
    serde_json::json!({
        "phase": phase,
        "number": number,
        "name": name,
        "held": p.held,
        "setup": p.setup,
        "canMerge": p.can_merge,
        "canSwap": p.can_swap,
        "since": clock.unlisted,
        "calls": calls,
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

    // runs share the per-process RUNNING flag, so these tests take turns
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

    /// Fails its first connects (the channel held), then connects: the console's retry.
    #[derive(Default)]
    struct Flaky {
        tries: Arc<Mutex<u32>>,
        up: bool,
    }
    impl BuiltinBackend for Flaky {
        fn connect(&mut self, _d: Option<&str>) -> Vec<String> {
            let mut t = self.tries.lock().unwrap();
            *t += 1;
            self.up = *t > 1;
            vec![]
        }
        fn handle(&mut self, _c: command::Command) -> Vec<String> {
            vec![]
        }
        fn prompt(&self) -> PromptState {
            PromptState { phase: if self.up { Phase::Idle } else { Phase::Disconnected }, ..PromptState::default() }
        }
        fn should_quit(&self) -> bool {
            false
        }
        fn connected(&self) -> bool {
            self.up
        }
    }

    #[test]
    fn a_failed_connect_is_retried_every_5_s_until_up() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tries = Arc::new(Mutex::new(0));
        let (cap, ctl, _tx, h) = start(Options::default(), Flaky { tries: tries.clone(), up: false });
        let t0 = std::time::Instant::now();
        while *tries.lock().unwrap() < 2 && t0.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(*tries.lock().unwrap(), 2, "retried once");
        assert!(t0.elapsed() >= Duration::from_secs(4), "not before the 5 s retry");
        assert!(cap.wait_for("ready"));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(*tries.lock().unwrap(), 2, "no retry once up");
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }

    #[test]
    fn a_call_survives_a_short_link_drop() {
        let s = Duration::from_secs;
        assert!(hold_through_drop(true, false, Phase::Disconnected, s(0)));
        assert!(hold_through_drop(true, false, Phase::Connecting, s(17)), "the 17 s reconnect of 17 Dec");
        assert!(!hold_through_drop(true, false, Phase::Disconnected, CALL_GRACE), "past the grace it goes out");
        assert!(!hold_through_drop(false, false, Phase::Disconnected, s(0)), "no call: a drop goes out at once");
        assert!(!hold_through_drop(true, false, Phase::Idle, s(0)), "a real end goes out at once");
        assert!(
            !hold_through_drop(true, true, Phase::Disconnected, s(0)),
            "the phone ended the call, then the link dropped: no grace"
        );
    }

    fn clcc(line: &str) -> crate::profile::Call {
        crate::profile::Call::parse_clcc(line).unwrap()
    }

    const OWN: &str = "16505550176";

    #[test]
    fn an_in_call_with_no_call_listed_right_after_an_end_stays_off_screen() {
        let ms = Duration::from_millis;
        // the indicator came back 1.2 s after the end with an empty list
        assert!(hold_reentry(Phase::InCall, 0, Some(ms(1172))));
        assert!(hold_reentry(Phase::InCall, 0, Some(ms(2999))));
        assert!(!hold_reentry(Phase::InCall, 0, Some(REENTRY_WINDOW)), "past the window it shows");
        assert!(!hold_reentry(Phase::InCall, 0, None), "no end before it (the launch case): it shows");
        assert!(!hold_reentry(Phase::InCall, 1, Some(ms(500))), "a listed call shows at once");
        assert!(!hold_reentry(Phase::Ringing, 0, Some(ms(500))));
        assert!(!hold_reentry(Phase::Idle, 0, Some(ms(500))));
    }

    #[test]
    fn a_call_to_the_phones_own_number_is_not_a_listed_call() {
        let own = vec![OWN.to_string()];
        assert!(is_own_number("+1 (650) 555-0176", &own));
        assert!(is_own_number("6505550176", &own));
        assert!(!is_own_number("+14085550169", &own));
        assert!(!is_own_number("", &own), "an empty number is no one");
        assert!(!is_own_number(OWN, &[]), "own number not known yet");
        assert!(!same_number("", ""), "two empty numbers are not the same line");
        let mut p = PromptState { phase: Phase::InCall, own_numbers: own, ..PromptState::default() };
        p.calls = vec![clcc(r#"1,0,0,0,0,"+16505550176",145"#)];
        assert_eq!(listed_calls(&p), 0);
        p.calls.push(clcc(r#"2,0,0,0,0,"+14085550169",145"#));
        assert_eq!(listed_calls(&p), 1);
    }

    #[test]
    fn the_phones_own_number_never_goes_out_as_the_other_party() {
        let own = vec![OWN.to_string()];
        assert_eq!(party_number("+1 650 555 0176", &own), "");
        assert_eq!(party_number("+14085550169", &own), "+14085550169");
        assert_eq!(party_number("", &own), "");
        let p = PromptState {
            phase: Phase::InCall,
            own_numbers: own,
            ringing_number: Some("+16505550176".into()),
            calls: vec![clcc(r#"1,0,0,0,0,"+16505550176",145"#)],
            ..PromptState::default()
        };
        let j: serde_json::Value = serde_json::from_str(&call_json(&p)).unwrap();
        assert!(j["number"].is_null(), "{j}");
        assert!(j["name"].is_null(), "{j}");
        assert_eq!(j["calls"][0]["number"], "", "{j}");
        assert!(j["calls"][0]["name"].is_null(), "{j}");
    }

    #[test]
    fn clcc_retries_run_for_2_s() {
        let ms = Duration::from_millis;
        assert!(!clcc_retry_due(ms(100), 0));
        assert!(clcc_retry_due(ms(400), 0));
        assert!(!clcc_retry_due(ms(500), 1));
        assert!(clcc_retry_due(ms(2000), 4));
        assert!(!clcc_retry_due(ms(5000), 5), "no more past 2 s");
        let sent = (0..200).map(|i| ms(i * 50)).fold(0, |n, t| n + u32::from(clcc_retry_due(t, n)));
        assert_eq!(sent, 5);
    }

    #[test]
    fn a_calls_start_survives_its_number_arriving_hold_and_a_list_gap() {
        let mut k = CallClock::default();
        let mut p = PromptState { phase: Phase::InCall, ..PromptState::default() };
        // the indicator first, no list yet
        k.update(&p, 1000);
        assert_eq!(k.unlisted, Some(1000));
        // the list arrives with the number: the call keeps its start
        p.calls = vec![clcc(r#"1,1,0,0,0,"+14085550169",129"#)];
        k.update(&p, 3000);
        assert_eq!(k.line(1), Some(1000));
        assert_eq!(k.unlisted, None);
        let j: serde_json::Value = serde_json::from_str(&call_json_at(&p, &k)).unwrap();
        assert_eq!(j["calls"][0]["since"], 1000, "{j}");
        // an empty list mid-call keeps it
        let listed = p.calls.clone();
        p.calls.clear();
        k.update(&p, 4000);
        assert_eq!(k.line(1), Some(1000));
        p.calls = listed;
        // held, then a second call answered: the first keeps its start, the second starts now
        p.calls[0] = clcc(r#"1,1,1,0,0,"+14085550169",129"#);
        p.calls.push(clcc(r#"2,1,0,0,0,"+14085550100",129"#));
        k.update(&p, 9000);
        assert_eq!((k.line(1), k.line(2)), (Some(1000), Some(9000)));
        // the first ends
        p.calls.remove(0);
        k.update(&p, 10_000);
        assert_eq!((k.line(1), k.line(2)), (None, Some(9000)));
        // all over
        k.update(&PromptState { phase: Phase::Idle, ..PromptState::default() }, 11_000);
        assert_eq!(k, CallClock::default());
    }

    #[test]
    fn a_ringing_or_dialing_call_has_no_start_until_it_is_active() {
        let mut k = CallClock::default();
        let mut p = PromptState { phase: Phase::Ringing, calls: vec![clcc(r#"1,1,4,0,0,"+14085550169",129"#)], ..PromptState::default() };
        k.update(&p, 1000);
        assert_eq!((k.line(1), k.unlisted), (None, None));
        p.phase = Phase::InCall;
        p.calls = vec![clcc(r#"1,1,0,0,0,"+14085550169",129"#)];
        k.update(&p, 5000);
        assert_eq!(k.line(1), Some(5000));
        let mut d = CallClock::default();
        let dialing = PromptState { phase: Phase::InCall, setup: 2, ..PromptState::default() };
        d.update(&dialing, 1000);
        assert_eq!(d.unlisted, None, "dialing is not talking");
    }

    /// A call ends, the indicator flips back for 0.5 s with nothing listed.
    #[test]
    fn the_phantom_after_an_end_never_reaches_the_window() {
        let cap = Arc::new(Cap::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let mut t = Tracker::default();
        let own = vec![OWN.to_string()];
        let in_call = |calls: Vec<crate::profile::Call>| PromptState {
            phase: Phase::InCall,
            own_numbers: own.clone(),
            calls,
            ..PromptState::default()
        };
        let idle = PromptState { phase: Phase::Idle, own_numbers: own.clone(), ..PromptState::default() };
        let calls = |cap: &Cap| cap.0.lock().unwrap().iter().filter(|l| l.starts_with("call ")).cloned().collect::<Vec<_>>();

        t.check(&ctx, &in_call(vec![clcc(r#"1,0,0,0,0,"+14085550169",129"#)]));
        t.check(&ctx, &idle);
        assert_eq!(calls(&cap).len(), 2);
        // the flip, then the list naming only the phone's own number, then idle again
        t.check(&ctx, &in_call(vec![]));
        t.check(&ctx, &in_call(vec![clcc(r#"1,1,0,0,0,"+16505550176",145"#)]));
        t.check(&ctx, &idle);
        let c = calls(&cap);
        assert_eq!(c.len(), 2, "nothing more went out: {c:?}");
        assert!(!c.iter().any(|l| l.contains(OWN)), "{c:?}");

        // a real call right after the end shows as soon as the list names it
        t.check(&ctx, &in_call(vec![]));
        assert_eq!(calls(&cap).len(), 2);
        t.check(&ctx, &in_call(vec![clcc(r#"1,1,2,0,0,"+14085550169",129"#)]));
        let c = calls(&cap);
        assert_eq!(c.len(), 3);
        assert!(c[2].contains(r#""phase":"in-call""#), "{c:?}");
    }

    /// At launch the phone is already in a call and its list is empty: the call shows.
    #[test]
    fn an_in_call_with_no_list_and_no_end_before_it_shows() {
        let cap = Arc::new(Cap::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let mut t = Tracker::default();
        t.check(&ctx, &PromptState { phase: Phase::InCall, ..PromptState::default() });
        assert!(cap.has(r#""phase":"in-call""#));
    }

    /// The link stays down for the call past the grace, and a check still sees the call: it stays.
    #[test]
    fn a_call_seen_by_the_checks_stays_past_the_grace() {
        let cap = Arc::new(Cap::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let mut t = Tracker::default();
        t.check(&ctx, &PromptState { phase: Phase::InCall, ..PromptState::default() });
        t.lost = Some(std::time::Instant::now() - CALL_GRACE - Duration::from_secs(1));
        t.check(&ctx, &PromptState { phase: Phase::Disconnected, call_seen: true, ..PromptState::default() });
        assert!(!cap.has(r#""phase":"disconnected""#));
        t.check(&ctx, &PromptState { phase: Phase::Disconnected, ..PromptState::default() });
        assert!(cap.has(r#""phase":"disconnected""#));
    }

    /// Up in a call, drops, comes back: no "disconnected" in between.
    #[derive(Default)]
    struct Drops {
        prompt: Arc<Mutex<PromptState>>,
        changed: Option<Arc<dyn Fn() + Send + Sync>>,
        /// The phone ends the call (indicators 0, `AT+CLCC` pending) just before the drop.
        ends_first: bool,
    }
    impl BuiltinBackend for Drops {
        fn connect(&mut self, _d: Option<&str>) -> Vec<String> {
            self.prompt.lock().unwrap().phase = Phase::InCall;
            let (prompt, changed) = (self.prompt.clone(), self.changed.clone().unwrap());
            let ends_first = self.ends_first;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                if ends_first {
                    prompt.lock().unwrap().ending = true;
                    changed();
                }
                prompt.lock().unwrap().phase = Phase::Disconnected;
                changed();
                std::thread::sleep(Duration::from_millis(300));
                prompt.lock().unwrap().phase = Phase::InCall;
                changed();
            });
            vec![]
        }
        fn handle(&mut self, _c: command::Command) -> Vec<String> {
            vec![]
        }
        fn prompt(&self) -> PromptState {
            self.prompt.lock().unwrap().clone()
        }
        fn should_quit(&self) -> bool {
            false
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
    fn a_dropped_link_does_not_close_the_call() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (cap, ctl, _tx, h) = start(Options::default(), Drops::default());
        assert!(cap.wait_for(r#""phase":"in-call""#));
        std::thread::sleep(Duration::from_millis(600));
        let calls: Vec<String> = cap.0.lock().unwrap().iter().filter(|l| l.starts_with("call ")).cloned().collect();
        assert!(!calls.iter().any(|l| l.contains("disconnected")), "{calls:?}");
        assert_eq!(calls.len(), 1, "one in-call event, nothing else: {calls:?}");
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
    }

    #[test]
    fn an_ended_call_closes_at_once_even_if_the_link_drops() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let backend = Drops { ends_first: true, ..Drops::default() };
        let (cap, ctl, _tx, h) = start(Options::default(), backend);
        assert!(cap.wait_for(r#""phase":"in-call""#));
        let t0 = std::time::Instant::now();
        assert!(cap.wait_for(r#""phase":"disconnected""#), "no 20 s grace after a real end");
        assert!(t0.elapsed() < Duration::from_secs(2));
        ctl.stop.stop();
        assert_eq!(h.join().unwrap(), 0);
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

    fn names(n: &str) -> Option<String> {
        same_number(n, "+1 (408) 555-0169").then(|| "Anna Bell".to_string())
    }

    fn json(p: &PromptState, x: &CallExtras) -> serde_json::Value {
        serde_json::from_str(&call_json_with(p, &CallClock::default(), x, &names)).unwrap()
    }

    #[test]
    fn the_first_ring_event_carries_the_contact_name() {
        let p = PromptState { phase: Phase::Ringing, ringing_number: Some("4085550169".into()), ..PromptState::default() };
        let j = json(&p, &CallExtras::default());
        assert_eq!(j["name"], "Anna Bell", "{j}");
        let p = PromptState { phase: Phase::InCall, calls: vec![clcc(r#"1,1,4,0,0,"+14085550169",145"#)], ..PromptState::default() };
        assert_eq!(json(&p, &CallExtras::default())["calls"][0]["name"], "Anna Bell");
    }

    #[test]
    fn the_phones_clip_name_names_a_caller_the_contacts_lack() {
        let p = PromptState {
            phase: Phase::Ringing,
            ringing_number: Some("+447700900123".into()),
            ringing_name: Some("Carl Dunn".into()),
            ..PromptState::default()
        };
        assert_eq!(json(&p, &CallExtras::default())["name"], "Carl Dunn");
        // the list's line for the same number keeps it
        let p = PromptState { calls: vec![clcc(r#"1,1,4,0,0,"07700 900123",129"#)], ..p };
        assert_eq!(json(&p, &CallExtras::default())["calls"][0]["name"], "Carl Dunn");
        // a contact wins over it
        let p = PromptState { ringing_number: Some("4085550169".into()), calls: vec![], ..p };
        assert_eq!(json(&p, &CallExtras::default())["name"], "Anna Bell");
    }

    #[test]
    fn the_ancs_name_shows_before_the_number_and_stays_through_the_call() {
        let mut x = CallExtras::default();
        // ANCS came first: ringing, no number yet
        let mut p = PromptState { phase: Phase::Ringing, setup: 1, ..PromptState::default() };
        x.update(&p, || Some("Eve Adams".into()), || None);
        assert_eq!(json(&p, &x)["name"], "Eve Adams");
        // the number arrives: the hint binds to it
        p.ringing_number = Some("+1 212 555 0100".into());
        x.update(&p, || None, || None);
        assert_eq!(x.hints, vec![("Eve Adams".to_string(), Some("125550100".to_string()))]);
        assert_eq!(json(&p, &x)["name"], "Eve Adams");
        // answered: the line keeps the name, the ANCS notification is gone
        let p = PromptState { phase: Phase::InCall, calls: vec![clcc(r#"1,1,0,0,0,"2125550100",129"#)], ..PromptState::default() };
        x.update(&p, || None, || panic!("an answered call takes no dial"));
        let j = json(&p, &x);
        assert_eq!(j["calls"][0]["name"], "Eve Adams", "{j}");
        // another party on the line is not named by it
        let p2 = PromptState { calls: vec![clcc(r#"1,0,0,0,0,"3105550111",129"#)], ..p.clone() };
        assert!(json(&p2, &x)["calls"][0]["name"].is_null());
        // the call ends: gone
        x.update(&PromptState { phase: Phase::Idle, ..PromptState::default() }, || None, || None);
        assert_eq!(x, CallExtras::default());
    }

    #[test]
    fn a_number_dialed_here_names_the_outgoing_call_before_the_list() {
        let mut x = CallExtras::default();
        // callsetup 2, the AT+CLCC reply lost to the link release: no list
        let p = PromptState { phase: Phase::InCall, setup: 2, ..PromptState::default() };
        x.update(&p, || None, || Some("(408) 555-0169".into()));
        let j = json(&p, &x);
        assert_eq!(j["number"], "(408) 555-0169", "{j}");
        assert_eq!(j["name"], "Anna Bell", "{j}");
        // the list without a number keeps it; with one it is the phone's
        let p = PromptState { calls: vec![clcc(r#"1,0,3,0,0"#)], ..p };
        assert_eq!(json(&p, &x)["calls"][0]["number"], "(408) 555-0169");
        let p = PromptState { calls: vec![clcc(r#"1,0,3,0,0,"+13105550111",145"#)], ..p };
        let j = json(&p, &x);
        assert_eq!(j["calls"][0]["number"], "+13105550111", "{j}");
        assert!(j["calls"][0]["name"].is_null(), "{j}");
        // a call that rang never takes a dial
        let mut x = CallExtras::default();
        let p = PromptState { phase: Phase::InCall, ringing_number: Some("2125550100".into()), ..PromptState::default() };
        x.update(&p, || None, || panic!("no dial for a call that rang"));
        assert_eq!(x.dialed, None);
    }

    #[test]
    fn a_name_arriving_after_the_ring_goes_out_at_the_next_check() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let cap = Arc::new(Cap::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let calls = |cap: &Cap| cap.0.lock().unwrap().iter().filter(|l| l.starts_with("call ")).cloned().collect::<Vec<_>>();
        let mut t = Tracker::default();
        let p = PromptState { phase: Phase::Ringing, setup: 1, ringing_number: Some("+15550101234".into()), ..PromptState::default() };
        *CALLER_HINT.lock().unwrap() = None;
        t.check(&ctx, &p);
        assert_eq!(calls(&cap).len(), 1);
        // a number for a title is not a name
        hint_incoming_caller("+1 (555) 010-1234");
        t.check(&ctx, &p);
        assert_eq!(calls(&cap).len(), 1);
        hint_incoming_caller("Ivy Moss");
        t.check(&ctx, &p);
        let c = calls(&cap);
        assert_eq!(c.len(), 2, "{c:?}");
        assert!(c[1].contains(r#""name":"Ivy Moss""#), "{c:?}");
        // nothing new: nothing more
        t.check(&ctx, &p);
        assert_eq!(calls(&cap).len(), 2);
        // a stale hint names no later call
        t.check(&ctx, &PromptState { phase: Phase::Idle, ..PromptState::default() });
        *CALLER_HINT.lock().unwrap() = Some(("Old".into(), std::time::Instant::now() - EARLY_FOR));
        t.check(&ctx, &p);
        assert!(!calls(&cap).last().unwrap().contains("Old"));
    }

    #[test]
    fn a_dial_from_this_pc_goes_out_with_the_first_dialing_event() {
        let cap = Arc::new(Cap::default());
        let (ctx, _ctl) = Ctx::new(cap.clone());
        let mut t = Tracker::default();
        t.check(&ctx, &PromptState { phase: Phase::Idle, ..PromptState::default() });
        t.dialing("+15550104321");
        t.check(&ctx, &PromptState { phase: Phase::InCall, setup: 2, ..PromptState::default() });
        assert!(cap.has(r#""number":"+15550104321""#));
    }
}
