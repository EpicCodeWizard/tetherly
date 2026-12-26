//! Phone calls (HFP): the Windows RFCOMM sockets of the built-in stack backend. Call control
//! only; there is no SCO, so call audio stays on the phone.

#[cfg(windows)]
pub mod builtin;
