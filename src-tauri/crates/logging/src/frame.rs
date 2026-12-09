//! The screen mirror's per-frame records, passed between stages by value (each stage stamps its
//! own QPC field), and its hot-path event codes. Here because the GPU crates fill them too.

use crate::spsc::SpscRing;

pub const FR_IDR: u32 = 1 << 0;
pub const FR_HAS_PARAMS: u32 = 1 << 1;
/// Decoded but not presented: a newer frame was already queued.
pub const FR_STALE: u32 = 1 << 2;
pub const FR_SKIPPED: u32 = 1 << 3;
pub const FR_PHONE_TIME: u32 = 1 << 4;
/// Decoded but lost before the presenter took it: the decoder needed its surface again.
pub const FR_DROPPED: u32 = 1 << 5;

/// `present_mode`: from DXGI_FRAME_STATISTICS_MEDIA.CompositionMode, +1 so 0 means unknown.
pub const PM_UNKNOWN: u32 = 0;
pub const PM_COMPOSED: u32 = 1;
pub const PM_OVERLAY: u32 = 2;
pub const PM_DIRECT: u32 = 3;
pub const PM_COMPOSITION_FAILURE: u32 = 4;

/// QPC ticks; 0 = stage not reached. MSVC x64 layout, checked by the test below.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct FrameRecord {
    pub seq: u64,
    pub bytes: u32,
    pub flags: u32,
    pub width: u16,
    pub height: u16,
    pub present_mode: u32,
    /// USB IRP completion (or replay delivery) of the frame's last byte.
    pub t_last_byte: u64,
    pub t_frame_complete: u64,
    pub t_annexb: u64,
    pub t_decode_submit: u64,
    pub t_parse_return: u64,
    pub t_present_dequeue: u64,
    pub t_decode_done: u64,
    pub t_mapped: u64,
    pub t_copy_queued: u64,
    pub t_present_queued: u64,
    /// CPU observed copy completion (only when the CPU waits).
    pub t_copy_done: u64,
    /// DXGI frame statistics: SyncQPCTime of the flip that showed it.
    pub t_flip: u64,
    /// Phone presentation time mapped to host QPC (FR_PHONE_TIME).
    pub phone_pts_qpc: u64,
    pub present_id: u32,
    pub gpu_copy_us: f32,
}

pub type TraceRing = SpscRing<FrameRecord, 4096>;

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    UsbReadError = 1,
    UsbShortRing,
    ProtocolError,
    ParseError,
    DecodeError,
    MapError,
    CopyError,
    PresentError,
    DroppedBeforeIdr,
    SequenceChange,
    PicRingFull,
    TraceRingFull,
    UnknownPacket,
    NeedLate,
}

impl Ev {
    pub fn name(self) -> &'static str {
        match self {
            Ev::UsbReadError => "USB bulk read failed",
            Ev::UsbShortRing => "USB ring overrun (consumer fell behind)",
            Ev::ProtocolError => "screen-capture packet malformed",
            Ev::ParseError => "cuvidParseVideoData failed",
            Ev::DecodeError => "decode error",
            Ev::MapError => "cuvidMapVideoFrame64 failed",
            Ev::CopyError => "GPU copy into the render texture failed",
            Ev::PresentError => "Present failed",
            Ev::DroppedBeforeIdr => "frame dropped while waiting for an IDR",
            Ev::SequenceChange => "sequence (format) change",
            Ev::PicRingFull => "picture ring full (frame dropped)",
            Ev::TraceRingFull => "telemetry ring full",
            Ev::UnknownPacket => "unknown screen-capture packet type",
            Ev::NeedLate => "NEED reply late",
        }
    }
}

#[derive(Clone, Copy)]
#[repr(u16)]
pub enum EvSrc {
    Ingest = 0,
    Present = 1,
}

pub static EVENTS: crate::hot::HotEvents<Ev, 2> = crate::hot::HotEvents::new();

#[inline]
pub fn hot_event(src: EvSrc, code: Ev, a: u32, b: u64) {
    // one producer per ring: ingest code runs only on T0, present code only on the present thread
    EVENTS.push(src as usize, code, a, b);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn layout_matches_cpp() {
        assert_eq!(size_of::<FrameRecord>(), 136);
        assert_eq!(offset_of!(FrameRecord, t_last_byte), 24);
        assert_eq!(offset_of!(FrameRecord, phone_pts_qpc), 120);
        assert_eq!(offset_of!(FrameRecord, present_id), 128);
        assert_eq!(offset_of!(FrameRecord, gpu_copy_us), 132);
    }
}
