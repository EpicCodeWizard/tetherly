//! The real `AudioPlaybackConnection` behind [`PlaybackConnection`]. Blocking calls run on the
//! MTA supervisor thread; the `StateChanged` handler only `try_send`s.

use crate::a2dp::engine::state::{ConnError, OpenError, PlaybackConnection};
use crate::a2dp::engine::winrt::Ctx;
use crate::a2dp::engine::{hresult, Result};
use crate::a2dp::model::ConnState;
use crossbeam_channel::Sender;
use std::time::Duration;
use tetherly_windows::StopToken;
use windows_future::AsyncOperationCompletedHandler;
use windows::Foundation::TypedEventHandler;
use windows::Media::Audio::{
    AudioPlaybackConnection, AudioPlaybackConnectionOpenResultStatus, AudioPlaybackConnectionState,
};
use windows_core::{IInspectable, Ref, HSTRING};

/// Posted from a WinRT threadpool thread.
#[derive(Clone, Debug)]
pub struct SessionStateMsg {
    pub device_id: String,
    pub state: ConnState,
}

pub struct WinrtConnection {
    conn: AudioPlaybackConnection,
    device_id: String,
    open_timeout: Option<Duration>,
    stop: Option<StopToken>,
}

impl WinrtConnection {
    /// Does not start it.
    pub fn create(device_id: &str) -> Result<WinrtConnection> {
        let conn = AudioPlaybackConnection::TryCreateFromId(&HSTRING::from(device_id))
            .ctx("AudioPlaybackConnection::TryCreateFromId")?;
        Ok(WinrtConnection {
            conn,
            device_id: device_id.to_string(),
            open_timeout: None,
            stop: None,
        })
    }

    /// With neither set, `open` blocks until the OS completes it. A stop cancels a pending open.
    pub fn with_open_limits(mut self, timeout: Option<Duration>, stop: Option<StopToken>) -> Self {
        self.open_timeout = timeout;
        self.stop = stop;
        self
    }

    /// Returns the token for [`WinrtConnection::unsubscribe_state`].
    pub fn subscribe_state(&self, tx: Sender<SessionStateMsg>) -> Result<i64> {
        let id = self.device_id.clone();
        let handler = TypedEventHandler::<AudioPlaybackConnection, IInspectable>::new(
            move |sender: Ref<AudioPlaybackConnection>, _args: Ref<IInspectable>| {
                if let Some(conn) = sender.as_ref() {
                    let state = read_state(conn);
                    // never block a threadpool thread; drop the event instead
                    let _ = tx.try_send(SessionStateMsg {
                        device_id: id.clone(),
                        state,
                    });
                }
                Ok(())
            },
        );
        self.conn
            .StateChanged(&handler)
            .ctx("AudioPlaybackConnection::StateChanged")
    }

    pub fn unsubscribe_state(&self, token: i64) {
        let _ = self.conn.RemoveStateChanged(token);
    }
}

fn read_state(conn: &AudioPlaybackConnection) -> ConnState {
    match conn.State() {
        Ok(s) if s == AudioPlaybackConnectionState::Opened => ConnState::Opened,
        _ => ConnState::Closed,
    }
}

fn raw(context: &str, e: windows_core::Error) -> String {
    format!("{context}: {}", hresult::describe(e.code().0, &e.message()))
}

impl PlaybackConnection for WinrtConnection {
    fn device_id(&self) -> String {
        self.device_id.clone()
    }

    fn start(&self) -> std::result::Result<(), ConnError> {
        self.conn
            .StartAsync()
            .and_then(|a| a.join())
            .map_err(|e| ConnError(raw("StartAsync", e)))
    }

    fn open(&self) -> std::result::Result<(), OpenError> {
        // no backoff: the caller's own pace retries, the auth guard answers any pairing request
        self.open_now()
    }

    fn close(&self) -> std::result::Result<(), ConnError> {
        self.conn.Close().map_err(|e| ConnError(raw("Close", e)))
    }

    fn state(&self) -> ConnState {
        read_state(&self.conn)
    }
}

impl WinrtConnection {
    fn open_now(&self) -> std::result::Result<(), OpenError> {
        let op = self
            .conn
            .OpenAsync()
            .map_err(|e| OpenError::Failed(raw("OpenAsync", e)))?;
        // Completed and a stop both wake the wait: no polling
        let (tx, rx) = crossbeam_channel::bounded::<()>(2);
        let done = tx.clone();
        op.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = done.try_send(());
            Ok(())
        }))
        .map_err(|e| OpenError::Failed(raw("OpenAsync.Completed", e)))?;
        if let Some(stop) = &self.stop {
            stop.on_stop(move || {
                let _ = tx.try_send(());
            });
        } else {
            drop(tx);
        }
        let woke = match self.open_timeout {
            Some(t) => rx.recv_timeout(t).is_ok(),
            None => rx.recv().is_ok(),
        };
        if self.stop.as_ref().is_some_and(|s| s.is_stopped()) {
            let _ = op.Cancel();
            return Err(OpenError::Failed("open cancelled".into()));
        }
        if !woke {
            let _ = op.Cancel();
            return Err(OpenError::TimedOut);
        }
        let result = op
            .GetResults()
            .map_err(|e| OpenError::Failed(raw("OpenAsync", e)))?;

        let status = result
            .Status()
            .unwrap_or(AudioPlaybackConnectionOpenResultStatus::UnknownFailure);
        match status {
            AudioPlaybackConnectionOpenResultStatus::Success => Ok(()),
            AudioPlaybackConnectionOpenResultStatus::RequestTimedOut => Err(OpenError::TimedOut),
            AudioPlaybackConnectionOpenResultStatus::DeniedBySystem => {
                Err(OpenError::DeniedBySystem)
            }
            _ => {
                let hr = result.ExtendedError().map(|h| h.0).unwrap_or(0);
                Err(OpenError::Failed(format!(
                    "open failed: {}",
                    hresult::describe(hr, "")
                )))
            }
        }
    }

}
