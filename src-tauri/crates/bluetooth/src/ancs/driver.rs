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
use windows::Devices::Bluetooth::GenericAttributeProfile::GattSession;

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
        device_id: HSTRING,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> AppResult<()> {
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }

            let outcome = match self.connect_and_stream(&device_id, &mut shutdown).await {
                Ok(StreamExit::Shutdown) => return Ok(()),
                Ok(StreamExit::Disconnected) => {
                    self.feature.connection(ConnectionPhase::Disconnected {
                        reason: "link dropped".into(),
                    });
                    Outcome::Dropped
                }
                Err(e) => {
                    // a stale bond never fixes itself: no retry loop
                    if let super::error::AppError::Bluetooth(msg) = &e {
                        if msg.contains("security error") || msg.contains("access denied") {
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
                    self.feature.error(format!("stream error: {detail}"));
                    if is_canceled(&detail) {
                        Outcome::Canceled
                    } else {
                        Outcome::Failed
                    }
                }
            };

            let (attempt, delay) = self.reconnect.next(outcome);
            self.feature.connection(ConnectionPhase::Reconnecting {
                attempt,
                delay_ms: delay.as_millis() as u64,
            });
            if delay.is_zero() {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return Ok(()); }
                }
            }
        }
    }

    async fn connect_and_stream(
        &mut self,
        device_id: &HSTRING,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> AppResult<StreamExit> {
        self.feature.connection(ConnectionPhase::WaitingForPhone);

        // a maintained session keeps the link up through discovery; without it
        // the probe link drops and races discovery (0x800704C7)
        let device = pairing::open_device(device_id)?;
        let session = match wait_for_connection(&device, shutdown).await? {
            Some(s) => s,
            None => return Ok(StreamExit::Shutdown),
        };

        // before discovery, so discovery itself runs at the short interval
        let mut fast_link = if self.conn_params == ConnParamPolicy::Always {
            match FastLink::request(&device).map_err(|e| match e {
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
        let mut renewal = link::fast_renewal();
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

        // same session as wait_for_connection, so the link never drops in between
        let mut client = AncsClient::discover_and_subscribe(
            device.clone(),
            Some(session),
            notify_tx.clone(),
            svc_changed_tx.clone(),
            Duration::from_secs(10),
        )
        .await?;
        self.feature
            .connection(ConnectionPhase::ServicesDiscovered { mtu: client.mtu() });
        self.feature.connection(ConnectionPhase::Subscribed);
        self.reconnect.streamed();
        self.latency = Tracker::new();

        // AMS attaches after ANCS subscribes, in the background so it never delays ANCS
        if let Some(media) = &self.media {
            super::ams_gatt::spawn_attach(media, device.clone(), client.session().clone());
        }

        let mut engine = self.feature.new_engine();
        let mut toaster = self.feature.new_presenter(toast_tx)?;

        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<bool>();
        let conn_handler_tx = conn_tx.clone();
        let status_token = device
            .ConnectionStatusChanged(&windows::Foundation::TypedEventHandler::<
            BluetoothLEDevice,
            windows::core::IInspectable,
        >::new(move |sender, _args| {
            if let Some(dev) = sender.as_ref() {
                let connected = dev
                    .ConnectionStatus()
                    .map(|s| s == windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected)
                    .unwrap_or(false);
                let _ = conn_handler_tx.send(connected);
            }
            Ok(())
        }))?;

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
                        break Ok(StreamExit::Disconnected);
                    }
                }

                Some(p) = params_rx.recv() => {
                    report_conn_params(p, fast_held);
                    // the phone moved the link off the fast interval: ask again (NT-7)
                    if let (Some(p), true) = (p, fast_link.is_some()) {
                        if renewal.should_renew(&p, Instant::now()) {
                            match FastLink::renew(&device, &mut fast_link) {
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

        // runs on error exits too, so no WinRT handler leaks
        let _ = device.RemoveConnectionStatusChanged(status_token);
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
}

/// Returns the maintained session that opened the link, or `None` on shutdown.
/// Keep that same session alive, or the link drops and races discovery.
async fn wait_for_connection(
    device: &BluetoothLEDevice,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> AppResult<Option<GattSession>> {
    let ancs = windows::core::GUID::from_u128(super::ancs_ids::uuid::ANCS_SERVICE);
    loop {
        if *shutdown.borrow() {
            return Ok(None);
        }
        // ConnectionStatus reads Connected only while a maintained session is
        // held, so holding one is what opens the link
        if let Ok(session) = crate::devices::maintained_session(device, false) {
            if let Ok(result) = device
                .GetGattServicesForUuidAsync(ancs)
                .and_then(|op| op.join())
            {
                let reachable = result.Status()
                    == Ok(windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus::Success)
                    && result.Services().and_then(|s| s.Size()).unwrap_or(0) > 0;
                if reachable {
                    return Ok(Some(session));
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return Ok(None); }
            }
        }
    }
}

fn report_conn_params(p: Option<ConnParams>, fast_held: bool) {
    if let Some(p) = p {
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
    /// 0x800704C7, seen on the first attempt after start; the next one works.
    Canceled,
    Failed,
}

fn is_canceled(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("0x800704c7") || d.contains("operation was canceled") || d.contains("cancelled")
}

/// One immediate retry after a cancel or drop, then backoff. Streaming resets
/// it; without the reset every reconnect late in a session waited 30 s.
#[derive(Debug, Default)]
struct Reconnect {
    attempt: u32,
    quick_used: bool,
}

impl Reconnect {
    fn streamed(&mut self) {
        self.attempt = 0;
        self.quick_used = false;
    }

    fn next(&mut self, outcome: Outcome) -> (u32, Duration) {
        self.attempt = self.attempt.saturating_add(1);
        let quick = matches!(outcome, Outcome::Canceled | Outcome::Dropped) && !self.quick_used;
        if quick {
            self.quick_used = true;
            return (self.attempt, Duration::ZERO);
        }
        (self.attempt, backoff_delay(self.attempt))
    }
}

/// 1 s doubling, capped at 30 s, plus deterministic jitter under 250 ms.
fn backoff_delay(attempt: u32) -> Duration {
    let base_ms = 1000u64.saturating_mul(1 << attempt.min(5));
    let capped = base_ms.min(30_000);
    let jitter = (attempt as u64).wrapping_mul(97) % 250;
    Duration::from_millis(capped + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_first_connect_retries_at_once() {
        let mut r = Reconnect::default();
        assert_eq!(r.next(Outcome::Canceled), (1, Duration::ZERO));
        assert_eq!(r.next(Outcome::Canceled), (2, backoff_delay(2)));
        assert_eq!(r.next(Outcome::Failed), (3, backoff_delay(3)));
    }

    #[test]
    fn streaming_resets_backoff_and_drop_reconnects_at_once() {
        let mut r = Reconnect::default();
        for _ in 0..6 {
            r.next(Outcome::Failed);
        }
        assert!(r.next(Outcome::Failed).1 >= Duration::from_secs(30));
        r.streamed();
        assert_eq!(r.next(Outcome::Dropped), (1, Duration::ZERO));
        assert_eq!(r.next(Outcome::Failed), (2, backoff_delay(2)));
    }

    #[test]
    fn failed_attempts_never_retry_at_once() {
        let mut r = Reconnect::default();
        assert_eq!(r.next(Outcome::Failed), (1, backoff_delay(1)));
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
    fn backoff_grows_and_caps() {
        assert!(backoff_delay(0) >= Duration::from_millis(1000));
        assert!(backoff_delay(1) >= Duration::from_millis(2000));
        assert!(backoff_delay(20) <= Duration::from_millis(30_250));
        assert!(backoff_delay(20) >= Duration::from_millis(30_000));
    }
}
