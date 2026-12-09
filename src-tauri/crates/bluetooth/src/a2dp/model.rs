//! Plain data types shared by the engine and the CLI; no WinRT.

use serde::{Deserialize, Serialize};
use std::fmt;

pub use crate::addr::BtAddr;
pub use crate::adapter::RadioState;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// Windows device-interface id (opaque, stable, case-insensitive).
    pub id: String,
    pub name: String,
    pub address: Option<BtAddr>,
    pub paired: bool,
    /// Connected at the BR/EDR level, not necessarily streaming.
    pub connected: bool,
    /// Can stream audio to this PC; `--all` lists may include devices that cannot.
    pub a2dp: bool,
}

impl DeviceRecord {
    pub fn address_display(&self) -> String {
        match self.address {
            Some(a) => a.to_string(),
            None => "--".to_string(),
        }
    }
}

/// Mirror of `Windows.Media.Audio.AudioPlaybackConnectionState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ConnState {
    Closed,
    Opened,
}

impl fmt::Display for ConnState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConnState::Closed => "Closed",
            ConnState::Opened => "Opened",
        })
    }
}

/// High-level lifecycle of a [`crate::a2dp::engine::state::SinkSession`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum SessionState {
    Idle,
    /// Sink enabled (`StartAsync` done), waiting for a stream.
    Listening,
    Opened,
    /// Backing off, or gave up.
    Faulted,
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SessionState::Idle => "Idle",
            SessionState::Listening => "Listening",
            SessionState::Opened => "Opened",
            SessionState::Faulted => "Faulted",
        })
    }
}
