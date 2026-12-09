//! The AMS GATT UUIDs and ATT error codes the GATT client needs.
//! Re-exported by `media_ios::ams::protocol`.

/// GATT UUIDs as `u128` so tests can compare them without WinRT.
pub mod uuid {
    pub const SERVICE: u128 = 0x89D3502B_0F36_433A_8EF4_C502AD55F8DC;
    pub const REMOTE_COMMAND: u128 = 0x9B3C81D8_57B1_4A8A_B8DF_0E56F7CA51C2;
    pub const ENTITY_UPDATE: u128 = 0x2F7CABCE_808D_411F_9A0C_BB92BA96C102;
    pub const ENTITY_ATTRIBUTE: u128 = 0xC6B2F38C_23AB_46D8_A6AB_A3A870BBD5D7;
}

/// ATT error codes AMS (and the bond) can return on a write.
pub mod att {
    pub const INSUFFICIENT_AUTHENTICATION: u8 = 0x05;
    pub const INSUFFICIENT_ENCRYPTION: u8 = 0x0F;
    /// Wrote before subscribing to Entity Update.
    pub const INVALID_STATE: u8 = 0xA0;
    /// Malformed command: a bug on our side.
    pub const INVALID_COMMAND: u8 = 0xA1;
    /// The attribute is empty on the phone; treat as an empty value.
    pub const ABSENT_ATTRIBUTE: u8 = 0xA2;
}
