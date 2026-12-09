//! The AMS hub: transport trait, setup, hot path, read-back and command workers, fan-out.
//! Lives for the whole process; connections attach and detach a transport, so state,
//! subscribers and histograms survive reconnects. `on_notify` never blocks or does I/O.

use super::commands::{CommandError, CommandQueue, CommandTicket, QueuedCommand};
use super::latency::{Latency, Metric};
use super::model::{ChangeSet, ConnParams, LinkState, MediaState, Snapshot};
use super::parser::{parse_entity_update, parse_supported_commands};
use super::protocol::{att, encode_entity_attribute_request, RemoteCommand, REGISTRATIONS};
use arc_swap::ArcSwap;
use serde::Serialize;
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

pub use bluetooth::ancs::ams_link::{
    AmsChar, AmsTransport, CharInfo, Characteristics, ConnParamPolicy, GattError, WriteMode,
};

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub conn_params: ConnParamPolicy,
    /// How long after leaving Playing before low-latency is released.
    pub low_latency_linger: Duration,
    pub queue_cap: usize,
    pub volume_cap: usize,
}

impl Default for HubConfig {
    fn default() -> Self {
        HubConfig {
            conn_params: ConnParamPolicy::WhilePlaying,
            low_latency_linger: Duration::from_secs(30),
            queue_cap: CommandQueue::DEFAULT_CAP,
            volume_cap: CommandQueue::DEFAULT_VOLUME_CAP,
        }
    }
}

#[derive(Default)]
pub struct Metrics {
    pub notifications: AtomicU64,
    pub parse_errors: AtomicU64,
    pub readbacks_requested: AtomicU64,
    pub readbacks_applied: AtomicU64,
    pub readbacks_stale: AtomicU64,
    pub readbacks_failed: AtomicU64,
    pub att_invalid_state: AtomicU64,
    pub att_invalid_command: AtomicU64,
    pub att_absent_attribute: AtomicU64,
    pub commands_sent: AtomicU64,
    pub commands_failed: AtomicU64,
    pub commands_dropped: AtomicU64,
    pub commands_rejected: AtomicU64,
}

#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub notifications: u64,
    pub parse_errors: u64,
    pub readbacks_requested: u64,
    pub readbacks_applied: u64,
    pub readbacks_stale: u64,
    pub readbacks_failed: u64,
    pub att_invalid_state: u64,
    pub att_invalid_command: u64,
    pub att_absent_attribute: u64,
    pub commands_sent: u64,
    pub commands_failed: u64,
    pub commands_dropped: u64,
    pub commands_rejected: u64,
}

impl Metrics {
    fn inc(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        MetricsSnapshot {
            notifications: g(&self.notifications),
            parse_errors: g(&self.parse_errors),
            readbacks_requested: g(&self.readbacks_requested),
            readbacks_applied: g(&self.readbacks_applied),
            readbacks_stale: g(&self.readbacks_stale),
            readbacks_failed: g(&self.readbacks_failed),
            att_invalid_state: g(&self.att_invalid_state),
            att_invalid_command: g(&self.att_invalid_command),
            att_absent_attribute: g(&self.att_absent_attribute),
            commands_sent: g(&self.commands_sent),
            commands_failed: g(&self.commands_failed),
            commands_dropped: g(&self.commands_dropped),
            commands_rejected: g(&self.commands_rejected),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Delta {
    pub seq: u64,
    /// Microseconds since hub start (monotonic).
    pub t_us: u64,
    pub changes: ChangeSet,
    pub snapshot: Arc<Snapshot>,
}

type Waker = Arc<dyn Fn() + Send + Sync>;
type RecorderFn = Arc<dyn Fn(AmsChar, &[u8], Instant) + Send + Sync>;

struct Link {
    epoch: u64,
    transport: Arc<dyn AmsTransport>,
    chars: Characteristics,
    /// WinRT handler tokens etc.; dropping it unhooks the callbacks.
    _guard: Option<Box<dyn Any + Send + Sync>>,
}

#[derive(Debug, Clone, Copy)]
struct ReadbackReq {
    entity: u8,
    attribute: u8,
    generation: u32,
    epoch: u64,
}

#[derive(Default)]
struct WorkState {
    commands: Option<CommandQueue>,
    readbacks: VecDeque<ReadbackReq>,
    /// Desired low-latency state and whether it is currently applied.
    ll_desired: bool,
    ll_applied: bool,
    ll_release_at: Option<Instant>,
    ll_dirty: bool,
}

struct Inner {
    cfg: HubConfig,
    start: Instant,
    state: Mutex<MediaState>,
    snapshot: ArcSwap<Snapshot>,
    seq: AtomicU64,
    seq_tx: tokio::sync::watch::Sender<u64>,
    deltas: tokio::sync::broadcast::Sender<Arc<Delta>>,
    wakers: RwLock<Vec<Waker>>,
    link: Mutex<Option<Link>>,
    epoch: AtomicU64,
    work: Mutex<WorkState>,
    cmd_cv: Condvar,
    rb_cv: Condvar,
    next_ticket: AtomicU64,
    pub metrics: Metrics,
    pub latency: Latency,
    warned_reserved_flags: AtomicBool,
    warned_unknown_set: AtomicBool,
    shutdown: AtomicBool,
    recorder: RwLock<Option<RecorderFn>>,
    /// App display name (lowercase) -> bundle id, learned from ANCS.
    app_ids: Mutex<std::collections::HashMap<String, String>>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

/// Cheap to clone; all clones share one hub.
#[derive(Clone)]
pub struct AmsHub {
    inner: Arc<Inner>,
}

impl AmsHub {
    pub fn new(cfg: HubConfig) -> Self {
        let hub = Self::new_without_workers(cfg);
        hub.spawn_workers();
        hub
    }

    fn new_without_workers(cfg: HubConfig) -> Self {
        let (seq_tx, _) = tokio::sync::watch::channel(0u64);
        let (deltas, _) = tokio::sync::broadcast::channel(256);
        let work = WorkState {
            commands: Some(CommandQueue::new(cfg.queue_cap, cfg.volume_cap)),
            ..Default::default()
        };
        AmsHub {
            inner: Arc::new(Inner {
                cfg,
                start: Instant::now(),
                state: Mutex::new(MediaState::default()),
                snapshot: ArcSwap::from_pointee(Snapshot::default()),
                seq: AtomicU64::new(0),
                seq_tx,
                deltas,
                wakers: RwLock::new(Vec::new()),
                link: Mutex::new(None),
                epoch: AtomicU64::new(0),
                work: Mutex::new(work),
                cmd_cv: Condvar::new(),
                rb_cv: Condvar::new(),
                next_ticket: AtomicU64::new(1),
                metrics: Metrics::default(),
                latency: Latency::new(),
                warned_reserved_flags: AtomicBool::new(false),
                warned_unknown_set: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
                recorder: RwLock::new(None),
                app_ids: Mutex::new(std::collections::HashMap::new()),
                workers: Mutex::new(Vec::new()),
            }),
        }
    }

    fn spawn_workers(&self) {
        let a = self.clone();
        let cmd = std::thread::Builder::new()
            .name("ams-cmd".into())
            .spawn(move || {
                crate::ams::raise_thread_priority();
                a.command_worker();
            });
        let b = self.clone();
        let rb = std::thread::Builder::new()
            .name("ams-readback".into())
            .spawn(move || b.readback_worker());
        if let Ok(mut w) = self.inner.workers.lock() {
            w.extend(cmd.into_iter().chain(rb));
        }
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.detach();
        self.inner.cmd_cv.notify_all();
        self.inner.rb_cv.notify_all();
        // the recorder closure holds a hub clone; dropping it breaks the cycle
        if let Ok(mut r) = self.inner.recorder.write() {
            *r = None;
        }
    }

    /// Waits at most `limit`; false if a worker was still busy (it is left to finish).
    pub fn join_workers(&self, limit: Duration) -> bool {
        let handles = match self.inner.workers.lock() {
            Ok(mut w) => std::mem::take(&mut *w),
            Err(_) => return false,
        };
        let deadline = Instant::now() + limit;
        let mut all = true;
        for h in handles {
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if !h.is_finished() {
                all = false;
                tracing::warn!("an AMS worker did not stop in time");
            } else if h.join().is_err() {
                tracing::warn!("an AMS worker panicked");
            }
        }
        all
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.inner.snapshot.load_full()
    }

    /// Latest-value-wins sequence channel for tokio consumers.
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.seq_tx.subscribe()
    }

    /// Ordered, bounded delta stream; on `Lagged`, re-read the snapshot.
    pub fn subscribe_deltas(&self) -> tokio::sync::broadcast::Receiver<Arc<Delta>> {
        self.inner.deltas.subscribe()
    }

    /// Runs on the publishing thread after every change; must not block.
    pub fn add_waker(&self, w: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut v) = self.inner.wakers.write() {
            v.push(Arc::new(w));
        }
    }

    pub fn set_recorder(&self, r: impl Fn(AmsChar, &[u8], Instant) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.inner.recorder.write() {
            *slot = Some(Arc::new(r));
        }
    }

    pub fn metrics(&self) -> MetricsSnapshot {
        self.inner.metrics.snapshot()
    }

    pub fn latency(&self) -> &Latency {
        &self.inner.latency
    }

    /// Monotonic microseconds since the hub started.
    pub fn t_us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.inner.start).as_micros() as u64
    }

    /// Starts a connection; returns the epoch a later `attach` must present.
    pub fn begin_connection(&self) -> u64 {
        let epoch = self.inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.drop_link();
        self.update_link(|l| {
            l.state = LinkState::Connecting;
        });
        epoch
    }

    pub fn current_epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::SeqCst)
    }

    pub fn set_no_media_service(&self, epoch: u64) {
        if self.current_epoch() != epoch {
            return;
        }
        self.update_link(|l| {
            *l = super::model::LinkMeta {
                state: LinkState::NoMediaService,
                phone_name: l.phone_name.take(),
                mtu: l.mtu,
                conn: l.conn,
                ..Default::default()
            };
        });
    }

    /// Installs a transport and runs setup (blocking). A stale epoch discards the transport.
    pub fn attach(
        &self,
        transport: Arc<dyn AmsTransport>,
        guard: Option<Box<dyn Any + Send + Sync>>,
        epoch: u64,
    ) -> Result<(), GattError> {
        if self.current_epoch() != epoch {
            return Err(GattError::NotConnected);
        }
        let chars = transport.characteristics();
        let mtu = transport.mtu();
        let conn = transport.connection_parameters();
        {
            let mut link = self.inner.link.lock().unwrap_or_else(|e| e.into_inner());
            // checked under the link lock: begin_connection/detach bump the epoch before taking
            // it, so either we see the new epoch or they remove what we install
            if self.current_epoch() != epoch {
                return Err(GattError::NotConnected);
            }
            *link = Some(Link {
                epoch,
                transport: transport.clone(),
                chars,
                _guard: guard,
            });
        }
        tracing::info!(
            mtu,
            max_value = super::protocol::max_value_len(mtu),
            remote_command = chars.remote_command.present,
            entity_update = chars.entity_update.present,
            entity_attribute = chars.entity_attribute.present,
            rc_write_without_response = chars.remote_command.write_without_response,
            "AMS discovered"
        );
        if let Some(c) = conn {
            tracing::info!(
                interval_ms = c.interval_ms,
                latency = c.latency,
                timeout_ms = c.timeout_ms,
                "connection parameters at AMS attach"
            );
        }
        self.update_link(|l| {
            l.mtu = mtu;
            l.conn = conn;
            l.remote_command = chars.remote_command.present;
            l.entity_update = chars.entity_update.present;
            l.entity_attribute = chars.entity_attribute.present;
        });

        let res = self.run_setup(&*transport, chars);
        if self.current_epoch() != epoch {
            return Err(GattError::NotConnected);
        }
        match res {
            Ok(()) => {
                self.update_link(|l| l.state = LinkState::Ready);
                // iOS doesn't reliably resend initial values after re-registration (seen after
                // Service Changed), so read every attribute once
                if chars.entity_attribute.present {
                    self.resync(&*transport, epoch);
                }
                if self.inner.cfg.conn_params == ConnParamPolicy::Always {
                    self.want_low_latency(true);
                } else {
                    let playing = self.is_playing();
                    self.on_playing_changed(playing);
                }
                Ok(())
            }
            Err(e) => {
                tracing::warn!("AMS setup failed: {e}");
                self.drop_link();
                self.update_link(|l| l.state = LinkState::NoMediaService);
                Err(e)
            }
        }
    }

    /// Each read is tagged with the pair's generation, so a notification arriving
    /// meanwhile wins.
    fn resync(&self, t: &dyn AmsTransport, epoch: u64) {
        const PAIRS: [(u8, u8); 11] = [
            (0, 0),
            (0, 1),
            (0, 2),
            (1, 0),
            (1, 1),
            (1, 2),
            (1, 3),
            (2, 0),
            (2, 1),
            (2, 2),
            (2, 3),
        ];
        let mut read = 0;
        for (e, a) in PAIRS {
            if self.current_epoch() != epoch {
                return;
            }
            let Some(gen) = self.lock_state().generation(e, a) else {
                continue;
            };
            let select = encode_entity_attribute_request(e, a);
            let value = match t
                .write(AmsChar::EntityAttribute, &select, WriteMode::WithResponse)
                .and_then(|_| t.read(AmsChar::EntityAttribute))
            {
                Ok(v) => v,
                Err(GattError::Att(att::ABSENT_ATTRIBUTE)) => Vec::new(),
                Err(e2) => {
                    tracing::debug!(entity = e, attribute = a, "AMS resync read failed: {e2}");
                    continue;
                }
            };
            read += 1;
            let mut st = self.lock_state();
            if let Some(ch) = st.apply_readback(e, a, gen, &value, Instant::now()) {
                if !ch.is_empty() {
                    self.publish_locked(&st, ch, None);
                }
            }
        }
        tracing::debug!(read, "AMS state resynced");
    }

    /// Service Changed with the phone still there: drop the transport but keep the state
    /// so the flyout doesn't blank while AMS is rediscovered.
    pub fn suspend(&self) {
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        self.drop_link();
        self.update_link(|l| {
            l.state = LinkState::Connecting;
            l.low_latency = false;
        });
    }

    /// Disconnect: drops the transport, fails pending commands, clears the media state.
    pub fn detach(&self) {
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        self.drop_link();
        let mut st = self.lock_state();
        let mut ch = st.clear_media();
        let before = st.link.clone();
        st.link.state = LinkState::Disconnected;
        st.link.low_latency = false;
        if st.link != before {
            ch |= ChangeSet::LINK;
        }
        if !ch.is_empty() {
            self.publish_locked(&st, ch, None);
        }
    }

    fn drop_link(&self) {
        let old = self
            .inner
            .link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        {
            let mut w = self.lock_work();
            if let Some(q) = w.commands.as_mut() {
                let n = q.clear();
                if n > 0 {
                    self.inner
                        .metrics
                        .commands_dropped
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            w.readbacks.clear();
            w.ll_applied = false;
            w.ll_desired = false;
            w.ll_release_at = None;
        }
        drop(old);
    }

    /// Maps the display name to a bundle id so the AMS player name can be resolved.
    pub fn learn_app(&self, bundle_id: &str, display_name: &str) {
        let name = display_name.trim().to_lowercase();
        if name.is_empty() || bundle_id.is_empty() {
            return;
        }
        if let Ok(mut m) = self.inner.app_ids.lock() {
            m.insert(name, bundle_id.to_string());
        }
    }

    pub fn bundle_for_app(&self, display_name: &str) -> Option<String> {
        let name = display_name.trim().to_lowercase();
        self.inner.app_ids.lock().ok()?.get(&name).cloned()
    }

    /// The phone's Bluetooth device name, as Windows reports it.
    pub fn set_phone_name(&self, name: Option<String>) {
        let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        self.update_link(|l| l.phone_name = name);
    }

    /// The ATT MTU changed (GattSession.MaxPduSizeChanged).
    pub fn set_mtu(&self, mtu: u16) {
        tracing::info!(
            mtu,
            max_value = super::protocol::max_value_len(mtu),
            "ATT MTU changed"
        );
        self.update_link(|l| l.mtu = mtu);
    }

    /// The connection parameters changed (ConnectionParametersChanged).
    pub fn set_conn_params(&self, c: Option<ConnParams>) {
        if let Some(c) = c {
            tracing::info!(
                interval_ms = c.interval_ms,
                latency = c.latency,
                timeout_ms = c.timeout_ms,
                "connection parameters changed"
            );
        }
        self.update_link(|l| l.conn = c);
    }

    fn update_link(&self, f: impl FnOnce(&mut super::model::LinkMeta)) {
        let mut st = self.lock_state();
        let before = st.link.clone();
        f(&mut st.link);
        if st.link != before {
            self.publish_locked(&st, ChangeSet::LINK, None);
        }
    }

    fn setup_transport_error(&self, e: GattError) -> GattError {
        if let GattError::Att(code) = e {
            self.count_att(code);
        }
        e
    }

    fn run_setup(&self, t: &dyn AmsTransport, chars: Characteristics) -> Result<(), GattError> {
        // enable Entity Update notifications before any registration write
        if chars.entity_update.present {
            t.enable_notifications(AmsChar::EntityUpdate)
                .map_err(|e| self.setup_transport_error(e))?;
        }
        if chars.remote_command.present {
            t.enable_notifications(AmsChar::RemoteCommand)
                .map_err(|e| self.setup_transport_error(e))?;
        }
        if chars.entity_update.present {
            for reg in REGISTRATIONS {
                self.register(t, reg)?;
            }
        }
        Ok(())
    }

    fn register(&self, t: &dyn AmsTransport, reg: &[u8]) -> Result<(), GattError> {
        match t.write(AmsChar::EntityUpdate, reg, WriteMode::WithResponse) {
            Ok(_) => Ok(()),
            Err(GattError::Att(att::INVALID_STATE)) => {
                // Wrote before the subscription took: resubscribe, retry once.
                self.count_att(att::INVALID_STATE);
                tracing::warn!(
                    entity = reg[0],
                    "AMS Invalid State on registration; resubscribing"
                );
                t.enable_notifications(AmsChar::EntityUpdate)
                    .map_err(|e| self.setup_transport_error(e))?;
                t.write(AmsChar::EntityUpdate, reg, WriteMode::WithResponse)
                    .map(|_| ())
                    .map_err(|e| self.setup_transport_error(e))
            }
            Err(GattError::Att(att::INVALID_COMMAND)) => {
                self.count_att(att::INVALID_COMMAND);
                tracing::error!(command = ?reg, "AMS rejected registration as Invalid Command (bug)");
                Ok(())
            }
            Err(e) => Err(self.setup_transport_error(e)),
        }
    }

    fn count_att(&self, code: u8) {
        let m = &self.inner.metrics;
        match code {
            att::INVALID_STATE => Metrics::inc(&m.att_invalid_state),
            att::INVALID_COMMAND => Metrics::inc(&m.att_invalid_command),
            att::ABSENT_ATTRIBUTE => Metrics::inc(&m.att_absent_attribute),
            _ => {}
        }
    }

    /// A notification arrived. `t_rx` must be captured at ValueChanged entry.
    pub fn on_notify(&self, ch: AmsChar, bytes: &[u8], t_rx: Instant) {
        Metrics::inc(&self.inner.metrics.notifications);
        if let Ok(r) = self.inner.recorder.try_read() {
            if let Some(rec) = r.as_ref() {
                rec(ch, bytes, t_rx);
            }
        }
        match ch {
            AmsChar::EntityUpdate => {
                let upd = match parse_entity_update(bytes) {
                    Ok(u) => u,
                    Err(e) => {
                        Metrics::inc(&self.inner.metrics.parse_errors);
                        tracing::debug!("AMS parse error: {e}");
                        return;
                    }
                };
                let t_parsed = Instant::now();
                self.inner
                    .latency
                    .record(Metric::RxToParsed, t_parsed - t_rx);
                if upd.flags.reserved_bits() != 0
                    && !self
                        .inner
                        .warned_reserved_flags
                        .swap(true, Ordering::Relaxed)
                {
                    tracing::warn!(
                        flags = upd.flags.0,
                        "AMS Entity Update has reserved flag bits set (ignored; logged once)"
                    );
                }
                let mut st = self.lock_state();
                let changes = st.apply(&upd, t_rx);
                if upd.truncated() {
                    if let Some(generation) = st.generation(upd.entity_id, upd.attribute_id) {
                        self.request_readback(upd.entity_id, upd.attribute_id, generation);
                    }
                }
                let playing_changed = changes.intersects(ChangeSet::PLAYBACK_STATE);
                let playing = is_playing_state(&st);
                if !changes.is_empty() {
                    self.publish_locked(&st, changes, Some(t_rx));
                    self.inner
                        .latency
                        .record(Metric::RxToPublished, t_rx.elapsed());
                }
                drop(st);
                if playing_changed {
                    self.on_playing_changed(playing);
                }
            }
            AmsChar::RemoteCommand => {
                let set = parse_supported_commands(bytes);
                self.inner
                    .latency
                    .record(Metric::RxToParsed, t_rx.elapsed());
                if set.has_unknown() {
                    tracing::debug!(raw = ?bytes, "player advertises reserved command IDs");
                }
                let mut st = self.lock_state();
                let changes = st.set_supported(set);
                if !changes.is_empty() {
                    self.publish_locked(&st, changes, Some(t_rx));
                    self.inner
                        .latency
                        .record(Metric::RxToPublished, t_rx.elapsed());
                }
            }
            AmsChar::EntityAttribute => {}
        }
    }

    fn publish_locked(&self, st: &MediaState, changes: ChangeSet, rx_at: Option<Instant>) {
        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let snap = Arc::new(Snapshot::from_state(st, seq, rx_at));
        self.inner.snapshot.store(snap.clone());
        self.inner.seq_tx.send_replace(seq);
        if self.inner.deltas.receiver_count() > 0 {
            let _ = self.inner.deltas.send(Arc::new(Delta {
                seq,
                t_us: self.t_us(rx_at.unwrap_or_else(Instant::now)),
                changes,
                snapshot: snap,
            }));
        }
        if let Ok(w) = self.inner.wakers.try_read() {
            for f in w.iter() {
                f();
            }
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, MediaState> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_work(&self) -> std::sync::MutexGuard<'_, WorkState> {
        self.inner.work.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_playing(&self) -> bool {
        is_playing_state(&self.lock_state())
    }

    fn request_readback(&self, entity: u8, attribute: u8, generation: u32) {
        Metrics::inc(&self.inner.metrics.readbacks_requested);
        let epoch = self.current_epoch();
        let mut w = self.lock_work();
        if let Some(r) = w
            .readbacks
            .iter_mut()
            .find(|r| r.entity == entity && r.attribute == attribute)
        {
            r.generation = generation;
            r.epoch = epoch;
        } else {
            if w.readbacks.len() >= 16 {
                w.readbacks.pop_front();
            }
            w.readbacks.push_back(ReadbackReq {
                entity,
                attribute,
                generation,
                epoch,
            });
        }
        drop(w);
        self.inner.rb_cv.notify_one();
    }

    fn readback_worker(&self) {
        loop {
            let req = {
                let mut w = self.lock_work();
                loop {
                    if self.inner.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(r) = w.readbacks.pop_front() {
                        break r;
                    }
                    w = self.inner.rb_cv.wait(w).unwrap_or_else(|e| e.into_inner());
                }
            };
            self.process_readback(req);
        }
    }

    fn process_readback(&self, req: ReadbackReq) {
        let Some((transport, chars, epoch)) = self.current_transport() else {
            return;
        };
        if epoch != req.epoch || !chars.entity_attribute.present {
            return;
        }
        // Skip the round trip if a newer notification already superseded it.
        if self
            .lock_state()
            .generation(req.entity, req.attribute)
            .is_none_or(|g| g != req.generation)
        {
            Metrics::inc(&self.inner.metrics.readbacks_stale);
            return;
        }
        let select = encode_entity_attribute_request(req.entity, req.attribute);
        let value = transport
            .write(AmsChar::EntityAttribute, &select, WriteMode::WithResponse)
            .and_then(|_| transport.read(AmsChar::EntityAttribute));
        let value = match value {
            Ok(v) => v,
            Err(GattError::Att(att::ABSENT_ATTRIBUTE)) => {
                self.count_att(att::ABSENT_ATTRIBUTE);
                Vec::new()
            }
            Err(e) => {
                if let GattError::Att(c) = e {
                    self.count_att(c);
                }
                Metrics::inc(&self.inner.metrics.readbacks_failed);
                tracing::debug!(
                    entity = req.entity,
                    attribute = req.attribute,
                    "AMS read-back failed: {e}"
                );
                return;
            }
        };
        if self.current_epoch() != epoch {
            return;
        }
        let now = Instant::now();
        let mut st = self.lock_state();
        match st.apply_readback(req.entity, req.attribute, req.generation, &value, now) {
            Some(ch) => {
                Metrics::inc(&self.inner.metrics.readbacks_applied);
                if !ch.is_empty() {
                    self.publish_locked(&st, ch, None);
                }
            }
            None => Metrics::inc(&self.inner.metrics.readbacks_stale),
        }
    }

    fn current_transport(&self) -> Option<(Arc<dyn AmsTransport>, Characteristics, u64)> {
        self.inner
            .link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| (l.transport.clone(), l.chars, l.epoch))
    }

    /// Queue a Remote Command. Never blocks on I/O.
    pub fn send(&self, cmd: RemoteCommand) -> Result<CommandTicket, CommandError> {
        self.send_at(cmd, Instant::now())
    }

    /// As `send`, with the instant the user acted (for t_btn latency).
    pub fn send_at(
        &self,
        cmd: RemoteCommand,
        t_btn: Instant,
    ) -> Result<CommandTicket, CommandError> {
        let res = self.gate_and_enqueue(cmd, t_btn);
        if res.is_err() {
            Metrics::inc(&self.inner.metrics.commands_rejected);
        }
        res
    }

    fn gate_and_enqueue(
        &self,
        cmd: RemoteCommand,
        t_btn: Instant,
    ) -> Result<CommandTicket, CommandError> {
        let chars = match self.current_transport() {
            Some((_, c, _)) => c,
            None => return Err(CommandError::NotConnected),
        };
        if self.lock_state().link.state != LinkState::Ready {
            return Err(CommandError::NotConnected);
        }
        if !chars.remote_command.present || matches!(cmd, RemoteCommand::Unknown(_)) {
            return Err(CommandError::Unsupported(cmd));
        }
        match self.lock_state().supported {
            Some(set) if !set.contains(cmd) => return Err(CommandError::Unsupported(cmd)),
            Some(_) => {}
            None => {
                if !self.inner.warned_unknown_set.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "sending {cmd} before the phone reported its supported commands"
                    );
                }
            }
        }
        let ticket = CommandTicket {
            id: self.inner.next_ticket.fetch_add(1, Ordering::Relaxed),
            command: cmd,
        };
        let mut w = self.lock_work();
        let q = w.commands.as_mut().ok_or(CommandError::NotConnected)?;
        let dropped = q.push(QueuedCommand { ticket, t_btn })?;
        drop(w);
        if dropped > 0 {
            self.inner
                .metrics
                .commands_dropped
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
        self.inner.cmd_cv.notify_one();
        Ok(ticket)
    }

    /// Allowed when the supported set contains it or has not been received yet.
    pub fn is_supported(snapshot: &Snapshot, cmd: RemoteCommand) -> bool {
        snapshot.link.remote_command
            && (!snapshot.supported_received || snapshot.supported_commands.contains(cmd))
    }

    fn command_worker(&self) {
        loop {
            enum Job {
                Cmd(QueuedCommand),
                LowLatency(bool),
            }
            let job = {
                let mut w = self.lock_work();
                loop {
                    if self.inner.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(c) = w.commands.as_mut().and_then(|q| q.pop()) {
                        break Job::Cmd(c);
                    }
                    let now = Instant::now();
                    if let Some(at) = w.ll_release_at {
                        if now >= at {
                            w.ll_release_at = None;
                            w.ll_desired = false;
                            w.ll_dirty = true;
                        }
                    }
                    if w.ll_dirty {
                        w.ll_dirty = false;
                        if w.ll_desired != w.ll_applied {
                            w.ll_applied = w.ll_desired;
                            break Job::LowLatency(w.ll_desired);
                        }
                        continue;
                    }
                    w = match w.ll_release_at {
                        Some(at) => {
                            self.inner
                                .cmd_cv
                                .wait_timeout(w, at.saturating_duration_since(now))
                                .unwrap_or_else(|e| e.into_inner())
                                .0
                        }
                        None => self.inner.cmd_cv.wait(w).unwrap_or_else(|e| e.into_inner()),
                    };
                }
            };
            match job {
                Job::Cmd(c) => self.execute_command(c),
                Job::LowLatency(on) => self.apply_low_latency(on),
            }
        }
    }

    fn execute_command(&self, qc: QueuedCommand) {
        let Some((transport, chars, _)) = self.current_transport() else {
            Metrics::inc(&self.inner.metrics.commands_failed);
            return;
        };
        let mode = if chars.remote_command.write_without_response {
            WriteMode::WithoutResponse
        } else {
            WriteMode::WithResponse
        };
        let payload = qc.ticket.command.encode();
        let res = transport.write(AmsChar::RemoteCommand, &payload, mode);
        let done = Instant::now();
        match res {
            Ok(submitted) => {
                Metrics::inc(&self.inner.metrics.commands_sent);
                self.inner.latency.record(
                    Metric::BtnToWriteSubmitted,
                    submitted.saturating_duration_since(qc.t_btn),
                );
                self.inner.latency.record(
                    Metric::BtnToWriteCompleted,
                    done.saturating_duration_since(qc.t_btn),
                );
                tracing::debug!(command = %qc.ticket.command, ticket = qc.ticket.id, "AMS command forwarded");
            }
            Err(e) => {
                Metrics::inc(&self.inner.metrics.commands_failed);
                if let GattError::Att(c) = e {
                    self.count_att(c);
                    if c == att::INVALID_COMMAND {
                        tracing::error!(command = %qc.ticket.command, "AMS Invalid Command (bug)");
                    }
                }
                tracing::warn!(command = %qc.ticket.command, "AMS command failed: {e}");
            }
        }
    }

    fn on_playing_changed(&self, playing: bool) {
        match self.inner.cfg.conn_params {
            ConnParamPolicy::Off | ConnParamPolicy::Always => {}
            ConnParamPolicy::WhilePlaying => {
                let mut w = self.lock_work();
                if playing {
                    w.ll_release_at = None;
                    if !w.ll_desired {
                        w.ll_desired = true;
                        w.ll_dirty = true;
                    }
                } else if w.ll_desired && w.ll_release_at.is_none() {
                    w.ll_release_at = Some(Instant::now() + self.inner.cfg.low_latency_linger);
                }
                drop(w);
                self.inner.cmd_cv.notify_one();
            }
        }
    }

    fn want_low_latency(&self, on: bool) {
        let mut w = self.lock_work();
        w.ll_desired = on;
        w.ll_release_at = None;
        w.ll_dirty = true;
        drop(w);
        self.inner.cmd_cv.notify_one();
    }

    fn apply_low_latency(&self, on: bool) {
        let Some((t, _, _)) = self.current_transport() else {
            return;
        };
        let before = t.connection_parameters();
        match t.set_low_latency(on) {
            Ok(after) => {
                tracing::info!(
                    requested = if on { "ThroughputOptimized" } else { "default" },
                    before = ?before,
                    after = ?after,
                    "connection parameter request"
                );
                self.update_link(|l| {
                    l.low_latency = on;
                    if after.is_some() {
                        l.conn = after;
                    }
                });
            }
            Err(e) => tracing::warn!("connection parameter request failed: {e}"),
        }
    }
}

fn is_playing_state(st: &MediaState) -> bool {
    use super::protocol::PlaybackState as P;
    matches!(
        st.player.state,
        Some(P::Playing | P::FastForwarding | P::Rewinding)
    )
}

#[cfg(test)]
impl AmsHub {
    /// A hub without worker threads; tests drive work with `run_pending`.
    pub fn new_manual(cfg: HubConfig) -> Self {
        Self::new_without_workers(cfg)
    }

    pub fn run_pending(&self) {
        loop {
            let (cmd, rb, ll) = {
                let mut w = self.lock_work();
                let cmd = w.commands.as_mut().and_then(|q| q.pop());
                let rb = if cmd.is_none() {
                    w.readbacks.pop_front()
                } else {
                    None
                };
                let mut ll = None;
                if cmd.is_none() && rb.is_none() && w.ll_dirty {
                    w.ll_dirty = false;
                    if w.ll_desired != w.ll_applied {
                        w.ll_applied = w.ll_desired;
                        ll = Some(w.ll_desired);
                    }
                }
                (cmd, rb, ll)
            };
            match (cmd, rb, ll) {
                (Some(c), _, _) => self.execute_command(c),
                (None, Some(r), _) => self.process_readback(r),
                (None, None, Some(on)) => self.apply_low_latency(on),
                (None, None, None) => break,
            }
        }
    }

    pub fn expire_low_latency_linger(&self) {
        let mut w = self.lock_work();
        if w.ll_release_at.take().is_some() {
            w.ll_desired = false;
            w.ll_dirty = true;
        }
    }

    pub fn pending_commands(&self) -> usize {
        self.lock_work().commands.as_ref().map_or(0, |q| q.len())
    }
}
