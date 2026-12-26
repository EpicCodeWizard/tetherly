//! Connection and pairing phases, reported by the driver and the pairing loop.
//! Re-exported by `notifications_ios::output::event`.

#[derive(Debug, Clone)]
pub enum ConnectionPhase {
    PreflightPass(String),
    PreflightFail(String),
    PeripheralUp { advertised_name: String },
    WaitingForPhone,
    PhoneConnected { name: String, address: String },
    ServicesDiscovered { mtu: u16 },
    Subscribed,
    Disconnected { reason: String },
    Reconnecting { attempt: u32, delay_ms: u64 },
    ShuttingDown,
}

#[derive(Debug, Clone)]
pub enum PairingPhase {
    ShowingPairingHelp { advertised_name: String },
    ConfirmRequested { pin: String },
    Confirmed,
    Declined,
    Completed,
    Failed { reason: String },
    Unpaired,
    SecurityError { detail: String },
}
