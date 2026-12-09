//! Apple Media Service (AMS) client: protocol, parsing, state, commands.
//! WinRT-free; the transport is `bluetooth::ancs::ams_gatt` and the SMTC
//! publisher `media_windows::smtc`.

pub mod bench;
pub mod client;
pub mod commands;
pub use logging::histogram as latency;
pub mod link;
pub mod logger;
pub mod model;
pub mod parser;
pub mod protocol;
pub mod record;
pub mod seek;
pub mod smtc_plan;

#[cfg(test)]
mod alloc_tests;
#[cfg(test)]
mod client_tests;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
#[cfg(test)]
mod perf_tests;

/// Raise the calling thread to ABOVE_NORMAL priority. Best effort.
pub fn raise_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: pseudo-handle for the current thread; no ownership transfer.
        if let Err(e) =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
        {
            tracing::debug!("SetThreadPriority failed: {e}");
        }
    }
}
