//! Event payloads as the UI reads them: the payload types the windows share. Core sends events as
//! JSON (its types are Serialize only), so these are the Deserialize mirrors. Every field defaults,
//! so a field core adds later never breaks a window. Window-specific payloads live with their
//! window's code; only the ones several windows share are here.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum StateName {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Exited,
    Crashed,
    NotStopped,
}

impl StateName {
    /// Live: running, or on its way up or down.
    pub fn live(self) -> bool {
        matches!(self, StateName::Starting | StateName::Running | StateName::Stopping | StateName::NotStopped)
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Status {
    pub id: String,
    pub state: StateName,
    pub code: Option<i64>,
    pub note: Option<String>,
    pub message: Option<String>,
    pub last_line: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ActionSpec {
    pub id: String,
    pub label: String,
    pub input: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CommandSpec {
    pub id: String,
    pub label: String,
    pub input: Option<String>,
}

/// One row of `list_features` (core `host::Row`).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Feature {
    pub id: String,
    pub feature: String,
    pub label: String,
    pub group: String,
    pub actions: Vec<ActionSpec>,
    pub commands: Vec<CommandSpec>,
    pub note: String,
    pub available: bool,
    /// Why it cannot run on this Windows.
    pub unavailable: Option<String>,
    /// The data link gate now; `features://gate` replaces it.
    pub link: Option<Gate>,
    pub status: Status,
}

/// `featuregate::Gate`, one per feature.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Gate {
    pub feature: String,
    pub service: Option<String>,
    pub requires: String,
    /// native, ready, no_transport, bandwidth, needs_cable, needs_bluetooth, needs_wifi
    pub link: String,
    pub transport: Option<TransportId>,
    pub allowed: bool,
    pub reason: Option<String>,
    pub ready: bool,
    pub held: Option<String>,
    pub phone_bt: bool,
    pub bt_radio: bool,
    pub phone_wired: bool,
    pub limited: Option<String>,
}

/// `feature-state`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct StateChange {
    pub id: String,
    pub state: StateName,
    pub code: Option<i64>,
    pub note: Option<String>,
    pub message: Option<String>,
}

/// One item of `feature-batch`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct BatchItem {
    pub id: String,
    pub kind: String,
    pub json: String,
}

/// `ui://cards` and `cards_get`.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Cards {
    pub notifications: bool,
    pub media: bool,
    pub clipboard: bool,
    pub files: bool,
    pub camera: bool,
    pub microphone: bool,
    pub speaker: bool,
    /// cards whose help popup is off ("Don't show again")
    pub help_hidden: Vec<String>,
}

impl Default for Cards {
    fn default() -> Self {
        Cards { notifications: true, media: true, clipboard: true, files: true, camera: true, microphone: true, speaker: false, help_hidden: Vec::new() }
    }
}

/// `ui://identity` (the UI reads only the display name).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct IdentityView {
    pub display: Option<String>,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    #[default]
    Wired,
    Wifi,
    Bluetooth,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct TransportId {
    pub kind: LinkKind,
    pub name: Option<String>,
}

impl TransportId {
    /// `linkKey`: `wired`, `wifi:same:bonjour`.
    pub fn key(&self) -> String {
        match &self.name {
            Some(n) => format!("{}:{n}", self.kind_str()),
            None => self.kind_str().to_string(),
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            LinkKind::Wired => "wired",
            LinkKind::Wifi => "wifi",
            LinkKind::Bluetooth => "bluetooth",
        }
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct TransportInfo {
    pub transport: Option<TransportId>,
    pub class: Option<String>,
    pub active: bool,
    pub mbps: Option<f64>,
    pub measured: bool,
    pub cached: Option<bool>,
    pub listed: Option<bool>,
    pub testing: bool,
    pub speed_deferred: Option<bool>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PhoneNet {
    pub wifi: bool,
    pub cellular: bool,
    pub wired: bool,
    pub bluetooth: bool,
    pub wifi_net: Option<String>,
    pub ble: Option<String>,
    pub ble_central: Option<bool>,
    pub ble_seq: Option<u64>,
}

/// `datalink_status` and the `status` of `datalink://batch`. The probe's step-by-step parts stay
/// JSON here; the probe panel reads them with its own types.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct DataLinkStatus {
    pub active: Option<TransportId>,
    pub transports: Vec<TransportInfo>,
    pub connecting: Vec<TransportId>,
    pub errors: BTreeMap<String, String>,
    pub probe_running: bool,
    pub last_probe: Option<Value>,
    pub reach: String,
    pub rechecking: bool,
    pub phone_net: Option<PhoneNet>,
    pub probe_pending: Option<bool>,
    pub links: Option<Vec<TransportId>>,
    pub probe_done: Option<bool>,
    pub probe_waiting: Option<bool>,
    pub workflows: Option<Vec<Value>>,
    pub retries: Option<Vec<Value>>,
    pub bluetooth_pairing: Option<String>,
    pub bluetooth_bonded: Option<bool>,
}

impl DataLinkStatus {
    /// `linkUpOf`: something carries the cards.
    pub fn link_up(&self) -> bool {
        self.active.is_some() || self.transports.iter().any(|t| t.transport.is_some())
    }

    pub fn connecting_on(&self, kind: LinkKind) -> bool {
        self.connecting.iter().any(|t| t.kind == kind)
    }
}

/// `datalink://batch`: the link's events in order, and the status after them when it changed.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct DataLinkBatch {
    pub events: Vec<Value>,
    pub status: Option<DataLinkStatus>,
}

/// A core command result (a Serialize-only core type) read as one of these mirrors.
pub fn mirror<T: serde::de::DeserializeOwned, S: serde::Serialize>(value: &S) -> Result<T, String> {
    serde_json::to_value(value).and_then(serde_json::from_value).map_err(|e| e.to_string())
}
