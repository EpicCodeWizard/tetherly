//! The clipboard service on the data link (`wired`), session budget and traces, and the usbmux
//! client the Apple device support check and the guided phone test use (sessions never ride it).

pub mod session;
pub mod wired;

/// The shared async usbmux client with ClipBridge's settings.
pub mod client {
    pub use usb::plist::Node as PValue;
    pub use usb::usbmux::aio::*;
    use usb::plist::Layout;
    use usb::usbmux::{Ident, KeyOrder};

    pub const PROG_NAME: &str = "ClipBridge";
    /// MessageType, ClientVersionString, ProgName (both ClipBridge), one element per line.
    pub const IDENT: Ident = ident(PROG_NAME, KeyOrder::TypeFirst, Layout::Lines);

    /// csmuxd's endpoint unless given; replies within 3 s.
    pub fn new_client(endpoint: Option<std::net::SocketAddr>) -> UsbmuxClient {
        UsbmuxClient::new(endpoint, IDENT, std::time::Duration::from_secs(3))
    }

    /// A frame laid out the way ClipBridge writes them (test fakes answer in it too).
    pub fn encode_message(kv: Vec<(String, PValue)>, tag: u32) -> Vec<u8> {
        usb::usbmux::aio::encode_message(kv, tag, Layout::Lines)
    }
}
