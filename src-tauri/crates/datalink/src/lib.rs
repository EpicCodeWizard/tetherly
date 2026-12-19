//! The general PC to phone data layer. Features ask [`Link::global`] for a channel to a named
//! service; it rides the best transport that is up (wired, wifi or Bluetooth) and moves when that
//! changes. Contract: `app/docs/datalink.md`.
//!
//! Modules: [`wire`] (preamble and frames), [`transport`] (the [`Transport`] trait and the three
//! kinds), [`session`] (control session, keepalive, channel mux), [`channel`], [`speed`] (the
//! per-transport speed test), [`link`] (the list, the per-event workflows, events, feature API),
//! [`probe`] (the link probe the Wi-Fi workflow runs), [`detect`] (what the workflows try), [`setup`] (what onboarding calls), [`store`]
//! (`datalink.json`), [`pace`] (sharing a transport between realtime and the rest), [`share`]
//! (`--tool` children use the app's link).

pub mod channel;
pub mod detect;
pub mod link;
pub mod pace;
pub mod probe;
pub mod services;
pub mod session;
pub mod setup;
pub mod share;
pub mod speed;
pub mod store;
#[cfg(feature = "test-harness")]
pub mod testing;
pub mod transport;
pub mod wire;

pub use channel::{Channel, ChannelStatus, LinkSpeed};
pub use link::{shares_path, Decision, Event, Hint, Link, LinkRank, ProbeProgress, Reach, RealtimeHold, RetryInfo, Status, Step, TransportInfo, Workflow, WorkflowInfo};
pub use transport::{Bluetooth, Class, Kind, Transport, TransportId, Wifi, WifiTarget, Wired};
pub use wire::{PairBluetooth, PairBluetoothState, PairBluetoothStep, PhoneNet, Priority};

pub type BoxFut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "code", content = "message", rename_all = "snake_case")]
pub enum OpenError {
    /// Nothing is up.
    NoTransport,
    /// High-bandwidth service while only Bluetooth is up.
    Bandwidth,
    UnknownService(String),
    Busy(String),
    Refused(String),
    Timeout,
    Io(String),
}

impl OpenError {
    pub(crate) fn from_phone(code: &str, msg: String) -> OpenError {
        match code {
            "bandwidth" => OpenError::Bandwidth,
            "unknown" => OpenError::UnknownService(msg),
            "busy" => OpenError::Busy(msg),
            _ => OpenError::Refused(msg),
        }
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NoTransport => f.write_str("the phone is not connected"),
            OpenError::Bandwidth => f.write_str("needs the cable or Wi-Fi: Bluetooth is too slow for this"),
            OpenError::UnknownService(m) => write!(f, "the phone does not offer this service {m}"),
            OpenError::Busy(m) => write!(f, "the phone is busy {m}"),
            OpenError::Refused(m) => write!(f, "the phone refused the channel {m}"),
            OpenError::Timeout => f.write_str("the phone did not answer"),
            OpenError::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for OpenError {}

pub(crate) fn transport_usbmux() -> usb::usbmux::aio::UsbmuxClient {
    use usb::plist::Layout;
    use usb::usbmux::aio::{ident, UsbmuxClient};
    use usb::usbmux::KeyOrder;
    UsbmuxClient::new(None, ident("Tetherly", KeyOrder::TypeFirst, Layout::Compact), std::time::Duration::from_secs(5))
}
