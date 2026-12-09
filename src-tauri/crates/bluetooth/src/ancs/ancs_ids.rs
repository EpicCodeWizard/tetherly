//! The ANCS GATT UUIDs and ATT application errors the GATT client needs.
//! Re-exported by `notifications_ios::ancs`.

/// The four ANCS GATT UUIDs, as `u128` so this module stays free of the `windows` crate.
pub mod uuid {
    pub const ANCS_SERVICE: u128 = 0x7905F431_B5CE_4E99_A40F_4B1E122D00D0;
    pub const NOTIFICATION_SOURCE: u128 = 0x9FBF120D_6301_42D9_8C58_25E699A21DBD;
    pub const CONTROL_POINT: u128 = 0x69D1D8F3_45E1_49A8_9821_9BBDFDAAD9D9;
    pub const DATA_SOURCE: u128 = 0x22EAC6E9_24D6_4BB5_BE44_B36ACE7C7BFB;
}

/// ATT application errors 0xA0 to 0xA3 from the ANCS spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AncsError {
    UnknownCommand,
    InvalidCommand,
    InvalidParameter,
    ActionFailed,
    Other(u8),
}

impl AncsError {
    pub fn from_att_code(code: u8) -> Self {
        match code {
            0xA0 => AncsError::UnknownCommand,
            0xA1 => AncsError::InvalidCommand,
            0xA2 => AncsError::InvalidParameter,
            0xA3 => AncsError::ActionFailed,
            other => AncsError::Other(other),
        }
    }

    pub fn name(&self) -> String {
        match self {
            AncsError::UnknownCommand => "unknown_command(0xA0)".into(),
            AncsError::InvalidCommand => "invalid_command(0xA1)".into(),
            AncsError::InvalidParameter => "invalid_parameter(0xA2)".into(),
            AncsError::ActionFailed => "action_failed(0xA3)".into(),
            AncsError::Other(v) => format!("ancs_error(0x{v:02x})"),
        }
    }
}
