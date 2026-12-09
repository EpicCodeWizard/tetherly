//! The Bluetooth speaker (was bluesink, then `speaker`): an A2DP audio sink for Windows. It supervises the OS sink
//! (`AudioPlaybackConnection`) and never touches the remote-control profile.

pub mod engine;
pub mod exit;
pub mod model;
pub mod output;
pub mod settings;

pub use logging::timestamp;

#[cfg(windows)]
pub mod api;
#[cfg(windows)]
pub mod cli;

/// `CARGO_PKG_VERSION`, plus the git sha from `build.rs` when there is one.
pub fn version() -> String {
    match option_env!("BLUESINK_GIT_SHA") {
        Some(sha) if !sha.is_empty() => format!("{} ({sha})", env!("CARGO_PKG_VERSION")),
        _ => env!("CARGO_PKG_VERSION").to_string(),
    }
}
