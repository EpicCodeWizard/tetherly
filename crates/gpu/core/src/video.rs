//! What every decoder hands its consumer (the presenter), whichever backend decodes.

use logging::frame::FrameRecord;
use std::sync::atomic::AtomicU64;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Fence, ID3D11Texture2D};

#[derive(Clone, Copy, Default, Debug)]
pub struct PicItem {
    pub pic_idx: i32,
    /// Another picture was already queued behind this one at submit time.
    pub stale: u32,
    /// D3D11: the decode's fence value (also in `GpuShared::surface_tag`).
    pub tag: u64,
    /// Generation of the decode surface's owner word at decode ([`crate::surfaces::Surfaces`]);
    /// 0 when unguarded.
    pub surf_gen: u32,
    pub rec: FrameRecord,
}

#[derive(Clone, Copy, Debug)]
pub struct VideoFormat {
    pub coded_w: u32,
    pub coded_h: u32,
    pub width: u32,
    pub height: u32,
    pub full_range: bool,
    /// H.264 matrix_coefficients (1 = BT.709, 5/6 = BT.601).
    pub matrix: u8,
    pub surfaces: u32,
    pub generation: u32,
    /// Slices of a coded-size D3D11 array (display window at crop_left, crop_top).
    pub d3d11: bool,
    pub crop_left: u32,
    pub crop_top: u32,
}

impl Default for VideoFormat {
    fn default() -> Self {
        VideoFormat {
            coded_w: 0,
            coded_h: 0,
            width: 0,
            height: 0,
            full_range: false,
            matrix: 1,
            surfaces: 0,
            generation: 0,
            d3d11: false,
            crop_left: 0,
            crop_top: 0,
        }
    }
}

#[cfg(windows)]
/// Implemented by the presenter. Runs on the decoding thread, inside the parse call.
pub trait PictureSink {
    /// Sequence callback, before the decoder is reconfigured: finish with every surface.
    fn drain(&mut self);
    /// After (re)configuration, before any picture of the new format; `array` only for D3D11.
    fn on_format(&mut self, f: &VideoFormat, array: Option<&ID3D11Texture2D>);
    fn on_picture(&mut self, item: &PicItem);
    /// True if pictures are queued that the sink has not started on (catch-up hint).
    fn backlog(&self) -> bool;
}

#[derive(Default)]
pub struct DecoderStats {
    pub submitted: AtomicU64,
    pub parse_errors: AtomicU64,
    pub decode_errors: AtomicU64,
    pub sequences: AtomicU64,
    pub own_pictures: AtomicU64,
    pub parser_fallbacks: AtomicU64,
    /// Queued pictures taken back because the decoder needed their surface.
    pub surface_drops: AtomicU64,
    pub surface_waits: AtomicU64,
}

#[cfg(windows)]
/// A COM pointer handed to another thread. ID3D11Fence methods are free-threaded.
pub struct SendFence(pub ID3D11Fence);
#[cfg(windows)]
unsafe impl Send for SendFence {}
#[cfg(windows)]
unsafe impl Sync for SendFence {}
