//! The forwarding loop: capture -> encoder/coalescer -> GATT notify, plus toggle and teardown.
//! Every exit path sends release reports.

use std::time::{Duration, Instant};

use tetherly_windows::Ctx;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::MissedTickBehavior;

use crate::api::Command;
use crate::ble::{self, Ack, BleServer, GattEvent, LinkInfo, Target};
use crate::capture::{Capture, CaptureOpts, CaptureSignal, Note, SignalRx};
use crate::config::{initial_resolution, Config, Hotkey, Mode};
use crate::error::Result;
use crate::hid::events::{InputEvent, KeyId};
use crate::hid::{Coalescer, EncodedReport, Encoder};
use crate::stats::{latency_json, Stage};

/// `kind` of the state events sent through `ctx.event`.
pub const EVENT_KIND: &str = "hid";
/// `kind` of the live status snapshots (only when the status line is on).
pub const STATUS_KIND: &str = "hid-status";
/// `kind` of the per-second latency stages and connection interval changes.
pub const LATENCY_KIND: &str = logging::latency::KIND;
/// `feature` field of the latency events.
pub const FEATURE: &str = "remote-control";

/// The machine side of the coordinator: real BLE and input hooks in production,
/// fakes in the in-process tests.
pub(crate) trait Platform {
    type Server: Link;
    type Cap: CaptureCtl;
    /// Adapter check; returns the adapter's name.
    fn adapter_name(&self) -> Result<String>;
    fn pick_target(&self, preferred: Option<String>) -> Option<Target>;
    /// Remember the chosen target in the saved config.
    fn save_last_target(&self, name: &str);
    fn start_server(
        &self,
        config: Config,
        report_map: Vec<u8>,
        events: UnboundedSender<GattEvent>,
        maintain_device_id: Option<String>,
        ack_tx: UnboundedSender<Ack>,
    ) -> Result<Self::Server>;
    fn start_capture(&self, opts: CaptureOpts) -> Result<(Self::Cap, SignalRx)>;
    /// Process-wide tuning held for the run, and a boost for the calling
    /// (loop) thread. `None` where the platform has none (the fakes).
    fn tune(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

pub(crate) trait Link {
    fn notify(&self, report: EncodedReport);
    fn stop(self);
}

pub(crate) trait CaptureCtl {
    fn set_capture(&self, on: bool);
    fn is_capturing(&self) -> bool;
    fn set_exclusive(&self, on: bool);
    fn is_exclusive(&self) -> bool;
    fn stop(self);
}

impl Link for BleServer {
    fn notify(&self, report: EncodedReport) {
        BleServer::notify(self, report)
    }
    fn stop(self) {
        BleServer::stop(self)
    }
}

impl CaptureCtl for Capture {
    fn set_capture(&self, on: bool) {
        Capture::set_capture(self, on)
    }
    fn is_capturing(&self) -> bool {
        Capture::is_capturing(self)
    }
    fn set_exclusive(&self, on: bool) {
        Capture::set_exclusive(self, on)
    }
    fn is_exclusive(&self) -> bool {
        Capture::is_exclusive(self)
    }
    fn stop(self) {
        Capture::stop(self)
    }
}

/// The real Bluetooth peripheral and input hooks.
pub(crate) struct Real;

impl Platform for Real {
    type Server = BleServer;
    type Cap = Capture;

    fn adapter_name(&self) -> Result<String> {
        ble::on_winrt(|| {
            let info = ble::get_adapter_info()?;
            ble::require_peripheral_capable(&info)?;
            Ok(info.name)
        })
    }

    fn pick_target(&self, preferred: Option<String>) -> Option<Target> {
        ble::on_winrt(move || Ok(select_target(ble::targets::list_targets()?, preferred.as_deref())))
            .ok()
            .flatten()
    }

    fn save_last_target(&self, name: &str) {
        // only the target; this run's flags stay out of the saved config
        let mut saved = Config::load();
        saved.last_target = Some(name.to_string());
        let _ = saved.save();
    }

    fn start_server(
        &self,
        config: Config,
        report_map: Vec<u8>,
        events: UnboundedSender<GattEvent>,
        maintain_device_id: Option<String>,
        ack_tx: UnboundedSender<Ack>,
    ) -> Result<BleServer> {
        BleServer::start(config.gatt(), report_map, events, maintain_device_id, ack_tx, crate::tuning::hot_thread)
    }

    fn start_capture(&self, opts: CaptureOpts) -> Result<(Capture, SignalRx)> {
        Capture::start(opts)
    }

    fn tune(&self) -> Option<Box<dyn std::any::Any>> {
        let process = crate::tuning::acquire_process();
        let boost = crate::tuning::hot_thread(true);
        Some(Box::new((process, boost)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Advertising,
    Connected,
    Capturing,
}

impl State {
    fn label(self) -> &'static str {
        match self {
            State::Advertising => "advertising",
            State::Connected => "connected",
            State::Capturing => "CAPTURING",
        }
    }
}

/// Recovers a lost ack and flushes trailing motion; armed only while something is pending.
const SAFETY_TICK: Duration = Duration::from_millis(50);

/// How long a lock waits for the phone to subscribe before it gives up with `lock-timeout`. iOS
/// subscribed within 3 to 20 s of the service going up in the owner's runs.
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(25);

/// A lock asked for while no input report is subscribed: when it gives up.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LockWait {
    until: Option<Instant>,
}

impl LockWait {
    /// `Command::Lock` came: waits from now unless the phone is subscribed (or a wait runs).
    pub(crate) fn ask(&mut self, subscribers: usize, now: Instant, wait: Duration) {
        if subscribers > 0 {
            self.until = None;
        } else if self.until.is_none() {
            self.until = Some(now + wait);
        }
    }

    /// Subscribed, let go or done: nothing waits.
    pub(crate) fn clear(&mut self) {
        self.until = None;
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.until
    }

    /// True once, when the wait ran out; the wait is over then.
    pub(crate) fn expired(&mut self, now: Instant) -> bool {
        match self.until {
            Some(t) if now >= t => {
                self.until = None;
                true
            }
            _ => false,
        }
    }
}

/// Hotkey and command starts use `mode`; an automatic start is exclusive only if the run asked.
#[derive(Debug, Clone, Copy)]
struct Exclusivity {
    mode: Mode,
    requested: bool,
}

impl Exclusivity {
    fn for_start(self, automatic: bool) -> bool {
        self.mode == Mode::Exclusive && (!automatic || self.requested)
    }
}

struct Out<'a, L: Link> {
    link: &'a L,
    in_flight: usize,
    credits: usize,
    reports_since: u64,
    last_notify: Option<Instant>,
    to_notify: Stage,
    in_notify: Stage,
}

impl<L: Link> Out<'_, L> {
    /// Sends while a credit is free. Each report folds in all motion so far, so the pointer
    /// never lags in a late burst.
    fn pump(&mut self, coalescer: &mut Coalescer, encoder: &Encoder) {
        while self.in_flight < self.credits {
            let Some((report, at)) = coalescer.drain_tick_timed(encoder) else { break };
            let now = Instant::now();
            if let Some(at) = at {
                self.to_notify.record(now.saturating_duration_since(at).as_micros() as u64);
            }
            if report.report_id == crate::hid::usage::REPORT_ID_KEYBOARD {
                tracing::debug!("[KEY] notify keyboard report {:02x?}", report.payload);
            }
            self.in_flight += 1;
            self.reports_since += 1;
            self.last_notify = Some(now);
            self.link.notify(report);
        }
    }
}

/// Returns on stop or a startup error. `exclusive_requested`: see `api::Options::mode`.
pub(crate) async fn run<P: Platform>(
    platform: &P,
    config: Config,
    headless: bool,
    exclusive_requested: bool,
    ctx: &Ctx,
    mut stop_rx: UnboundedReceiver<()>,
    mut cmd_rx: UnboundedReceiver<Command>,
) -> Result<()> {
    let excl = Exclusivity { mode: config.mode, requested: exclusive_requested };

    // held until the loop returns
    let _tuning = if config.tuning { platform.tune() } else { None };

    let adapter_name = platform.adapter_name()?;
    ctx.out(&format!("[\u{2713}] Adapter: {adapter_name}  \u{2014} peripheral role supported"));

    let target = platform.pick_target(config.last_target.clone());
    let target_name = target.as_ref().map(|t| t.name.clone());
    let target_id = target.as_ref().map(|t| t.id.clone());
    match &target_name {
        Some(name) => {
            ctx.out(&format!("[\u{2713}] Target: {name}  \u{2014} input will be sent here."));
            platform.save_last_target(name);
        }
        None => ctx.out(&format!(
            "\nNo bonded target yet. On the target device, open Bluetooth settings and\n\
             connect to \"{}\" \u{2014} it connects to THIS PC and will not appear in\n\
             Windows' own paired-devices list.",
            config.device_name
        )),
    }

    let report_map = config.report_map();
    let (gatt_tx, mut gatt_rx) = unbounded_channel::<GattEvent>();
    let (ack_tx, mut ack_rx) = unbounded_channel::<Ack>();
    // diagnostic only: iOS must stay free to connect to us as the central
    let maintain_id = if config.maintain_link { target_id.clone() } else { None };
    let ble_server = platform.start_server(config.clone(), report_map, gatt_tx, maintain_id, ack_tx)?;
    ctx.out(&format!("[\u{2713}] Advertising as HID keyboard/mouse: \"{}\"", config.device_name));
    event(ctx, serde_json::json!({ "event": "advertising", "name": config.device_name }));

    // exclusive is set per start
    let hotkey = Hotkey::parse(&config.hotkey)?;
    let (capture, mut capture_rx) = platform.start_capture(CaptureOpts {
        hotkey,
        exclusive: false,
    })?;

    if config.auto_start {
        ctx.out(&format!(
            "\nForwarding will START automatically as soon as {} connects over Bluetooth.\n\
             Press {} to toggle capture on/off. Ctrl+C to quit.\n",
            target_name.as_deref().unwrap_or("the target"),
            config.hotkey
        ));
        if config.mode == Mode::Exclusive && !exclusive_requested {
            ctx.out("Automatic start shares the PC's input. Pass --mode exclusive to take it over.");
        }
    } else {
        ctx.out(&format!(
            "\nPress {} to START/STOP forwarding your keyboard/mouse. Ctrl+C to quit.\n",
            config.hotkey
        ));
    }

    let mut encoder = Encoder::new(config.consumer);
    crate::config::set_ios_shortcuts_live(config.ios_shortcuts);
    encoder.set_ios_shortcuts(config.ios_shortcuts);
    let mut coalescer = Coalescer::new(128);
    coalescer.set_scroll_steps(config.scroll_step, config.pan_step);
    coalescer.set_side_rate(config.sidescroll_speed);
    coalescer.set_side_easing(config.sidescroll_easing.to_fn());
    coalescer.set_vert_rate(config.scroll_speed);
    coalescer.set_vert_easing(config.scroll_easing.to_fn());
    let initial_res = initial_resolution(config.hires_scroll);
    let reset_resolution = |c: &mut Coalescer| c.set_hires(initial_res & 0b0011 != 0, initial_res & 0b1100 != 0);
    reset_resolution(&mut coalescer);
    let mut state = State::Advertising;
    let mut subscribers = 0usize;
    // Command::Lock: take input exclusively now, or when the phone connects
    let mut want_lock = false;
    let mut lock_wait = LockWait::default();
    let mut link_params: Option<LinkInfo> = None;

    let mut safety = tokio::time::interval(SAFETY_TICK);
    safety.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut status_timer = tokio::time::interval(Duration::from_millis(400));
    let mut latency_timer = tokio::time::interval(Duration::from_secs(1));
    latency_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut out = Out {
        link: &ble_server,
        in_flight: 0,
        credits: config.notify_credits.clamp(1, 4) as usize,
        reports_since: 0,
        last_notify: None,
        to_notify: Stage::new("input to notify call"),
        in_notify: Stage::new("notify call"),
    };

    let mut events_since = 0u64;
    let mut counter_window = Instant::now();

    if !ctx.stop.is_stopped() {
        ctx.ready("");
    }

    let result = loop {
        let armed = out.in_flight > 0 || coalescer.has_pending();
        let lock_deadline = lock_wait.deadline();
        let lock_sleep = tokio::time::Instant::from_std(lock_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600)));
        tokio::select! {
            biased;

            Some(()) = stop_rx.recv() => {
                break Ok(());
            }

            // the phone never took the keyboard: say so instead of waiting for ever
            _ = tokio::time::sleep_until(lock_sleep), if lock_deadline.is_some() => {
                if lock_wait.expired(Instant::now()) && want_lock && subscribers == 0 {
                    want_lock = false;
                    bluetooth::hid_diag!("lock: given up, the phone did not subscribe to the keyboard in {} s", LOCK_WAIT.as_secs());
                    ctx.out("The phone did not connect the keyboard and mouse; the lock was given up.");
                    event(ctx, serde_json::json!({ "event": "lock-timeout", "waited_s": LOCK_WAIT.as_secs() }));
                }
            }

            // before input, so a fast mouse cannot starve the sender
            Some(ack) = ack_rx.recv() => {
                out.in_flight = out.in_flight.saturating_sub(1);
                out.in_notify.record(ack.notify_us as u64);
                out.pump(&mut coalescer, &encoder);
            }

            sig = capture_rx.recv() => {
                // drain the whole burst, then send once
                let mut next = Some(sig);
                while let Some(sig) = next {
                    match sig {
                        CaptureSignal::Input(ev, at) => {
                            events_since += 1;
                            let ev = if config.shift_as_fn { remap_shift_as_fn(ev) } else { ev };
                            // the setting can change while forwarding (the mirror window's toggle)
                            encoder.set_ios_shortcuts(crate::config::ios_shortcuts_live());
                            coalescer.push_event_at(&mut encoder, ev, at);
                        }
                        CaptureSignal::ToggleCapture => {
                            bluetooth::hid_diag!("lock: hotkey toggles forwarding {}", if capture.is_capturing() { "off" } else { "on" });
                            toggle(&capture, excl, &mut state, subscribers, &mut encoder, &mut coalescer, &ble_server, ctx);
                            want_lock &= capture.is_capturing();
                        }
                        CaptureSignal::Escape => {
                            bluetooth::hid_diag!("lock: let go by the capture layer ({})", crate::capture::escape_reason());
                            want_lock = false;
                            lock_wait.clear();
                            escape(&capture, &mut state, subscribers, &mut encoder, &mut coalescer, &ble_server, ctx);
                        }
                        CaptureSignal::Note(n) => log_note(n),
                    }
                    next = capture_rx.try_recv();
                }
                out.pump(&mut coalescer, &encoder);
            }

            Some(ev) = gatt_rx.recv() => {
                match ev {
                    GattEvent::SubscribersChanged(n) => {
                        let was = subscribers;
                        subscribers = n;
                        bluetooth::hid_diag!("link: {n} input report subscription(s) (was {was})");
                        if n > 0 {
                            lock_wait.clear();
                        }
                        if n == 0 && was > 0 {
                            if capture.is_capturing() {
                                bluetooth::hid_diag!("lock: off, the phone dropped every subscription");
                            }
                            event(ctx, serde_json::json!({ "event": "disconnected" }));
                            want_lock = false;
                            // drop capture and release everything
                            if capture.is_capturing() {
                                capture.set_capture(false);
                                capture.set_exclusive(false);
                                release_and_flush(&mut encoder, &mut coalescer, &ble_server);
                                forwarding_event(ctx, false);
                            }
                            reset_resolution(&mut coalescer);
                            link_params = None;
                            state = State::Advertising;
                        } else if n > 0 && was == 0 {
                            event(ctx, serde_json::json!({
                                "event": "connected",
                                "target": target_name,
                                "subscribers": n,
                            }));
                            if want_lock {
                                lock(&capture, &mut state, ctx);
                            } else if config.auto_start && !capture.is_capturing() {
                                capture.set_exclusive(excl.for_start(true));
                                capture.set_capture(true);
                                state = State::Capturing;
                                ctx.out(&format!(
                                    "\n[\u{2713}] {} connected \u{2014} forwarding STARTED. \
                                     Press {} to toggle capture off/on.",
                                    target_name.as_deref().unwrap_or("Target"),
                                    config.hotkey
                                ));
                                forwarding_event(ctx, true);
                            } else if !capture.is_capturing() {
                                state = State::Connected;
                            }
                        }
                    }
                    GattEvent::ScrollResolution { wheel, pan } => {
                        coalescer.set_hires(wheel, pan);
                        let (w, p) = coalescer.multipliers();
                        ctx.out(&format!("Smooth scrolling: wheel {w}x, pan {p}x (set by the phone)"));
                    }
                    GattEvent::Link(info) => {
                        report_link(ctx, &info, &mut link_params);
                    }
                }
            }

            Some(cmd) = cmd_rx.recv() => {
                let capturing = capture.is_capturing();
                let flip = match cmd {
                    Command::StartForwarding => !capturing,
                    Command::StopForwarding => capturing,
                    Command::Toggle => true,
                    Command::Lock => {
                        want_lock = true;
                        lock_wait.ask(subscribers, Instant::now(), LOCK_WAIT);
                        if subscribers > 0 {
                            lock(&capture, &mut state, ctx);
                        } else {
                            bluetooth::hid_diag!("lock: asked for, waiting for the phone to subscribe (up to {} s)", LOCK_WAIT.as_secs());
                            event(ctx, serde_json::json!({ "event": "lock-pending" }));
                        }
                        false
                    }
                };
                if flip {
                    bluetooth::hid_diag!("lock: command {cmd:?} turns forwarding {}", if capturing { "off" } else { "on" });
                }
                if flip {
                    toggle(&capture, excl, &mut state, subscribers, &mut encoder, &mut coalescer, &ble_server, ctx);
                    out.pump(&mut coalescer, &encoder);
                }
                want_lock &= capture.is_capturing() || matches!(cmd, Command::Lock);
                if !want_lock {
                    lock_wait.clear();
                }
            }

            _ = safety.tick(), if armed => {
                // lost ack (a failed notify): free the credit
                if out.in_flight > 0 {
                    if let Some(t) = out.last_notify {
                        if t.elapsed() > Duration::from_millis(150) {
                            out.in_flight = 0;
                        }
                    }
                }
                out.pump(&mut coalescer, &encoder);
            }

            _ = latency_timer.tick() => {
                if let Some(json) = latency_json(FEATURE, &mut [&mut out.to_notify, &mut out.in_notify]) {
                    ctx.event(LATENCY_KIND, &json);
                }
            }

            _ = status_timer.tick(), if !headless => {
                let elapsed = counter_window.elapsed().as_secs_f64().max(0.001);
                let eps = (events_since as f64 / elapsed).round() as u64;
                let rps = (out.reports_since as f64 / elapsed).round() as u64;
                events_since = 0;
                out.reports_since = 0;
                counter_window = Instant::now();
                paint_status(ctx, state, target_name.as_deref(), subscribers, capture.is_capturing(), capture.is_exclusive(), eps, rps, out.last_notify);
            }
        }
    };

    ctx.out("\nShutting down \u{2014} releasing all keys/buttons\u{2026}");
    let was_capturing = capture.is_capturing();
    bluetooth::hid_diag!("remote control stopping (forwarding was {})", if was_capturing { "on" } else { "off" });
    capture.set_capture(false);
    capture.set_exclusive(false);
    for report in encoder.release_all() {
        ble_server.notify(report);
    }
    drop(out);
    ble_server.stop();
    capture.stop();
    if was_capturing {
        forwarding_event(ctx, false);
    }
    result
}

pub(crate) fn event(ctx: &Ctx, v: serde_json::Value) {
    let l = LISTENER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(f) = l {
        f(&v);
    }
    ctx.event(EVENT_KIND, &v.to_string());
}

pub type Listener = std::sync::Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

static LISTENER: std::sync::Mutex<Option<Listener>> = std::sync::Mutex::new(None);

/// In-process observer of the `hid` events (forwarding on or off, lock pending, connected),
/// called on the forwarding loop at once, unbatched: the mirror window's pointer lock.
pub fn set_listener(f: Option<Listener>) {
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = f;
}

/// Command::Lock with the phone connected: take input exclusively, capturing or not.
fn lock<C: CaptureCtl>(capture: &C, state: &mut State, ctx: &Ctx) {
    bluetooth::hid_diag!("lock: on, the PC's keyboard and mouse go to the phone only");
    capture.set_exclusive(true);
    capture.set_capture(true);
    *state = State::Capturing;
    event(ctx, serde_json::json!({ "event": "forwarding", "on": true, "exclusive": true }));
}

pub(crate) fn forwarding_event(ctx: &Ctx, on: bool) {
    event(ctx, serde_json::json!({ "event": "forwarding", "on": on }));
}

/// Log the link news; a changed interval also goes out as a latency event.
fn report_link(ctx: &Ctx, info: &LinkInfo, last: &mut Option<LinkInfo>) {
    match info {
        LinkInfo::Requested { ok: true, detail } => ctx.out(&format!("Fast link requested: {detail}")),
        LinkInfo::Requested { ok: false, detail } => ctx.out(&format!("Fast link not set: {detail}")),
        LinkInfo::Params { interval_us, latency, timeout_ms } => {
            if last.as_ref() == Some(info) {
                return;
            }
            *last = Some(info.clone());
            ctx.out(&format!(
                "Link interval {} ms, peripheral latency {latency}, timeout {timeout_ms} ms",
                *interval_us as f64 / 1000.0
            ));
            ctx.event(
                LATENCY_KIND,
                &serde_json::json!({
                    "feature": FEATURE,
                    "event": "connection interval",
                    "interval_us": interval_us,
                    "latency": latency,
                    "timeout_ms": timeout_ms,
                })
                .to_string(),
            );
        }
    }
}

/// What the capture hotkey does: flip forwarding, releasing everything on the way off.
#[allow(clippy::too_many_arguments)]
fn toggle<C: CaptureCtl, L: Link>(
    capture: &C,
    excl: Exclusivity,
    state: &mut State,
    subscribers: usize,
    encoder: &mut Encoder,
    coalescer: &mut Coalescer,
    ble_server: &L,
    ctx: &Ctx,
) {
    let now_on = !capture.is_capturing();
    if now_on {
        capture.set_exclusive(excl.for_start(false));
        capture.set_capture(true);
        *state = State::Capturing;
    } else {
        capture.set_capture(false);
        capture.set_exclusive(false);
        *state = if subscribers > 0 { State::Connected } else { State::Advertising };
        release_and_flush(encoder, coalescer, ble_server);
    }
    forwarding_event(ctx, now_on);
}

/// The capture thread's news, written here so it never waits on a file.
fn log_note(n: Note) {
    match n {
        Note::Rehooked(why) => {
            tracing::info!("input hooks reinstalled ({why})");
            bluetooth::hid_diag!("capture: input hooks reinstalled ({why})");
        }
        Note::Leaked { keys, vk } => {
            tracing::warn!("{keys} key(s) passed the keyboard hook while input was taken");
            bluetooth::hid_diag!("capture: {keys} key(s) passed the keyboard hook while input was taken (vk {vk:#04x}); forwarded from raw input");
        }
        Note::Resynced { keys, why } => {
            tracing::info!("{keys} held key(s) released on the phone ({why})");
            bluetooth::hid_diag!("capture: {keys} held key(s) were up on the PC and are released on the phone ({why})");
        }
    }
}

/// The capture layer let go (Escape held) and may already have turned itself
/// off: release the held button and keys on the phone at once, and always say forwarding is off
/// so the mirror window lets the cursor go.
fn escape<C: CaptureCtl, L: Link>(
    capture: &C,
    state: &mut State,
    subscribers: usize,
    encoder: &mut Encoder,
    coalescer: &mut Coalescer,
    ble_server: &L,
    ctx: &Ctx,
) {
    capture.set_capture(false);
    capture.set_exclusive(false);
    *state = if subscribers > 0 { State::Connected } else { State::Advertising };
    release_and_flush(encoder, coalescer, ble_server);
    forwarding_event(ctx, false);
}

/// Left Shift becomes Caps Lock on the target only (iPad Globe key). Right Shift is untouched.
pub(crate) fn remap_shift_as_fn(ev: InputEvent) -> InputEvent {
    const VK_LSHIFT: u16 = 0xA0;
    const VK_CAPITAL: u16 = 0x14;
    match ev {
        InputEvent::KeyDown(k) if k.vk == VK_LSHIFT => {
            InputEvent::KeyDown(KeyId::new(VK_CAPITAL, false))
        }
        InputEvent::KeyUp(k) if k.vk == VK_LSHIFT => {
            InputEvent::KeyUp(KeyId::new(VK_CAPITAL, false))
        }
        other => other,
    }
}

/// Release reports go out at once, without waiting for credits.
fn release_and_flush<L: Link>(encoder: &mut Encoder, coalescer: &mut Coalescer, ble_server: &L) {
    coalescer.push_event(encoder, InputEvent::ReleaseAll);
    while let Some(report) = coalescer.drain_tick(encoder) {
        ble_server.notify(report);
    }
}

/// `--target` / last target first, then any connected, then any bonded.
fn select_target(targets: Vec<Target>, preferred: Option<&str>) -> Option<Target> {
    if let Some(p) = preferred {
        if let Some(t) = targets.iter().find(|t| t.matches(p)) {
            return Some(t.clone());
        }
    }
    if let Some(t) = targets.iter().find(|t| t.connected) {
        return Some(t.clone());
    }
    if let Some(t) = targets.iter().find(|t| t.bonded) {
        return Some(t.clone());
    }
    targets.into_iter().next()
}

/// One status snapshot. `line` is the exe's `\r` status line, unterminated.
#[allow(clippy::too_many_arguments)]
fn paint_status(
    ctx: &Ctx,
    state: State,
    target_name: Option<&str>,
    subscribers: usize,
    capturing: bool,
    exclusive: bool,
    eps: u64,
    rps: u64,
    last_notify: Option<Instant>,
) {
    let target = match target_name {
        Some(name) => {
            let readiness = if subscribers > 0 { "connected" } else { "waiting" };
            format!("{name} [{readiness}]")
        }
        None if subscribers > 0 => format!("{subscribers} client(s)"),
        None => "no target".to_string(),
    };
    let suppressed = if capturing && exclusive {
        " (local input suppressed)"
    } else {
        ""
    };
    let last_ms = last_notify.map(|t| t.elapsed().as_secs_f64() * 1000.0);
    let last = match last_ms {
        Some(ms) => format!("{ms:.1} ms ago"),
        None => "\u{2014}".to_string(),
    };
    let line = format!(
        "\rStatus: {} \u{2014} {} \u{2014} {}{}   events/s: {}  reports/s: {}  last: {}      ",
        state.label(),
        target,
        if capturing { "capture ON" } else { "capture OFF" },
        suppressed,
        eps,
        rps,
        last,
    );
    let snapshot = serde_json::json!({
        "state": state.label(),
        "target": target,
        "capturing": capturing,
        "events_per_sec": eps,
        "reports_per_sec": rps,
        "last_notify_ms": last_ms,
        "line": line,
    });
    ctx.event(STATUS_KIND, &snapshot.to_string());
}

#[cfg(test)]
mod lock_wait_tests {
    use super::*;

    #[test]
    fn a_lock_without_the_phone_gives_up_once() {
        let t0 = Instant::now();
        let mut w = LockWait::default();
        w.ask(0, t0, LOCK_WAIT);
        assert_eq!(w.deadline(), Some(t0 + LOCK_WAIT));
        assert!(!w.expired(t0 + LOCK_WAIT - Duration::from_millis(1)));
        assert!(w.expired(t0 + LOCK_WAIT));
        // once only: the window hears one lock-timeout
        assert!(!w.expired(t0 + LOCK_WAIT * 2));
        assert_eq!(w.deadline(), None);
    }

    #[test]
    fn a_second_ask_keeps_the_first_deadline() {
        let t0 = Instant::now();
        let mut w = LockWait::default();
        w.ask(0, t0, LOCK_WAIT);
        w.ask(0, t0 + Duration::from_secs(5), LOCK_WAIT);
        assert_eq!(w.deadline(), Some(t0 + LOCK_WAIT));
    }

    #[test]
    fn a_subscribed_phone_never_waits() {
        let t0 = Instant::now();
        let mut w = LockWait::default();
        w.ask(1, t0, LOCK_WAIT);
        assert_eq!(w.deadline(), None);
        w.ask(0, t0, LOCK_WAIT);
        w.clear();
        assert!(!w.expired(t0 + LOCK_WAIT));
    }
}
