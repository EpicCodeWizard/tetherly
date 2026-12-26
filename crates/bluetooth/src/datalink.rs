//! The data link's Bluetooth carrier: the data pair of the PC's link service
//! ([`crate::link_gatt`], `...5A33` notify to the phone, `...5A34` written by the phone), both
//! encryption required so the bond setup made protects them. Independent of the coordination
//! pair, so a probe can run beside the data link.

use crate::coord::Central;
use std::sync::mpsc;
use std::time::Duration;

pub use crate::link_gatt::{DATA_TO_PC_UUID, DATA_TO_PHONE_UUID};

/// Takes the phone's data carrier (its app opens one once connected). Blocking: call from a
/// blocking pool thread. The receiver ends when the returned [`Central`] is dropped or the phone
/// ends the carrier. Never pairs: the one pairing is setup's; `_notes` is kept for callers.
pub fn connect(_name_hint: &str, wait: Duration, _notes: &crate::bond::Notes) -> Result<(Central, mpsc::Receiver<Vec<u8>>), String> {
    crate::link_gatt::connect(crate::link_gatt::Pair::Data, wait)
}
