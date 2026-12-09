//! The iPhone's microphone, phone side: the sideband (hello, clock sync, phone stats), the audio
//! stream and its parsing, and the receive thread that converts and publishes each packet. Also
//! the support code both sides share (logging and the hot-path event log, QPC, the SPSC ring, the
//! audio thread setup, the options).

// index loops and check!(!(a < b)) follow the C++ reference (native/cpp_ref)
#![allow(clippy::needless_range_loop, clippy::neg_cmp_op_on_partial_ord)]

#[macro_use]
pub mod console;

pub mod clock_sync;
pub mod frame_types;
pub mod hot;
pub mod ingest;
pub mod link_io;
pub mod options;
pub mod pcm;
pub mod qpc;
pub mod rng;
pub mod sideband;
pub mod spsc;
pub mod wire;
