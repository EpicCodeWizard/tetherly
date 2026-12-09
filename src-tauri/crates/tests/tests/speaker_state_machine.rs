//! The sink state machine against a mock connection.

use bluetooth::a2dp::engine::backoff::Backoff;
use bluetooth::a2dp::engine::state::{
    Action, ConnError, Notice, OpenError, PlaybackConnection, SessionOpts, SinkSession,
};
use bluetooth::a2dp::model::{ConnState, SessionState};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::Duration;

struct Mock {
    id: String,
    state: Cell<ConnState>,
    opens: Cell<u32>,
    closes: Cell<u32>,
    queued: RefCell<VecDeque<Result<(), OpenError>>>,
    default: RefCell<Result<(), OpenError>>,
}

impl Mock {
    fn new(id: &str) -> Self {
        Mock {
            id: id.into(),
            state: Cell::new(ConnState::Closed),
            opens: Cell::new(0),
            closes: Cell::new(0),
            queued: RefCell::new(VecDeque::new()),
            default: RefCell::new(Ok(())),
        }
    }
    fn set_default(&self, r: Result<(), OpenError>) {
        *self.default.borrow_mut() = r;
    }
}

impl PlaybackConnection for Mock {
    fn device_id(&self) -> String {
        self.id.clone()
    }
    fn start(&self) -> Result<(), ConnError> {
        Ok(())
    }
    fn open(&self) -> Result<(), OpenError> {
        self.opens.set(self.opens.get() + 1);
        let r = self
            .queued
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| self.default.borrow().clone());
        if r.is_ok() {
            self.state.set(ConnState::Opened);
        }
        r
    }
    fn close(&self) -> Result<(), ConnError> {
        self.closes.set(self.closes.get() + 1);
        self.state.set(ConnState::Closed);
        Ok(())
    }
    fn state(&self) -> ConnState {
        self.state.get()
    }
}

fn scheduled(acts: &[Action]) -> Option<Duration> {
    acts.iter().find_map(|a| match a {
        Action::ScheduleRetry(d) => Some(*d),
        _ => None,
    })
}

#[test]
fn remote_open_and_close_drives_states() {
    let mut s = SinkSession::new(
        Mock::new("dev"),
        SessionOpts {
            auto_reconnect: false,
            backoff: Backoff::default(),
        },
    );
    s.start();
    assert_eq!(s.state(), SessionState::Listening);

    let acts = s.on_remote_state(ConnState::Opened);
    assert_eq!(s.state(), SessionState::Opened);
    assert!(acts.contains(&Action::Notify(Notice::Opened)));

    let acts = s.on_remote_state(ConnState::Closed);
    assert_eq!(s.state(), SessionState::Listening);
    assert!(scheduled(&acts).is_none());
}

#[test]
fn auto_reconnect_reopens_on_tick() {
    let conn = Mock::new("dev");
    conn.set_default(Ok(()));
    let mut s = SinkSession::new(conn, SessionOpts::default());
    s.start();
    s.set_bt_connected(true);
    s.on_remote_state(ConnState::Opened);

    let acts = s.on_remote_state(ConnState::Closed);
    assert_eq!(scheduled(&acts), Some(Duration::from_millis(1000)));
    assert!(s.is_retrying());

    let acts = s.on_retry_tick();
    assert_eq!(s.state(), SessionState::Opened);
    assert!(acts.contains(&Action::Notify(Notice::Opened)));
}

#[test]
fn auto_reconnect_gives_up_after_backoff_exhausted() {
    let conn = Mock::new("dev");
    conn.set_default(Err(OpenError::Failed("busy".into())));
    let mut s = SinkSession::new(conn, SessionOpts::default());
    s.start();
    s.set_bt_connected(true);
    s.on_remote_state(ConnState::Opened);
    s.on_remote_state(ConnState::Closed);

    // 10 attempts (Backoff::default), then Faulted.
    for _ in 0..10 {
        s.on_retry_tick();
    }
    assert_eq!(s.state(), SessionState::Faulted);
    assert!(!s.is_retrying());
}

#[test]
fn stop_during_retry_returns_to_idle() {
    let conn = Mock::new("dev");
    conn.set_default(Err(OpenError::TimedOut));
    let mut s = SinkSession::new(conn, SessionOpts::default());
    s.start();
    s.set_bt_connected(true);
    s.on_remote_state(ConnState::Opened);
    s.on_remote_state(ConnState::Closed);
    assert!(s.is_retrying());

    let acts = s.stop();
    assert_eq!(s.state(), SessionState::Idle);
    assert!(acts.contains(&Action::ClearRetry));
}
