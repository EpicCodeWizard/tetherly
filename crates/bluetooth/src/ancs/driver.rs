//! Connection lifecycle for a bonded phone: connect, discover ANCS, feed the
//! engine and run its actions, reconnect with backoff. The only writer of the
//! Control Point.

//!
//! The engine and the presenter live in the feature crates; the driver reaches
//! them through [`AncsEngine`] and [`AncsFeature`].

use super::ams_link::{AmsLink, ConnParamPolicy, ConnParams};
use super::error::AppResult;
use super::events::{ConnectionPhase, PairingPhase};
use super::gatt::{AncsClient, Notify, Source};
use crate::link::{self, FastLink, FastLinkError, ParamsWatch};
use super::pairing;
use logging::timeline::{Exchange, Tracker};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use windows::core::HSTRING;
use windows::Devices::Bluetooth::BluetoothLEDevice;
use windows::Devices::Bluetooth::GenericAttributeProfile::{GattDeviceService, GattSession};

/// The ANCS state machine, as the driver feeds it (`notifications_ios::engine::Engine`).
pub trait AncsEngine {
    /// What one step asks for: events, toasts and at most one Control Point write.
    type Actions;
    fn write(actions: &Self::Actions) -> Option<Vec<u8>>;
    /// A Data Source response finished (complete or malformed) this step.
    fn response_complete(actions: &Self::Actions) -> bool;
    fn on_notification_source(&mut self, bytes: &[u8]) -> Self::Actions;
    fn on_data_source(&mut self, bytes: &[u8]) -> Self::Actions;
    fn on_command_timeout(&mut self) -> Self::Actions;
    fn on_command_written(&mut self) -> Self::Actions;
    fn on_command_error(&mut self, detail: &str) -> Self::Actions;
    fn in_flight_info(&self) -> Option<(u32, Exchange)>;
    fn in_flight_expects_response(&self) -> bool;
    fn command_timeout(&self) -> Duration;
}

/// The feature side of the driver: settings, sink, engine session state, the
/// presenter (toasts) and what the actions do on Windows.
pub trait AncsFeature {
    type Engine: AncsEngine;
    /// Shows the toasts; built per connection.
    type Presenter;
    /// A click or dismissal coming back from the presenter.
    type Interaction: Send + 'static;

    fn connection(&mut self, phase: ConnectionPhase);
    fn pairing(&mut self, phase: PairingPhase);
    fn error(&mut self, detail: String);
    /// A fresh engine carrying the session state over.
    fn new_engine(&mut self) -> Self::Engine;
    /// Service Changed: rebuild the engine; session state carries over.
    fn rebuild_engine(&mut self, engine: Self::Engine) -> Self::Engine;
    /// The connection ended: keep the engine's session state.
    fn retire_engine(&mut self, engine: Self::Engine);
    /// Built and warmed up per connection.
    fn new_presenter(
        &mut self,
        interactions: mpsc::UnboundedSender<Self::Interaction>,
    ) -> AppResult<Self::Presenter>;
    fn on_interaction(
        &mut self,
        engine: &mut Self::Engine,
        interaction: Self::Interaction,
    ) -> <Self::Engine as AncsEngine>::Actions;
    /// Runs the actions' toasts, then their events.
    fn emit(
        &mut self,
        actions: <Self::Engine as AncsEngine>::Actions,
        presenter: &mut Self::Presenter,
        latency: &mut Tracker,
    );
}

pub struct Driver<F: AncsFeature> {
    feature: F,
    conn_params: ConnParamPolicy,
    media: Option<Arc<dyn AmsLink>>,
    reconnect: Reconnect,
    latency: Tracker,
}

impl<F: AncsFeature> Driver<F> {
    pub fn new(feature: F, conn_params: ConnParamPolicy, media: Option<Arc<dyn AmsLink>>) -> Self {
        Driver {
            feature,
            conn_params,
            media,
            reconnect: Reconnect::default(),
            latency: Tracker::new(),
        }
    }

    pub async fn run(
        &mut self,
        mut device_id: HSTRING,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> AppResult<()> {
        // before setup completes the ANCS central would pair on its own
        crate::gate::check().map_err(super::error::AppError::Bluetooth)?;
        // radio on wakes a waiting reconnect; radio off ends a stream at once
        let (radio_tx, mut radio_rx) = mpsc::unbounded_channel::<bool>();
        let _radio_watch = RadioWatch::start(radio_tx);
        // setup bonding another phone while this one is away moves the wait to it
        let mut hint_rx = pairing::hint_changes();
        let mut nudge_rx = nudges();
        let mut first = true;
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            if !std::mem::take(&mut first) {
                super::timing::begin("ANCS reconnect");
            }
            // this attempt is the answer to every nudge so far
            nudge_rx.borrow_and_update();

            let outcome = match self
                .connect_and_stream(&device_id, &mut shutdown, &mut radio_rx, &mut hint_rx, &mut nudge_rx)
                .await
            {
                Ok(StreamExit::Shutdown) => return Ok(()),
                Ok(StreamExit::Nudged) => Outcome::Nudged,
                Ok(StreamExit::Retarget(id)) => {
                    tracing::info!("moving to the phone setup bonded");
                    device_id = id;
                    continue;
                }
                Ok(StreamExit::Disconnected) => {
                    self.feature.connection(ConnectionPhase::Disconnected {
                        reason: "link dropped".into(),
                    });
                    Outcome::Dropped
                }
                Err(e) => {
                    // sharing off: the bond is fine and the user may turn it on any time, so
                    // report once and keep retrying
                    let off = match &e {
                        super::error::AppError::Bluetooth(msg) => sharing_off(msg),
                        _ => false,
                    };
                    if off {
                        let detail = e.to_string();
                        log_stream_error(&detail);
                        self.feature.error(format!("{SHARING_OFF}: {detail}"));
                    }
                    // a stale bond never fixes itself: no retry loop
                    if let (super::error::AppError::Bluetooth(msg), false) = (&e, off) {
                        if msg.contains("security error") || msg.contains("access denied") {
                            // the evidence for "the iPhone forgot this PC", in connectivity.log
                            crate::btlog::log(serde_json::json!({
                                "ancs": "security error", "detail": msg,
                                "no_bond_on_phone": crate::nobond::in_detail(msg),
                                "device": device_id.to_string_lossy(),
                            }));
                            self.feature.pairing(PairingPhase::SecurityError {
                                detail: msg.clone(),
                            });
                            logging::console::NOTIFICATIONS.err_text(&format!(
                                "\n{}\n",
                                pairing::security_recovery_text()
                            ));
                            return Err(e);
                        }
                    }
                    let detail = e.to_string();
                    if !off {
                        log_stream_error(&detail);
                        self.feature.error(format!("stream error: {detail}"));
                    }
                    // one more attempt that reached the phone and never subscribed
                    if crate::stale::ancs_failure_counts(&detail) {
                        crate::stale::note(crate::stale::Event::AncsFailed);
                    }
                    if off {
                        Outcome::Failed
                    } else if is_canceled(&detail) || super::gatt::is_timed_out(&detail) {
                        // no answer from the phone is no answer about sharing: a fresh
                        // connection at once
                        Outcome::Canceled
                    } else if is_unreachable(&detail) {
                        // back to the event-driven wait
                        Outcome::Dropped
                    } else {
                        Outcome::Failed
                    }
                }
            };

            self.reconnect.streamed_now = false;
            let (attempt, delay) = self.reconnect.next(outcome);
            self.feature.connection(ConnectionPhase::Reconnecting {
                attempt,
                delay_ms: delay.as_millis() as u64,
            });
            if delay.is_zero() {
                continue;
            }
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { return Ok(()); }
                    }
                    Some(on) = radio_rx.recv() => {
                        if on { break; }
                    }
                    r = nudge_rx.changed() => if r.is_ok() { break },
                }
            }
        }
    }

    async fn connect_and_stream(
        &mut self,
        device_id: &HSTRING,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
        radio_rx: &mut mpsc::UnboundedReceiver<bool>,
        hint_rx: &mut tokio::sync::watch::Receiver<u64>,
        nudge_rx: &mut tokio::sync::watch::Receiver<u64>,
    ) -> AppResult<StreamExit> {
        self.feature.connection(ConnectionPhase::WaitingForPhone);
        super::timing::mark("connecting");

        // a maintained session keeps the link up through discovery; without it
        // the probe link drops and races discovery (0x800704C7)
        let device = pairing::open_device(device_id)?;
        super::timing::mark("device opened");
        // registered before the wait so a reconnect is event driven; the guard
        // unhooks it on every exit
        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<bool>();
        let _conn_watch = ConnWatch::start(&device, conn_tx)?;
        let (session, service) =
            match wait_for_connection(&device, device_id, shutdown, &mut conn_rx, radio_rx, hint_rx, nudge_rx).await? {
                Wait::Up(s, svc) => (s, svc),
                Wait::Shutdown => return Ok(StreamExit::Shutdown),
                Wait::Retarget(id) => return Ok(StreamExit::Retarget(id)),
            };
        super::timing::mark("phone reachable");
        // events from before the link came up are stale
        while conn_rx.try_recv().is_ok() {}
        while radio_rx.try_recv().is_ok() {}
        // a closed session stops notifications without ConnectionStatusChanged
        // when another holder keeps the device connected
        let (closed_tx, mut closed_rx) = mpsc::unbounded_channel::<()>();
        let _session_watch = SessionWatch::start(&session, closed_tx);

        // the stable preset, not ThroughputOptimized: iOS renegotiates a request outside Apple's
        // rules, and the renewals that followed fought it; this one also lifts iOS's 720 ms
        // supervision timeout to seconds
        // asked only to lift a timeout shorter than the preset's: on a link iOS already runs at
        // 9600 ms the request cut it to 4000 ms and made iOS renegotiate
        let wants = self.conn_params == ConnParamPolicy::Always;
        let mut fast_link = if wants && link::stable_needed_now(&device) {
            crate::btlog::log(serde_json::json!({ "ancs": "connection parameters", "asked": link::stable_preset_text() }));
            match FastLink::request_stable(&device).map_err(|e| match e {
                FastLinkError::Unavailable(e) => {
                    format!("fast connection parameters unavailable (Windows 11 only): {e}")
                }
                FastLinkError::Request(e) => format!("connection parameter request failed: {e}"),
                FastLinkError::StatusUnreadable(e) => e.to_string(),
                FastLinkError::Refused(status) => {
                    format!("connection parameter request status {status}")
                }
            }) {
                Ok(h) => {
                    tracing::info!("fast connection parameters requested for this connection");
                    Some(h)
                }
                Err(e) => {
                    tracing::warn!("{e}");
                    None
                }
            }
        } else {
            None
        };
        let fast_held = fast_link.is_some();
        if wants && !fast_held {
            crate::btlog::log(serde_json::json!({ "ancs": "connection parameters", "asked": "nothing: the phone's own timeout is long enough", "now": link::current(&device) }));
        }
        super::timing::mark("connection parameters requested");
        let preset_timeout = link::stable_timeout_ms();
        let mut renewal = link::Renewal::budget_only();
        let (params_tx, mut params_rx) = mpsc::unbounded_channel::<Option<ConnParams>>();
        let _params_watch = ParamsWatch::start(&device, move |p| {
            let _ = params_tx.send(p);
        });
        report_conn_params(link::current(&device), fast_held);

        let name = device
            .Name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let address = device
            .BluetoothAddress()
            .map(crate::addr::format_bt_address)
            .unwrap_or_default();
        self.feature
            .connection(ConnectionPhase::PhoneConnected { name, address });

        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Notify>();
        let (toast_tx, mut toast_rx) = mpsc::unbounded_channel::<F::Interaction>();
        let (svc_changed_tx, mut svc_changed_rx) = mpsc::unbounded_channel::<()>();

        // same session as wait_for_connection, so the link never drops in between. Raced against
        // the link's own events: a discovery that hangs on a dead link must not outlive it
        let discover = AncsClient::discover_and_subscribe(
            device.clone(),
            Some(session),
            service,
            notify_tx.clone(),
            svc_changed_tx.clone(),
            Duration::from_secs(10),
        );
        tokio::pin!(discover);
        // a request iOS held behind its prompt answers right after the grant; one that does not
        // by then is given up for a fresh attempt instead of waiting out OP_LIMIT
        let mut grace: Option<tokio::time::Instant> = None;
        let mut client = loop {
            let grace_over = async {
                match grace {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                r = &mut discover => break r?,
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return Ok(StreamExit::Shutdown); }
                }
                r = nudge_rx.changed(), if grace.is_none() => {
                    if r.is_ok() { grace = Some(tokio::time::Instant::now() + NUDGE_GRACE); }
                }
                _ = grace_over => {
                    crate::btlog::log(serde_json::json!({ "ancs": "discovery restarted", "why": "nudged" }));
                    return Ok(StreamExit::Nudged);
                }
                Some(up) = conn_rx.recv() => {
                    if !up {
                        log_drop("the LE connection closed during ANCS discovery", &device);
                        return Ok(StreamExit::Disconnected);
                    }
                }
                Some(()) = closed_rx.recv() => {
                    log_drop("the GATT session closed during ANCS discovery", &device);
                    return Ok(StreamExit::Disconnected);
                }
            }
        };
        self.feature
            .connection(ConnectionPhase::ServicesDiscovered { mtu: client.mtu() });
        self.feature.connection(ConnectionPhase::Subscribed);
        super::timing::mark("subscribed");
        pairing::remember(device_id);
        // the bond works on both sides
        crate::stale::note(crate::stale::Event::Session);
        self.reconnect.streamed();
        self.latency = Tracker::new();

        // before AMS attaches, so a presenter error leaves no hub attached
        let mut toaster = self.feature.new_presenter(toast_tx)?;
        let mut engine = self.feature.new_engine();

        // AMS attaches after ANCS subscribes, in the background so it never delays ANCS
        if let Some(media) = &self.media {
            super::ams_gatt::spawn_attach(media, device.clone(), client.session().clone());
        }

        let mut command_deadline: Option<tokio::time::Instant> = None;

        let exit = loop {
            let timeout_sleep = async {
                match command_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                biased;

                _ = shutdown.changed() => {
                    if *shutdown.borrow() { break Ok(StreamExit::Shutdown); }
                }

                Some(connected) = conn_rx.recv() => {
                    if !connected {
                        log_drop("the LE connection to the phone closed (ConnectionStatusChanged)", &device);
                        break Ok(StreamExit::Disconnected);
                    }
                }

                Some(()) = closed_rx.recv() => {
                    log_drop("the GATT session closed", &device);
                    break Ok(StreamExit::Disconnected);
                }

                Some(on) = radio_rx.recv() => {
                    if !on {
                        log_drop("the PC's Bluetooth radio went off", &device);
                        break Ok(StreamExit::Disconnected);
                    }
                }

                Some(p) = params_rx.recv() => {
                    report_conn_params(p, fast_held);
                    // the phone cut the supervision timeout under the preset's: ask (bounded)
                    if let (Some(p), true) = (p, wants) {
                        if link::stable_needed(Some(p), preset_timeout) && renewal.should_renew(&p, Instant::now()) {
                            crate::btlog::log(serde_json::json!({ "ancs": "connection parameters", "asked": link::stable_preset_text(), "why": "timeout under the preset's" }));
                            match FastLink::renew_stable(&device, &mut fast_link) {
                                Ok(()) => tracing::info!(interval_ms = p.interval_ms, "fast connection parameters asked for again"),
                                Err(e) => tracing::debug!("fast connection parameters not renewed: {e:?}"),
                            }
                        }
                    }
                }

                Some(()) = svc_changed_rx.recv() => {
                    // rediscover without a full reconnect
                    while svc_changed_rx.try_recv().is_ok() {}
                    self.feature.connection(ConnectionPhase::Disconnected {
                        reason: "GATT services changed: rediscovering".into(),
                    });
                    client.teardown();
                    if let Some(media) = &self.media {
                        // keeps the now-playing state; AMS re-attaches below
                        media.suspend();
                    }
                    command_deadline = None;
                    // raced against shutdown so Ctrl+C takes under a second, not ~10 s
                    let rediscover = AncsClient::discover_and_subscribe(
                        device.clone(),
                        None,
                        None,
                        notify_tx.clone(),
                        svc_changed_tx.clone(),
                        Duration::from_secs(10),
                    );
                    let outcome = tokio::select! {
                        biased;
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() { break Ok(StreamExit::Shutdown); }
                            continue;
                        }
                        res = rediscover => res,
                    };
                    match outcome {
                        Ok(fresh) => {
                            self.feature.connection(
                                ConnectionPhase::ServicesDiscovered { mtu: fresh.mtu() },
                            );
                            self.feature.connection(ConnectionPhase::Subscribed);
                            client = fresh;
                            if let Some(media) = &self.media {
                                super::ams_gatt::spawn_attach(
                                    media,
                                    device.clone(),
                                    client.session().clone(),
                                );
                            }
                            // no in-flight command may outlive the old handles;
                            // session state carries over
                            engine = self.feature.rebuild_engine(engine);
                        }
                        Err(e) => {
                            self.feature.error(format!(
                                "rediscovery after Service Changed failed: {e}"
                            ));
                            log_drop(&format!("rediscovery after Service Changed failed: {e}"), &device);
                            break Ok(StreamExit::Disconnected);
                        }
                    }
                }

                Some(notify) = notify_rx.recv() => {
                    let actions = match notify.source {
                        Source::NotificationSource => {
                            match source_uid(&notify.bytes) {
                                Some((uid, false)) => self.latency.source(uid, notify.at),
                                Some((uid, true)) => self.latency.abandon(uid),
                                None => {}
                            }
                            engine.on_notification_source(&notify.bytes)
                        }
                        Source::DataSource => {
                            let a = engine.on_data_source(&notify.bytes);
                            if F::Engine::response_complete(&a) {
                                self.latency.response_done(Instant::now());
                            }
                            a
                        }
                    };
                    match self.dispatch(actions, &client, &mut engine, &mut toaster, command_deadline).await {
                        Ok(d) => command_deadline = d,
                        Err(e) => break Err(e), // e.g. a write-time security error
                    }
                }

                Some(interaction) = toast_rx.recv() => {
                    let actions = self.feature.on_interaction(&mut engine, interaction);
                    match self.dispatch(actions, &client, &mut engine, &mut toaster, command_deadline).await {
                        Ok(d) => command_deadline = d,
                        Err(e) => break Err(e),
                    }
                }

                _ = timeout_sleep => {
                    let actions = engine.on_command_timeout();
                    match self.dispatch(actions, &client, &mut engine, &mut toaster, None).await {
                        Ok(d) => command_deadline = d,
                        Err(e) => break Err(e),
                    }
                }
            }
        };

        self.feature.retire_engine(engine);

        drop(fast_link);
        if let Some(media) = &self.media {
            media.detach();
        }
        client.teardown();
        exit
    }

    /// Returns the new command deadline. `Err` only for a security error on
    /// write, so the loop breaks and recovery steps print.
    async fn dispatch(
        &mut self,
        actions: <F::Engine as AncsEngine>::Actions,
        client: &AncsClient,
        engine: &mut F::Engine,
        toaster: &mut F::Presenter,
        current_deadline: Option<tokio::time::Instant>,
    ) -> AppResult<Option<tokio::time::Instant>> {
        // the write goes on the air first, the toasts are built while it is out
        let started = F::Engine::write(&actions).map(|command| {
            if let Some((uid, ex)) = engine.in_flight_info() {
                self.latency.write_started(uid, ex, Instant::now());
            }
            client.start_control_point_write(&command)
        });
        self.feature.emit(actions, toaster, &mut self.latency);

        if let Some(started) = started {
            match started.and_then(|w| w.finish()) {
                Ok(()) => {
                    if engine.in_flight_expects_response() {
                        return Ok(Some(tokio::time::Instant::now() + engine.command_timeout()));
                    }
                    // Perform Notification Action gets no response: complete it now
                    let follow = engine.on_command_written();
                    return Box::pin(self.dispatch(follow, client, engine, toaster, None)).await;
                }
                Err(e) => {
                    // stale bond or sharing declined: retrying cannot help
                    if pairing::is_security_error_msg(&e) {
                        return Err(e);
                    }
                    let msg = format!("{e}");
                    // the link is gone even if no status event said so: reconnect
                    if is_unreachable(&msg) {
                        return Err(e);
                    }
                    self.latency.response_done(Instant::now());
                    let follow = engine.on_command_error(&msg);
                    return Box::pin(self.dispatch(follow, client, engine, toaster, None)).await;
                }
            }
        }

        // clear the deadline when nothing awaits a response, or a spurious
        // timeout fires against an empty slot
        if engine.in_flight_expects_response() {
            Ok(current_deadline)
        } else {
            Ok(None)
        }
    }
}

enum StreamExit {
    Shutdown,
    Disconnected,
    /// Setup bonded another phone while this one was away.
    Retarget(HSTRING),
    /// A nudge during discovery that got no answer: a fresh attempt now.
    Nudged,
}

enum Wait {
    /// The maintained session, and the ANCS service when the probe found it.
    Up(GattSession, Option<GattDeviceService>),
    Shutdown,
    Retarget(HSTRING),
}

/// Setup's bond, when it is another device than the one waited for.
fn retarget(current: &HSTRING) -> Option<HSTRING> {
    let h = pairing::hint().filter(|h| h.trusted)?;
    (h.id != current.to_string_lossy()).then(|| HSTRING::from(h.id.as_str()))
}

/// The one background retry while the phone is away; link and radio events
/// wake the wait sooner.
const WAIT_RETRY: Duration = Duration::from_secs(5);

/// Returns the maintained session that opened the link. Keep that same session
/// alive, or the link drops and races discovery.
async fn wait_for_connection(
    device: &BluetoothLEDevice,
    device_id: &HSTRING,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    conn_rx: &mut mpsc::UnboundedReceiver<bool>,
    radio_rx: &mut mpsc::UnboundedReceiver<bool>,
    hint_rx: &mut tokio::sync::watch::Receiver<u64>,
    nudge_rx: &mut tokio::sync::watch::Receiver<u64>,
) -> AppResult<Wait> {
    use windows::Devices::Bluetooth::BluetoothCacheMode;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCommunicationStatus, GattSessionStatus,
    };
    let ancs = windows::core::GUID::from_u128(super::ancs_ids::uuid::ANCS_SERVICE);
    let probe = |mode: Option<BluetoothCacheMode>| {
        let op = match mode {
            Some(m) => device.GetGattServicesForUuidWithCacheModeAsync(ancs, m),
            None => device.GetGattServicesForUuidAsync(ancs),
        };
        let result = op.and_then(|op| op.join()).ok()?;
        if result.Status() != Ok(GattCommunicationStatus::Success) {
            return None;
        }
        let services = result.Services().ok()?;
        (services.Size().unwrap_or(0) > 0).then(|| services.GetAt(0).ok()).flatten()
    };
    let mut session: Option<GattSession> = None;
    loop {
        if *shutdown.borrow() {
            return Ok(Wait::Shutdown);
        }
        if let Some(id) = retarget(device_id) {
            return Ok(Wait::Retarget(id));
        }
        // held across waits so Windows reconnects as soon as the phone is back;
        // radio off closes it, so take a fresh one then
        if session
            .as_ref()
            .is_none_or(|s| s.SessionStatus() != Ok(GattSessionStatus::Active))
        {
            // ConnectionStatus reads Connected only while a maintained session is
            // held, so holding one is what opens the link
            session = crate::devices::maintained_session(device, false).ok();
            super::timing::mark("session");
        }
        if let Some(s) = &session {
            // connected already (setup's link, or another holder's): the cache answers with
            // no round trip; otherwise this probe is what brings the link up
            let found = if crate::devices::le_connected(device) {
                probe(Some(BluetoothCacheMode::Cached)).or_else(|| probe(None))
            } else {
                probe(None)
            };
            if let Some(svc) = found {
                return Ok(Wait::Up(s.clone(), Some(svc)));
            }
        }
        // retried forever every WAIT_RETRY, sooner on the phone's link or the radio
        let sleep = tokio::time::sleep(WAIT_RETRY);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return Ok(Wait::Shutdown); }
                }
                Some(up) = conn_rx.recv() => if up { break },
                Some(on) = radio_rx.recv() => if on { break },
                r = hint_rx.changed(), if hint_rx.has_changed().is_ok() => {
                    if r.is_ok() { break }
                }
                r = nudge_rx.changed() => if r.is_ok() { break },
            }
        }
    }
}

fn nudge_tx() -> &'static tokio::sync::watch::Sender<u64> {
    static TX: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> = std::sync::OnceLock::new();
    TX.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// The phone says ANCS may answer differently now (its authorization changed, the app is back
/// from Settings): a waiting retry goes at once. iOS sends nothing over ANCS itself when the
/// user turns sharing on, so this and the short retry are all the PC has.
pub fn nudge(why: &str) {
    crate::btlog::log(serde_json::json!({ "ancs": "nudged", "why": why }));
    nudge_tx().send_modify(|n| *n = n.wrapping_add(1));
}

fn nudges() -> tokio::sync::watch::Receiver<u64> {
    nudge_tx().subscribe()
}

/// How long a nudged discovery may still answer before a fresh attempt replaces it.
const NUDGE_GRACE: Duration = Duration::from_secs(1);

/// `BluetoothLEDevice.ConnectionStatusChanged` as `true` (connected) / `false`.
struct ConnWatch {
    device: BluetoothLEDevice,
    token: i64,
}

impl ConnWatch {
    fn start(device: &BluetoothLEDevice, tx: mpsc::UnboundedSender<bool>) -> AppResult<Self> {
        use windows::Devices::Bluetooth::BluetoothConnectionStatus;
        let token = device.ConnectionStatusChanged(&windows::Foundation::TypedEventHandler::<
            BluetoothLEDevice,
            windows::core::IInspectable,
        >::new(move |sender, _args| {
            if let Some(dev) = sender.as_ref() {
                let connected = dev
                    .ConnectionStatus()
                    .map(|s| s == BluetoothConnectionStatus::Connected)
                    .unwrap_or(false);
                let _ = tx.send(connected);
            }
            Ok(())
        }))?;
        Ok(ConnWatch {
            device: device.clone(),
            token,
        })
    }
}

impl Drop for ConnWatch {
    fn drop(&mut self) {
        let _ = self.device.RemoveConnectionStatusChanged(self.token);
    }
}

/// Signals once the session reports Closed. Best effort: `None` hook just means
/// the other drop signals must catch it.
struct SessionWatch(Option<(GattSession, i64)>);

impl SessionWatch {
    fn start(session: &GattSession, tx: mpsc::UnboundedSender<()>) -> Self {
        use windows::Devices::Bluetooth::GenericAttributeProfile::{
            GattSessionStatus, GattSessionStatusChangedEventArgs,
        };
        let handler = windows::Foundation::TypedEventHandler::<
            GattSession,
            GattSessionStatusChangedEventArgs,
        >::new(move |_s, args| {
            if let Some(a) = args.as_ref() {
                if a.Status() == Ok(GattSessionStatus::Closed) {
                    let _ = tx.send(());
                }
            }
            Ok(())
        });
        match session.SessionStatusChanged(&handler) {
            Ok(t) => SessionWatch(Some((session.clone(), t))),
            Err(e) => {
                tracing::debug!("session status not watched: {e}");
                SessionWatch(None)
            }
        }
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        if let Some((s, t)) = self.0.take() {
            let _ = s.RemoveSessionStatusChanged(t);
        }
    }
}

/// The Bluetooth radio's StateChanged as `true` (on) / `false`. Read only.
struct RadioWatch(Option<(windows::Devices::Radios::Radio, i64)>);

impl RadioWatch {
    fn start(tx: mpsc::UnboundedSender<bool>) -> Self {
        match crate::adapter::subscribe_radio_state(move |on| {
            let _ = tx.send(on);
        }) {
            Ok(sub) => RadioWatch(sub),
            Err(e) => {
                tracing::debug!("radio state not watched: {e}");
                RadioWatch(None)
            }
        }
    }
}

impl Drop for RadioWatch {
    fn drop(&mut self) {
        if let Some((r, t)) = self.0.take() {
            let _ = r.RemoveStateChanged(t);
        }
    }
}

/// One line per ANCS drop in connectivity.log, with the parameters the link had.
fn log_drop(why: &str, device: &BluetoothLEDevice) {
    let p = link::current(device);
    crate::btlog::log(serde_json::json!({
        "ancs": "dropped", "why": why,
        "interval_ms": p.map(|p| p.interval_ms), "timeout_ms": p.map(|p| p.timeout_ms),
    }));
}

/// A failed ANCS attempt in connectivity.log, once per distinct error (retries repeat it).
fn log_stream_error(detail: &str) {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != detail {
        *last = detail.to_string();
        crate::btlog::log(serde_json::json!({ "ancs": "attempt failed", "detail": detail }));
    }
}

fn report_conn_params(p: Option<ConnParams>, fast_held: bool) {
    link::note_le_params(p);
    if let Some(p) = p {
        crate::btlog::log(serde_json::json!({ "ancs": "connection parameters", "interval_ms": p.interval_ms, "latency": p.latency, "timeout_ms": p.timeout_ms }));
        tracing::info!(
            interval_ms = p.interval_ms,
            latency = p.latency,
            timeout_ms = p.timeout_ms,
            "connection interval"
        );
        logging::console::NOTIFICATIONS.event(
            "latency",
            &logging::timeline::conn_json(
                p.interval_ms,
                p.latency,
                p.timeout_ms,
                fast_held,
            ),
        );
    }
}

/// The uid and whether the event is a removal.
fn source_uid(bytes: &[u8]) -> Option<(u32, bool)> {
    if bytes.len() < 8 {
        return None;
    }
    let uid = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    Some((uid, bytes[0] == 2))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Dropped,
    /// 0x800704C7, seen on the first attempt after start; the next one works. Also a request
    /// that timed out (iOS holds ANCS requests while its sharing prompt is up).
    Canceled,
    /// An answer that is not a subscription, mostly iOS's "sharing off" refusal.
    Failed,
    /// The phone said its answer may have changed.
    Nudged,
}

/// Put in the error line when the phone refuses ANCS for notification sharing (setup reads it
/// as the iPhone's answer "off").
pub const SHARING_OFF: &str = "notification sharing is off on the iPhone";

/// The phone refused ANCS with the bond in place: Insufficient Authorization or plain access
/// denied, which iOS answers while Share System Notifications is off (see `nobond`). Not a
/// no-bond answer, and not a request that got no answer.
fn sharing_off(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    let refused = d.contains("0x80650008")
        || d.contains("att 0x08")
        || d.contains("insufficient authorization")
        || d.contains("access denied")
        || d.contains("0x80070005");
    refused && !crate::nobond::in_detail(detail) && !super::gatt::is_timed_out(detail)
}

/// Unreachable or not connected: the link is down whatever the status events say.
fn is_unreachable(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("unreachable") || d.contains("0x8007048f")
}

fn is_canceled(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("0x800704c7") || d.contains("operation was canceled") || d.contains("cancelled")
}

/// One immediate retry after a cancel or drop, then a short backoff: the grant shows the moment
/// the phone answers, and a hung request already spent `OP_LIMIT`. Streaming resets it.
/// Phone-away waits are event driven in `wait_for_connection`.
#[derive(Debug, Default)]
struct Reconnect {
    attempt: u32,
    quick_used: bool,
    /// The current attempt reached streaming.
    streamed_now: bool,
}

impl Reconnect {
    fn streamed(&mut self) {
        self.attempt = 0;
        self.quick_used = false;
        self.streamed_now = true;
    }

    fn next(&mut self, outcome: Outcome) -> (u32, Duration) {
        self.attempt = self.attempt.saturating_add(1);
        if outcome == Outcome::Nudged {
            return (self.attempt, Duration::ZERO);
        }
        let quick = matches!(outcome, Outcome::Canceled | Outcome::Dropped) && !self.quick_used;
        if quick {
            self.quick_used = true;
            return (self.attempt, Duration::ZERO);
        }
        (self.attempt, backoff_delay(self.attempt, outcome))
    }
}

/// No answer yet: retried within a second.
const NO_ANSWER_CAP: Duration = Duration::from_secs(1);
/// Sharing refused: the user may turn it on any moment and iOS says nothing when they do, so the
/// refusal is asked again every 2 s at most.
const REFUSED_CAP: Duration = Duration::from_secs(2);

/// 250 ms doubling, capped per outcome.
fn backoff_delay(attempt: u32, outcome: Outcome) -> Duration {
    let cap = if outcome == Outcome::Failed { REFUSED_CAP } else { NO_ANSWER_CAP };
    let ms = 250u64.saturating_mul(1 << attempt.saturating_sub(1).min(4));
    Duration::from_millis(ms).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_first_connect_retries_at_once() {
        let mut r = Reconnect::default();
        assert_eq!(r.next(Outcome::Canceled), (1, Duration::ZERO));
        assert_eq!(r.next(Outcome::Canceled), (2, backoff_delay(2, Outcome::Canceled)));
        assert_eq!(r.next(Outcome::Failed), (3, backoff_delay(3, Outcome::Failed)));
    }

    #[test]
    fn streaming_resets_backoff_and_drop_reconnects_at_once() {
        let mut r = Reconnect::default();
        for _ in 0..6 {
            r.next(Outcome::Failed);
        }
        assert_eq!(r.next(Outcome::Failed).1, REFUSED_CAP);
        r.streamed();
        assert_eq!(r.next(Outcome::Dropped), (1, Duration::ZERO));
        assert_eq!(r.next(Outcome::Failed), (2, backoff_delay(2, Outcome::Failed)));
    }

    #[test]
    fn failed_attempts_never_retry_at_once() {
        let mut r = Reconnect::default();
        assert_eq!(r.next(Outcome::Failed), (1, Duration::from_millis(250)));
    }

    #[test]
    fn a_nudge_always_retries_at_once() {
        let mut r = Reconnect::default();
        for _ in 0..10 {
            r.next(Outcome::Failed);
        }
        assert_eq!(r.next(Outcome::Nudged).1, Duration::ZERO);
        assert_eq!(r.next(Outcome::Nudged).1, Duration::ZERO);
    }

    /// The 25 Dec setup (connectivity.log 1798264208..252): every attempt hung 8 s on the
    /// characteristics while iOS's sharing prompt was up, and a drop came at 38 s. Before, the
    /// sleeps between attempts added 4, 5 and 5 s (14 s); now at most 1 s each (2.5 s).
    #[test]
    fn hung_attempts_while_the_prompt_is_up_barely_wait() {
        let sleeps = |r: &mut Reconnect| -> Duration {
            [Outcome::Canceled, Outcome::Canceled, Outcome::Canceled, Outcome::Dropped].iter().map(|o| r.next(*o).1).sum()
        };
        let total = sleeps(&mut Reconnect::default());
        assert!(total <= Duration::from_millis(2500), "{total:?}");
    }

    #[tokio::test]
    async fn a_nudge_ends_a_wait_at_once() {
        let mut rx = nudges();
        rx.borrow_and_update();
        let t = std::time::Instant::now();
        let waiter = tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(REFUSED_CAP) => false,
                r = rx.changed() => r.is_ok(),
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        nudge_tx().send_modify(|n| *n = n.wrapping_add(1));
        assert!(waiter.await.unwrap(), "the nudge woke the wait");
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    }

    #[test]
    fn canceled_detection() {
        assert!(is_canceled(
            "windows error: The operation was canceled by the user. (0x800704C7)"
        ));
        assert!(is_canceled("x (0x800704c7)"));
        assert!(!is_canceled("bluetooth error: ANCS service not found"));
    }

    #[test]
    fn source_uid_parses_and_flags_removal() {
        assert_eq!(source_uid(&[0, 0, 4, 1, 0x2A, 0, 0, 0]), Some((42, false)));
        assert_eq!(source_uid(&[2, 0, 4, 1, 1, 1, 0, 0]), Some((257, true)));
        assert_eq!(source_uid(&[0, 0, 4]), None);
    }

    #[test]
    fn backoff_grows_and_caps_per_outcome() {
        let ms = Duration::from_millis;
        assert_eq!(backoff_delay(1, Outcome::Failed), ms(250));
        assert_eq!(backoff_delay(2, Outcome::Failed), ms(500));
        assert_eq!(backoff_delay(3, Outcome::Failed), ms(1000));
        assert_eq!(backoff_delay(2, Outcome::Canceled), ms(500));
        for a in 4..40 {
            assert_eq!(backoff_delay(a, Outcome::Failed), REFUSED_CAP);
            assert_eq!(backoff_delay(a, Outcome::Canceled), NO_ANSWER_CAP);
            assert_eq!(backoff_delay(a, Outcome::Dropped), NO_ANSWER_CAP);
        }
    }

    #[test]
    fn retries_never_exceed_two_seconds() {
        let mut r = Reconnect::default();
        for o in [Outcome::Dropped, Outcome::Canceled, Outcome::Failed].iter().cycle().take(50) {
            assert!(r.next(*o).1 <= REFUSED_CAP);
        }
    }

    #[test]
    fn sharing_off_is_the_authorization_answer_only() {
        assert!(sharing_off("security error: x (0x80650008)"));
        assert!(sharing_off("failed to enable notifications (status ProtocolError, ATT 0x08)"));
        assert!(sharing_off("ATT access denied enabling notifications (security error)"));
        // the phone forgot the PC: not sharing
        assert!(!sharing_off("security error: insufficient encryption enabling notifications, ATT 0x0F (no bond on the phone)"));
        // no answer at all says nothing
        let t = super::super::gatt::timed_out_text("enabling notifications", Duration::from_secs(8));
        assert!(!sharing_off(&t));
        assert!(super::super::gatt::is_timed_out(&format!("bluetooth error: {t}")));
        assert!(!super::super::gatt::is_timed_out("bluetooth error: ANCS service not found within discovery window"));
    }

    #[test]
    fn unreachable_detection() {
        assert!(is_unreachable("bluetooth error: Control Point write failed: phone unreachable"));
        assert!(is_unreachable("windows error: The device is not connected. (0x8007048F)"));
        assert!(!is_unreachable("Control Point write protocol error 0xA1 (Unknown command)"));
        assert!(!is_unreachable("ATT access denied writing Control Point (security error)"));
    }
}
