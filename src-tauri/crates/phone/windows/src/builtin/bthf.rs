//! Interactive HFP HF backend over a raw `AF_BTH` RFCOMM socket: runs the
//! `hfp-profile` SLC, maps console commands to AT, and a reader thread handles
//! unsolicited AG lines. Control only; call audio stays on the phone.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::profile::at::{cmd, command_line, AtLine, AtParser};
use crate::profile::cind::{self, Indicators};
use crate::profile::slc::{Slc, SlcAction, SlcConfig};
use crate::profile::{CallerId, ChldSupport, InBandRing};

use super::btsock::{self, RawSock};
use super::BuiltinBackend;
use crate::command::{Command, RhAction};
use crate::prompt::{Phase, PromptState};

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
    /// `None` entries are not call-control actions and only keep the queue in step.
    pending: VecDeque<(Option<&'static str>, Instant)>,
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
    if sh.pending.len() >= MAX_PENDING {
        sh.pending.clear();
    }
    sh.pending.push_back((name, Instant::now()));
    let r = btsock::send_raw(sock, at);
    if r.is_err() {
        sh.pending.pop_back();
    }
    r
}

// a final result code answers the oldest pending command
fn on_final_result(sh: &mut Shared, line: &AtLine, now: Instant) -> Option<String> {
    let ok = match line {
        AtLine::Ok => true,
        AtLine::Error
        | AtLine::CmeError(_)
        | AtLine::NoCarrier
        | AtLine::Busy
        | AtLine::NoAnswer
        | AtLine::Delayed
        | AtLine::Blacklisted => false,
        _ => return None,
    };
    let (name, sent) = sh.pending.pop_front()?;
    let name = name?;
    let us = now.saturating_duration_since(sent).as_micros().min(u64::MAX as u128) as u64;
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
    /// Cleared by the reader when the socket drops; the hotkey watchdog reconnects on it.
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

    /// Ends any call (`AT+CHUP`) or redials (`AT+BLDN`), decided from the reader's
    /// live indicators with no round trip.
    pub fn toggle_call(&mut self) -> Vec<String> {
        if !self.is_connected() {
            return vec!["not connected".into()];
        }
        let on_call = {
            let sh = self.shared.lock().unwrap();
            sh.indicators.call() == 1
                || sh.indicators.callsetup() != 0
                || sh.indicators.callheld() != 0
        };
        if on_call {
            let mut out = vec![">> call active → ending it (AT+CHUP)".to_string()];
            out.extend(self.send(&cmd::chup(), Some("hang up")));
            out
        } else {
            let mut out = vec![">> idle → redialing last number (AT+BLDN)".to_string()];
            out.extend(self.send(&cmd::dial_last(), Some("redial")));
            out
        }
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
                return vec![
                    format!("connect failed: {e}"),
                    "the in-box Windows HFP is probably holding the channel: free it with an \
                     elevated Set up on the Phone calls row, then retry."
                        .into(),
                ];
            }
        };
        self.sock = Some(sock);

        let mut out = vec![format!(
            ">> connected to {name} over the built-in adapter (RFCOMM)"
        )];
        // control only: no codec negotiation, so iOS never offers this PC as a call-audio route
        let cfg = SlcConfig::default();
        let mut slc = Slc::new(cfg);
        let mut parser = AtParser::new();
        if let Err(e) = btsock::send_raw(sock, &slc.begin()) {
            return vec![format!("SLC send failed: {e}")];
        }
        let mut buf = [0u8; 512];
        let mut established = false;
        'slc: for _ in 0..128 {
            let n = match btsock::recv_raw(sock, &mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => return vec![format!("SLC recv failed: {e}")],
            };
            for line in parser.push(&buf[..n]) {
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => {
                            let _ = btsock::send_raw(sock, &b);
                        }
                        SlcAction::Established => established = true,
                        SlcAction::Failed(msg) => return vec![format!("SLC failed: {msg}")],
                    }
                }
            }
            if established && slc.is_idle() {
                break 'slc;
            }
        }
        {
            let mut sh = self.shared.lock().unwrap();
            sh.indicators = slc.indicators.clone();
            sh.chld = slc.chld.clone();
            sh.prompt.phase = Phase::Idle;
            sh.pending.clear();
        }
        out.push(format!(
            "   SLC established · AG features 0x{:04X} · CHLD {}",
            slc.ag_features,
            chld_summary(&slc.chld)
        ));
        out.push("   control only: call audio stays on the phone".into());

        // the reader prints the +CLCC reply for calls already up
        let shared = self.shared.clone();
        let stop = self.stop.clone();
        let alive = self.alive.clone();
        let changed = self.changed.clone();
        self.alive.store(true, Ordering::SeqCst);
        self.reader = Some(std::thread::spawn(move || {
            reader_loop(sock, shared, stop, alive, changed)
        }));
        let _ = send_tracked(sock, &self.shared, &cmd::clcc(), None);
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

        let at: Vec<u8> = match &cmd {
            Command::Dial(n) => cmd::dial(n),
            Command::DialLast => cmd::dial_last(),
            Command::Answer => cmd::answer(),
            Command::Reject | Command::Hangup(None) => cmd::chup(),
            Command::Hangup(Some(i)) => cmd::chld(&format!("1{i}")),
            Command::Hold | Command::Resume | Command::Swap | Command::AcceptWaiting => {
                cmd::chld("2")
            }
            Command::RejectWaiting => cmd::chld("0"),
            Command::EndAndAccept => cmd::chld("1"),
            Command::Merge => cmd::chld("3"),
            Command::TransferCalls => cmd::chld("4"),
            Command::Private(i) => cmd::chld(&format!("2{i}")),
            Command::Rh(a) => cmd::btrh(match a {
                RhAction::Hold => "0",
                RhAction::Accept => "1",
                RhAction::Reject => "2",
                RhAction::Query => "?",
            }),
            Command::Dtmf(digits) => {
                let mut lines = Vec::new();
                for c in digits.chars() {
                    lines.extend(self.send(&cmd::vts(c), Some("dtmf")));
                }
                return lines;
            }
            Command::Calls => cmd::clcc(),
            Command::At(raw) => command_line(raw),
            Command::Keypad => return vec!["keypad mode: type DTMF digits and press Enter".into()],
            _ => return vec![format!("{cmd:?}: not wired")],
        };
        self.send(&at, action_name(&cmd))
    }

    fn prompt(&self) -> PromptState {
        self.shared.lock().unwrap().prompt.clone()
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
        Some(Arc::new(move || shared.lock().unwrap_or_else(|e| e.into_inner()).prompt.clone()))
    }

    fn on_change(&mut self, f: Arc<dyn Fn() + Send + Sync>) {
        self.changed = Some(f);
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

/// Diagnostic: connect, run the SLC, print the raw AG stream for `duration_secs`,
/// optionally answering the first incoming call.
pub fn monitor(duration_secs: u64, auto_answer: bool) -> Result<(), String> {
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
    if auto_answer {
        crate::out::line(
            ">> auto-answer ON: will send ATA on the first RING, then hang up at the end.",
        );
    }
    let _ = btsock::send_raw(sock, &cmd::clcc());

    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let a2 = answered.clone();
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
                let incoming = matches!(&line, AtLine::Ring)
                    || matches!(&line, AtLine::Response { name, .. } if name == "CLIP");
                if auto_answer && incoming && !a2.swap(true, Ordering::SeqCst) {
                    let _ = btsock::send_raw(sock, &cmd::answer());
                    crate::out::line(">> [auto] sent ATA (answer)");
                    let _ = btsock::send_raw(sock, &cmd::clcc());
                }
            }
        }
    });

    std::thread::sleep(std::time::Duration::from_secs(duration_secs.max(1)));
    let _ = btsock::send_raw(sock, &cmd::chup());
    std::thread::sleep(std::time::Duration::from_millis(400));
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
    while !stop.load(Ordering::SeqCst) {
        let n = match btsock::recv_raw(sock, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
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
    // the hotkey watchdog reconnects on this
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

    let latency = on_final_result(&mut shared.lock().unwrap(), line, Instant::now());
    if let Some(json) = latency {
        crate::out::event(logging::latency::KIND, &json);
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
                    let who = match clip_name(args) {
                        Some(n) => format!("{} ({})", cid.number, n),
                        None => cid.number.clone(),
                    };
                    let mut sh = shared.lock().unwrap();
                    sh.prompt.phase = Phase::Ringing;
                    sh.prompt.ringing_number = Some(cid.number.clone());
                    crate::out::line(&format!(">> Incoming call from {who}  (answer / reject)"));
                }
            }
            "BCS" => {
                let codec = match args.trim() {
                    "1" => "CVSD",
                    "2" => "mSBC",
                    "3" => "LC3-SWB",
                    other => other,
                };
                crate::out::line(&format!(">> phone offered {codec} call audio; call audio stays on the phone"));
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
                    if let Some(nm) = sh.indicators.apply_ciev(idx, val) {
                        update_phase(&mut sh);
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
                        drop(sh);
                        if let Some(msg) = announce {
                            crate::out::line(&msg);
                        }
                        // HFP 1.8 call status sync: re-read +CLCC on any call state change
                        if refresh {
                            let _ = send_tracked(sock, shared, &cmd::clcc(), None);
                        }
                    }
                }
            }
            "CLCC" => crate::out::line(&format!(">> call: {args}")),
            "BSIR" => {
                let mode = InBandRing::from_bsir(args);
                shared.lock().unwrap().in_band_ring = Some(mode);
            }
            _ => {}
        },
        _ => {}
    }
}

fn update_phase(sh: &mut Shared) {
    let call = sh.indicators.call();
    let setup = sh.indicators.callsetup();
    sh.prompt.phase = if call == 1 {
        sh.prompt.in_call_secs = Some(0);
        Phase::InCall
    } else if setup == 1 {
        Phase::Ringing
    } else if setup == 2 || setup == 3 {
        Phase::InCall // outgoing dialing or alerting
    } else {
        sh.prompt.in_call_secs = None;
        sh.prompt.ringing_number = None;
        Phase::Idle
    };
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn each_action_reports_on_its_own_result_code_in_order() {
        let mut sh = Shared::default();
        let t0 = Instant::now();
        sh.pending.push_back((Some("answer"), t0));
        sh.pending.push_back((None, t0)); // the reader's AT+CLCC
        sh.pending.push_back((Some("hang up"), t0 + Duration::from_millis(5)));
        // Unsolicited lines answer nothing.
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
}
