//! screen-mirror, Windows side: the iPhone's screen over one USB cable through Apple's QuickTime
//! screen-capture protocol, decoded on the GPU (through the `gpu` crate) and shown on a tearing D3D11 swap
//! chain, plus the phone's audio and csmuxd in process. Screen audio ([`audio_only`]) is the same
//! session with audio only, played through [`audio_player`].

pub mod api;
pub mod app;
pub mod audio_cushion;
pub mod audio_only;
pub mod audio_out;
pub mod audio_player;
pub mod audio_probe;
pub mod audio_settings;
pub mod decoder;
pub mod hwdec;
pub mod presenter;
pub mod setup;
pub mod telemetry;
pub mod tuning;

/// Lowest-latency PCM playback, shared with AirPlay.
pub use audio_out::{LowLatencyConfig, LowLatencyOutput, LowLatencyStats};
pub use gpu::d3d11::d3d_decoder;
pub use logging::sysinfo;
pub use screen_mirror_ios::{
    arena, frame, ingest, log, nal, options, precise_sleep, qpc, spsc, usb, valeria,
};
pub use ::usb::{amds, net_guard};
/// csmuxd, under the name the mirror always used for it.
pub use ::usb::csmuxd as muxd;

pub use screen_mirror_ios::{error, info, verbose, warn};
