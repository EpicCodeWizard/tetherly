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
