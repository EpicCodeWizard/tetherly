//! The previews' sources, each on its own thread (never the UI thread, never GPUI's executor):
//! Tetherly's own virtual camera through Media Foundation, and Tetherly's own microphone endpoint
//! through WASAPI shared-mode capture. Both only read: nothing is played back and no other audio
//! or video device is opened or changed.
//!
//! Opening either is a real read: the camera or microphone
//! asks the phone to stream while a preview runs, and may stop once it ends. A capture stops when
//! its handle drops (the window hid, closed or the row stopped).
//!
//! The thread reports its phase on a channel, and new pictures or samples through a shared slot
//! plus one coalesced wake, so a 60 fps source costs the UI thread one wake per drawn frame.

pub mod camera;
pub mod mic;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::channel::mpsc::UnboundedSender;

use super::model::Phase;

pub enum Msg {
    /// The preview's phase changed, with its detail line.
    Phase(Phase, String),
    /// A new picture or new samples wait in the slot.
    Data,
}

/// The thread's side of the channel to the UI.
#[derive(Clone)]
pub struct Report {
    tx: UnboundedSender<Msg>,
    /// set while a Data wake is on its way, cleared by the UI when it reads
    pending: Arc<AtomicBool>,
}

impl Report {
    pub fn new(tx: UnboundedSender<Msg>, pending: Arc<AtomicBool>) -> Self {
        Report { tx, pending }
    }

    pub fn phase(&self, p: Phase, detail: impl Into<String>) {
        let _ = self.tx.unbounded_send(Msg::Phase(p, detail.into()));
    }

    /// One wake for any number of new frames until the UI has read them.
    pub fn data(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.tx.unbounded_send(Msg::Data);
        }
    }
}

/// Sleeps up to `d` in short steps; false once `stop` is set.
fn nap(stop: &AtomicBool, d: Duration) -> bool {
    let step = Duration::from_millis(50);
    let mut left = d;
    while !left.is_zero() {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let s = left.min(step);
        std::thread::sleep(s);
        left -= s;
    }
    !stop.load(Ordering::Acquire)
}

/// How long a missing device waits before the next look.
const RELOOK: Duration = Duration::from_secs(2);

#[cfg(windows)]
struct Com;

#[cfg(windows)]
impl Com {
    fn init() -> Option<Com> {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok().map(|_| Com) }
    }
}

#[cfg(windows)]
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
}
