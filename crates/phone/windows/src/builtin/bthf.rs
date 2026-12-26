//! Interactive HFP HF backend over a raw `AF_BTH` RFCOMM socket: runs the
//! `hfp-profile` SLC, maps console commands to AT, and a reader thread handles
//! unsolicited AG lines. Control only; call audio stays on the phone.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::profile::at::{cmd, command_line, AtLine, AtParser};
use crate::profile::audio;
use crate::profile::cind::{self, Indicators};
use crate::profile::phase;
use crate::profile::slc::{self, Slc, SlcAction, SlcConfig};
use crate::profile::{Call, CallerId, ChldSupport, InBandRing};

use super::btsock::{self, RawSock};
use super::BuiltinBackend;
use crate::command::{Command, RhAction};
use crate::prompt::{Phase, PromptState};

/// A sent command awaiting its final result code.
#[derive(Clone, Copy, Debug)]
struct Pending {
    /// Latency stage; `None` for commands that are not call-control actions.
    name: Option<&'static str>,
    /// Set on `AT+CLCC`: its sequence number.
    clcc: Option<u64>,
    sent: Instant,
}

#[derive(Default)]
struct Shared {
    prompt: PromptState,
    indicators: Indicators,
    chld: ChldSupport,
    in_band_ring: Option<InBandRing>,
    /// On by default: with no audio, the echo is the only sign of an incoming call.
    log_at: bool,
    quit: bool,
    /// Sent commands awaiting a final result code, oldest first (the AG answers in order).
    /// Commands are pipelined: each goes out at once, none waits for the one before.
    pending: VecDeque<Pending>,
    /// `+CLCC` lines of the reply being read; they come in one burst before its OK.
    clcc_buf: Vec<Call>,
    clcc_open: bool,
    /// `AT+CLCC` commands sent so far.
    clcc_seq: u64,
    /// The call phase; an end waits for the AG's call list (see [`phase`]).
    tracker: phase::Tracker,
    /// When the link is released so iOS keeps call audio on the phone (see [`audio`]).
    audio: audio::Guard,
    /// Set when this HF released the link itself, for the reader's drop line.
    released: Option<audio::Why>,
    /// `prompt` holds a call read by a connect that stopped before the SLC (no link): shown
    /// only while the checks keep seeing it (see [`view`]).
    detected: bool,
}

fn ind(i: &Indicators) -> audio::Ind {
    audio::Ind { call: i.call(), setup: i.callsetup(), held: i.callheld() }
}

/// Gives call audio back to the phone: an HF's audio transfer to the AG is releasing its link,
/// as SCO cannot be refused or closed from Windows user mode. No SLC, no audio connection, so iOS
/// keeps the call on the iPhone. The console reconnects after [`audio::RECONNECT_AFTER`]; the
/// call stays on screen through the drop (`api::CALL_GRACE`).
fn release_to_phone(sock: RawSock, sh: &mut Shared, why: audio::Why) {
    sh.released = Some(why);
    if why == audio::Why::CallActive {
        promote_connected(sh, true);
    }
    bluetooth::btlog::log(serde_json::json!({
        "hfp": "audio", "route": "phone", "why": why.as_str(),
        "action": "released the Hands-Free link so call audio stays on the phone",
        "call": sh.indicators.call(), "callsetup": sh.indicators.callsetup(), "callheld": sh.indicators.callheld(),
        "reconnect_ms": audio::RECONNECT_AFTER.as_millis() as u64,
    }));
    crate::out::line(&format!(">> {}: call audio stays on the phone (Hands-Free link released)", why.as_str()));
    btsock::shutdown_raw(sock);
}

/// Latency event feature name.
pub const FEATURE: &str = "phone-calls";

/// Past this many unanswered commands the queue has lost step with the AG.
const MAX_PENDING: usize = 64;

/// Latency stage name, or None for commands that are not call-control actions.
pub fn action_name(cmd: &Command) -> Option<&'static str> {
    Some(match cmd {
        Command::Dial(_) => "dial",
        Command::DialLast => "redial",
        Command::Answer => "answer",
        Command::Reject => "reject",
        Command::Hangup(_) => "hang up",
        Command::Hold => "hold",
        Command::Resume => "resume",
        Command::Swap => "swap",
        Command::AcceptWaiting => "accept waiting",
        Command::RejectWaiting => "reject waiting",
        Command::EndAndAccept => "end and accept",
        Command::Merge => "merge",
        Command::TransferCalls => "transfer",
        Command::Private(_) => "private",
        Command::Rh(_) => "response and hold",
        Command::Dtmf(_) => "dtmf",
        _ => return None,
    })
}

// holds the lock across queue and wire so the reader's own sends cannot slip in between
fn send_tracked(sock: RawSock, shared: &Mutex<Shared>, at: &[u8], name: Option<&'static str>) -> Result<(), String> {
    let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
    send_locked(sock, &mut sh, at, name, false)
}

/// `AT+CLCC`, numbered so a call's end is decided by a list asked for after the change.
fn send_clcc(sock: RawSock, shared: &Mutex<Shared>) -> Result<(), String> {
    let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
    send_locked(sock, &mut sh, &cmd::clcc(), None, true)
}

fn send_locked(sock: RawSock, sh: &mut Shared, at: &[u8], name: Option<&'static str>, clcc: bool) -> Result<(), String> {
    if sh.pending.len() >= MAX_PENDING {
        sh.pending.clear();
    }
    let clcc = clcc.then(|| {
        sh.clcc_seq += 1;
        sh.clcc_seq
    });
    sh.pending.push_back(Pending { name, clcc, sent: Instant::now() });
    let r = btsock::send_raw(sock, at);
    if r.is_err() {
        sh.pending.pop_back();
    }
    r
}

/// The AT lines a console command sends, in order; `None` for commands that send nothing.
/// Each DTMF digit is its own `AT+VTS`, all sent at once in the order typed.
fn at_lines(cmd: &Command) -> Option<Vec<Vec<u8>>> {
    let one = |b: Vec<u8>| Some(vec![b]);
    match cmd {
        Command::Dial(n) => one(cmd::dial(n)),
        Command::DialLast => one(cmd::dial_last()),
        Command::Answer => one(cmd::answer()),
        Command::Reject | Command::Hangup(None) => one(cmd::chup()),
        Command::Hangup(Some(i)) => one(cmd::chld(&format!("1{i}"))),
        // AT+CHLD=2 holds the active call and takes the other (held or waiting) one: hold,
        // resume and swap are the same command
        Command::Hold | Command::Resume | Command::Swap | Command::AcceptWaiting => one(cmd::chld("2")),
        Command::RejectWaiting => one(cmd::chld("0")),
        Command::EndAndAccept => one(cmd::chld("1")),
        Command::Merge => one(cmd::chld("3")),
        Command::TransferCalls => one(cmd::chld("4")),
        Command::Private(i) => one(cmd::chld(&format!("2{i}"))),
        Command::Rh(a) => one(cmd::btrh(match a {
            RhAction::Hold => "0",
            RhAction::Accept => "1",
            RhAction::Reject => "2",
            RhAction::Query => "?",
        })),
        Command::Dtmf(digits) => Some(
            digits
                .chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | 'A'..='D'))
                .map(cmd::vts)
                .collect(),
        ),
        Command::Calls => one(cmd::clcc()),
        // call audio stays on the phone: no codec, Siri, echo or gain lines, even typed
        Command::At(raw) if crate::profile::brsf::blocked_at(raw) => None,
        Command::At(raw) => one(command_line(raw)),
        _ => None,
    }
}

fn final_ok(line: &AtLine) -> Option<bool> {
    match line {
        AtLine::Ok => Some(true),
        AtLine::Error
        | AtLine::CmeError(_)
        | AtLine::NoCarrier
        | AtLine::Busy
        | AtLine::NoAnswer
        | AtLine::Delayed
        | AtLine::Blacklisted => Some(false),
        _ => None,
    }
}

// a final result code answers the oldest pending command; an AT+CLCC's ends its call list
fn on_final_result(sh: &mut Shared, line: &AtLine, now: Instant) -> Option<String> {
    let ok = final_ok(line)?;
    let p = sh.pending.pop_front()?;
    if let Some(seq) = p.clcc {
        let calls = std::mem::take(&mut sh.clcc_buf);
        sh.clcc_open = false;
        if ok {
            sh.prompt.calls = calls.clone();
        }
        if let Some(next) = sh.tracker.on_clcc(seq, &calls, ok) {
            apply_phase(sh, next);
        }
        sh.prompt.ending = sh.tracker.end_pending();
    }
    let name = p.name?;
    let us = now.saturating_duration_since(p.sent).as_micros().min(u64::MAX as u128) as u64;
    let stage = if ok { name.to_string() } else { format!("{name} error") };
    Some(logging::latency::json(
        FEATURE,
        &[logging::latency::Stage::from_samples(&stage, &mut [us])],
    ))
}

pub struct BtHfBackend {
    sock: Option<RawSock>,
    /// Sole closer of the socket, shared with the interrupter so a stop during
    /// connect cannot double close.
    live: Arc<Mutex<Option<RawSock>>>,
    connecting: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// Cleared by the reader when the socket drops.
    alive: Arc<AtomicBool>,
    /// Called by the reader after each line it handled.
    changed: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for BtHfBackend {
    fn default() -> Self {
        BtHfBackend {
            sock: None,
            live: Arc::new(Mutex::new(None)),
            connecting: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Mutex::new(Shared {
                log_at: true,
                ..Shared::default()
            })),
            stop: Arc::new(AtomicBool::new(false)),
            reader: None,
            alive: Arc::new(AtomicBool::new(false)),
            changed: None,
        }
    }
}

impl BtHfBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn send(&self, at: &[u8], name: Option<&'static str>) -> Vec<String> {
        match self.sock {
            Some(s) => match send_tracked(s, &self.shared, at, name) {
                Ok(()) => vec![format!(">> {}", String::from_utf8_lossy(at).trim())],
                Err(e) => vec![format!("send failed: {e}")],
            },
            None => vec!["not connected".into()],
        }
    }

    fn close_sock(&mut self) {
        self.sock = None;
        if let Some(s) = self.live.lock().unwrap_or_else(|e| e.into_inner()).take() {
            btsock::close_raw(s);
        }
    }

    pub fn is_connected(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Leaves the backend ready to connect again.
    pub fn teardown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.close_sock();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        self.alive.store(false, Ordering::SeqCst);
        // re-arm for the next connect; the reader clones this flag
        self.stop.store(false, Ordering::SeqCst);
    }

    pub fn reconnect(&mut self, device: Option<&str>) -> Vec<String> {
        self.teardown();
        self.connect(device)
    }
}

impl BuiltinBackend for BtHfBackend {
    fn connect(&mut self, _device: Option<&str>) -> Vec<String> {
        let (addr, name) = match btsock::iphone_bt_address() {
            Ok(Some(x)) => x,
            Ok(None) => return vec!["no paired iPhone found (pair it in Windows Settings)".into()],
            Err(e) => return vec![format!("address lookup failed: {e}")],
        };
        let opened = btsock::open_raw().and_then(|sock| {
            *self.live.lock().unwrap_or_else(|e| e.into_inner()) = Some(sock);
            self.connecting.store(true, Ordering::SeqCst);
            btsock::connect_open(sock, addr).map(|()| sock)
        });
        let _connecting = ClearOnDrop(self.connecting.clone());
        let sock = match opened {
            Ok(s) => s,
            Err(e) => {
                self.close_sock();
                // waiting for a call to end: a failed check keeps the call's pace, not 5 s
                let waiting = {
                    let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                    sh.audio.on_check_failed(Instant::now());
                    // the reconnect after a watched call's end failed: no link, not idle
                    if !sh.detected && sh.prompt.phase == Phase::Idle {
                        sh.prompt.phase = Phase::Disconnected;
                    }
                    sh.audio.waiting_for_call()
                };
                let (free, channel) = crate::setup::check_channel_free();
                bluetooth::btlog::log(serde_json::json!({
                    "hfp": "connect failed", "why": e, "target": bluetooth::addr::format_bt_address(addr),
                    "channel_free": free, "channel": channel, "waiting_for_call": waiting,
                }));
                return vec![
                    format!("connect failed: {e}"),
                    "the in-box Windows HFP is probably holding the channel: free it with an \
                     elevated Set up on the Phone calls row, then retry."
                        .into(),
                ];
            }
        };
        self.sock = Some(sock);

        bluetooth::btlog::log(serde_json::json!({ "hfp": "rfcomm connected", "target": bluetooth::addr::format_bt_address(addr) }));
        let slc_t0 = Instant::now();
        let mut out = vec![format!(
            ">> connected to {name} over the built-in adapter (RFCOMM)"
        )];
        // control only: no codec negotiation; and no SLC during a call, which iOS would move to
        // this PC
        let cfg = SlcConfig { stop_in_call: true, ..SlcConfig::default() };
        let mut slc = Slc::new(cfg);
        let mut parser = AtParser::new();
        if let Err(e) = btsock::send_raw(sock, &slc.begin()) {
            bluetooth::btlog::log(serde_json::json!({ "hfp": "slc failed", "why": e }));
            self.close_sock();
            return vec![format!("SLC send failed: {e}")];
        }
        let mut buf = [0u8; 512];
        let mut established = false;
        'slc: for _ in 0..128 {
            let n = match btsock::recv_raw(sock, &mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    bluetooth::btlog::log(serde_json::json!({ "hfp": "slc failed", "why": e }));
                    self.close_sock();
                    return vec![format!("SLC recv failed: {e}")];
                }
            };
            for line in parser.push(&buf[..n]) {
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => {
                            let _ = btsock::send_raw(sock, &b);
                        }
                        SlcAction::Established => established = true,
                        SlcAction::InCall => {
                            let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                            let first = !sh.audio.waiting_for_call();
                            sh.audio.on_in_call(Instant::now());
                            // a call already up when Tetherly starts shows like one that started
                            // while it ran
                            on_call_at_connect(&mut sh, &slc.indicators, slc.calls.clone());
                            let phase = sh.prompt.phase;
                            drop(sh);
                            if first {
                                bluetooth::btlog::log(serde_json::json!({
                                    "hfp": "waiting for the call to end",
                                    "why": "a call is in progress: no Hands-Free link until it ends, so iOS keeps its audio on the iPhone",
                                    "call": slc.indicators.call(), "callsetup": slc.indicators.callsetup(), "callheld": slc.indicators.callheld(),
                                    "listed": slc.calls.as_ref().map(Vec::len), "phase": format!("{phase:?}"),
                                    "watch_ms": audio::WATCH_EVERY.as_millis() as u64,
                                }));
                            }
                            // the channel stays open short of the SLC and watches the call, so the
                            // phone is not paged again until the call ends; no AT goes out from
                            // the console over it (`live` still owns the socket for the close)
                            self.sock = None;
                            let ecs = slc.ag_features & crate::profile::brsf::ag::ENHANCED_CALL_STATUS != 0;
                            let (shared, stop, alive, changed) =
                                (self.shared.clone(), self.stop.clone(), self.alive.clone(), self.changed.clone());
                            self.alive.store(true, Ordering::SeqCst);
                            self.reader = Some(std::thread::spawn(move || {
                                watch_loop(sock, shared, stop, alive, changed, ecs)
                            }));
                            return vec![">> a call is in progress: the Hands-Free link waits until it ends".into()];
                        }
                        SlcAction::Failed(msg) => {
                            bluetooth::btlog::log(serde_json::json!({ "hfp": "slc failed", "why": msg }));
                            self.close_sock();
                            return vec![format!("SLC failed: {msg}")];
                        }
                    }
                }
            }
            if established && slc.is_idle() {
                break 'slc;
            }
        }
        {
            let mut sh = self.shared.lock().unwrap();
            sh.audio.on_established();
            sh.detected = false;
            sh.indicators = slc.indicators.clone();
            sh.chld = slc.chld.clone();
            sh.prompt.can_merge = slc.chld.merge;
            sh.prompt.can_swap = slc.chld.hold_active_accept;
            sh.pending.clear();
            sh.clcc_buf.clear();
            sh.clcc_open = false;
            sh.tracker.reset();
            update_phase(&mut sh);
        }
        out.push(format!(
            "   SLC established · AG features 0x{:04X} · CHLD {}",
            slc.ag_features,
            chld_summary(&slc.chld)
        ));
        out.push("   control only: call audio stays on the phone".into());
        // whether Windows' own Hands-Free audio and A2DP sink are off: either one on can make
        // this PC the call's audio device
        let slc_ms = slc_t0.elapsed().as_millis() as u64;
        let (audio_off, audio) = crate::setup::check_protected();
        bluetooth::btlog::log(serde_json::json!({
            "svc": "hfp", "up": true, "hfp": "up", "ag_features": slc.ag_features, "slc_ms": slc_ms,
            "call": slc.indicators.call(), "callsetup": slc.indicators.callsetup(), "callheld": slc.indicators.callheld(),
            "windows_audio_off": audio_off, "windows_audio": audio,
        }));

        // the reader prints the +CLCC reply for calls already up
        let shared = self.shared.clone();
        let stop = self.stop.clone();
        let alive = self.alive.clone();
        let changed = self.changed.clone();
        self.alive.store(true, Ordering::SeqCst);
        self.reader = Some(std::thread::spawn(move || {
            reader_loop(sock, shared, stop, alive, changed)
        }));
        let _ = send_clcc(sock, &self.shared);
        // the phone's own number, so a call list naming it never shows the owner as the caller
        let _ = send_tracked(sock, &self.shared, &cmd::cnum(), None);
        // up during a call: released once so iOS cannot leave that call's audio on this PC; the
        // reader ends at once and the console reconnects after audio::RECONNECT_AFTER
        {
            let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(why) = sh.audio.on_link_up(ind(&slc.indicators), Instant::now()) {
                release_to_phone(sock, &mut sh, why);
            }
        }
        out
    }

    fn handle(&mut self, cmd: Command) -> Vec<String> {
        match &cmd {
            Command::Empty => return vec![],
            Command::Quit => {
                self.shared.lock().unwrap().quit = true;
                self.stop.store(true, Ordering::SeqCst);
                if let Some(s) = self.sock {
                    // best effort, so the phone moves on before the close
                    let _ = btsock::send_raw(s, &cmd::chup());
                }
                self.close_sock();
                return vec!["bye".into()];
            }
            Command::Help(_) => return crate::app::help_text(None),
            Command::Connect(d) => return self.connect(d.as_deref()),
            Command::Status => return vec![self.status_line()],
            Command::Log(crate::command::LogArg::AtOn) => {
                self.shared.lock().unwrap().log_at = true;
                return vec!["AT echo on".into()];
            }
            Command::Log(crate::command::LogArg::AtOff) => {
                self.shared.lock().unwrap().log_at = false;
                return vec!["AT echo off".into()];
            }
            Command::Log(_) | Command::Stats | Command::Devices | Command::Pair => {
                return vec![format!(
                    "{cmd:?}: not applicable to the built-in RFCOMM path"
                )]
            }
            _ => {}
        }

        match &cmd {
            Command::At(raw) if crate::profile::brsf::blocked_at(raw) => {
                return vec![format!("AT{}: not sent, call audio stays on the phone", raw.trim())]
            }
            Command::Keypad => return vec!["keypad mode: type DTMF digits and press Enter".into()],
            _ => {}
        }
        let Some(lines) = at_lines(&cmd) else {
            return vec![format!("{cmd:?}: not wired")];
        };
        let name = action_name(&cmd);
        let mut out = Vec::new();
        for at in &lines {
            if matches!(cmd, Command::Calls) {
                // a typed `calls` refreshes the list like the reader's own AT+CLCC
                out.extend(match self.sock {
                    Some(s) => match send_clcc(s, &self.shared) {
                        Ok(()) => vec![">> AT+CLCC".to_string()],
                        Err(e) => vec![format!("send failed: {e}")],
                    },
                    None => vec!["not connected".into()],
                });
            } else {
                out.extend(self.send(at, name));
            }
        }
        out
    }

    fn prompt(&self) -> PromptState {
        view(&self.shared.lock().unwrap(), Instant::now())
    }

    fn interrupter(&self) -> Option<Box<dyn Fn() + Send + Sync>> {
        let live = self.live.clone();
        let connecting = self.connecting.clone();
        Some(Box::new(move || {
            if connecting.load(Ordering::SeqCst) {
                if let Some(s) = live.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    btsock::close_raw(s);
                }
            }
        }))
    }

    fn should_quit(&self) -> bool {
        self.shared.lock().unwrap().quit
    }

    fn prompt_reader(&self) -> Option<Arc<dyn Fn() -> PromptState + Send + Sync>> {
        let shared = self.shared.clone();
        Some(Arc::new(move || view(&shared.lock().unwrap_or_else(|e| e.into_inner()), Instant::now())))
    }

    fn on_change(&mut self, f: Arc<dyn Fn() + Send + Sync>) {
        self.changed = Some(f);
    }

    fn refresh_calls(&mut self) {
        if let (Some(s), true) = (self.sock, self.is_connected()) {
            let _ = send_clcc(s, &self.shared);
        }
    }

    fn connected(&self) -> bool {
        self.is_connected()
    }

    fn retry(&mut self) -> Vec<String> {
        self.reconnect(None)
    }

    /// Not right after a release: iOS settles the call on the phone first.
    fn may_retry(&self) -> bool {
        !self.shared.lock().unwrap_or_else(|e| e.into_inner()).audio.hold_reconnect(Instant::now())
    }
}

impl BtHfBackend {
    fn status_line(&self) -> String {
        let sh = self.shared.lock().unwrap();
        format!(
            "built-in RFCOMM · phase {:?} · service {} signal {}/5 batt {}",
            sh.prompt.phase,
            sh.indicators.service(),
            sh.indicators.signal(),
            sh.indicators.battchg(),
        )
    }
}

struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Drop for BtHfBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.close_sock();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

/// Diagnostic: connect, run the SLC, print the raw AG stream for `duration_secs`. It never
/// answers: an answer is only ever the user's click.
pub fn monitor(duration_secs: u64) -> Result<(), String> {
    let (addr, name) = match btsock::iphone_bt_address() {
        Ok(Some(x)) => x,
        Ok(None) => return Err("no paired iPhone found".into()),
        Err(e) => return Err(e),
    };
    let sock = btsock::connect_raw(addr)?;
    crate::out::line(&format!(">> connected to {name} (RFCOMM); running SLC…"));

    let mut slc = Slc::new(SlcConfig::default());
    let mut parser = AtParser::new();
    btsock::send_raw(sock, &slc.begin())?;
    let mut buf = [0u8; 512];
    let mut established = false;
    for _ in 0..128 {
        let n = btsock::recv_raw(sock, &mut buf)?;
        if n == 0 {
            break;
        }
        for line in parser.push(&buf[..n]) {
            for action in slc.handle(&line) {
                match action {
                    SlcAction::Send(b) => {
                        let _ = btsock::send_raw(sock, &b);
                    }
                    SlcAction::Established => established = true,
                    SlcAction::InCall => return Err("a call is in progress".into()),
                    SlcAction::Failed(m) => return Err(format!("SLC failed: {m}")),
                }
            }
        }
        if established && slc.is_idle() {
            break;
        }
    }
    crate::out::line(&format!(
        ">> SLC established. Monitoring {duration_secs}s: place a call to the iPhone now."
    ));
    let _ = btsock::send_raw(sock, &cmd::clcc());

    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let reader = std::thread::spawn(move || {
        let mut parser = AtParser::new();
        let mut buf = [0u8; 512];
        while !s2.load(Ordering::SeqCst) {
            let n = match btsock::recv_raw(sock, &mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            for line in parser.push(&buf[..n]) {
                echo_line(&line);
            }
        }
    });

    std::thread::sleep(std::time::Duration::from_secs(duration_secs.max(1)));
    stop.store(true, Ordering::SeqCst);
    btsock::close_raw(sock);
    let _ = reader.join();
    crate::out::line(">> monitor done.");
    Ok(())
}

/// One shot: connect, end the call if one is up or redial if idle, then close.
pub fn toggle() -> Result<(), String> {
    let (addr, name) = match btsock::iphone_bt_address() {
        Ok(Some(x)) => x,
        Ok(None) => return Err("no paired iPhone found (pair it in Windows Settings)".into()),
        Err(e) => return Err(e),
    };
    let sock = btsock::connect_raw(addr).map_err(|e| {
        format!(
            "connect failed: {e}\n\
             the in-box Windows HFP is probably holding the channel: free it with an \
             elevated Set up on the Phone calls row, then retry."
        )
    })?;
    crate::out::line(&format!(">> connected to {name} (RFCOMM); running SLC…"));

    let cfg = SlcConfig::default();
    let mut slc = Slc::new(cfg);
    let mut parser = AtParser::new();
    if let Err(e) = btsock::send_raw(sock, &slc.begin()) {
        btsock::close_raw(sock);
        return Err(format!("SLC send failed: {e}"));
    }
    let mut buf = [0u8; 512];
    let mut established = false;
    'slc: for _ in 0..128 {
        let n = match btsock::recv_raw(sock, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                btsock::close_raw(sock);
                return Err(format!("SLC recv failed: {e}"));
            }
        };
        for line in parser.push(&buf[..n]) {
            for action in slc.handle(&line) {
                match action {
                    SlcAction::Send(b) => {
                        let _ = btsock::send_raw(sock, &b);
                    }
                    SlcAction::Established => established = true,
                    SlcAction::InCall => {
                        btsock::close_raw(sock);
                        return Err("a call is in progress".into());
                    }
                    SlcAction::Failed(m) => {
                        btsock::close_raw(sock);
                        return Err(format!("SLC failed: {m}"));
                    }
                }
            }
        }
        if established && slc.is_idle() {
            break 'slc;
        }
    }
    if !established {
        btsock::close_raw(sock);
        return Err("SLC did not establish".into());
    }

    // values from the SLC's AT+CIND?; a held or ringing call counts too
    let on_call = slc.indicators.call() == 1
        || slc.indicators.callsetup() != 0
        || slc.indicators.callheld() != 0;
    let (at, what) = if on_call {
        (cmd::chup(), "call active → ending it (AT+CHUP)")
    } else {
        (
            cmd::dial_last(),
            "no active call → redialing last number (AT+BLDN)",
        )
    };
    crate::out::line(&format!(">> {what}"));
    if let Err(e) = btsock::send_raw(sock, &at) {
        btsock::close_raw(sock);
        return Err(format!("send failed: {e}"));
    }

    let _ = btsock::set_recv_timeout(sock, 3000);
    let mut result = "no reply".to_string();
    'wait: for _ in 0..32 {
        let n = match btsock::recv_raw(sock, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        for line in parser.push(&buf[..n]) {
            echo_line(&line);
            if line.is_final() {
                result = match &line {
                    AtLine::Ok => "OK".into(),
                    AtLine::Error => "ERROR".into(),
                    AtLine::CmeError(c) => format!("+CME ERROR: {c}"),
                    other => format!("{other:?}"),
                };
                break 'wait;
            }
        }
    }
    if on_call {
        crate::out::line(&format!(">> done ({result})."));
    } else {
        crate::out::line(&format!(
            ">> done ({result}). The call is ringing on the phone; audio stays on the phone."
        ));
    }

    std::thread::sleep(std::time::Duration::from_millis(200));
    btsock::close_raw(sock);
    Ok(())
}

// caller name is the alpha field, index 4, of +CLIP / +CCWA
fn clip_name(args: &str) -> Option<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in args.chars() {
        match c {
            '"' => q = !q,
            ',' if !q => fields.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    let name = fields.get(4)?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn echo_line(line: &AtLine) {
    match line {
        AtLine::Ring => crate::out::line("<< RING"),
        AtLine::Response { name, args } if args.is_empty() => {
            crate::out::line(&format!("<< +{name}"))
        }
        AtLine::Response { name, args } => crate::out::line(&format!("<< +{name}: {args}")),
        AtLine::Ok => crate::out::line("<< OK"),
        AtLine::Error => crate::out::line("<< ERROR"),
        AtLine::CmeError(n) => crate::out::line(&format!("<< +CME ERROR: {n}")),
        other => crate::out::line(&format!("<< {other:?}")),
    }
}

fn chld_summary(c: &ChldSupport) -> String {
    let mut parts = Vec::new();
    if c.release_all_held {
        parts.push("0");
    }
    if c.release_active_accept {
        parts.push("1");
    }
    if c.hold_active_accept {
        parts.push("2");
    }
    if c.merge {
        parts.push("3");
    }
    if c.transfer {
        parts.push("4");
    }
    format!("({})", parts.join(","))
}

fn reader_loop(
    sock: RawSock,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    changed: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let mut parser = AtParser::new();
    let mut buf = [0u8; 512];
    let mut why = "stopped".to_string();
    while !stop.load(Ordering::SeqCst) {
        let n = match btsock::recv_raw(sock, &mut buf) {
            Ok(0) => {
                why = "the phone closed the Hands-Free channel".into();
                break;
            }
            Ok(n) => n,
            Err(e) => {
                why = e;
                break;
            }
        };
        let lines = parser.push(&buf[..n]);
        for line in &lines {
            process_line(sock, &shared, line);
        }
        // the shared lock is free here; the callback reads the state itself
        if let (Some(f), false) = (&changed, lines.is_empty()) {
            f();
        }
    }
    let released = shared.lock().unwrap_or_else(|e| e.into_inner()).released.take();
    if !stop.load(Ordering::SeqCst) {
        match released {
            Some(r) => bluetooth::btlog::log(serde_json::json!({ "svc": "hfp", "up": false, "hfp": "released", "why": r.as_str() })),
            None => bluetooth::btlog::log(serde_json::json!({ "svc": "hfp", "up": false, "hfp": "dropped", "why": why })),
        }
    }
    {
        let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.prompt.phase = Phase::Disconnected;
        sh.tracker.reset();
    }
    // the console's 5 s retry reconnects on this
    alive.store(false, Ordering::SeqCst);
    if let Some(f) = &changed {
        f();
    }
}

fn process_line(sock: RawSock, shared: &Arc<Mutex<Shared>>, line: &AtLine) {
    if shared.lock().unwrap().log_at {
        match line {
            AtLine::Ring => crate::out::line_after_blank("<< RING"),
            AtLine::Response { name, args } if args.is_empty() => {
                crate::out::line_after_blank(&format!("<< +{name}"))
            }
            AtLine::Response { name, args } => {
                crate::out::line_after_blank(&format!("<< +{name}: {args}"))
            }
            AtLine::Ok | AtLine::Error | AtLine::CmeError(_) => {}
            other => crate::out::line_after_blank(&format!("<< {other:?}")),
        }
    }

    if final_ok(line).is_some() {
        let mut sh = shared.lock().unwrap();
        let front = sh.pending.front().copied();
        let latency = on_final_result(&mut sh, line, Instant::now());
        // a reply the queue lost step with still ends its call list
        if sh.clcc_open {
            sh.clcc_open = false;
            sh.prompt.calls = std::mem::take(&mut sh.clcc_buf);
        }
        let phase = sh.prompt.phase;
        drop(sh);
        if let Some(json) = latency {
            crate::out::event(logging::latency::KIND, &json);
        }
        // why a hold, resume or answer failed, for the next look at connectivity.log
        if let (Some(Pending { name: Some(action), sent, .. }), Some(false)) = (front, final_ok(line)) {
            bluetooth::btlog::log(serde_json::json!({
                "hfp": "action failed", "action": action, "result": format!("{line:?}"),
                "ms": sent.elapsed().as_millis() as u64, "phase": format!("{phase:?}"),
            }));
        }
    }

    match line {
        AtLine::Ring => {
            let mut sh = shared.lock().unwrap();
            if sh.prompt.phase != Phase::InCall {
                sh.prompt.phase = Phase::Ringing;
            }
            crate::out::line(">> RING: incoming call (answer / reject)");
        }
        AtLine::Response { name, args } => match name.as_str() {
            "CLIP" => {
                if let Some(cid) = CallerId::parse(args) {
                    let name = clip_name(args);
                    let who = match &name {
                        Some(n) => format!("{} ({})", cid.number, n),
                        None => cid.number.clone(),
                    };
                    let mut sh = shared.lock().unwrap();
                    if sh.prompt.phase != Phase::InCall {
                        sh.prompt.phase = Phase::Ringing;
                    }
                    sh.prompt.ringing_number = Some(cid.number.clone());
                    // the phone's own name for the caller: shown when the PC's contacts lack it
                    sh.prompt.ringing_name = name;
                    crate::out::line(&format!(">> Incoming call from {who}  (answer / reject)"));
                }
            }
            // never confirmed with AT+BCS: an unanswered codec offer fails the audio setup,
            // so the call's audio cannot come to this PC
            "BCS" => {
                let codec = match args.trim() {
                    "1" => "CVSD",
                    "2" => "mSBC",
                    "3" => "LC3-SWB",
                    other => other,
                };
                bluetooth::btlog::log(serde_json::json!({ "hfp": "codec offer ignored", "codec": codec }));
                crate::out::line(&format!(">> phone offered {codec} call audio; call audio stays on the phone"));
                let mut sh = shared.lock().unwrap();
                if let Some(why) = sh.audio.on_codec_offer(Instant::now()) {
                    release_to_phone(sock, &mut sh, why);
                }
            }
            "CCWA" => {
                if let Some(cid) = CallerId::parse(args) {
                    crate::out::line(&format!(
                        ">> Call waiting from {}  (aw / rw / ea)",
                        cid.number
                    ));
                }
            }
            "CIEV" => {
                if let Some((idx, val)) = cind::parse_ciev(args) {
                    let mut sh = shared.lock().unwrap();
                    let before = ind(&sh.indicators);
                    if let Some(nm) = sh.indicators.apply_ciev(idx, val) {
                        update_phase(&mut sh);
                        let after = ind(&sh.indicators);
                        let release = sh.audio.on_indicators(before, after, Instant::now());
                        let announce = match (nm.as_str(), val) {
                            (cind::IND_CALLSETUP, 1) => Some(">> incoming call".to_string()),
                            (cind::IND_CALLSETUP, 2) => Some(">> Dialing…".to_string()),
                            (cind::IND_CALLSETUP, 3) => Some(">> Ringing (remote)…".to_string()),
                            (cind::IND_CALLSETUP, 0) => None,
                            (cind::IND_CALL, 1) => Some(">> Connected".to_string()),
                            (cind::IND_CALL, 0) => Some(">> Call ended".to_string()),
                            (cind::IND_CALLHELD, _) => Some(format!(">> call held state {val}")),
                            _ => None,
                        };
                        let refresh = nm == cind::IND_CALL
                            || nm == cind::IND_CALLSETUP
                            || nm == cind::IND_CALLHELD;
                        let phase = sh.prompt.phase;
                        let end_pending = sh.tracker.end_pending();
                        drop(sh);
                        if let Some(msg) = announce {
                            crate::out::line(&msg);
                        }
                        if refresh {
                            bluetooth::btlog::log(serde_json::json!({
                                "hfp": "ciev", "ind": nm, "value": val,
                                "phase": format!("{phase:?}"), "end_pending": end_pending,
                            }));
                        }
                        // HFP 1.8 call status sync: re-read +CLCC on any call state change;
                        // its reply also decides whether an all-zero state is an end
                        if refresh || end_pending {
                            let _ = send_clcc(sock, shared);
                        }
                        if let Some(why) = release {
                            release_to_phone(sock, &mut shared.lock().unwrap(), why);
                        }
                    }
                }
            }
            "CLCC" => {
                crate::out::line(&format!(">> call: {args}"));
                if let Some(c) = Call::parse_clcc(args) {
                    let mut sh = shared.lock().unwrap();
                    if !sh.clcc_open {
                        sh.clcc_open = true;
                        sh.clcc_buf.clear();
                    }
                    sh.clcc_buf.push(c);
                }
            }
            "CNUM" => {
                if let Some(n) = crate::profile::cnum_number(args) {
                    let mut sh = shared.lock().unwrap();
                    if !sh.prompt.own_numbers.contains(&n) {
                        sh.prompt.own_numbers.push(n);
                    }
                }
            }
            "BSIR" => {
                let mode = InBandRing::from_bsir(args);
                shared.lock().unwrap().in_band_ring = Some(mode);
            }
            _ => {}
        },
        _ => {}
    }
}

/// The prompt state as the console sees it. A call read at a connect that stopped before the SLC
/// goes out of view once the checks stop seeing it (the phone left, or the checks fail), so it
/// never stays on screen with nothing confirming it.
fn view(sh: &Shared, now: Instant) -> PromptState {
    let mut p = sh.prompt.clone();
    p.call_seen = sh.audio.call_seen_recently(now);
    if sh.detected && !p.call_seen {
        p.phase = Phase::Disconnected;
    }
    p
}

/// A connect found a call in progress and stopped before the SLC: the call state from its
/// `AT+CIND?` and, when the AG listed them, its `AT+CLCC` calls. Without a list the last one
/// known is kept (the same call through a reconnect check).
fn on_call_at_connect(sh: &mut Shared, indicators: &Indicators, calls: Option<Vec<Call>>) {
    sh.indicators = indicators.clone();
    sh.pending.clear();
    sh.clcc_buf.clear();
    sh.clcc_open = false;
    if let Some(c) = calls {
        sh.prompt.calls = c;
    }
    sh.tracker.reset();
    update_phase(sh);
    sh.detected = true;
}

/// What one call-watch read says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    InCall,
    /// No call the SLC must wait for: close and connect for real.
    Ended,
}

/// One call-watch read: `cind` the `AT+CIND?` values, `calls` the `AT+CLCC` list when one was
/// read. A call ends when the indicators show none the SLC waits for and the list (if read)
/// has no call past ringing; a ringing call alone ends the watch too, so the SLC comes up for it.
fn on_watch_read(sh: &mut Shared, cind: &str, calls: Option<Vec<Call>>, now: Instant) -> Watch {
    let mut i = sh.indicators.clone();
    i.set_values(cind);
    let listed_up = calls.as_deref().is_some_and(|c| phase::from_calls(c) == Phase::InCall);
    if slc::call_in_progress(&i) || listed_up {
        sh.audio.on_in_call(now);
        let list = calls.clone();
        on_call_at_connect(sh, &i, calls);
        // indicators that lag the list read idle; the list's call is the truth
        if sh.prompt.phase != Phase::InCall {
            if let Some(c) = list {
                sh.prompt.calls = c;
            }
            apply_phase(sh, Phase::InCall);
        }
        return Watch::InCall;
    }
    sh.audio.on_call_over();
    sh.detected = false;
    sh.indicators = i;
    if let Some(c) = calls {
        sh.prompt.calls = c;
    }
    sh.tracker.reset();
    update_phase(sh);
    Watch::Ended
}

/// How long the call watch waits for a reply before taking the channel as lost.
const WATCH_REPLY_MS: u32 = 3000;

/// Sends `at` and reads to its final result code: the arguments of every `+<name>:` line, and
/// whether it was `OK`. Other lines (unsolicited ones) are skipped.
fn query(sock: RawSock, parser: &mut AtParser, at: &[u8], name: &str) -> Result<(Vec<String>, bool), String> {
    btsock::send_raw(sock, at)?;
    let mut buf = [0u8; 512];
    let mut args = Vec::new();
    loop {
        let n = btsock::recv_raw(sock, &mut buf)?;
        if n == 0 {
            return Err("the phone closed the Hands-Free channel".into());
        }
        for line in parser.push(&buf[..n]) {
            match line {
                AtLine::Response { name: n, args: a } if n == name => args.push(a),
                l => {
                    if let Some(ok) = final_ok(&l) {
                        return Ok((args, ok));
                    }
                }
            }
        }
    }
}

/// During a call: the channel the connect opened stays up short of the SLC (no `AT+CMER`, so no
/// Hands-Free unit for iOS to route audio to) and reads the call indicators every
/// [`audio::WATCH_EVERY`], with the call list when they change. The end shows at once and the
/// console connects for real; a lost channel falls back to the paged check every
/// [`audio::IN_CALL_RETRY`].
fn watch_loop(
    sock: RawSock,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    changed: Option<Arc<dyn Fn() + Send + Sync>>,
    ecs: bool,
) {
    let _ = btsock::set_recv_timeout(sock, WATCH_REPLY_MS);
    let mut parser = AtParser::new();
    let mut last: Option<String> = None;
    let t0 = Instant::now();
    let outcome: Result<bool, String> = loop {
        if stop.load(Ordering::SeqCst) {
            break Ok(false);
        }
        let cind = match query(sock, &mut parser, &cmd::cind_read(), "CIND") {
            Ok((a, true)) if !a.is_empty() => a[a.len() - 1].clone(),
            Ok(_) => break Err("AT+CIND? refused".into()),
            Err(e) => break Err(e),
        };
        let fresh = last.as_deref() != Some(cind.as_str());
        let no_call = {
            let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = sh.indicators.clone();
            i.set_values(&cind);
            !slc::call_in_progress(&i)
        };
        // the list names the parties, and confirms an end the indicators show
        let calls = if ecs && (fresh || no_call) {
            match query(sock, &mut parser, &cmd::clcc(), "CLCC") {
                Ok((lines, true)) => Some(lines.iter().filter_map(|l| Call::parse_clcc(l)).collect()),
                Ok(_) => None,
                Err(e) => break Err(e),
            }
        } else {
            None
        };
        let step = on_watch_read(&mut shared.lock().unwrap_or_else(|e| e.into_inner()), &cind, calls, Instant::now());
        if fresh || step == Watch::Ended {
            if let Some(f) = &changed {
                f();
            }
        }
        last = Some(cind);
        if step == Watch::Ended {
            break Ok(true);
        }
        let next = Instant::now() + audio::WATCH_EVERY;
        while Instant::now() < next && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    // a stop closes the socket under the read: not a lost channel
    let outcome = if stop.load(Ordering::SeqCst) { Ok(false) } else { outcome };
    let watched_ms = t0.elapsed().as_millis() as u64;
    match &outcome {
        Ok(true) => bluetooth::btlog::log(serde_json::json!({ "hfp": "call ended", "via": "call watch", "watched_ms": watched_ms })),
        Ok(false) => {}
        Err(e) => {
            // still in the call as far as anyone knows: the paged check takes over at its pace
            shared.lock().unwrap_or_else(|e| e.into_inner()).audio.on_check_failed(Instant::now());
            bluetooth::btlog::log(serde_json::json!({
                "hfp": "call watch lost", "why": e, "watched_ms": watched_ms,
                "check_ms": audio::IN_CALL_RETRY.as_millis() as u64,
            }));
        }
    }
    btsock::shutdown_raw(sock);
    // the console's retry connects on this: at once after an end, at the check's pace otherwise
    alive.store(false, Ordering::SeqCst);
    if let Some(f) = &changed {
        f();
    }
}

/// From the indicators, through [`phase::Tracker`]: a held call stays a call, and a moment of
/// all-zero indicators (a hold, a swap, a late answer) is an end only once the `AT+CLCC` sent
/// for it comes back empty. No dial or alerting timeout: the AG decides when a call is over.
fn update_phase(sh: &mut Shared) {
    let call = sh.indicators.call();
    let setup = sh.indicators.callsetup();
    let held = sh.indicators.callheld();
    sh.prompt.setup = setup.min(255) as u8;
    sh.prompt.held = usize::from(held != 0);
    // the reader sends this change's AT+CLCC right after
    let next = sh.clcc_seq + 1;
    let p = sh.tracker.on_indicators(call, setup, held, next);
    sh.prompt.ending = sh.tracker.end_pending();
    apply_phase(sh, p);
}

/// `call` 1 with no setup under way: the one ringing or outgoing call connected. Marked active
/// now, from the indicators, because the audio guard releases the link on this very change and
/// the `AT+CLCC` reply that would say so is lost with it; the list after the reconnect confirms.
/// `released`: the guard is releasing the link for this `call` 1 now, so a `callsetup` 0 that
/// would follow it may never be read.
fn promote_connected(sh: &mut Shared, released: bool) {
    use crate::profile::CallState;
    if sh.indicators.call() != 1 || (sh.indicators.callsetup() != 0 && !released) || sh.indicators.callheld() != 0 {
        return;
    }
    let calls = &mut sh.prompt.calls;
    if calls.len() != 1 || calls.iter().any(|c| c.state == CallState::Active) {
        return;
    }
    let c = &mut calls[0];
    if matches!(c.state, CallState::Incoming | CallState::Dialing | CallState::Alerting) {
        c.state = CallState::Active;
    }
}

fn apply_phase(sh: &mut Shared, p: Phase) {
    match p {
        Phase::InCall => {
            if sh.prompt.in_call_secs.is_none() {
                sh.prompt.in_call_secs = Some(0);
            }
            promote_connected(sh, false);
        }
        Phase::Idle => {
            sh.prompt.in_call_secs = None;
            sh.prompt.ringing_number = None;
            sh.prompt.ringing_name = None;
            sh.prompt.calls.clear();
        }
        _ => {}
    }
    sh.prompt.phase = p;
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn each_action_reports_on_its_own_result_code_in_order() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        let p = |name, sent| Pending { name, clcc: None, sent };
        sh.pending.push_back(p(Some("answer"), t0));
        sh.pending.push_back(Pending { name: None, clcc: Some(1), sent: t0 }); // the reader's AT+CLCC
        sh.pending.push_back(p(Some("hang up"), t0 + Duration::from_millis(5)));
        // unsolicited lines answer nothing
        assert!(on_final_result(&mut sh, &AtLine::Ring, t0).is_none());
        assert_eq!(sh.pending.len(), 3);

        let j = on_final_result(&mut sh, &AtLine::Ok, t0 + Duration::from_micros(1500)).unwrap();
        assert_eq!(
            j,
            r#"{"feature":"phone-calls","stages":[{"name":"answer","p50_us":1500,"p99_us":1500,"max_us":1500,"n":1}]}"#
        );
        assert!(on_final_result(&mut sh, &AtLine::Ok, t0).is_none(), "CLCC is not an action");
        let j = on_final_result(&mut sh, &AtLine::CmeError(3), t0 + Duration::from_millis(7)).unwrap();
        assert!(j.contains(r#""name":"hang up error","p50_us":2000"#), "{j}");
        assert!(on_final_result(&mut sh, &AtLine::Ok, t0).is_none(), "nothing pending");
    }

    #[test]
    fn call_control_commands_have_stage_names() {
        assert_eq!(action_name(&Command::Answer), Some("answer"));
        assert_eq!(action_name(&Command::Dial("123".into())), Some("dial"));
        assert_eq!(action_name(&Command::Hangup(None)), Some("hang up"));
        assert_eq!(action_name(&Command::Calls), None);
        assert_eq!(action_name(&Command::Status), None);
    }

    fn text(lines: &[Vec<u8>]) -> Vec<String> {
        lines.iter().map(|l| String::from_utf8_lossy(l).trim().to_string()).collect()
    }

    #[test]
    fn dtmf_digits_go_out_at_once_in_the_order_typed() {
        let lines = at_lines(&Command::Dtmf("19*#0".into())).unwrap();
        assert_eq!(text(&lines), ["AT+VTS=1", "AT+VTS=9", "AT+VTS=*", "AT+VTS=#", "AT+VTS=0"]);
        // nothing a tone cannot be
        assert_eq!(text(&at_lines(&Command::Dtmf("1,+2".into())).unwrap()), ["AT+VTS=1", "AT+VTS=2"]);
    }

    #[test]
    fn dtmf_digits_pipeline_without_waiting_for_ok() {
        // each digit is queued as it is sent; the AG's OKs come back later, in order
        let mut sh = Shared::default();
        let t0 = Instant::now();
        for _ in 0..4 {
            sh.pending.push_back(Pending { name: Some("dtmf"), clcc: None, sent: t0 });
        }
        for i in 0..4 {
            assert!(on_final_result(&mut sh, &AtLine::Ok, t0).is_some(), "OK {i}");
        }
        assert!(sh.pending.is_empty());
    }

    /// Call audio stays on the phone: no command ever asks for a codec connection, picks a
    /// codec, starts Siri or sets gains, so the HF never invites SCO.
    #[test]
    fn no_command_sends_an_audio_line() {
        use crate::command::LogArg;
        let all = [
            Command::Dial("5551234".into()),
            Command::DialLast,
            Command::Answer,
            Command::Reject,
            Command::Hangup(None),
            Command::Hangup(Some(2)),
            Command::Hold,
            Command::Resume,
            Command::Swap,
            Command::AcceptWaiting,
            Command::RejectWaiting,
            Command::EndAndAccept,
            Command::Merge,
            Command::TransferCalls,
            Command::Private(1),
            Command::Rh(RhAction::Query),
            Command::Dtmf("123".into()),
            Command::Calls,
            Command::At("+BCC".into()),
            Command::At("+BCS=2".into()),
            Command::At("+BAC=1,2".into()),
            Command::At("+BVRA=1".into()),
            Command::Log(LogArg::AtOn),
        ];
        for c in &all {
            for l in text(&at_lines(c).unwrap_or_default()) {
                assert!(!crate::profile::brsf::blocked_at(&l), "{c:?} sent {l}");
            }
        }
        assert!(at_lines(&Command::At("+BCC".into())).is_none());
    }

    const IOS_TEST: &str = "(\"call\",(0,1)),(\"callsetup\",(0,3)),(\"service\",(0,1)),(\"signal\",(0,5)),(\"roam\",(0,1)),(\"battchg\",(0,5)),(\"callheld\",(0,2))";

    fn shared() -> Shared {
        let mut sh = Shared::default();
        sh.indicators = Indicators::parse_test(IOS_TEST);
        sh.indicators.set_values("0,0,1,4,0,3,0");
        update_phase(&mut sh);
        sh
    }

    /// As the reader: one +CIEV, then the AT+CLCC it sends.
    fn ciev(sh: &mut Shared, name: &str, v: u32) {
        let i = sh.indicators.index_of(name).unwrap();
        sh.indicators.apply_ciev(i, v);
        update_phase(sh);
        sh.clcc_seq += 1;
        let seq = sh.clcc_seq;
        sh.pending.push_back(Pending { name: None, clcc: Some(seq), sent: Instant::now() });
    }

    /// The oldest pending AT+CLCC's reply.
    fn clcc_reply(sh: &mut Shared, lines: &[&str]) {
        for l in lines {
            sh.clcc_open = true;
            sh.clcc_buf.push(Call::parse_clcc(l).unwrap());
        }
        on_final_result(sh, &AtLine::Ok, Instant::now());
    }

    /// A connect that stopped before the SLC, as `connect` handles it.
    fn stopped_at_connect(sh: &mut Shared, cind: &str, calls: Option<&[&str]>, at: Instant) {
        let mut i = Indicators::parse_test(IOS_TEST);
        i.set_values(cind);
        sh.audio.on_in_call(at);
        let calls = calls.map(|l| l.iter().map(|c| Call::parse_clcc(c).unwrap()).collect());
        on_call_at_connect(sh, &i, calls);
    }

    #[test]
    fn a_call_active_at_startup_shows_as_active() {
        use crate::profile::CallState;
        let mut sh = Shared::default();
        let t0 = Instant::now();
        assert_eq!(view(&sh, t0).phase, Phase::Disconnected);
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", Some(&["1,1,0,0,0,\"5551234\",129"]), t0);
        let p = view(&sh, t0);
        assert_eq!(p.phase, Phase::InCall);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.calls[0].state, CallState::Active);
        assert_eq!(p.calls[0].number, "5551234");
        assert_eq!(p.held, 0);
        assert!(p.in_call_secs.is_some());
    }

    #[test]
    fn a_held_call_at_startup_shows_held() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "0,0,1,4,0,3,2", Some(&["1,0,1,0,0,\"5551234\",129"]), t0);
        let p = view(&sh, t0);
        assert_eq!(p.phase, Phase::InCall);
        assert_eq!(p.held, 1);
        assert_eq!(p.calls[0].state, crate::profile::CallState::Held);
    }

    /// An AG with no `AT+CLCC`: the indicators alone show the call, and a later check without a
    /// list keeps the call already known.
    #[test]
    fn a_call_at_startup_without_a_list_shows_from_the_indicators() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0);
        let p = view(&sh, t0);
        assert_eq!(p.phase, Phase::InCall);
        assert!(p.calls.is_empty());

        sh.prompt.calls = vec![Call::parse_clcc("1,1,0,0,0,\"5551234\",129").unwrap()];
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0 + Duration::from_secs(5));
        assert_eq!(view(&sh, t0 + Duration::from_secs(5)).calls.len(), 1);
    }

    /// Nothing confirms the call once the checks stop seeing it: it goes out of view.
    #[test]
    fn a_call_seen_at_startup_leaves_when_the_checks_stop_seeing_it() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0);
        assert_eq!(view(&sh, t0 + audio::IN_CALL_RETRY * 2).phase, Phase::InCall);
        assert_eq!(view(&sh, t0 + audio::IN_CALL_RETRY * 4).phase, Phase::Disconnected);
    }

    /// The call ends: the next connect brings the SLC up with no call, and the screen goes idle.
    #[test]
    fn the_call_from_startup_ends_on_the_next_connect() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", Some(&["1,1,0,0,0,\"5551234\",129"]), t0);
        // as connect does once the SLC is up
        sh.audio.on_established();
        sh.detected = false;
        sh.indicators.set_values("0,0,1,4,0,3,0");
        sh.tracker.reset();
        update_phase(&mut sh);
        let p = view(&sh, t0 + Duration::from_secs(5));
        assert_eq!(p.phase, Phase::Idle);
        assert!(p.calls.is_empty());
    }

    fn listed(lines: &[&str]) -> Option<Vec<Call>> {
        Some(lines.iter().map(|l| Call::parse_clcc(l).unwrap()).collect())
    }

    #[test]
    fn the_call_watch_follows_the_call_and_sees_its_end_at_once() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", Some(&["1,1,0,0,0,\"5551234\",129"]), t0);
        let t1 = t0 + audio::WATCH_EVERY;
        // unchanged: no list read, the known call stays
        assert_eq!(on_watch_read(&mut sh, "1,0,1,4,0,3,0", None, t1), Watch::InCall);
        assert_eq!(view(&sh, t1).calls.len(), 1);
        // put on hold on the phone
        let t2 = t1 + audio::WATCH_EVERY;
        assert_eq!(on_watch_read(&mut sh, "0,0,1,4,0,3,2", listed(&["1,1,1,0,0,\"5551234\",129"]), t2), Watch::InCall);
        assert_eq!((view(&sh, t2).phase, view(&sh, t2).held), (Phase::InCall, 1));
        // hung up: the empty list confirms it, the screen goes idle and the SLC may come up now
        let t3 = t2 + audio::WATCH_EVERY;
        assert_eq!(on_watch_read(&mut sh, "0,0,1,4,0,3,0", listed(&[]), t3), Watch::Ended);
        let p = view(&sh, t3);
        assert_eq!(p.phase, Phase::Idle);
        assert!(p.calls.is_empty() && !sh.detected);
        assert!(!sh.audio.waiting_for_call() && !sh.audio.hold_reconnect(t3));
    }

    /// The indicators can drop a moment before the list does (a swap): the list keeps the call.
    #[test]
    fn the_call_watch_keeps_a_call_the_list_still_names() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0);
        assert_eq!(on_watch_read(&mut sh, "0,0,1,4,0,3,0", listed(&["1,0,0,0,0,\"5551234\",129"]), t0), Watch::InCall);
        assert_eq!(view(&sh, t0).phase, Phase::InCall);
    }

    /// An AG without `AT+CLCC`: the indicators alone end the call.
    #[test]
    fn the_call_watch_ends_on_the_indicators_without_a_list() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0);
        assert_eq!(on_watch_read(&mut sh, "0,0,1,4,0,3,0", None, t0), Watch::Ended);
        assert_eq!(view(&sh, t0).phase, Phase::Idle);
    }

    /// A new call rings as the old one ends: the watch ends so the SLC comes up for the ring.
    #[test]
    fn the_call_watch_hands_a_ringing_call_to_the_slc() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        stopped_at_connect(&mut sh, "1,0,1,4,0,3,0", None, t0);
        assert_eq!(on_watch_read(&mut sh, "0,1,1,4,0,3,0", listed(&["2,1,4,0,0,\"5559876\",129"]), t0), Watch::Ended);
        assert_eq!(view(&sh, t0).phase, Phase::Ringing);
    }

    #[test]
    fn hold_and_resume_never_end_the_call() {
        let mut sh = shared();
        let mut seen = vec![];
        ciev(&mut sh, cind::IND_CALL, 1);
        clcc_reply(&mut sh, &["1,0,0,0,0,\"5551234\",129"]);
        // AT+CHLD=2 (hold), then an AG that clears call before it raises callheld
        ciev(&mut sh, cind::IND_CALL, 0);
        seen.push(sh.prompt.phase);
        ciev(&mut sh, cind::IND_CALLHELD, 2);
        seen.push(sh.prompt.phase);
        clcc_reply(&mut sh, &["1,0,1,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,0,1,0,0,\"5551234\",129"]);
        seen.push(sh.prompt.phase);
        assert_eq!(sh.prompt.held, 1);
        assert_eq!(sh.prompt.calls.len(), 1, "the held call is still listed");
        // AT+CHLD=2 (resume)
        ciev(&mut sh, cind::IND_CALLHELD, 0);
        ciev(&mut sh, cind::IND_CALL, 1);
        clcc_reply(&mut sh, &["1,0,0,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,0,0,0,0,\"5551234\",129"]);
        seen.push(sh.prompt.phase);
        assert!(seen.iter().all(|p| *p == Phase::InCall), "{seen:?}");
    }

    #[test]
    fn an_answer_shows_active_before_the_call_list_comes_back() {
        let mut sh = shared();
        ciev(&mut sh, cind::IND_CALLSETUP, 1);
        clcc_reply(&mut sh, &["1,1,4,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,1,4,0,0,\"5551234\",129"]);
        // ATA: call 1 then callsetup 0, and the link is released before any +CLCC reply
        ciev(&mut sh, cind::IND_CALL, 1);
        ciev(&mut sh, cind::IND_CALLSETUP, 0);
        assert_eq!(sh.prompt.phase, Phase::InCall);
        assert_eq!(sh.prompt.calls.len(), 1);
        assert_eq!(sh.prompt.calls[0].state, crate::profile::CallState::Active);
    }

    #[test]
    fn a_release_on_answer_shows_active_without_the_callsetup_change() {
        let mut sh = shared();
        ciev(&mut sh, cind::IND_CALLSETUP, 1);
        clcc_reply(&mut sh, &["1,1,4,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,1,4,0,0,\"5551234\",129"]);
        ciev(&mut sh, cind::IND_CALL, 1);
        promote_connected(&mut sh, true);
        assert_eq!(sh.prompt.calls[0].state, crate::profile::CallState::Active);
    }

    #[test]
    fn a_late_answer_connects_and_a_real_end_ends() {
        let mut sh = shared();
        ciev(&mut sh, cind::IND_CALLSETUP, 2);
        ciev(&mut sh, cind::IND_CALLSETUP, 3);
        clcc_reply(&mut sh, &["1,0,2,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,0,3,0,0,\"5551234\",129"]);
        // the far end answers after a long ring, callsetup first
        ciev(&mut sh, cind::IND_CALLSETUP, 0);
        assert_eq!(sh.prompt.phase, Phase::InCall);
        assert_eq!(sh.prompt.calls.len(), 1, "the list is kept while the end is unconfirmed");
        ciev(&mut sh, cind::IND_CALL, 1);
        clcc_reply(&mut sh, &["1,0,0,0,0,\"5551234\",129"]);
        clcc_reply(&mut sh, &["1,0,0,0,0,\"5551234\",129"]);
        assert_eq!(sh.prompt.phase, Phase::InCall);
        // hang up: the empty list confirms it
        ciev(&mut sh, cind::IND_CALL, 0);
        assert_eq!(sh.prompt.phase, Phase::InCall);
        clcc_reply(&mut sh, &[]);
        assert_eq!(sh.prompt.phase, Phase::Idle);
        assert!(sh.prompt.calls.is_empty());
    }
}
