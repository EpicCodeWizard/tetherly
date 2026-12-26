//! Bluetooth connect decisions, one JSON value each. The app points the sink at
//! `connectivity.log`; without a sink they only go to tracing.

use std::sync::OnceLock;

type Sink = Box<dyn Fn(serde_json::Value) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Set once at start-up; later calls are ignored.
pub fn set_sink(f: impl Fn(serde_json::Value) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(f));
}

pub fn log(v: serde_json::Value) {
    tracing::info!(target: "bluetooth", "{v}");
    if let Some(s) = SINK.get() {
        s(v);
    }
}
