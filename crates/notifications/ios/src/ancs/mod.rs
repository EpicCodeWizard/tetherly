//! ANCS protocol layer: pure encode/decode and Data Source reassembly, no
//! Windows or BLE dependency. Reference: Apple Notification Center Service
//! Specification.

pub mod encode;
pub mod ids;
pub mod parse;
pub mod reassembler;

pub use encode::*;
pub use ids::*;
pub use parse::*;
pub use reassembler::*;

/// The four ANCS GATT UUIDs, as `u128`; they live with the GATT client.
pub use bluetooth::ancs::ancs_ids::uuid;
