//! ANCS and AMS (was `notifications`, ancs-bridge): the ANCS and AMS GATT clients on one BLE
//! link, the BLE peripheral and pairing, launch checks and the connection driver. Link
//! parameters are [`crate::link`], apartments and buffers [`crate::com`]. The ANCS engine and the toaster are in the
//! `notifications-*` crates, the AMS hub in `media-ios`; they plug in through
//! [`driver::AncsFeature`], [`driver::AncsEngine`] and [`ams_link::AmsLink`].

pub mod ams_gatt;
pub mod ams_ids;
pub mod ams_link;
pub mod ancs_ids;
pub mod driver;
pub mod error;
pub mod events;
pub mod gatt;
pub mod pairing;
pub mod peripheral;
pub mod preflight;
pub mod timing;

/// BLE local name, shown on the iPhone while pairing.
pub const ADVERTISED_NAME: &str = "ancs-bridge";
