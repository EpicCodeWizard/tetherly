//! The Bluetooth speaker: an A2DP audio sink for Windows. It supervises the OS sink
//! (`AudioPlaybackConnection`) and never touches the remote-control profile.

pub mod engine;
pub mod exit;
pub mod model;
pub mod output;
pub mod settings;

pub use logging::timestamp;

#[cfg(windows)]
pub mod api;
