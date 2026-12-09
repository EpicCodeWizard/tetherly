//! Intel Quick Sync Video (oneVPL): not implemented yet. To implement, fill in [`Backend`] below (probe the
//! driver, answer [`Backend::can`] per job, return a device from [`Backend::open`]) and
//! the `gpu_core::hw` traits that device hands out; the `gpu` crate already registers
//! [`BACKEND`]. See `crates/gpu/docs/API.md`, "Adding a backend".

use gpu_core::{Backend, BackendInfo, Job, Kind};

/// PCI vendor id of the adapters this backend drives.
pub const VENDOR_ID: u32 = 0x8086;

pub static BACKEND: Stub = Stub;

static INFO: BackendInfo = BackendInfo {
    id: "intel",
    name: "Intel",
    kind: Kind::Vendor { pci_id: VENDOR_ID },
};

pub struct Stub;

impl Backend for Stub {
    fn info(&self) -> &'static BackendInfo {
        &INFO
    }

    fn probe(&self) -> Result<(), String> {
        Err(not_implemented())
    }

    fn can(&self, _job: Job) -> Result<(), String> {
        Err(not_implemented())
    }
}

fn not_implemented() -> String {
    "Intel Quick Sync Video (oneVPL) is not implemented".into()
}
