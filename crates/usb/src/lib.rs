//! USB interop with the phone, one implementation per job, shared by every feature. Each
//! feature's tuning (names in requests, ports, timeouts, buffers, frame limits, boost rules) is a
//! value it passes in; the code is the same.
//!
//! - [`usbmux`]: the usbmux client (blocking and tokio), device listing, Listen watchers.
//! - [`plist`]: the property list value, writer and reader.
//! - [`lockdown`]: lockdownd framing, unpaired queries, the pair record, TLS sessions.
//! - [`net_guard`]: the USB-only socket check.
//! - [`pipe`]: the blocking socket pipe with an abort slot.
//! - [`amds`]: the usbmux service's process: finding it and boosting it.
//! - [`cable`]: sharing the cable between live streams and bulk transfers.
//! - [`libusb0`], [`apple_device`], [`probe`], [`user_poll`], [`link`]: the phone on the
//!   libusb0 driver and our own usbmux link over it.
//! - [`csmuxd`]: usbmuxd for a phone on libusb0, and the client side the mirror uses.

pub mod amds;
pub mod apple_device;
pub mod cable;
pub mod csmuxd;
pub mod libusb0;
pub mod link;
pub mod lockdown;
pub mod net_guard;
pub mod pipe;
pub mod plist;
pub mod probe;
pub mod user_poll;
pub mod usbmux;
