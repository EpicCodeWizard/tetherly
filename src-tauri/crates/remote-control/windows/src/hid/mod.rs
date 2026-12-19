//! Pure HID core: events, keymap, report map, encoder and coalescer. No I/O.

pub mod coalesce;
pub mod encoder;
pub mod events;
pub mod keymap;
pub mod shortcuts;
pub use bluetooth::hid::{report_map, usage};

pub use coalesce::Coalescer;
pub use encoder::{EncodedReport, Encoder};
pub use events::{InputEvent, KeyId, MouseButton};

#[cfg(test)]
mod tests;
