//! The data link's Bluetooth carrier: the coordination service (`8B1F5A00-...`, see
//! [`crate::coord`]) with a second characteristic pair that carries the `datalink` byte stream.
//! Same rules as the coordination pair: write with response PC to phone, notify phone to PC, both
//! encryption required so the existing bond protects them. The two pairs are independent streams
//! on one GATT link, so a probe over the coordination pair can run beside the data link.

use crate::coord::{self, Central};
use std::sync::mpsc;
use std::time::Duration;

/// Write with response, encryption required: PC to phone.
pub const DATA_PC_TO_PHONE_UUID: &str = "8B1F5A03-6C2D-4E37-9A41-7D5E0C3B2F10";
/// Notify, encryption required: phone to PC.
pub const DATA_PHONE_TO_PC_UUID: &str = "8B1F5A04-6C2D-4E37-9A41-7D5E0C3B2F10";

/// Opens the data pair on the paired phone (found as in [`coord::connect`]). Blocking: call from a
/// blocking pool thread. The receiver ends when the returned [`Central`] is dropped.
pub fn connect(name_hint: &str, scan: Duration) -> Result<(Central, mpsc::Receiver<Vec<u8>>), String> {
    coord::connect_pair(name_hint, scan, DATA_PC_TO_PHONE_UUID, DATA_PHONE_TO_PC_UUID)
}
