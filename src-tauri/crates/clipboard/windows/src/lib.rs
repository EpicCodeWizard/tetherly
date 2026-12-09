//! ClipBridge, Windows side: clipboard capture and restore, the controller and `api::run`.
//! The phone-facing code (codec, transports, settings, pairing) is `clipboard_ios`.

pub mod api;
pub mod app;
pub mod clip;
pub mod setup;

pub use clipboard_ios::{core, http, usbmux};
