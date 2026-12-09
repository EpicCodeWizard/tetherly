//! The Bluetooth device address, for every module (was `phone::hci::BdAddr`,
//! `speaker::model::BtAddr` and the two `format_bt_address` copies).
//!
//! Held as Windows reports it: the 48-bit address in the low 6 bytes of a `u64`. Printed most
//! significant byte first (`AA:BB:CC:DD:EE:FF`); little-endian on the HCI wire. Serializes as
//! the plain `u64`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct BtAddr(pub u64);

/// The HCI name for the same address.
pub type BdAddr = BtAddr;

impl BtAddr {
    pub const ZERO: BtAddr = BtAddr(0);

    /// Most significant byte first.
    pub fn from_be_bytes(be: [u8; 6]) -> Self {
        let mut b = [0u8; 8];
        b[2..].copy_from_slice(&be);
        BtAddr(u64::from_be_bytes(b))
    }

    /// HCI wire order.
    pub fn from_le_bytes(le: [u8; 6]) -> Self {
        let mut b = [0u8; 8];
        b[..6].copy_from_slice(&le);
        BtAddr(u64::from_le_bytes(b))
    }

    pub fn to_be_bytes(self) -> [u8; 6] {
        let b = self.0.to_be_bytes();
        [b[2], b[3], b[4], b[5], b[6], b[7]]
    }

    pub fn to_le_bytes(self) -> [u8; 6] {
        let b = self.0.to_le_bytes();
        [b[0], b[1], b[2], b[3], b[4], b[5]]
    }

    pub fn is_zero(self) -> bool {
        self.0 & 0xFFFF_FFFF_FFFF == 0
    }

    /// Strict: `AA:BB:CC:DD:EE:FF`, `AA-BB-...`, dots or spaces, or 12 bare hex digits; anything
    /// else is `None` (so a device name is never read as an address).
    pub fn parse(s: &str) -> Option<BtAddr> {
        let cleaned: String = s
            .chars()
            .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
            .collect();
        if cleaned.len() != 12 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(&cleaned, 16).ok().map(BtAddr)
    }

    /// Lenient: the 12 hex digits with any separators, or none (the HCI tools' `FromStr`).
    pub fn parse_lenient(s: &str) -> Result<BtAddr, ParseBdAddrError> {
        let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() != 12 {
            return Err(ParseBdAddrError(format!(
                "expected 12 hex digits, got {} in {s:?}",
                hex.len()
            )));
        }
        u64::from_str_radix(&hex, 16)
            .map(BtAddr)
            .map_err(|e| ParseBdAddrError(e.to_string()))
    }
}

/// `AA:BB:CC:DD:EE:FF` for a Windows `u64` address.
pub fn format_bt_address(addr: u64) -> String {
    BtAddr(addr).to_string()
}

impl fmt::Display for BtAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.to_be_bytes();
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            b[0], b[1], b[2], b[3], b[4], b[5]
        )
    }
}

impl fmt::Debug for BtAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BtAddr({self})")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid BD_ADDR: {0}")]
pub struct ParseBdAddrError(String);

impl FromStr for BtAddr {
    type Err = ParseBdAddrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        BtAddr::parse_lenient(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_display_parse() {
        let a: BtAddr = "AA:BB:CC:DD:EE:FF".parse().unwrap();
        assert_eq!(a.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(a.to_be_bytes(), [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(BtAddr::from_be_bytes(a.to_be_bytes()), a);
    }

    #[test]
    fn wire_is_little_endian() {
        let a: BtAddr = "AA:BB:CC:DD:EE:FF".parse().unwrap();
        assert_eq!(a.to_le_bytes(), [0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]);
        assert_eq!(BtAddr::from_le_bytes(a.to_le_bytes()), a);
    }

    #[test]
    fn accepts_bare_and_lowercase() {
        let a: BtAddr = "aabbccddeeff".parse().unwrap();
        assert_eq!(a.to_string(), "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn rejects_bad_length() {
        assert!("AA:BB:CC".parse::<BtAddr>().is_err());
        assert!("".parse::<BtAddr>().is_err());
    }

    #[test]
    fn addr_parse_roundtrip_colon() {
        let a = BtAddr::parse("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(a.0, 0x0000_AABB_CCDD_EEFF);
        assert_eq!(a.to_string(), "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn addr_parse_accepts_dashes_and_bare_and_lowercase() {
        assert_eq!(
            BtAddr::parse("aa-bb-cc-dd-ee-ff").unwrap().to_string(),
            "AA:BB:CC:DD:EE:FF"
        );
        assert_eq!(
            BtAddr::parse("001122334455").unwrap().to_string(),
            "00:11:22:33:44:55"
        );
    }

    #[test]
    fn addr_parse_rejects_bad_input() {
        assert!(BtAddr::parse("AA:BB:CC:DD:EE").is_none()); // too short
        assert!(BtAddr::parse("AA:BB:CC:DD:EE:GG").is_none()); // non-hex
        assert!(BtAddr::parse("Pixel").is_none());
        assert!(BtAddr::parse("").is_none());
    }

    #[test]
    fn addr_display_zero_padded() {
        assert_eq!(
            BtAddr(0x0000_0102_0304_0506).to_string(),
            "01:02:03:04:05:06"
        );
        assert_eq!(BtAddr(0).to_string(), "00:00:00:00:00:00");
        assert_eq!(format_bt_address(0x0000_0102_0304_0506), "01:02:03:04:05:06");
    }

    #[test]
    fn serializes_as_the_windows_u64() {
        let a = BtAddr::parse("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(serde_json::to_string(&a).unwrap(), "187723572702975");
    }
}
