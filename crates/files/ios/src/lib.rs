//! TetherFS, phone side: the wire protocol, the data sources behind the drive (protocol
//! client with reconnect and resend, lane pool, metadata/data split, priority gate, local folder
//! mirror), the data link channel the drive talks over, and the phone's change push.
//! The socket base is in `usb`; the logger is `logging::file::TETHERFS`.

pub mod backend;
pub mod error;
pub mod log;
pub mod path_util;
pub mod proto;
pub mod transport;
pub mod watch;

static TRANSFER_LOST: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Called when a request that was under way fails because the phone stopped answering (the app
/// was closed or suspended mid-copy). The host tells the user; set once.
pub fn on_transfer_lost(f: fn()) {
    let _ = TRANSFER_LOST.set(f);
}

pub(crate) fn transfer_lost() {
    if let Some(f) = TRANSFER_LOST.get() {
        f();
    }
}
