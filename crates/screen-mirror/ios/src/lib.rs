//! screen-mirror, phone side: the QuickTime screen-capture ("Valeria") protocol, the USB and
//! replay ingest sources, and the options both sides read.

pub mod ingest;
pub mod log;
pub mod options;
pub mod tuning;
pub mod valeria;

/// The screen mirror's log macros (`logging::console::mirror()`).
#[macro_export]
macro_rules! info { ($($a:tt)*) => { $crate::__logging::info!($crate::__logging::console::mirror(); $($a)*) } }
#[macro_export]
macro_rules! warn { ($($a:tt)*) => { $crate::__logging::warn!($crate::__logging::console::mirror(); $($a)*) } }
#[macro_export]
macro_rules! error { ($($a:tt)*) => { $crate::__logging::error!($crate::__logging::console::mirror(); $($a)*) } }
#[macro_export]
macro_rules! verbose { ($($a:tt)*) => { $crate::__logging::verbose!($crate::__logging::console::mirror(); $($a)*) } }

#[doc(hidden)]
pub use logging as __logging;

pub use h264_config::nal_scan as nal;
pub use logging::{frame, qpc, spsc};
pub use tetherly_windows::{arena, precise_sleep};
pub use ::usb;
