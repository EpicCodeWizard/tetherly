//! Per-device sink state machine, generic over [`PlaybackConnection`] so tests can use a mock.
//! It never sleeps: a due retry comes back as [`Action::ScheduleRetry`].

use crate::a2dp::engine::backoff::Backoff;
use crate::a2dp::model::{ConnState, SessionState};
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// `AudioPlaybackConnectionOpenResultStatus::RequestTimedOut`.
    TimedOut,
    /// `AudioPlaybackConnectionOpenResultStatus::DeniedBySystem`.
    DeniedBySystem,
    /// `UnknownFailure` or a raw HRESULT.
    Failed(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::TimedOut => f.write_str("request timed out"),
            OpenError::DeniedBySystem => f.write_str("denied by system"),
            OpenError::Failed(m) => write!(f, "{m}"),
        }
    }
}

/// Failure of `start`/`close`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnError(pub String);

impl fmt::Display for ConnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub trait PlaybackConnection {
    fn device_id(&self) -> String;
    /// Enable the sink (`AudioPlaybackConnection::StartAsync`).
    fn start(&self) -> Result<(), ConnError>;
    /// Actively open the A2DP stream (`OpenAsync`), mapping the result status.
    fn open(&self) -> Result<(), OpenError>;
    /// `IClosable::Close`.
    fn close(&self) -> Result<(), ConnError>;
    fn state(&self) -> ConnState;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Listening,
    /// The PC is opening the stream (`OpenAsync` pending).
    Opening,
    /// A PC-side open failed; the sink stays enabled and waits for the phone.
    OpenFailed(String),
    Opened,
    Closed,
    Idle,
    Faulted(String),
}

/// Side effects the supervisor performs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Notify(Notice),
    /// Arm a timer; call [`SinkSession::on_retry_tick`] after this delay.
    ScheduleRetry(Duration),
    ClearRetry,
}

#[derive(Clone, Copy, Debug)]
pub struct SessionOpts {
    /// Re-open a dropped stream while the device stays BT-connected.
    pub auto_reconnect: bool,
    pub backoff: Backoff,
}

impl Default for SessionOpts {
    fn default() -> Self {
        SessionOpts {
            auto_reconnect: true,
            backoff: Backoff::default(),
        }
    }
}

pub struct SinkSession<C: PlaybackConnection> {
    conn: C,
    state: SessionState,
    opts: SessionOpts,
    /// Last known `BluetoothDevice.ConnectionStatus`.
    bt_connected: bool,
    retrying: bool,
    /// 0-based count of retries in the current sequence.
    retry_attempt: u32,
    /// Restart listening when the radio comes back.
    restart_on_radio: bool,
    fault_reason: Option<String>,
}

impl<C: PlaybackConnection> SinkSession<C> {
    pub fn new(conn: C, opts: SessionOpts) -> Self {
        SinkSession {
            conn,
            state: SessionState::Idle,
            opts,
            bt_connected: false,
            retrying: false,
            retry_attempt: 0,
            restart_on_radio: false,
            fault_reason: None,
        }
    }

    pub fn device_id(&self) -> String {
        self.conn.device_id()
    }
    pub fn state(&self) -> SessionState {
        self.state
    }
    pub fn is_retrying(&self) -> bool {
        self.retrying
    }
    pub fn retry_attempt(&self) -> u32 {
        self.retry_attempt
    }
    pub fn fault_reason(&self) -> Option<&str> {
        self.fault_reason.as_deref()
    }
    pub fn connection(&self) -> &C {
        &self.conn
    }

    pub fn bt_connected(&self) -> bool {
        self.bt_connected
    }

    pub fn set_bt_connected(&mut self, connected: bool) {
        self.bt_connected = connected;
    }

    /// Enable the sink (Idle/Faulted -> Listening). No-op if already active.
    pub fn start(&mut self) -> Vec<Action> {
        match self.state {
            SessionState::Idle | SessionState::Faulted => match self.conn.start() {
                Ok(()) => {
                    self.state = SessionState::Listening;
                    self.fault_reason = None;
                    vec![Action::Notify(Notice::Listening)]
                }
                Err(e) => self.fault(e.to_string()),
            },
            SessionState::Listening | SessionState::Opened => Vec::new(),
        }
    }

    /// PC-initiated open; starts the sink first. On failure the session stays `Listening`.
    pub fn request_open(&mut self) -> Result<Vec<Action>, OpenError> {
        let mut acts = Vec::new();
        if matches!(self.state, SessionState::Idle | SessionState::Faulted) {
            acts.extend(self.start());
            if self.state != SessionState::Listening {
                return Err(OpenError::Failed("failed to enable sink".into()));
            }
        }
        if self.state == SessionState::Opened {
            return Ok(acts);
        }
        match self.conn.open() {
            Ok(()) => {
                self.state = SessionState::Opened;
                self.retrying = false;
                self.retry_attempt = 0;
                acts.push(Action::ClearRetry);
                acts.push(Action::Notify(Notice::Opened));
                Ok(acts)
            }
            Err(e) => Err(e),
        }
    }

    /// Feed an `AudioPlaybackConnection` `StateChanged` transition.
    pub fn on_remote_state(&mut self, s: ConnState) -> Vec<Action> {
        match s {
            ConnState::Opened => match self.state {
                SessionState::Listening | SessionState::Faulted => {
                    self.state = SessionState::Opened;
                    self.retrying = false;
                    self.retry_attempt = 0;
                    self.fault_reason = None;
                    vec![Action::ClearRetry, Action::Notify(Notice::Opened)]
                }
                _ => Vec::new(),
            },
            ConnState::Closed => {
                if self.state == SessionState::Opened {
                    self.handle_stream_drop()
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn handle_stream_drop(&mut self) -> Vec<Action> {
        self.state = SessionState::Listening;
        let mut acts = vec![Action::Notify(Notice::Closed)];
        if self.opts.auto_reconnect && self.bt_connected {
            self.retrying = true;
            self.retry_attempt = 0;
            match self.opts.backoff.delay(0) {
                Some(d) => acts.push(Action::ScheduleRetry(d)),
                None => self.retrying = false,
            }
        } else {
            self.retrying = false;
            acts.push(Action::ClearRetry);
        }
        acts
    }

    pub fn on_retry_tick(&mut self) -> Vec<Action> {
        if !self.retrying || self.state != SessionState::Listening {
            return Vec::new();
        }
        match self.conn.open() {
            Ok(()) => {
                self.state = SessionState::Opened;
                self.retrying = false;
                self.retry_attempt = 0;
                vec![Action::ClearRetry, Action::Notify(Notice::Opened)]
            }
            Err(OpenError::DeniedBySystem) => {
                // another owner holds the sink: report it, don't fight it
                self.fault("denied by system".into())
                    .into_iter()
                    .chain(std::iter::once(Action::ClearRetry))
                    .collect()
            }
            Err(e) => {
                self.retry_attempt += 1;
                match self.opts.backoff.delay(self.retry_attempt) {
                    Some(d) => vec![Action::ScheduleRetry(d)],
                    None => {
                        let reason = format!(
                            "gave up reconnecting after {} attempts: {e}",
                            self.retry_attempt
                        );
                        let mut acts = vec![Action::ClearRetry];
                        acts.extend(self.fault(reason));
                        acts
                    }
                }
            }
        }
    }

    /// Drops to Idle and remembers whether to restart when the radio returns.
    pub fn on_radio_off(&mut self) -> Vec<Action> {
        self.restart_on_radio =
            matches!(self.state, SessionState::Listening | SessionState::Opened) || self.retrying;
        let _ = self.conn.close();
        self.state = SessionState::Idle;
        self.retrying = false;
        self.retry_attempt = 0;
        self.fault_reason = Some("radio off".into());
        vec![Action::ClearRetry, Action::Notify(Notice::Idle)]
    }

    /// Restarts only if the session was active when the radio went off.
    pub fn on_radio_on(&mut self) -> Vec<Action> {
        if self.restart_on_radio && self.state == SessionState::Idle {
            self.restart_on_radio = false;
            self.start()
        } else {
            Vec::new()
        }
    }

    pub fn on_bt_connection(&mut self, connected: bool) -> Vec<Action> {
        self.bt_connected = connected;
        if connected {
            return Vec::new();
        }
        // device left: cancel retries, stay Listening, let the remote re-initiate
        let mut acts = Vec::new();
        if self.retrying {
            self.retrying = false;
            self.retry_attempt = 0;
            acts.push(Action::ClearRetry);
        }
        if self.state == SessionState::Opened {
            self.state = SessionState::Listening;
            acts.push(Action::Notify(Notice::Closed));
        }
        acts
    }

    pub fn stop(&mut self) -> Vec<Action> {
        let was_opened = self.state == SessionState::Opened;
        let _ = self.conn.close();
        self.state = SessionState::Idle;
        self.retrying = false;
        self.retry_attempt = 0;
        self.restart_on_radio = false;
        self.fault_reason = None;
        let mut acts = vec![Action::ClearRetry];
        if was_opened {
            acts.push(Action::Notify(Notice::Closed));
        }
        acts.push(Action::Notify(Notice::Idle));
        acts
    }

    fn fault(&mut self, reason: String) -> Vec<Action> {
        self.state = SessionState::Faulted;
        self.retrying = false;
        self.fault_reason = Some(reason.clone());
        vec![Action::Notify(Notice::Faulted(reason))]
    }
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// Not thread-safe, which is why the trait has no `Send`/`Sync` bound.
    pub struct MockConn {
        id: String,
        state: Cell<ConnState>,
        pub start_calls: Cell<u32>,
        pub open_calls: Cell<u32>,
        pub close_calls: Cell<u32>,
        start_result: RefCell<Result<(), ConnError>>,
        open_results: RefCell<VecDeque<Result<(), OpenError>>>,
        open_default: RefCell<Result<(), OpenError>>,
    }

    impl MockConn {
        pub fn new(id: &str) -> Self {
            MockConn {
                id: id.to_string(),
                state: Cell::new(ConnState::Closed),
                start_calls: Cell::new(0),
                open_calls: Cell::new(0),
                close_calls: Cell::new(0),
                start_result: RefCell::new(Ok(())),
                open_results: RefCell::new(VecDeque::new()),
                open_default: RefCell::new(Ok(())),
            }
        }
        pub fn fail_start(self, e: &str) -> Self {
            *self.start_result.borrow_mut() = Err(ConnError(e.into()));
            self
        }
        /// Queue a specific result for the next `open` call.
        pub fn push_open(&self, r: Result<(), OpenError>) {
            self.open_results.borrow_mut().push_back(r);
        }
        /// Result used once the queue is drained.
        pub fn set_open_default(&self, r: Result<(), OpenError>) {
            *self.open_default.borrow_mut() = r;
        }
    }

    impl PlaybackConnection for MockConn {
        fn device_id(&self) -> String {
            self.id.clone()
        }
        fn start(&self) -> Result<(), ConnError> {
            self.start_calls.set(self.start_calls.get() + 1);
            self.start_result.borrow().clone()
        }
        fn open(&self) -> Result<(), OpenError> {
            self.open_calls.set(self.open_calls.get() + 1);
            let r = self
                .open_results
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| self.open_default.borrow().clone());
            if r.is_ok() {
                self.state.set(ConnState::Opened);
            }
            r
        }
        fn close(&self) -> Result<(), ConnError> {
            self.close_calls.set(self.close_calls.get() + 1);
            self.state.set(ConnState::Closed);
            Ok(())
        }
        fn state(&self) -> ConnState {
            self.state.get()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockConn;
    use super::*;

    fn session(conn: MockConn) -> SinkSession<MockConn> {
        SinkSession::new(conn, SessionOpts::default())
    }

    fn has_schedule(acts: &[Action]) -> Option<Duration> {
        acts.iter().find_map(|a| match a {
            Action::ScheduleRetry(d) => Some(*d),
            _ => None,
        })
    }

    #[test]
    fn start_moves_idle_to_listening() {
        let mut s = session(MockConn::new("dev"));
        let acts = s.start();
        assert_eq!(s.state(), SessionState::Listening);
        assert_eq!(s.connection().start_calls.get(), 1);
        assert!(acts.contains(&Action::Notify(Notice::Listening)));
        // idempotent
        assert!(s.start().is_empty());
        assert_eq!(s.connection().start_calls.get(), 1);
    }

    #[test]
    fn start_failure_faults() {
        let mut s = session(MockConn::new("dev").fail_start("boom"));
        let acts = s.start();
        assert_eq!(s.state(), SessionState::Faulted);
        assert_eq!(s.fault_reason(), Some("boom"));
        assert!(matches!(acts[0], Action::Notify(Notice::Faulted(_))));
    }

    #[test]
    fn remote_open_then_remote_close_without_reconnect_stays_listening() {
        let conn = MockConn::new("dev");
        let mut s = SinkSession::new(
            conn,
            SessionOpts {
                auto_reconnect: false,
                ..SessionOpts::default()
            },
        );
        s.start();
        let acts = s.on_remote_state(ConnState::Opened);
        assert_eq!(s.state(), SessionState::Opened);
        assert!(acts.contains(&Action::Notify(Notice::Opened)));

        let acts = s.on_remote_state(ConnState::Closed);
        assert_eq!(s.state(), SessionState::Listening);
        assert!(acts.contains(&Action::Notify(Notice::Closed)));
        assert!(
            has_schedule(&acts).is_none(),
            "no retry when auto_reconnect off"
        );
    }

    #[test]
    fn pc_initiated_connect_opens() {
        let mut s = session(MockConn::new("dev"));
        let acts = s.request_open().expect("open ok");
        assert_eq!(s.state(), SessionState::Opened);
        assert_eq!(s.connection().start_calls.get(), 1);
        assert_eq!(s.connection().open_calls.get(), 1);
        assert!(acts.contains(&Action::Notify(Notice::Opened)));
    }

    #[test]
    fn pc_initiated_connect_timeout_bubbles_and_stays_listening() {
        let conn = MockConn::new("dev");
        conn.push_open(Err(OpenError::TimedOut));
        let mut s = session(conn);
        let err = s.request_open().unwrap_err();
        assert_eq!(err, OpenError::TimedOut);
        assert_eq!(s.state(), SessionState::Listening);
    }

    #[test]
    fn auto_reconnect_success_on_first_tick() {
        let conn = MockConn::new("dev");
        conn.set_open_default(Ok(()));
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);
        let acts = s.on_remote_state(ConnState::Closed);
        assert_eq!(s.state(), SessionState::Listening);
        let delay = has_schedule(&acts).expect("retry scheduled");
        assert_eq!(delay, Duration::from_millis(1000));
        assert!(s.is_retrying());
        let acts = s.on_retry_tick();
        assert_eq!(s.state(), SessionState::Opened);
        assert!(!s.is_retrying());
        assert!(acts.contains(&Action::Notify(Notice::Opened)));
    }

    #[test]
    fn auto_reconnect_backoff_then_give_up() {
        let conn = MockConn::new("dev");
        conn.set_open_default(Err(OpenError::Failed("phone busy".into())));
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);

        let acts = s.on_remote_state(ConnState::Closed);
        assert_eq!(has_schedule(&acts), Some(Duration::from_millis(1000)));

        // 10 failed ticks total; the 10th gives up (Backoff::default max=10).
        let expected = [
            2000u64, 4000, 8000, 16000, 30000, 30000, 30000, 30000, 30000,
        ];
        for (i, want) in expected.iter().enumerate() {
            let acts = s.on_retry_tick();
            assert_eq!(
                has_schedule(&acts),
                Some(Duration::from_millis(*want)),
                "tick {i}"
            );
            assert!(s.is_retrying());
        }
        let acts = s.on_retry_tick();
        assert!(has_schedule(&acts).is_none());
        assert_eq!(s.state(), SessionState::Faulted);
        assert!(!s.is_retrying());
        assert!(s.fault_reason().unwrap().contains("gave up"));
        assert_eq!(s.connection().open_calls.get(), 10);
    }

    #[test]
    fn denied_by_system_during_reconnect_does_not_fight() {
        let conn = MockConn::new("dev");
        conn.set_open_default(Err(OpenError::DeniedBySystem));
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);
        s.on_remote_state(ConnState::Closed);
        let acts = s.on_retry_tick();
        assert_eq!(s.state(), SessionState::Faulted);
        assert!(acts.contains(&Action::ClearRetry));
        assert_eq!(s.connection().open_calls.get(), 1, "must not keep retrying");
    }

    #[test]
    fn radio_off_mid_stream_drops_to_idle_then_restarts_on_radio_on() {
        let conn = MockConn::new("dev");
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);
        assert_eq!(s.state(), SessionState::Opened);

        let acts = s.on_radio_off();
        assert_eq!(s.state(), SessionState::Idle);
        assert!(acts.contains(&Action::Notify(Notice::Idle)));
        assert_eq!(s.connection().close_calls.get(), 1);

        let acts = s.on_radio_on();
        assert_eq!(s.state(), SessionState::Listening);
        assert!(acts.contains(&Action::Notify(Notice::Listening)));
    }

    #[test]
    fn stop_during_retry_goes_idle_and_clears_retry() {
        let conn = MockConn::new("dev");
        conn.set_open_default(Err(OpenError::TimedOut));
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);
        s.on_remote_state(ConnState::Closed);
        assert!(s.is_retrying());

        let acts = s.stop();
        assert_eq!(s.state(), SessionState::Idle);
        assert!(!s.is_retrying());
        assert!(acts.contains(&Action::ClearRetry));
    }

    #[test]
    fn bt_disconnect_cancels_retry_and_stays_listening() {
        let conn = MockConn::new("dev");
        conn.set_open_default(Err(OpenError::TimedOut));
        let mut s = session(conn);
        s.start();
        s.set_bt_connected(true);
        s.on_remote_state(ConnState::Opened);
        s.on_remote_state(ConnState::Closed);
        assert!(s.is_retrying());

        let acts = s.on_bt_connection(false);
        assert!(!s.is_retrying());
        assert_eq!(s.state(), SessionState::Listening);
        assert!(acts.contains(&Action::ClearRetry));
    }
}
