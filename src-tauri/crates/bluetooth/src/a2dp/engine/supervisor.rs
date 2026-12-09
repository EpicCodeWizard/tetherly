//! The supervisor: a blocking loop on the calling MTA thread that owns the sink sessions for
//! `listen` and `connect` and drains the WinRT event channels.

use crate::a2dp::engine::discovery::{self, WatcherMsg, WatcherTokens};
use crate::a2dp::engine::error::{Error, Result};
use crate::a2dp::engine::radio;
use crate::a2dp::engine::session::{SessionStateMsg, WinrtConnection};
use crate::a2dp::engine::state::{
    Action, Notice, OpenError, PlaybackConnection, SessionOpts, SinkSession,
};
use crate::a2dp::exit::ExitCode;
use crate::a2dp::model::{DeviceRecord, SessionState};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tetherly_windows::StopToken;
use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Devices::Enumeration::DeviceWatcher;
use windows::Devices::Radios::Radio;

/// Receives the device name and each notice.
pub type Emit<'a> = dyn FnMut(&str, &Notice) + 'a;

#[derive(Clone, Copy, Debug, Default)]
pub struct SupervisorConfig {
    pub session: SessionOpts,
    pub watch_devices: bool,
    /// Also listen for paired A2DP devices that appear while running.
    pub listen_all: bool,
    /// Bound for one stream open; `None` waits for the OS.
    pub open_timeout: Option<Duration>,
    /// The PC opens the stream as soon as the sink is enabled. An iPhone never opens A2DP to a
    /// PC by itself (Windows' sink is only reachable through `OpenAsync`), so the feature sets it.
    pub open_on_start: bool,
    /// Open again whenever the phone's Bluetooth link comes up (`ConnectionStatusChanged`).
    pub open_on_connect: bool,
    /// With no session yet, take the first A2DP device the watcher adds (paired while running).
    pub adopt_first: bool,
}

/// Requests from the host while running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkCommand {
    /// Open the stream now (the row's Connect button).
    Open,
}

struct SessionEntry {
    session: SinkSession<WinrtConnection>,
    rec: DeviceRecord,
    name: String,
    state_token: i64,
    retry_deadline: Option<Instant>,
    /// The Classic device and its `ConnectionStatusChanged` token; None when it could not be
    /// opened (then the link state is unknown and only StateChanged drives the session).
    bt: Option<(BluetoothDevice, i64)>,
}

pub struct Supervisor {
    cfg: SupervisorConfig,
    sessions: HashMap<String, SessionEntry>,

    state_tx: Sender<SessionStateMsg>,
    state_rx: Receiver<SessionStateMsg>,

    watcher: Option<(DeviceWatcher, WatcherTokens)>,
    watch_rx: Receiver<WatcherMsg>,

    radio: Option<(Radio, i64)>,
    radio_rx: Receiver<bool>,

    conn_tx: Sender<(String, bool)>,
    conn_rx: Receiver<(String, bool)>,

    cmd_rx: Receiver<SinkCommand>,

    /// Opens queued by `enable_listen`, run once the loop starts (after `ready`: an open can
    /// take the whole open timeout when the phone is away).
    pending_open: Vec<String>,

    stop: Option<StopToken>,
}

impl Supervisor {
    /// The calling thread must already be MTA.
    pub fn new(cfg: SupervisorConfig) -> Result<Supervisor> {
        let (state_tx, state_rx) = unbounded();

        let (watch_tx, watch_rx) = unbounded();
        let watcher = if cfg.watch_devices {
            let w = discovery::create_a2dp_watcher()?;
            let tokens = discovery::subscribe_watcher(&w, watch_tx)?;
            w.Start().ok();
            Some((w, tokens))
        } else {
            None
        };

        let (radio_tx, radio_rx) = unbounded();
        let radio = radio::subscribe_state(radio_tx).unwrap_or(None);
        let (conn_tx, conn_rx) = unbounded();

        Ok(Supervisor {
            cfg,
            sessions: HashMap::new(),
            state_tx,
            state_rx,
            watcher,
            watch_rx,
            radio,
            radio_rx,
            conn_tx,
            conn_rx,
            cmd_rx: crossbeam_channel::never(),
            pending_open: Vec::new(),
            stop: None,
        })
    }

    pub fn set_commands(&mut self, rx: Receiver<SinkCommand>) {
        self.cmd_rx = rx;
    }

    /// Lets a stop request cut short a pending open or a retry delay in `connect`.
    pub fn set_stop(&mut self, stop: StopToken) {
        self.stop = Some(stop);
    }

    /// Idempotent.
    pub fn enable_listen(&mut self, rec: &DeviceRecord, emit: &mut Emit<'_>) -> Result<()> {
        if self.sessions.contains_key(&rec.id) {
            return Ok(());
        }
        let conn = WinrtConnection::create(&rec.id)?
            .with_open_limits(self.cfg.open_timeout, self.stop.clone());
        let state_token = conn.subscribe_state(self.state_tx.clone())?;
        let mut session = SinkSession::new(conn, self.cfg.session);
        let bt = discovery::subscribe_connection(rec, self.conn_tx.clone());
        if bt.is_none() {
            tracing::warn!("no Classic device for {}; link changes are not watched", rec.name);
        }
        session.set_bt_connected(bt.as_ref().map_or(rec.connected, |b| b.2));
        let actions = session.start();
        self.sessions.insert(
            rec.id.clone(),
            SessionEntry {
                session,
                rec: rec.clone(),
                name: rec.name.clone(),
                state_token,
                retry_deadline: None,
                bt: bt.map(|(d, t, _)| (d, t)),
            },
        );
        self.apply(&rec.id, &rec.name.clone(), actions, emit);
        if self.cfg.open_on_start {
            self.pending_open.push(rec.id.clone());
        }
        Ok(())
    }

    /// One PC-side open; a failure leaves the sink enabled and waiting for the next link event.
    fn try_open(&mut self, id: &str, emit: &mut Emit<'_>) {
        let Some(entry) = self.sessions.get_mut(id) else { return };
        if entry.session.state() == SessionState::Opened {
            return;
        }
        let name = entry.name.clone();
        emit(&name, &Notice::Opening);
        let outcome = entry.session.request_open();
        match outcome {
            Ok(actions) => self.apply(id, &name, actions, emit),
            Err(e) => {
                if self.stop.as_ref().is_some_and(|s| s.is_stopped()) {
                    return;
                }
                tracing::info!("open {name}: {e}");
                emit(&name, &Notice::OpenFailed(open_hint(&e)));
            }
        }
    }

    pub fn connect(
        &mut self,
        rec: &DeviceRecord,
        retries: u32,
        retry_delay: Duration,
        emit: &mut Emit<'_>,
    ) -> Result<()> {
        self.enable_listen(rec, emit)?;
        let mut attempt = 0u32;
        loop {
            let outcome = {
                let entry = self
                    .sessions
                    .get_mut(&rec.id)
                    .expect("session just inserted");
                entry.session.request_open()
            };
            match outcome {
                Ok(actions) => {
                    self.apply(&rec.id, &rec.name.clone(), actions, emit);
                    return Ok(());
                }
                Err(oe) => {
                    if self.stop.as_ref().is_some_and(|s| s.is_stopped()) {
                        return Err(Error::Interrupted);
                    }
                    if attempt < retries {
                        attempt += 1;
                        tracing::warn!(
                            "open attempt {attempt} failed ({oe}); retrying in {:?}",
                            retry_delay
                        );
                        match &self.stop {
                            Some(s) => {
                                if s.wait(retry_delay) {
                                    return Err(Error::Interrupted);
                                }
                            }
                            None => std::thread::sleep(retry_delay),
                        }
                        continue;
                    }
                    return Err(map_open_err(oe));
                }
            }
        }
    }

    pub fn any_opened(&self) -> bool {
        self.sessions
            .values()
            .any(|e| e.session.state() == SessionState::Opened)
    }

    /// Runs until `stop_rx` fires, then shuts down; always returns [`ExitCode::Interrupted`].
    pub fn run(&mut self, stop_rx: &Receiver<()>, emit: &mut Emit<'_>) -> ExitCode {
        // Clone receivers so `select!` doesn't borrow `self` across the arms.
        let state_rx = self.state_rx.clone();
        let watch_rx = self.watch_rx.clone();
        let radio_rx = self.radio_rx.clone();
        let conn_rx = self.conn_rx.clone();
        let cmd_rx = self.cmd_rx.clone();

        loop {
            for id in std::mem::take(&mut self.pending_open) {
                self.try_open(&id, emit);
            }
            let timeout = self.nearest_timeout();
            select! {
                recv(stop_rx) -> _ => break,
                recv(state_rx) -> msg => {
                    if let Ok(m) = msg { self.on_state_msg(m, emit); }
                }
                recv(watch_rx) -> msg => {
                    if let Ok(m) = msg { self.on_watch(m, emit); }
                }
                recv(radio_rx) -> msg => {
                    if let Ok(on) = msg { self.on_radio(on, emit); }
                }
                recv(conn_rx) -> msg => {
                    if let Ok((id, up)) = msg { self.on_link(&id, up, emit); }
                }
                recv(cmd_rx) -> msg => match msg {
                    Ok(SinkCommand::Open) => {
                        let ids: Vec<String> = self.sessions.keys().cloned().collect();
                        for id in ids { self.try_open(&id, emit); }
                    }
                    // the host dropped its sender: no more commands, keep running
                    Err(_) => {}
                },
                default(timeout) => self.fire_due_retries(emit),
            }
        }

        self.shutdown();
        ExitCode::Interrupted
    }

    /// Closes every connection and removes every event handler.
    pub fn shutdown(&mut self) {
        for (_id, entry) in self.sessions.drain() {
            release(entry);
        }
        if let Some((w, t)) = self.watcher.take() {
            let _ = w.Stop();
            let _ = w.RemoveAdded(t.added);
            let _ = w.RemoveUpdated(t.updated);
            let _ = w.RemoveRemoved(t.removed);
            let _ = w.RemoveEnumerationCompleted(t.completed);
        }
        if let Some((radio, token)) = self.radio.take() {
            let _ = radio.RemoveStateChanged(token);
        }
    }

    fn nearest_timeout(&self) -> Duration {
        let now = Instant::now();
        self.sessions
            .values()
            .filter_map(|e| e.retry_deadline)
            .map(|d| d.saturating_duration_since(now))
            .min()
            .unwrap_or(Duration::from_secs(3600))
    }

    fn on_state_msg(&mut self, m: SessionStateMsg, emit: &mut Emit<'_>) {
        let (name, actions) = match self.sessions.get_mut(&m.device_id) {
            Some(e) => (e.name.clone(), e.session.on_remote_state(m.state)),
            None => return,
        };
        self.apply(&m.device_id, &name, actions, emit);
    }

    fn on_watch(&mut self, m: WatcherMsg, emit: &mut Emit<'_>) {
        match m {
            WatcherMsg::Added { id, name } => {
                let adopt = self.cfg.adopt_first && self.sessions.is_empty();
                if (self.cfg.listen_all || adopt) && !self.sessions.contains_key(&id) {
                    let rec = DeviceRecord {
                        id: id.clone(),
                        name,
                        address: None,
                        paired: true,
                        connected: false,
                        a2dp: true,
                    };
                    if let Err(e) = self.enable_listen(&rec, emit) {
                        tracing::warn!("failed to auto-listen new device {id}: {e}");
                    }
                }
            }
            WatcherMsg::Removed { id } => {
                if let Some(entry) = self.sessions.remove(&id) {
                    let name = entry.name.clone();
                    release(entry);
                    tracing::info!("device removed; stopped session for {id}");
                    emit(&name, &Notice::OpenFailed("The phone was unpaired from this PC.".into()));
                }
            }
            WatcherMsg::Updated { .. } | WatcherMsg::EnumCompleted => {}
        }
    }

    fn on_radio(&mut self, on: bool, emit: &mut Emit<'_>) {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        if on {
            // radio off closed each connection, and a closed AudioPlaybackConnection cannot be
            // started again: build a fresh one for every session that went idle
            for id in ids {
                let idle = self
                    .sessions
                    .get(&id)
                    .is_some_and(|e| e.session.state() == SessionState::Idle);
                if !idle {
                    continue;
                }
                if let Some(entry) = self.sessions.remove(&id) {
                    let rec = entry.rec.clone();
                    release(entry);
                    if let Err(e) = self.enable_listen(&rec, emit) {
                        emit(&rec.name, &Notice::Faulted(e.to_string()));
                    }
                }
            }
            return;
        }
        for id in ids {
            let (name, actions) = match self.sessions.get_mut(&id) {
                Some(e) => (e.name.clone(), e.session.on_radio_off()),
                None => continue,
            };
            self.apply(&id, &name, actions, emit);
        }
    }

    fn on_link(&mut self, id: &str, up: bool, emit: &mut Emit<'_>) {
        let (name, actions, open) = match self.sessions.get_mut(id) {
            Some(e) => {
                let was = e.session.bt_connected();
                let acts = e.session.on_bt_connection(up);
                let open = up
                    && !was
                    && self.cfg.open_on_connect
                    && e.session.state() == SessionState::Listening
                    && !e.session.is_retrying();
                (e.name.clone(), acts, open)
            }
            None => return,
        };
        self.apply(id, &name, actions, emit);
        if open {
            self.try_open(id, emit);
        }
    }

    fn fire_due_retries(&mut self, emit: &mut Emit<'_>) {
        let now = Instant::now();
        let due: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, e)| e.retry_deadline.map(|d| d <= now).unwrap_or(false))
            .map(|(id, _)| id.clone())
            .collect();

        for id in due {
            let (name, actions) = match self.sessions.get_mut(&id) {
                Some(e) => {
                    e.retry_deadline = None;
                    // the link state ConnectionStatusChanged last reported
                    let connected = e.session.bt_connected();
                    let acts = if connected {
                        e.session.on_retry_tick()
                    } else {
                        e.session.on_bt_connection(false)
                    };
                    (e.name.clone(), acts)
                }
                None => continue,
            };
            self.apply(&id, &name, actions, emit);
        }
    }

    fn apply(&mut self, id: &str, name: &str, actions: Vec<Action>, emit: &mut Emit<'_>) {
        for a in actions {
            match a {
                Action::Notify(n) => emit(name, &n),
                Action::ScheduleRetry(d) => {
                    if let Some(e) = self.sessions.get_mut(id) {
                        e.retry_deadline = Some(Instant::now() + d);
                    }
                }
                Action::ClearRetry => {
                    if let Some(e) = self.sessions.get_mut(id) {
                        e.retry_deadline = None;
                    }
                }
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn release(entry: SessionEntry) {
    let _ = entry.session.connection().close();
    entry.session.connection().unsubscribe_state(entry.state_token);
    if let Some((dev, token)) = entry.bt {
        let _ = dev.RemoveConnectionStatusChanged(token);
    }
}

/// What the user can do about a failed PC-side open.
pub fn open_hint(e: &OpenError) -> String {
    match e {
        OpenError::TimedOut => {
            "The phone did not answer. Unlock it and keep Bluetooth on; it connects when the phone is near.".into()
        }
        OpenError::DeniedBySystem => "Another app is using this phone as a Bluetooth speaker.".into(),
        OpenError::Failed(m) => format!("Could not connect: {m}"),
    }
}

fn map_open_err(e: OpenError) -> Error {
    match e {
        OpenError::TimedOut => Error::OpenTimedOut,
        OpenError::DeniedBySystem => Error::OpenDenied,
        OpenError::Failed(m) => Error::OpenFailed(m),
    }
}
