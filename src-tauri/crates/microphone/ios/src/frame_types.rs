//! Records handed from the audio threads to telemetry. Fixed size, by value.

use crate::spsc::SpscRing;

/// Phone fields are phone us; PC fields are QPC ticks.
#[derive(Clone, Copy, Default, Debug)]
pub struct PacketTiming {
    pub seq: u32,
    pub frames: u32,
    pub sample_rate: u32,
    pub flags: u16,
    pub channels: u8,
    pub format: u8,
    pub capture_us: u64,
    pub callback_us: u64,
    pub send_us: u64,
    pub recv_qpc: u64,
    pub publish_qpc: u64,
    /// phone - PC, valid when rtt_us >= 0
    pub offset_us: i64,
    /// -1 = no clock estimate yet
    pub rtt_us: i64,
}
pub type PacketRing = SpscRing<PacketTiming, 4096>;

/// One WASAPI period or one USB transfer.
#[derive(Clone, Copy, Default, Debug)]
pub struct HwTiming {
    pub written_qpc: u64,
    pub published_qpc: u64,
    pub capture_qpc: i64,
    pub padding_frames: u32,
    pub written_frames: u32,
    pub device_rate: u32,
    pub underrun_frames: u32,
    pub fill_ms: f32,
    pub ppm: f32,
}
pub type HwRing = SpscRing<HwTiming, 4096>;

/// phone_us - pc_us, from the sideband thread.
pub use logging::telemetry::ClockEstimate;
