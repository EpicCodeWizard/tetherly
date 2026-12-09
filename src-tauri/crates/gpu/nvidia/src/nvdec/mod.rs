//! The one NVDEC decoder: the CUVID parser, the decoder, its context lock and the shared
//! context it runs under, for the camera and the screen mirror alike. Each feature's decode
//! front implements [`ParserSink`] (monomorphised, no dynamic dispatch) and chooses its tuning
//! through [`DecoderOptions`] and [`SurfaceGuard`]; what happens to a mapped picture is the
//! caller's ([`crate::readback`] for the camera, [`crate::interop`] for the mirror).

pub use gpu_core::surfaces::{
    SURF_FREE, SURF_GEN_MASK, SURF_MAPPING, SURF_QUEUED, SurfaceEvents, SurfaceGuard, Surfaces,
    MAX_SURFACES,
};

use crate::context::{ContextOptions, Gpu, KeepaliveUser};
use crate::cuda::{self, *};
use std::ffi::{c_char, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

pub use crate::cuda::{CUDA_ERROR_UNKNOWN, CUDA_SUCCESS, CUcontext, CUdevice, CUdeviceptr, CUresult};

pub const CODEC_H264: i32 = CUDA_VIDEO_CODEC_H264;
pub const CODEC_HEVC: i32 = CUDA_VIDEO_CODEC_HEVC;
pub const DECODE_STATUS_IN_PROGRESS: i32 = CUVID_DECODE_STATUS_IN_PROGRESS;
pub const DECODE_STATUS_SUCCESS: i32 = 2;
pub const DECODE_STATUS_ERROR: i32 = CUVID_DECODE_STATUS_ERROR;
pub const DECODE_STATUS_ERROR_CONCEALED: i32 = CUVID_DECODE_STATUS_ERROR_CONCEALED;

/// nvcuda.dll and nvcuvid.dll; Err says which is missing.
pub fn load() -> Result<(), String> {
    cuda::load_nvdec()
}

/// `cuGetErrorName (code: cuGetErrorString)`.
pub fn error_text(r: CUresult) -> String {
    cuda::error_text(r)
}

/// Loads both DLLs and runs cuInit; Err is `cuInit: ...` or a load error.
pub fn init_driver() -> Result<(), String> {
    let a = cuda::load()?;
    cuda::load_nvcuvid()?;
    cuda::ok(unsafe { (a.cuInit)(0) }, "cuInit")
}

/// The CUDA device of `ordinal` (after [`init_driver`]); Err is `cuDeviceGet: ...`.
pub fn device(ordinal: u32) -> Result<CUdevice, String> {
    let mut dev = 0;
    cuda::ok(
        unsafe { (cuda::api().cuDeviceGet)(&mut dev, ordinal as i32) },
        "cuDeviceGet",
    )?;
    Ok(dev)
}

/// Which context [`probe`] asks the decoder caps in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeContext {
    /// The process's shared context (created if none exists).
    Shared,
    /// A spin-scheduled context of its own, destroyed right after (the camera's start check).
    Temporary,
}

/// The GPU's name, driver version and H.264 4:2:0 8-bit NVDEC caps; Err if NVDEC cannot decode.
pub fn probe(ordinal: u32, how: ProbeContext) -> Result<String, String> {
    cuda::load_nvdec()?;
    let a = cuda::api();
    let v = cuda::cuvid();
    unsafe {
        cuda::ok((a.cuInit)(0), "cuInit")?;
        let (mut drv, mut count) = (0, 0);
        (a.cuDriverGetVersion)(&mut drv);
        (a.cuDeviceGetCount)(&mut count);
        if ordinal as i32 >= count {
            return Err(format!(
                "GPU ordinal {ordinal} out of range ({count} CUDA devices)"
            ));
        }
        let mut dev = 0;
        (a.cuDeviceGet)(&mut dev, ordinal as i32);
        let mut name = [0 as c_char; 256];
        (a.cuDeviceGetName)(name.as_mut_ptr(), 256, dev);
        let name = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_string_lossy()
            .into_owned();
        let mut caps: CUVIDDECODECAPS = zeroed();
        caps.eCodecType = CUDA_VIDEO_CODEC_H264;
        caps.eChromaFormat = CUDA_VIDEO_CHROMA_420;
        let r = match how {
            ProbeContext::Shared => {
                let g = Gpu::acquire(&ContextOptions {
                    ordinal,
                    ..Default::default()
                })?;
                let r = {
                    let _cur = g.push();
                    (v.cuvidGetDecoderCaps)(&mut caps)
                };
                drop(g);
                r
            }
            ProbeContext::Temporary => {
                let mut ctx = std::ptr::null_mut();
                cuda::ok((a.cuCtxCreate)(&mut ctx, CU_CTX_SCHED_SPIN, dev), "cuCtxCreate")?;
                let r = (v.cuvidGetDecoderCaps)(&mut caps);
                (a.cuCtxDestroy)(ctx);
                r
            }
        };
        cuda::ok(r, "cuvidGetDecoderCaps")?;
        let report = format!(
            "{name}, CUDA driver API {}.{}, H.264 4:2:0 8-bit: bIsSupported={} nNumNVDECs={} nMaxWidth={} nMaxHeight={} nMaxMBCount={} nOutputFormatMask=0x{:X}{}",
            drv / 1000,
            (drv % 1000) / 10,
            caps.bIsSupported,
            caps.nNumNVDECs,
            caps.nMaxWidth,
            caps.nMaxHeight,
            caps.nMaxMBCount,
            caps.nOutputFormatMask,
            if caps.nOutputFormatMask & (1 << CUDA_VIDEO_SURFACE_NV12) != 0 {
                " (NV12 ok)"
            } else {
                " (NO NV12!)"
            }
        );
        if caps.bIsSupported == 0 {
            return Err("NVDEC does not support H.264 4:2:0 8-bit on this GPU".into());
        }
        Ok(report)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

impl Rect {
    fn r16(&self) -> Rect16 {
        Rect16 {
            left: self.l as i16,
            top: self.t as i16,
            right: self.r as i16,
            bottom: self.b as i16,
        }
    }
}

/// The sequence fields a decoder acts on (from the CUVID parser's CUVIDEOFORMAT or
/// h264-config's SequenceInfo).
#[derive(Clone, Copy, Default, Debug)]
pub struct SeqFormat {
    pub codec: i32,
    pub chroma_format: i32,
    pub bit_depth_luma_minus8: u8,
    pub min_num_decode_surfaces: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_area: Rect,
    pub full_range: bool,
    /// H.264 matrix_coefficients.
    pub matrix: u8,
}

impl SeqFormat {
    fn from_cuvid(f: &CUVIDEOFORMAT) -> SeqFormat {
        SeqFormat {
            codec: f.codec,
            chroma_format: f.chroma_format,
            bit_depth_luma_minus8: f.bit_depth_luma_minus8,
            min_num_decode_surfaces: f.min_num_decode_surfaces,
            coded_width: f.coded_width,
            coded_height: f.coded_height,
            display_area: Rect {
                l: f.display_area.left,
                t: f.display_area.top,
                r: f.display_area.right,
                b: f.display_area.bottom,
            },
            full_range: f.video_signal_description.full_range(),
            matrix: f.video_signal_description.matrix_coefficients,
        }
    }

    /// The format a decoder is pre-created with before the first SPS (H.264, 4:2:0, BT.709).
    pub fn precreate(w: u32, h: u32) -> SeqFormat {
        let mut f: CUVIDEOFORMAT = zeroed();
        f.codec = CUDA_VIDEO_CODEC_H264;
        f.chroma_format = CUDA_VIDEO_CHROMA_420;
        f.coded_width = (w + 15) & !15;
        f.coded_height = (h + 15) & !15;
        f.display_area.right = w as i32;
        f.display_area.bottom = h as i32;
        f.min_num_decode_surfaces = 4; // the real SPS corrects this
        f.video_signal_description.matrix_coefficients = 1;
        SeqFormat::from_cuvid(&f)
    }

    /// h264-config's sequence as the decoder sees it (the CUVID parser's fields).
    pub fn from_h264(q: &h264_config::SequenceInfo) -> SeqFormat {
        let mut f: CUVIDEOFORMAT = zeroed();
        f.codec = CUDA_VIDEO_CODEC_H264;
        f.frame_rate = FrameRate {
            numerator: q.frame_rate_num,
            denominator: q.frame_rate_den,
        };
        f.progressive_sequence = q.progressive_sequence as u8;
        f.bit_depth_luma_minus8 = q.bit_depth_luma_minus8;
        f.bit_depth_chroma_minus8 = q.bit_depth_chroma_minus8;
        f.min_num_decode_surfaces = q.min_num_decode_surfaces.min(255) as u8;
        f.coded_width = q.coded_width;
        f.coded_height = q.coded_height;
        f.display_area = Rect32 {
            left: q.display_left as i32,
            top: q.display_top as i32,
            right: q.display_right as i32,
            bottom: q.display_bottom as i32,
        };
        f.chroma_format = q.chroma_format_idc as i32;
        f.bitrate = q.bitrate;
        f.display_aspect_ratio = [q.dar_x as i32, q.dar_y as i32];
        f.video_signal_description = VideoSignalDescription {
            bits: (q.video_format & 7) | ((q.video_full_range_flag as u8) << 3),
            color_primaries: q.colour_primaries,
            transfer_characteristics: q.transfer_characteristics,
            matrix_coefficients: q.matrix_coefficients,
        };
        SeqFormat::from_cuvid(&f)
    }

    pub fn is_h264(&self) -> bool {
        self.codec == CODEC_H264
    }

    pub fn is_420_8bit(&self) -> bool {
        self.chroma_format == CUDA_VIDEO_CHROMA_420 && self.bit_depth_luma_minus8 == 0
    }
}

/// A picture ready for cuvidDecodePicture (from the CUVID parser or h264-config).
#[derive(Clone, Copy)]
pub struct Pic(*mut CUVIDPICPARAMS_HEAD);

impl Pic {
    /// A picture from [`raw`](Self::raw) of another `Pic`.
    #[inline]
    pub fn from_raw(p: *mut c_void) -> Pic {
        Pic(p as *mut CUVIDPICPARAMS_HEAD)
    }

    #[inline]
    pub fn raw(&self) -> *mut c_void {
        self.0 as *mut c_void
    }

    #[inline]
    pub fn idx(&self) -> i32 {
        unsafe { (*self.0).CurrPicIdx }
    }

    #[inline]
    pub fn intra(&self) -> bool {
        unsafe { (*self.0).intra_pic_flag != 0 }
    }
}

/// Picture parameters for h264-config's pictures, refilled for each one.
#[derive(Default)]
pub struct OwnPics(Box<crate::cuvid::CuvidPicParams>);

impl OwnPics {
    /// Fills from `p`; the result is valid until the next fill.
    #[inline]
    pub fn fill(&mut self, p: &h264_config::Picture<'_>) -> Pic {
        crate::cuvid::fill(&mut self.0, p);
        // cuvidDecodePicture takes a non-const pointer but only reads it
        Pic(&mut *self.0 as *mut crate::cuvid::CuvidPicParams as *mut CUVIDPICPARAMS_HEAD)
    }
}

/// What the CUVID parser calls back into: the decode front driving the [`Nvdec`].
pub trait ParserSink {
    /// The sequence callback; returns the decode surfaces wanted (0: stop).
    ///
    /// # Safety
    /// `this` is the pointer given to [`Nvdec::create_parser`]; the parser calls in on the
    /// thread that runs [`Nvdec::parse`].
    unsafe fn sequence(this: *mut Self, f: &SeqFormat) -> i32;
    /// A picture to decode; returns 0 to stop the parser.
    ///
    /// # Safety
    /// As for [`sequence`](Self::sequence).
    unsafe fn decode(this: *mut Self, pic: Pic) -> i32;
}

unsafe extern "system" fn on_sequence<S: ParserSink>(u: *mut c_void, f: *mut CUVIDEOFORMAT) -> i32 {
    unsafe { S::sequence(u as *mut S, &SeqFormat::from_cuvid(&*f)) }
}
unsafe extern "system" fn on_decode<S: ParserSink>(u: *mut c_void, p: *mut CUVIDPICPARAMS_HEAD) -> i32 {
    unsafe { S::decode(u as *mut S, Pic(p)) }
}
/// Display order == decode order (no B-frames).
unsafe extern "system" fn on_display(_: *mut c_void, _: *mut c_void) -> i32 {
    1
}

/// How the decoder is sized beyond the stream itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderOptions {
    /// Output surfaces (pictures mapped at once). The camera uses 2; the mirror 3, so picture N
    /// may still be copied while N+1 is mapped.
    pub output_surfaces: u32,
    /// Reserve max(coded width, height) in both directions, so a rotation is a reconfigure,
    /// not a teardown (mirror). False: no headroom, a larger format recreates (camera).
    pub square_max: bool,
}

/// What cuvidCreateDecoder settled on.
pub struct Created {
    pub num_surfaces: u32,
    pub max_w: u32,
    pub max_h: u32,
    pub target_w: u32,
    pub target_h: u32,
}

/// The decoder handle as one picture's map, status poll and unmap see it.
#[derive(Clone, Copy)]
pub struct Decoder(CUvideodecoder);

impl Decoder {
    /// Spins on cuvidGetDecodeStatus while the picture is in progress and `before_deadline`;
    /// returns the last decodeStatus.
    #[inline]
    pub fn wait_decode_status(self, pic_idx: i32, before_deadline: impl Fn() -> bool) -> i32 {
        let mut st: CUVIDGETDECODESTATUS = zeroed();
        let v = cuda::cuvid();
        while unsafe { (v.cuvidGetDecodeStatus)(self.0, pic_idx, &mut st) } == CUDA_SUCCESS
            && st.decodeStatus == CUVID_DECODE_STATUS_IN_PROGRESS
            && before_deadline()
        {
            std::hint::spin_loop();
        }
        st.decodeStatus
    }

    /// cuvidMapVideoFrame64 on `stream` (progressive): (result, device pointer, pitch).
    #[inline]
    pub fn map(self, pic_idx: i32, stream: *mut c_void) -> (CUresult, CUdeviceptr, u32) {
        let mut pp: CUVIDPROCPARAMS = zeroed();
        pp.progressive_frame = 1;
        pp.output_stream = stream;
        let mut dptr = 0u64;
        let mut pitch = 0u32;
        let r = unsafe {
            (cuda::cuvid().cuvidMapVideoFrame64)(self.0, pic_idx, &mut dptr, &mut pitch, &mut pp)
        };
        (r, dptr, pitch)
    }

    #[inline]
    pub fn unmap(self, dptr: CUdeviceptr) {
        unsafe { (cuda::cuvid().cuvidUnmapVideoFrame64)(self.0, dptr) };
    }
}

/// One NVDEC session. Thread ownership is by role (the decode thread creates, parses and
/// submits; the mapping thread maps); every field is atomic or set once.
#[derive(Default)]
pub struct Nvdec {
    gpu: OnceLock<Gpu>,
    ka: OnceLock<KeepaliveUser>,
    lock: AtomicPtr<c_void>,
    parser: AtomicPtr<c_void>,
    dec: AtomicPtr<c_void>,
}

unsafe impl Send for Nvdec {}
unsafe impl Sync for Nvdec {}

impl Nvdec {
    /// The shared context, null before [`attach`](Self::attach).
    #[inline]
    pub fn context(&self) -> CUcontext {
        self.gpu.get().map_or(std::ptr::null_mut(), |g| g.context())
    }

    #[inline]
    pub fn gpu(&self) -> Option<&Gpu> {
        self.gpu.get()
    }

    /// The context this session runs under (set once; a second call keeps the first).
    pub fn attach(&self, g: Gpu) -> &Gpu {
        self.gpu.get_or_init(|| g)
    }

    #[inline]
    pub fn keepalive(&self) -> Option<&KeepaliveUser> {
        self.ka.get()
    }

    pub fn set_keepalive(&self, k: KeepaliveUser) {
        let _ = self.ka.set(k);
    }

    #[inline]
    pub fn has_decoder(&self) -> bool {
        !self.dec.load(Ordering::Acquire).is_null()
    }

    #[inline]
    pub fn has_parser(&self) -> bool {
        !self.parser.load(Ordering::Relaxed).is_null()
    }

    /// The current decoder, for mapping on another thread.
    #[inline]
    pub fn decoder(&self) -> Decoder {
        Decoder(self.dec.load(Ordering::Acquire))
    }

    /// cuvidCtxLockCreate on `g`'s context (current on this thread); Err is
    /// `cuvidCtxLockCreate: ...`.
    pub fn create_lock(&self, g: &Gpu) -> Result<(), String> {
        let mut lock = std::ptr::null_mut();
        cuda::ok(
            unsafe { (cuda::cuvid().cuvidCtxLockCreate)(&mut lock, g.context()) },
            "cuvidCtxLockCreate",
        )?;
        self.lock.store(lock, Ordering::Relaxed);
        Ok(())
    }

    pub fn destroy_lock(&self) {
        let l = self.lock.swap(std::ptr::null_mut(), Ordering::Relaxed);
        if !l.is_null() {
            unsafe { (cuda::cuvid().cuvidCtxLockDestroy)(l) };
        }
    }

    /// A CUVID parser for `codec` calling back into `sink`, which must stay at its address for
    /// as long as the parser lives. Err is the error text of the failure.
    pub fn create_parser<S: ParserSink>(&self, codec: i32, sink: *mut S) -> Result<(), String> {
        let mut pp: CUVIDPARSERPARAMS = zeroed();
        pp.CodecType = codec;
        pp.ulMaxNumDecodeSurfaces = 1; // corrected by the sequence callback's return value
        pp.ulMaxDisplayDelay = 0; // mandatory: no reorder buffering
        pp.ulClockRate = 10_000_000;
        pp.ulErrorThreshold = 100;
        pp.pUserData = sink as *mut c_void;
        pp.pfnSequenceCallback = Some(on_sequence::<S>);
        pp.pfnDecodePicture = Some(on_decode::<S>);
        pp.pfnDisplayPicture = Some(on_display);
        let mut parser = std::ptr::null_mut();
        let r = unsafe { (cuda::cuvid().cuvidCreateVideoParser)(&mut parser, &mut pp) };
        if r == CUDA_SUCCESS {
            self.parser.store(parser, Ordering::Relaxed);
            Ok(())
        } else {
            Err(cuda::error_text(r))
        }
    }

    pub fn destroy_parser(&self) {
        let old = self.parser.swap(std::ptr::null_mut(), Ordering::Relaxed);
        if !old.is_null() {
            unsafe { (cuda::cuvid().cuvidDestroyVideoParser)(old) };
        }
    }

    pub fn destroy_decoder(&self) {
        let old = self.dec.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !old.is_null() {
            unsafe { (cuda::cuvid().cuvidDestroyDecoder)(old) };
        }
    }

    /// cuvidCreateDecoder for `f`, cropped to `src`, scaled to `target` (NV12, weave, preferring
    /// CUVID, `(min surfaces + 4).max(8)` decode surfaces). Err is the log line.
    pub fn create_decoder(
        &self,
        f: &SeqFormat,
        src: Rect,
        target: (u32, u32),
        o: &DecoderOptions,
    ) -> Result<Created, String> {
        let mut ci: CUVIDDECODECREATEINFO = zeroed();
        ci.CodecType = f.codec;
        ci.ChromaFormat = CUDA_VIDEO_CHROMA_420;
        ci.OutputFormat = CUDA_VIDEO_SURFACE_NV12;
        ci.bitDepthMinus8 = 0;
        ci.DeinterlaceMode = CUDA_VIDEO_DEINTERLACE_WEAVE;
        ci.ulNumOutputSurfaces = o.output_surfaces;
        ci.ulCreationFlags = CUDA_VIDEO_CREATE_PREFER_CUVID;
        // four spare surfaces for the consumer; sized to the stream (each one is real memory)
        ci.ulNumDecodeSurfaces = (f.min_num_decode_surfaces as u32 + 4).max(8);
        ci.vidLock = self.lock.load(Ordering::Relaxed);
        ci.ulIntraDecodeOnly = 0;
        ci.ulWidth = f.coded_width;
        ci.ulHeight = f.coded_height;
        if o.square_max {
            let m = f.coded_width.max(f.coded_height);
            ci.ulMaxWidth = m;
            ci.ulMaxHeight = m;
        } else {
            ci.ulMaxWidth = f.coded_width;
            ci.ulMaxHeight = f.coded_height;
        }
        ci.display_area = src.r16();
        ci.ulTargetWidth = target.0;
        ci.ulTargetHeight = target.1;
        let mut dec = std::ptr::null_mut();
        let r = unsafe { (cuda::cuvid().cuvidCreateDecoder)(&mut dec, &mut ci) };
        if r != CUDA_SUCCESS {
            return Err(format!(
                "cuvidCreateDecoder({}x{}, {} surfaces): {}",
                ci.ulWidth,
                ci.ulHeight,
                ci.ulNumDecodeSurfaces,
                cuda::error_text(r)
            ));
        }
        self.dec.store(dec, Ordering::Release);
        Ok(Created {
            num_surfaces: ci.ulNumDecodeSurfaces,
            max_w: ci.ulMaxWidth,
            max_h: ci.ulMaxHeight,
            target_w: ci.ulTargetWidth,
            target_h: ci.ulTargetHeight,
        })
    }

    /// cuvidReconfigureDecoder: coded size, source crop and output size of the same decoder.
    pub fn reconfigure(&self, f: &SeqFormat, target: (u32, u32), num_surfaces: u32, src: Rect) -> bool {
        let mut rc: CUVIDRECONFIGUREDECODERINFO = zeroed();
        rc.ulWidth = f.coded_width;
        rc.ulHeight = f.coded_height;
        rc.ulTargetWidth = target.0;
        rc.ulTargetHeight = target.1;
        rc.ulNumDecodeSurfaces = num_surfaces;
        rc.display_area = src.r16();
        let r = unsafe {
            (cuda::cuvid().cuvidReconfigureDecoder)(self.dec.load(Ordering::Acquire), &mut rc)
        };
        r == CUDA_SUCCESS
    }

    #[inline]
    pub fn decode_picture(&self, pic: Pic) -> CUresult {
        unsafe { (cuda::cuvid().cuvidDecodePicture)(self.dec.load(Ordering::Acquire), pic.0) }
    }

    /// cuvidParseVideoData of `n` bytes at `p`; `eop` ends the picture (timestamp `ts`).
    #[inline]
    pub fn parse(&self, p: *const u8, n: usize, eop: bool, ts: i64) -> CUresult {
        let mut pkt = CUVIDSOURCEDATAPACKET {
            flags: if eop {
                CUVID_PKT_ENDOFPICTURE | CUVID_PKT_TIMESTAMP
            } else {
                0
            },
            payload_size: n as u32,
            payload: p,
            timestamp: ts,
        };
        unsafe { (cuda::cuvid().cuvidParseVideoData)(self.parser.load(Ordering::Relaxed), &mut pkt) }
    }

    /// End of stream: the parser delivers what it holds. No-op without a parser.
    pub fn flush(&self) {
        let parser = self.parser.load(Ordering::Relaxed);
        if parser.is_null() {
            return;
        }
        let mut pkt = CUVIDSOURCEDATAPACKET {
            flags: CUVID_PKT_ENDOFSTREAM,
            payload_size: 0,
            payload: std::ptr::null(),
            timestamp: 0,
        };
        unsafe { (cuda::cuvid().cuvidParseVideoData)(parser, &mut pkt) };
    }

    /// Spins on cuvidGetDecodeStatus while the picture is in progress and `before_deadline`.
    #[inline]
    pub fn wait_decode_status(&self, pic_idx: i32, before_deadline: impl Fn() -> bool) -> i32 {
        self.decoder().wait_decode_status(pic_idx, before_deadline)
    }

    /// cuvidMapVideoFrame64 on `stream`: (result, device pointer, pitch).
    #[inline]
    pub fn map(&self, pic_idx: i32, stream: *mut c_void) -> (CUresult, CUdeviceptr, u32) {
        self.decoder().map(pic_idx, stream)
    }

    #[inline]
    pub fn unmap(&self, dptr: CUdeviceptr) {
        self.decoder().unmap(dptr)
    }

    /// Waits for the shared context to idle (the keepalive held off) and destroys parser and
    /// decoder, then runs `between` (the caller's own CUDA objects), then the context lock.
    /// Without a context nothing is done.
    pub fn teardown(&self, between: impl FnOnce()) {
        let Some(g) = self.gpu.get() else { return };
        let v = cuda::cuvid();
        // cuvidDestroyDecoder waits for the whole shared context to go idle
        let _quiet = g.quiesce();
        let cur = g.push();
        unsafe {
            let p = self.parser.load(Ordering::Relaxed);
            if !p.is_null() {
                (v.cuvidDestroyVideoParser)(p);
            }
            let d = self.dec.load(Ordering::Acquire);
            if !d.is_null() {
                (v.cuvidDestroyDecoder)(d);
            }
            between();
            let l = self.lock.load(Ordering::Relaxed);
            if !l.is_null() {
                (v.cuvidCtxLockDestroy)(l);
            }
        }
        drop(cur);
    }
}
