//! camera, phone side: the sideband protocol, clock sync, the receive arena, access-unit assembly
//! and the records handed between pipeline stages.

/// Log macros of the camera's console (`logging::console::CAMERA`), for the camera crates.
#[macro_export]
macro_rules! info { ($($a:tt)*) => { $crate::log::write_line(false, "", &format!($($a)*)) } }
#[macro_export]
macro_rules! warn { ($($a:tt)*) => { $crate::log::write_line(false, "\x1b[33mwarning:\x1b[0m ", &format!($($a)*)) } }
#[macro_export]
macro_rules! error { ($($a:tt)*) => { $crate::log::write_line(true, "\x1b[31merror:\x1b[0m ", &format!($($a)*)) } }
#[macro_export]
macro_rules! verbose { ($($a:tt)*) => { if $crate::log::verbose() { $crate::log::write_line(false, "  ", &format!($($a)*)) } } }

pub use logging::spsc;

pub mod arena;
pub mod assembler;
pub mod clock_sync;
pub mod frame_types;
pub mod log;
pub mod sideband;
pub mod telemetry;
