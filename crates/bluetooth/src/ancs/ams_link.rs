//! What the AMS hub and its GATT transport share: characteristics, GATT errors,
//! the transport trait, connection parameters, and the hub interface the
//! transport drives ([`AmsLink`], implemented by `media_ios::ams::client::AmsHub`).

use super::ams_ids::att;
use std::any::Any;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmsChar {
    RemoteCommand,
    EntityUpdate,
    EntityAttribute,
}

impl AmsChar {
    pub fn tag(self) -> &'static str {
        match self {
            AmsChar::RemoteCommand => "rc",
            AmsChar::EntityUpdate => "eu",
            AmsChar::EntityAttribute => "ea",
        }
    }

    /// For tests and replay.
    pub fn from_tag(s: &str) -> Option<Self> {
        match s {
            "rc" => Some(AmsChar::RemoteCommand),
            "eu" => Some(AmsChar::EntityUpdate),
            "ea" => Some(AmsChar::EntityAttribute),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CharInfo {
    pub present: bool,
    /// The characteristic's WriteWithoutResponse property bit.
    pub write_without_response: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Characteristics {
    pub remote_command: CharInfo,
    pub entity_update: CharInfo,
    pub entity_attribute: CharInfo,
}

impl Characteristics {
    /// For tests and fakes.
    pub fn all() -> Self {
        let p = CharInfo {
            present: true,
            write_without_response: false,
        };
        Characteristics {
            remote_command: p,
            entity_update: p,
            entity_attribute: p,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GattError {
    Att(u8),
    /// Insufficient authentication/encryption, or access denied: the bond.
    Security(String),
    NotConnected,
    Other(String),
}

impl GattError {
    pub fn is_security(&self) -> bool {
        matches!(self, GattError::Security(_))
            || matches!(
                self,
                GattError::Att(att::INSUFFICIENT_AUTHENTICATION | att::INSUFFICIENT_ENCRYPTION)
            )
    }
}

impl std::fmt::Display for GattError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GattError::Att(c) => write!(f, "ATT error 0x{c:02X}{}", att_name(*c)),
            GattError::Security(m) => write!(f, "security error: {m}"),
            GattError::NotConnected => f.write_str("not connected"),
            GattError::Other(m) => f.write_str(m),
        }
    }
}

fn att_name(c: u8) -> &'static str {
    match c {
        att::INVALID_STATE => " (AMS Invalid State)",
        att::INVALID_COMMAND => " (AMS Invalid Command)",
        att::ABSENT_ATTRIBUTE => " (AMS Absent Attribute)",
        att::INSUFFICIENT_AUTHENTICATION => " (Insufficient Authentication)",
        att::INSUFFICIENT_ENCRYPTION => " (Insufficient Encryption)",
        _ => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    WithResponse,
    WithoutResponse,
}

/// GATT operations; all block the caller and are only called from hub worker threads.
/// Notifications flow the other way, via `AmsHub::on_notify`.
pub trait AmsTransport: Send + Sync {
    fn characteristics(&self) -> Characteristics;
    fn enable_notifications(&self, ch: AmsChar) -> Result<(), GattError>;
    /// Returns the instant the write was handed to the OS, once it completed.
    fn write(&self, ch: AmsChar, data: &[u8], mode: WriteMode) -> Result<Instant, GattError>;
    /// Read the full value (the OS performs a long read as needed).
    fn read(&self, ch: AmsChar) -> Result<Vec<u8>, GattError>;
    /// Returns the parameters in effect afterwards, if known.
    fn set_low_latency(&self, _on: bool) -> Result<Option<ConnParams>, GattError> {
        Ok(None)
    }
    fn connection_parameters(&self) -> Option<ConnParams> {
        None
    }
    fn mtu(&self) -> u16 {
        23
    }
}

/// When to hold ThroughputOptimized connection parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnParamPolicy {
    Off,
    #[default]
    WhilePlaying,
    Always,
}

impl ConnParamPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(ConnParamPolicy::Off),
            "playing" => Some(ConnParamPolicy::WhilePlaying),
            "always" => Some(ConnParamPolicy::Always),
            _ => None,
        }
    }
}

pub use crate::link::ConnParams;

/// The hub as the GATT transport and the ANCS driver drive it.
pub trait AmsLink: Send + Sync + 'static {
    /// Starts a connection; returns the epoch a later `attach` must present.
    fn begin_connection(&self) -> u64;
    fn current_epoch(&self) -> u64;
    fn set_no_media_service(&self, epoch: u64);
    /// Installs a transport and runs setup (blocking). A stale epoch discards the transport.
    fn attach(
        &self,
        transport: Arc<dyn AmsTransport>,
        guard: Option<Box<dyn Any + Send + Sync>>,
        epoch: u64,
    ) -> Result<(), GattError>;
    /// Service Changed: drop the transport, keep the state.
    fn suspend(&self);
    /// Disconnect: drop the transport and the media state.
    fn detach(&self);
    fn set_phone_name(&self, name: Option<String>);
    fn set_mtu(&self, mtu: u16);
    fn set_conn_params(&self, c: Option<ConnParams>);
    /// A notification from the phone; never blocks.
    fn on_notify(&self, ch: AmsChar, bytes: &[u8], t_rx: Instant);
}
