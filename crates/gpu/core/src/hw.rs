//! The hardware video path, backend-neutral: a shared [`Device`], decode sessions
//! ([`HwDecoder`]) with an optional built-in bitstream parser, and what happens to a mapped
//! picture ([`HostCopy`] to CPU memory, [`D3d11Copy`] into Direct3D 11 textures,
//! [`SharedTexture`] into another process's texture). Handles that cross the trait boundary
//! ([`DevPtr`], [`StreamRef`], [`Pic`]) are opaque: only the backend that made them reads them.
//!
//! Thread roles are the callers': a decode thread creates, parses and submits; a consumer
//! thread waits, maps, copies and unmaps. Every method takes `&self`.

use std::any::Any;
use std::ffi::c_void;
use std::sync::Arc;

use crate::WaitMode;

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Fence, ID3D11ShaderResourceView, ID3D11Texture2D,
};

/// A backend call's result code: 0 is success, anything else the backend's error number
/// (logged as is, explained by [`Device::error_text`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status(pub i32);

impl Status {
    pub const OK: Status = Status(0);
    /// A failure with no more specific code.
    pub const FAILED: Status = Status(999);

    #[inline]
    pub fn ok(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub fn code(self) -> u32 {
        self.0 as u32
    }

    /// `self` unless it is OK, then `next()`: chains steps that run only after success.
    #[inline]
    pub fn and_then(self, next: impl FnOnce() -> Status) -> Status {
        if self.ok() { next() } else { self }
    }
}

/// A mapped picture's address in the backend's memory space.
pub type DevPtr = u64;

/// A backend work queue (a CUDA stream on NVIDIA), as an opaque pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRef(pub *mut c_void);

impl StreamRef {
    pub const NULL: StreamRef = StreamRef(std::ptr::null_mut());
}

unsafe impl Send for StreamRef {}
unsafe impl Sync for StreamRef {}

/// The bitstream's codec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Codec {
    #[default]
    H264,
    /// HEVC 4:2:0 8-bit (AirPlay).
    Hevc,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }

    /// The decode job.
    pub fn job(self) -> crate::Job {
        match self {
            Codec::H264 => crate::Job::H264Decode,
            Codec::Hevc => crate::Job::HevcDecode,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

/// 4:2:0, as `chroma_format` (H.264 chroma_format_idc numbering).
pub const CHROMA_420: i32 = 1;

/// The sequence fields a decoder acts on (from a built-in parser or h264-config).
#[derive(Clone, Copy, Default, Debug)]
pub struct SeqFormat {
    pub codec: Codec,
    /// H.264 chroma_format_idc numbering ([`CHROMA_420`]).
    pub chroma_format: i32,
    pub bit_depth_luma_minus8: u8,
    pub min_num_decode_surfaces: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_area: Rect,
    pub full_range: bool,
    /// matrix_coefficients (1 = BT.709, 5/6 = BT.601).
    pub matrix: u8,
}

impl SeqFormat {
    /// The format a decoder is pre-created with before the first SPS (H.264, 4:2:0, BT.709).
    pub fn precreate(w: u32, h: u32) -> SeqFormat {
        SeqFormat {
            codec: Codec::H264,
            chroma_format: CHROMA_420,
            bit_depth_luma_minus8: 0,
            min_num_decode_surfaces: 4, // the real SPS corrects this
            coded_width: (w + 15) & !15,
            coded_height: (h + 15) & !15,
            display_area: Rect { l: 0, t: 0, r: w as i32, b: h as i32 },
            full_range: false,
            matrix: 1,
        }
    }

    /// h264-config's sequence.
    pub fn from_h264(q: &h264_config::SequenceInfo) -> SeqFormat {
        SeqFormat {
            codec: Codec::H264,
            chroma_format: q.chroma_format_idc as i32,
            bit_depth_luma_minus8: q.bit_depth_luma_minus8,
            min_num_decode_surfaces: q.min_num_decode_surfaces.min(255) as u8,
            coded_width: q.coded_width,
            coded_height: q.coded_height,
            display_area: Rect {
                l: q.display_left as i32,
                t: q.display_top as i32,
                r: q.display_right as i32,
                b: q.display_bottom as i32,
            },
            full_range: q.video_full_range_flag,
            matrix: q.matrix_coefficients,
        }
    }

    pub fn is_420_8bit(&self) -> bool {
        self.chroma_format == CHROMA_420 && self.bit_depth_luma_minus8 == 0
    }
}

/// A picture ready for [`HwDecoder::decode_picture`]: the backend's parameters (`raw`) and the
/// two fields callers read.
#[derive(Clone, Copy, Debug)]
pub struct Pic {
    pub raw: *mut c_void,
    /// The decode surface it goes to.
    pub idx: i32,
    pub intra: bool,
}

impl Pic {
    #[inline]
    pub fn idx(&self) -> i32 {
        self.idx
    }

    #[inline]
    pub fn intra(&self) -> bool {
        self.intra
    }
}

/// What a built-in parser calls back into (the decode front). Called on the thread that runs
/// [`HwDecoder::parse`].
pub trait ParserSink {
    /// The sequence callback; returns the decode surfaces wanted (0: stop).
    fn sequence(&mut self, f: &SeqFormat) -> i32;
    /// A picture to decode; returns 0 to stop the parser.
    fn decode(&mut self, pic: Pic) -> i32;
}

/// How the decoder is sized beyond the stream itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderOptions {
    /// Output surfaces (pictures mapped at once).
    pub output_surfaces: u32,
    /// Reserve max(coded width, height) in both directions, so a rotation is a reconfigure.
    pub square_max: bool,
}

/// What [`HwDecoder::create_decoder`] settled on.
#[derive(Clone, Copy, Debug)]
pub struct Created {
    pub num_surfaces: u32,
    pub max_w: u32,
    pub max_h: u32,
    pub target_w: u32,
    pub target_h: u32,
}

/// A decode's state as the consumer polls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeStatus {
    InProgress,
    Success,
    Error,
    /// Decoded with errors concealed.
    Concealed,
    /// The status could not be read (backend code).
    Unknown(i32),
}

impl DecodeStatus {
    pub fn is_error(self) -> bool {
        matches!(self, DecodeStatus::Error | DecodeStatus::Concealed)
    }

    pub fn code(self) -> u32 {
        match self {
            DecodeStatus::InProgress => 1,
            DecodeStatus::Success => 2,
            DecodeStatus::Error => 3,
            DecodeStatus::Concealed => 4,
            DecodeStatus::Unknown(c) => c as u32,
        }
    }
}

/// How the device's clocks are kept up between pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeepaliveMode {
    /// Light work that steps aside while a frame is in flight.
    Yield,
    Kernel,
    Copy,
    Memset,
}

impl KeepaliveMode {
    pub fn name(self) -> &'static str {
        match self {
            KeepaliveMode::Yield => "yield",
            KeepaliveMode::Kernel => "kernel",
            KeepaliveMode::Copy => "copy",
            KeepaliveMode::Memset => "memset",
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeepaliveConfig {
    pub name: String,
    pub mode: KeepaliveMode,
    /// Keep clocks up before the first picture (the mirror: first frame fast).
    pub warm_before_first_picture: bool,
}

impl KeepaliveConfig {
    pub fn new(name: &str, mode: KeepaliveMode) -> Self {
        KeepaliveConfig { name: name.into(), mode, warm_before_first_picture: true }
    }
}

/// One user's share of the device keepalive; leaves on drop.
pub trait Keepalive: Send + Sync {
    /// Per picture (one relaxed store).
    fn note_picture(&self);
    /// A frame is in flight (the yielding keepalive steps aside).
    fn frame_begin(&self);
    fn frame_end(&self);
    /// The keepalive waits for this fence to reach [`note_gpu_work`](Self::note_gpu_work)'s value.
    #[cfg(windows)]
    fn set_done_fence(&self, f: ID3D11Fence);
    fn note_gpu_work(&self, v: u64);
    /// Never waits on the device.
    fn leave(&self);
}

/// Anything held until dropped (a thread binding, a quiesce).
pub trait Held {}
impl<T> Held for T {}

/// A guard: undone when dropped.
pub struct Guard<'a>(#[allow(dead_code)] Option<Box<dyn Held + 'a>>);

impl<'a> Guard<'a> {
    pub fn new(h: impl Held + 'a) -> Guard<'a> {
        Guard(Some(Box::new(h)))
    }

    pub fn none() -> Guard<'a> {
        Guard(None)
    }
}

/// The process's shared device of one backend (the CUDA context on NVIDIA). Counted: the last
/// `Arc` going releases it.
pub trait Device: Send + Sync {
    fn backend(&self) -> &'static crate::BackendInfo;
    fn ordinal(&self) -> u32;
    /// The mode in force (the first user's choice).
    fn wait_mode(&self) -> WaitMode;
    /// DXGI adapter LUID (low | high << 32); 0 if unknown.
    fn luid(&self) -> u64;
    /// The text of a [`Status`] code.
    fn error_text(&self, s: Status) -> String {
        format!("error {}", s.0)
    }

    /// Current on this thread until the guard drops (not `Send`: drop it on this thread).
    fn enter(&self) -> Guard<'_>;
    /// Current on this thread with no guard; only inside a thread scope (`gpu::thread_scope`).
    fn make_current(&self);
    /// The keepalive off the device until the guard drops; hold it while destroying sessions.
    fn quiesce(&self) -> Guard<'static>;

    fn keepalive(&self, cfg: &KeepaliveConfig) -> Box<dyn Keepalive>;
    fn keepalive_status(&self) -> String;
    /// Priority range of the device's queues (least, greatest).
    fn queue_priority_range(&self) -> (i32, i32) {
        (0, 0)
    }

    /// A decode session in this device (no parser and no decoder yet). Device current.
    fn decoder(self: Arc<Self>) -> Result<Box<dyn HwDecoder>, String>;
    /// Readback to host memory: its queue and events. Device current.
    fn host_copy(self: Arc<Self>) -> Result<Box<dyn HostCopy>, String>;
    /// Copies into D3D11 textures: its queue (`high_priority`) and done event (`block_wait`:
    /// waits sleep). Device current.
    fn d3d11_copy(
        self: Arc<Self>,
        high_priority: bool,
        block_wait: bool,
    ) -> Result<Box<dyn D3d11Copy>, String>;
    /// One texture set's import state for [`D3d11Copy::copy`].
    fn planes(&self) -> Box<dyn PlaneSet>;
    /// Opens another process's named shared NV12 texture (with keyed mutex), `w`x`h`.
    fn shared_texture(&self, name: &str, w: u32, h: u32) -> Result<Box<dyn SharedTexture>, String>;

    /// Page-locks `len` bytes at each slot so readbacks write them directly; all or none.
    /// Device current.
    fn register_host(&self, slots: &[*mut u8], len: usize) -> Status;
    /// Undoes [`register_host`](Self::register_host) (enters the device itself).
    ///
    /// # Safety
    /// Every slot was registered in this device.
    unsafe fn unregister_host(&self, slots: &[*mut u8]);
}

/// One decode session. The decode thread creates, parses and submits; another thread may wait,
/// map and unmap.
pub trait HwDecoder: Send + Sync {
    fn device(&self) -> &Arc<dyn Device>;
    fn has_decoder(&self) -> bool;
    fn has_parser(&self) -> bool;

    /// A built-in parser for `codec` calling back into `sink`, which must stay at its address
    /// while the parser lives. Err: the backend has none or it failed (callers then give it
    /// h264-config's pictures).
    fn create_parser(&self, codec: Codec, sink: *mut dyn ParserSink) -> Result<(), String>;
    fn destroy_parser(&self);

    /// A decoder for `f`, cropped to `src`, scaled to `target` (NV12). Err is the log line.
    fn create_decoder(
        &self,
        f: &SeqFormat,
        src: Rect,
        target: (u32, u32),
        o: &DecoderOptions,
    ) -> Result<Created, String>;
    fn destroy_decoder(&self);
    /// Coded size, source crop and output size of the same decoder; false if it cannot.
    fn reconfigure(&self, f: &SeqFormat, target: (u32, u32), num_surfaces: u32, src: Rect) -> bool;

    /// h264-config's picture as this backend's parameters; valid until the next fill. Decode
    /// thread only.
    fn fill_h264(&self, p: &h264_config::Picture<'_>) -> Pic;
    fn decode_picture(&self, pic: Pic) -> Status;
    /// Feeds the built-in parser; `eop` ends the picture (timestamp `ts`).
    fn parse(&self, data: &[u8], eop: bool, ts: i64) -> Status;
    /// End of stream: the parser delivers what it holds.
    fn flush(&self);

    /// Polls while the decode is in progress and `before_deadline`; the last status.
    fn wait_decode_status(&self, idx: i32, before_deadline: &dyn Fn() -> bool) -> DecodeStatus;
    /// Maps decode surface `idx` on `stream`: (result, address, pitch).
    fn map(&self, idx: i32, stream: StreamRef) -> (Status, DevPtr, u32);
    fn unmap(&self, p: DevPtr);

    /// Waits for the device to idle (keepalive held off), destroys parser and decoder, runs
    /// `between` (the caller's own objects of this device), then the rest of the session.
    fn teardown(&self, between: &mut dyn FnMut());
}

/// Mapped pictures to host memory: a queue, timing and done events, pinned staging.
pub trait HostCopy: Send + Sync {
    /// The queue pictures are mapped and read back on.
    fn stream(&self) -> StreamRef;
    /// Waits for the last readback (sleeping in the driver when `block`, else spinning).
    fn wait_done(&self, block: bool) -> Status;
    fn staging(&self) -> *mut u8;
    /// Pinned staging of `bytes`; false on failure.
    fn alloc_staging(&self, bytes: usize) -> bool;
    /// Queues the readback of a mapped NV12 picture to `dst` (one linear copy, or Y and UV
    /// rows) and the done event; `first` brackets it with the timing events.
    ///
    /// # Safety
    /// `dst` holds `bytes` writable bytes (pinned or registered) until the done event fires.
    #[allow(clippy::too_many_arguments)]
    unsafe fn queue_readback(
        &self,
        dst: *mut u8,
        src: DevPtr,
        pitch: u32,
        w: u32,
        h: u32,
        dst_stride: u32,
        uv_offset: u32,
        bytes: u32,
        linear: bool,
        first: bool,
    ) -> Status;
    /// Device time of the last `first` readback in ms.
    fn readback_ms(&self) -> Option<f32>;
    /// Copies a mapped picture into rows from `row` of `tex` under its keyed mutex, then
    /// waits for it while `before_deadline`.
    #[allow(clippy::too_many_arguments)]
    fn copy_to_shared(
        &self,
        tex: &dyn SharedTexture,
        src: DevPtr,
        pitch: u32,
        w: u32,
        h: u32,
        row: u32,
        before_deadline: &dyn Fn() -> bool,
    ) -> Status;
    /// Destroys the events (device current; part of the session teardown).
    fn destroy_events(&self);
    /// Frees the pinned staging (device current; part of the session teardown).
    fn free_staging(&self);
}

/// Another process's shared NV12 texture, opened in a device. Released on drop.
pub trait SharedTexture: Send {
    fn as_any(&self) -> &dyn Any;
}

/// Which plane of a texture set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plane {
    Y,
    Uv,
}

/// One texture set (Y and UV plane textures) as the device sees it, and its copy timing.
pub trait PlaneSet: Send {
    fn create_events(&mut self);
    /// Legacy: registers both textures for a map around each copy.
    #[cfg(windows)]
    fn register(&mut self, y: &ID3D11Texture2D, uv: &ID3D11Texture2D) -> Result<(), String>;
    /// Imports one plane through its shared NT handle (`w`x`h`, `channels` bytes per texel).
    fn import(&mut self, plane: Plane, handle: *mut c_void, w: u32, h: u32, channels: u32)
    -> Result<(), String>;
    /// Device time of the last copy into this set in ms, once done (then cleared).
    fn take_copy_ms(&mut self) -> Option<f32>;
    /// Textures the set owns itself (after an [`D3d11Copy::attach`]ed copy): luma (R8) and
    /// chroma (R8G8) views to draw instead of the imported planes.
    #[cfg(windows)]
    fn views(&self) -> Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
        None
    }
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// Destroys imports, registrations and events (device current).
    fn release(self: Box<Self>);
}

/// Synchronizes a queue from any thread (the decode thread before a reconfigure).
#[derive(Clone, Copy)]
pub struct SyncToken {
    pub raw: u64,
    pub sync: fn(u64),
}

impl SyncToken {
    pub const NONE: SyncToken = SyncToken { raw: 0, sync: |_| {} };

    #[inline]
    pub fn sync(self) {
        if self.raw != 0 {
            (self.sync)(self.raw)
        }
    }
}

/// The presenter's copies of mapped pictures into its D3D11 texture sets, with the two shared
/// fences (write: the device signals after a copy; read: D3D11 signals when a set may be
/// overwritten).
pub trait D3d11Copy: Send {
    fn priority(&self) -> i32;
    fn stream(&self) -> StreamRef;
    fn sync_token(&self) -> SyncToken;
    /// Imports the shared fences' NT handles.
    fn import_fences(&mut self, write: *mut c_void, read: *mut c_void) -> Result<(), String>;
    /// Copies on the presenter's own device and immediate context (the presenter's thread)
    /// into textures the planes own ([`PlaneSet::views`]): no shared textures and no fences.
    /// False: not supported (the default); the shared textures and fences are used.
    #[cfg(windows)]
    fn attach(&mut self, _dev: &ID3D11Device, _ctx: &ID3D11DeviceContext) -> bool {
        false
    }
    fn synchronize(&self) -> Status;
    /// The queue waits until D3D11 signals `value` on the read fence.
    fn wait_read(&self, value: u64) -> Status;
    /// The write fence reaches `value` once the queue's work so far is done.
    fn signal_write(&self, value: u64) -> Status;
    /// Queues the copy of a mapped NV12 picture (`w`x`h`) into `p`'s planes, each step only
    /// while the result so far (`res`) is OK.
    #[allow(clippy::too_many_arguments)]
    fn copy(
        &self,
        p: &mut dyn PlaneSet,
        res: Status,
        src: DevPtr,
        pitch: u32,
        w: u32,
        h: u32,
        legacy: bool,
    ) -> Status;
    fn record_copy_done(&self);
    fn sync_copy_done(&self);
    fn spin_copy_done(&self);
    /// `p`'s planes into `nv12` (Y then UV, tight) and waits.
    fn read_back(&self, p: &dyn PlaneSet, w: u32, h: u32, legacy: bool, nv12: &mut [u8]) -> bool;
    /// Destroys fences and events (device current).
    fn release(&mut self);
}

/// One decoded 4:2:0 picture in host memory: NV12, or I420 when `v` is set.
#[derive(Clone, Copy, Debug)]
pub struct CpuFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub y_stride: usize,
    /// NV12: the interleaved chroma; I420: the U plane.
    pub uv: &'a [u8],
    pub uv_stride: usize,
    /// I420: the V plane (stride `uv_stride`).
    pub v: Option<&'a [u8]>,
    pub full_range: bool,
    pub matrix: u8,
    pub intra: bool,
}

/// A decoded picture kept past the decoder's next call (its buffers refcounted, not copied).
pub trait KeptFrame: Send {
    fn frame(&self) -> CpuFrame<'_>;
}

/// A decoder without device memory (the CPU): Annex B access units in, 4:2:0 frames out,
/// decode order = output order.
pub trait FrameDecoder: Send {
    /// Parameter sets (SPS/PPS, VPS) ahead of pictures.
    fn params(&mut self, annexb: &[u8]) -> Result<(), String>;
    /// One access unit; the frame it completes, if any.
    fn decode(&mut self, annexb: &[u8]) -> Result<Option<CpuFrame<'_>>, String>;
    /// [`decode`](Self::decode) with the frame kept (no copy); `None`: not supported.
    fn decode_kept(&mut self, _annexb: &[u8]) -> Option<Result<Option<Box<dyn KeptFrame>>, String>> {
        None
    }
    fn name(&self) -> String;
}
