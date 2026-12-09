//! Observable events and their human and NDJSON renderers. Every ANCS field of a
//! notification is printed, empty ones included; `--redact` swaps content for
//! byte lengths but never drops a field.

pub mod event;
pub mod human;
pub mod json;

pub use event::*;

use crate::config::Settings;

pub trait Sink: Send {
    fn emit(&mut self, event: &OutputEvent);
}

pub fn make_sink(settings: &Settings) -> Box<dyn Sink> {
    if settings.json {
        Box::new(json::JsonSink::new(settings.redact))
    } else {
        Box::new(human::HumanSink::new(settings.redact))
    }
}
