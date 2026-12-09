//! The phone app's side of the "clipboard" channel for the host-only tests: the data link's fake
//! phone (datalink::testing) serves the service, and each channel the PC opens arrives here as
//! ClipBridge frame reader and writer.

use std::sync::MutexGuard;
use std::time::Duration;

use clipboard_windows::core::{FrameReader, FrameWriter};
use clipboard_windows::usbmux::wired::SERVICE;
use datalink::testing::{FakePhone, Service};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

pub type PhoneReader = FrameReader<ReadHalf<DuplexStream>>;
pub type PhoneWriter = FrameWriter<WriteHalf<DuplexStream>>;

pub struct Phone {
    pub phone: &'static FakePhone,
    pub svc: Service,
    // tests of one process share the link and the service name
    _serial: MutexGuard<'static, ()>,
}

/// The link up on the fake phone, with "clipboard" offered. Holds the process-wide test lock.
pub fn phone() -> Phone {
    let phone = FakePhone::start().expect("the fake phone's link");
    let serial = phone.lock();
    // an earlier test may have unplugged it
    phone.plug().expect("plug the fake phone");
    let svc = phone.serve(SERVICE);
    Phone { phone, svc, _serial: serial }
}

impl Phone {
    /// The next channel the PC opens, within `t`.
    pub async fn accept_within(&mut self, t: Duration) -> Option<(PhoneReader, PhoneWriter)> {
        let a = tokio::time::timeout(t, self.svc.next()).await.ok()??;
        let (r, w) = tokio::io::split(a.io);
        Some((FrameReader::new(r, None), FrameWriter::new(w)))
    }

    pub async fn accept(&mut self) -> (PhoneReader, PhoneWriter) {
        self.accept_within(Duration::from_secs(5)).await.expect("the PC opened the clipboard channel")
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.phone.unserve(SERVICE);
    }
}
