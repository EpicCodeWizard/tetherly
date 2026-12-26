//! All Bluetooth code. Shared jobs: [`com`] (COM/WinRT apartments and helpers), [`addr`] (the
//! device address), [`adapter`] (adapter and radio; switches the radio on when it is off), [`devices`] (enumeration, opening
//! and unpairing devices), [`link`] (BLE connection parameters), [`coord`] and [`datalink`] (the
//! Tetherly GATT service: coordination and data characteristic pairs), [`native`] (the iPhone's own
//! battery, device information and time services). Protocols: [`ancs`] (ANCS and AMS
//! GATT clients for notifications and media), [`hid`] (BLE HID GATT server for remote control),
//! [`a2dp`] (the Bluetooth speaker sink), [`hfp`] (RFCOMM sockets for call control).
//!
//! Switches the Bluetooth radio on when it is off ([`adapter::start_keeper`]); never off.

pub mod addr;
/// LE pairing with the phone when its encrypted characteristics refuse access.
pub mod bond;
pub mod adapter;
/// Classic (BR/EDR) pairing after the LE bond, for calls and contacts.
pub mod classic;
#[cfg(windows)]
pub mod com;
#[cfg(windows)]
pub mod coord;
#[cfg(windows)]
pub mod datalink;
#[cfg(windows)]
pub mod devices;
pub mod link;
/// Errors that say the iPhone no longer has a bond with this PC.
pub mod nobond;
/// The setup hold: no pairing-capable connection before setup completes.
pub mod gate;
/// Noticing that the iPhone forgot this PC while Windows kept the bond.
pub mod stale;
/// Wake-ups for our own connects, and the classic connects' backoff ([`retry::Backoff`]).
pub mod retry;
/// Refuses the phone's classic authentication requests outside Repair or Pair.
pub mod authguard;
/// The PC's pairing GATT service: the one pairing of setup, the iPhone app as central.
pub mod setup_gatt;
/// The PC's link service: the data link and coordination carriers, the iPhone app as central.
pub mod link_gatt;
/// Bluetooth connect decisions, for the app's connectivity log.
pub mod btlog;
/// The radio's "allow the computer to turn off this device" setting, turned off at startup.
pub mod power;
/// The iPhone's own GATT services (battery, device information, current time) for device status.
pub mod native;

pub mod a2dp;
pub mod ancs;
pub mod hfp;
pub mod hid;
