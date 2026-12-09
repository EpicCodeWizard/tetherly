//! Every event the tool observes or performs, as consumed by both renderers.

use crate::model::{ActionKind, NotificationRecord};

/// Connection and pairing phases; the Bluetooth driver reports them.
pub use bluetooth::ancs::events::{ConnectionPhase, PairingPhase};

#[derive(Debug, Clone)]
pub enum ToastPhase {
    Shown { popup: bool },
    Updated { popup: bool },
    Removed,
    Clicked { action: ActionKind, label: String },
    Dismissed { reason: String },
    FloodSuppressed,
    Failed { detail: String },
}

#[derive(Debug, Clone)]
pub enum ActionOutcome {
    /// Silent in human mode; still a record in NDJSON.
    Success,
    Failed {
        detail: String,
    },
}

/// The sink stamps the time at render, so events carry no timestamp.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // emitted by reference, never stored in bulk
pub enum OutputEvent {
    Connection(ConnectionPhase),
    Pairing(PairingPhase),
    Notification {
        record: NotificationRecord,
        /// Pre-existing notification surfaced as a replay; wording only.
        replay: bool,
    },
    AppInfo {
        app_id: String,
        display_name: String,
    },
    ActionSent {
        uid: u32,
        action: ActionKind,
        app_name: String,
    },
    ActionResult {
        uid: u32,
        outcome: ActionOutcome,
    },
    Toast {
        uid: u32,
        app_name: String,
        phase: ToastPhase,
    },
    Error {
        detail: String,
        uid: Option<u32>,
    },
    /// A payload the phone sent that could not be mapped, kept as hex.
    Raw {
        context: String,
        hex: String,
    },
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

impl ActionKind {
    pub fn label(&self) -> &'static str {
        match self {
            ActionKind::Positive => "positive",
            ActionKind::Negative => "negative",
        }
    }
}
