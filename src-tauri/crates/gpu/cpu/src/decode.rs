//! Low-latency H.264 / HEVC decode on the CPU (static libavcodec through `ffshim.c`).
//!
//! One access unit in, its picture out of the same call when the stream has no reordering:
//! `AV_CODEC_FLAG_LOW_DELAY` and slice threads only (frame threads would hold `threads - 1`
//! pictures back). Output is I420 (8-bit 4:2:0 planar) in libavcodec's own pooled buffers.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;

#[repr(C)]
#[derive(Clone, Copy)]
struct RawFrame {
    data: [*const u8; 3],
    linesize: [i32; 3],
    width: i32,
    height: i32,
    format: i32,
    full_range: i32,
    matrix: i32,
    primaries: i32,
    transfer: i32,
    pts: i64,
    key: i32,
    decode_error: i32,
    av: *mut c_void,
}

impl Default for RawFrame {
    fn default() -> Self {
        RawFrame {
            data: [std::ptr::null(); 3],
            linesize: [0; 3],
            width: 0,
            height: 0,
            format: -1,
            full_range: 0,
            matrix: 2,
            primaries: 2,
            transfer: 2,
            pts: 0,
            key: 0,
            decode_error: 0,
            av: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
struct Ffd {
    _p: [u8; 0],
}

extern "C" {
    fn ffd_open(hevc: i32, threads: i32, flags: i32, extra: *const u8, extra_len: i32) -> *mut Ffd;
    fn ffd_send(d: *mut Ffd, data: *const u8, size: i32, pts: i64) -> i32;
    fn ffd_receive(d: *mut Ffd, o: *mut RawFrame) -> i32;
    fn ffd_frame_take(d: *mut Ffd, o: *mut RawFrame) -> i32;
    fn ffd_frame_free(av: *mut c_void);
    fn ffd_flush(d: *mut Ffd);
    fn ffd_delay(d: *mut Ffd) -> i32;
    fn ffd_close(d: *mut Ffd);
    fn ffd_version() -> u32;
}

const FFD_LOW_DELAY: i32 = 1;
const FFD_FAST: i32 = 2;
const FFD_FRAME_THREADS: i32 = 4;
const EAGAIN: i32 = -11;
// AVPixelFormat
const AV_PIX_FMT_YUV420P: i32 = 0;
const AV_PIX_FMT_YUVJ420P: i32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    /// HEVC Main (8-bit 4:2:0).
    Hevc,
}

#[derive(Clone, Copy, Debug)]
pub struct DecodeOptions {
    /// Slice threads; 0 = [`default_threads`] for the codec. Only multi-slice (H.264) or WPP/tile (HEVC)
    /// streams use more than one.
    pub threads: u32,
    /// `AV_CODEC_FLAG_LOW_DELAY`: never wait for reordering. Keep on.
    pub low_delay: bool,
    /// Frame threading (throughput mode, adds `threads - 1` frames of delay). Benchmarks only.
    pub frame_threads: bool,
    /// `AV_CODEC_FLAG2_FAST`. Benchmarks only: may break bit-exactness.
    pub fast: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions { threads: 0, low_delay: true, frame_threads: false, fast: false }
    }
}

/// Slice threads used when [`DecodeOptions::threads`] is 0 (measured on an i7-12650H, see
/// docs/API.md): the phone's H.264 has 4 slices per picture, so more threads idle; HEVC gains up
/// to 6. Never more than the logical CPUs.
pub fn default_threads(codec: Codec) -> u32 {
    let n = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4);
    n.min(if codec == Codec::Hevc { 6 } else { 4 }).max(1)
}

/// libavcodec version as `major.minor.micro`.
pub fn libavcodec_version() -> String {
    let v = unsafe { ffd_version() };
    format!("{}.{}.{}", v >> 16, (v >> 8) & 0xff, v & 0xff)
}

/// A picture's colour description (H.273 code points as the stream signals them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorInfo {
    pub full_range: bool,
    /// matrix_coefficients: 1 = BT.709, 5/6 = BT.601, 2 = unspecified.
    pub matrix: u8,
    pub primaries: u8,
    pub transfer: u8,
}

/// The planes of a decoded I420 picture, borrowed from the decoder.
#[derive(Clone, Copy, Debug)]
pub struct Planes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: usize,
    pub stride_u: usize,
    pub stride_v: usize,
    pub width: u32,
    pub height: u32,
}

impl Planes<'_> {
    /// Hash of the visible pixels (Y then U then V), for comparisons with other decoders.
    pub fn hash(&self) -> u64 {
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        let (w, ht) = (self.width as usize, self.height as usize);
        for r in 0..ht {
            h.feed(&self.y[r * self.stride_y..r * self.stride_y + w]);
        }
        let (cw, ch) = (w.div_ceil(2), ht.div_ceil(2));
        for r in 0..ch {
            h.feed(&self.u[r * self.stride_u..r * self.stride_u + cw]);
        }
        for r in 0..ch {
            h.feed(&self.v[r * self.stride_v..r * self.stride_v + cw]);
        }
        h.0
    }
}

struct Fnv(u64);
impl Fnv {
    fn feed(&mut self, b: &[u8]) {
        let mut c = b.chunks_exact(8);
        for x in &mut c {
            self.0 = (self.0 ^ u64::from_le_bytes(x.try_into().unwrap())).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(23);
        }
        for &x in c.remainder() {
            self.0 = (self.0 ^ x as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

fn planes_of(r: &RawFrame) -> Planes<'_> {
    let (w, h) = (r.width as usize, r.height as usize);
    let ch = h.div_ceil(2);
    let ls = |i: usize| r.linesize[i] as usize;
    // libavcodec planes cover at least (rows - 1) * stride + visible width bytes
    unsafe {
        Planes {
            y: std::slice::from_raw_parts(r.data[0], (h - 1) * ls(0) + w),
            u: std::slice::from_raw_parts(r.data[1], (ch - 1) * ls(1) + w.div_ceil(2)),
            v: std::slice::from_raw_parts(r.data[2], (ch - 1) * ls(2) + w.div_ceil(2)),
            stride_y: ls(0),
            stride_u: ls(1),
            stride_v: ls(2),
            width: w as u32,
            height: h as u32,
        }
    }
}

fn color_of(r: &RawFrame) -> ColorInfo {
    ColorInfo {
        full_range: r.full_range != 0 || r.format == AV_PIX_FMT_YUVJ420P,
        matrix: r.matrix as u8,
        primaries: r.primaries as u8,
        transfer: r.transfer as u8,
    }
}

/// A decoded picture borrowed from the [`Decoder`] until its next call.
pub struct Frame<'a> {
    raw: RawFrame,
    dec: *mut Ffd,
    _d: PhantomData<&'a mut Decoder>,
}

impl<'a> Frame<'a> {
    pub fn planes(&self) -> Planes<'_> {
        planes_of(&self.raw)
    }
    pub fn color(&self) -> ColorInfo {
        color_of(&self.raw)
    }
    pub fn pts(&self) -> i64 {
        self.raw.pts
    }
    pub fn key(&self) -> bool {
        self.raw.key != 0
    }
    /// Concealed errors in this picture.
    pub fn corrupt(&self) -> bool {
        self.raw.decode_error != 0
    }
    /// Keeps the picture past the next decode call (a reference to the pooled buffer, no copy),
    /// for handing to another thread.
    pub fn take(self) -> OwnedFrame {
        let mut r = RawFrame::default();
        let ok = unsafe { ffd_frame_take(self.dec, &mut r) } == 0;
        assert!(ok, "out of memory taking a frame");
        OwnedFrame { raw: r, av: NonNull::new(r.av).expect("frame") }
    }
}

/// A decoded picture that owns its (pooled, refcounted) buffers.
pub struct OwnedFrame {
    raw: RawFrame,
    av: NonNull<c_void>,
}

// AVFrame buffers are refcounted with atomics; nothing here is tied to the decoding thread.
unsafe impl Send for OwnedFrame {}
unsafe impl Sync for OwnedFrame {}

impl OwnedFrame {
    pub fn planes(&self) -> Planes<'_> {
        planes_of(&self.raw)
    }
    pub fn color(&self) -> ColorInfo {
        color_of(&self.raw)
    }
    pub fn pts(&self) -> i64 {
        self.raw.pts
    }
}

impl Drop for OwnedFrame {
    fn drop(&mut self) {
        unsafe { ffd_frame_free(self.av.as_ptr()) };
    }
}

pub struct Decoder {
    d: NonNull<Ffd>,
    codec: Codec,
    threads: u32,
    dropped: u32,
}

unsafe impl Send for Decoder {}

impl Decoder {
    /// Annex B input (start codes, parameter sets in band).
    pub fn new(codec: Codec, opt: DecodeOptions) -> Result<Decoder, String> {
        Self::with_extradata(codec, opt, &[])
    }

    /// Length-prefixed input described by an avcC / hvcC record (`extradata`), or Annex B when
    /// it is empty.
    pub fn with_extradata(codec: Codec, opt: DecodeOptions, extradata: &[u8]) -> Result<Decoder, String> {
        let threads = if opt.threads == 0 { default_threads(codec) } else { opt.threads };
        let flags = (if opt.low_delay { FFD_LOW_DELAY } else { 0 })
            | (if opt.fast { FFD_FAST } else { 0 })
            | (if opt.frame_threads { FFD_FRAME_THREADS } else { 0 });
        let p = unsafe {
            ffd_open(
                (codec == Codec::Hevc) as i32,
                threads as i32,
                flags,
                extradata.as_ptr(),
                extradata.len() as i32,
            )
        };
        let d = NonNull::new(p).ok_or_else(|| format!("libavcodec could not open the {codec:?} decoder"))?;
        Ok(Decoder { d, codec, threads, dropped: 0 })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn threads(&self) -> u32 {
        self.threads
    }

    /// Pictures the decoder holds back for reordering (0 for the phone's streams).
    pub fn delay(&self) -> u32 {
        unsafe { ffd_delay(self.d.as_ptr()) as u32 }
    }

    /// Decodes one access unit and returns its picture when it is ready (in the same call for
    /// streams without reordering). `Err` on a hard error; the decoder recovers at the next
    /// IDR, and concealed pictures come back with [`Frame::corrupt`].
    pub fn decode(&mut self, au: &[u8], pts: i64) -> Result<Option<Frame<'_>>, String> {
        let d = self.d.as_ptr();
        let mut r = unsafe { ffd_send(d, au.as_ptr(), au.len() as i32, pts) };
        if r == EAGAIN {
            // a picture the caller never collected blocks input: drop it (frame threads only)
            let mut raw = RawFrame::default();
            unsafe { ffd_receive(d, &mut raw) };
            self.dropped += 1;
            r = unsafe { ffd_send(d, au.as_ptr(), au.len() as i32, pts) };
        }
        if r < 0 {
            return Err(format!("avcodec_send_packet: {r}"));
        }
        self.receive()
    }

    /// A picture still queued (frame threads, reordering streams, end of stream after
    /// [`Decoder::finish`]).
    pub fn receive(&mut self) -> Result<Option<Frame<'_>>, String> {
        let d = self.d.as_ptr();
        let mut raw = RawFrame::default();
        match unsafe { ffd_receive(d, &mut raw) } {
            0 if is_i420(&raw) => Ok(Some(Frame { raw, dec: d, _d: PhantomData })),
            0 => Err(format!("unsupported pixel format {} (8-bit 4:2:0 only)", raw.format)),
            1 | 2 => Ok(None),
            e => Err(format!("avcodec_receive_frame: {e}")),
        }
    }

    /// End of stream: queued pictures then come out of [`Decoder::receive`].
    pub fn finish(&mut self) {
        unsafe { ffd_send(self.d.as_ptr(), std::ptr::null(), 0, 0) };
    }

    /// Forget all references (after a stream discontinuity).
    pub fn flush(&mut self) {
        unsafe { ffd_flush(self.d.as_ptr()) };
    }

    /// Pictures dropped because they were not collected before the next AU.
    pub fn dropped(&self) -> u32 {
        self.dropped
    }
}
fn is_i420(r: &RawFrame) -> bool {
    r.format == AV_PIX_FMT_YUV420P || r.format == AV_PIX_FMT_YUVJ420P
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ffd_close(self.d.as_ptr()) };
    }
}
