//! The built-in Windows stack's Bluetooth sockets (was hfpcli `builtin::{btsock, rfcomm}`; its
//! `winrt` helpers are now [`crate::com`]).

pub mod btsock;
pub mod rfcomm;
