//! phone, Windows side: HFP call control (HF role) over the built-in Windows stack, the console
//! and the in-process API. Call actions only; call audio stays on the phone.

pub mod api;
pub mod app;
pub mod builtin;
pub mod cli;
mod out;
pub mod pbap;
pub mod profile;
pub mod prompt;
#[cfg(windows)]
pub mod setup;
#[cfg(windows)]
pub mod sink;

// moved to phone-ios; kept at their old paths
pub use phone_ios::{command, number};

pub use cli::{Cli, TopSub};
