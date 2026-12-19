//! The phone side of the contacts feature as seen from the PC: the frames of the `contacts`
//! service on the data link ([`wire`]) and the contact record the phone sends ([`record`]).
//! The Swift twin is `Sources/ContactsWire` in tetherly-ios.

pub mod record;
pub mod wire;

pub use record::{Labeled, PostalAddress, Record};
