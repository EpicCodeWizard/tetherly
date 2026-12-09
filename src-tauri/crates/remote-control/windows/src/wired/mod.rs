//! Wired native remote control: the PC drives the phone over the USB cable with Apple's own
//! developer HID service (`dtuhidd`, the one Xcode 27 Device Hub uses), no Tetherly app.
//!
//! Why this route: iOS only takes a USB keyboard or pointer when it is the USB host, and with a
//! plain cable the PC is the host (a Lightning iPhone becomes host only through Apple's camera
//! adapter; Windows exposes no USB function mode on PCs). iAP2 HID over the existing USB link
//! needs Apple's MFi authentication chip. What is left is CoreDevice's remote HID over the
//! lockdown tunnel, which needs Developer Mode, a mounted Xcode 27 Developer Disk Image and, per
//! Device Hub, iOS 27 or later. [`probe`] reports each requirement.
//!
//! - [`input`]: PC events to key, button and finger actions (pure).
//! - [`indigo`]: the Indigo event messages (pure).
//! - [`gate`]: the screen-sharing stream that makes iOS accept them (offer and RTCP pure).
//! - [`session`]: tunnel, discovery, the gate and sending; the setup check and DDI mount.
//! - `run`: the forwarding loop (Windows).

pub mod gate;
pub mod indigo;
pub mod input;
pub mod session;
#[cfg(windows)]
pub(crate) mod run;

pub use session::{mount_ddi, probe, OpenError, Probe, Session};
