//! The A2DP sink engine (was bluesink): a portable core (pure logic) and a Windows-only WinRT
//! layer. The radio and apartments are the shared [`crate::adapter`] and [`crate::com`].

pub mod backoff;
pub mod config;
pub mod error;
pub mod hresult;
pub mod selector;
pub mod state;

pub use backoff::Backoff;
pub use config::Config;
pub use error::{Error, Result};
pub use selector::Selector;
pub use state::{
    Action, ConnError, Notice, OpenError, PlaybackConnection, SessionOpts, SinkSession,
};

#[cfg(windows)]
pub mod discovery;
#[cfg(windows)]
pub mod pairing;
#[cfg(windows)]
pub mod radio;
#[cfg(windows)]
pub mod session;
#[cfg(windows)]
pub mod supervisor;
#[cfg(windows)]
pub mod winrt;

#[cfg(windows)]
pub use supervisor::{Supervisor, SupervisorConfig};
