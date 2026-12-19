//! Byte pipes to the phone: a data link channel (`channel`, the drive's only path to the
//! phone; the link picks cable, Wi-Fi or Bluetooth) and loopback TCP (`socket`, the fake phone
//! in tests).

pub mod channel;
pub mod socket;

use crate::error::FsError;
pub use usb::pipe::{AbortGuard, AbortSlot, io_failure};

pub type IoResult = Result<(), FsError>;

/// Short so a dead device cannot wedge a file system callback; a tree stream raises it.
pub const DEFAULT_RECV_TIMEOUT_MS: u32 = 20000;

pub trait Transport: Send {
    /// NotConnected if the far end is unreachable.
    fn connect(&mut self) -> IoResult;
    fn send_all(&mut self, data: &[u8]) -> IoResult;
    /// Exactly `out.len()` bytes. Io on a close.
    fn recv_all(&mut self, out: &mut [u8]) -> IoResult;
    /// At least one byte, whatever has arrived. Io on a close.
    fn recv_some(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        self.recv_all(out)?;
        Ok(out.len())
    }
    fn close(&mut self);
    fn connected(&self) -> bool;
    fn set_recv_timeout_ms(&mut self, _ms: u32) {}
    /// The caller reconnects between requests.
    fn wants_switch(&self) -> bool {
        false
    }
    fn link_name(&self) -> &'static str {
        ""
    }
    /// Runs over the shared USB cable, so bulk data yields to live streams.
    fn wired(&self) -> bool {
        false
    }
    /// While paced, keep the receive window to a few cable pieces.
    fn set_paced(&mut self, _on: bool) {}
    fn set_abort(&mut self, _slot: AbortSlot) {}
    /// For pipes the abort slot cannot reach (no socket): called from any thread on abort.
    fn abort_hook(&mut self) -> Option<Box<dyn Fn() + Send + Sync>> {
        None
    }
    /// Path changes bump the link epoch, so a resend waits for one instead of re-dialling every 400 ms.
    fn event_driven(&self) -> bool {
        false
    }
    /// Why the last call failed, for the log.
    fn failure(&self) -> &'static str {
        ""
    }
    /// Nothing reaches the phone and the link has stopped looking: waiting for a path is futile.
    fn hopeless(&self) -> bool {
        false
    }
}

/// Bumped whenever a path to the phone appears or goes away; resend waits wake on it
static LINK_EPOCH: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
static LINK_CV: std::sync::Condvar = std::sync::Condvar::new();

pub fn link_epoch() -> u64 {
    *LINK_EPOCH.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn link_changed() {
    *LINK_EPOCH.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    LINK_CV.notify_all();
}

/// Returns the epoch now.
pub fn wait_link_change(seen: u64, timeout: std::time::Duration) -> u64 {
    let g = LINK_EPOCH.lock().unwrap_or_else(|e| e.into_inner());
    let (g, _) = LINK_CV.wait_timeout_while(g, timeout, |e| *e == seen).unwrap_or_else(|e| e.into_inner());
    *g
}
