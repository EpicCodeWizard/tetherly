//! The mirror's side of the hardware decoder (`gpu::hw`): the state the decoder and presenter
//! share (the backend device and decode session, keepalive, surface ownership) and the front
//! fed by the backend's built-in parser or h264-config. The decoder front ([`HwHost`]) owns the
//! format, the sink and the Direct3D 11 path.

use crate::log::{Ev, EvSrc, hot_event};
use crate::qpc::{qpc, ticks_to_us};
use gpu::d3d11::d3d_decoder::MAX_SURFACES;
pub use gpu::hw::Codec;
use gpu::hw::{
    DecoderOptions, Device, HwDecoder, Keepalive, KeepaliveConfig, KeepaliveMode, ParserSink, Pic,
    SeqFormat, Status,
};
use gpu::surfaces::{SurfaceEvents, SurfaceGuard, Surfaces};
use gpu::video::*;
use gpu::DeviceOptions;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::ID3D11Fence;

/// Three output surfaces (picture N may still be copied while N+1 is mapped); a square size
/// reserve, so a rotation is a reconfigure, not a teardown.
const DECODER: DecoderOptions = DecoderOptions {
    output_surfaces: 3,
    square_max: true,
};

/// 100 us sleeps after the spins and yields for a surface the presenter maps; generation 0 is
/// "unguarded" in a [`PicItem`].
const GUARD: SurfaceGuard = SurfaceGuard {
    wait_sleep: std::time::Duration::from_micros(100),
    nonzero_gen: true,
};

pub struct GpuShared {
    pub ordinal: u32,
    /// The backend device; opened once this run needs it (on the D3D11 path for the keepalive
    /// or after a fallback).
    device: OnceLock<Arc<dyn Device>>,
    /// The decode session. Its decoder is replaced only after the presenter drained.
    hw: OnceLock<Box<dyn HwDecoder>>,
    ka: OnceLock<Box<dyn Keepalive>>,
    pub last_pic_qpc: AtomicU64,
    done_fence: OnceLock<SendFence>,
    pub stats: DecoderStats,
    /// D3D11 backend: the tag of the picture each array slice holds (0: none).
    pub surface_tag: [AtomicU64; MAX_SURFACES],
    d3d_fence: OnceLock<SendFence>,
    /// Decode surface owners; `consumer_alive`: the separate present thread is running (a
    /// surface it maps will be freed).
    pub surf: Surfaces,
}

unsafe impl Send for GpuShared {}
unsafe impl Sync for GpuShared {}

impl GpuShared {
    /// Opens nothing yet.
    pub fn create(ordinal: u32) -> Result<Arc<GpuShared>, String> {
        Ok(Arc::new(GpuShared {
            ordinal,
            device: OnceLock::new(),
            hw: OnceLock::new(),
            ka: OnceLock::new(),
            last_pic_qpc: AtomicU64::new(0),
            done_fence: OnceLock::new(),
            stats: DecoderStats::default(),
            surface_tag: std::array::from_fn(|_| AtomicU64::new(0)),
            d3d_fence: OnceLock::new(),
            surf: Surfaces::default(),
        }))
    }

    /// The backend device for `codec` (opened once; later calls return the first).
    pub fn open_device(&self, codec: Codec, o: &DeviceOptions) -> Result<&Arc<dyn Device>, String> {
        if let Some(d) = self.device.get() {
            return Ok(d);
        }
        let d = gpu::open(codec.job(), gpu::pref(), o)?;
        Ok(self.device.get_or_init(|| d))
    }

    #[inline]
    pub fn device(&self) -> Option<&Arc<dyn Device>> {
        self.device.get()
    }

    /// The decode session, once the hardware path is taken.
    #[inline]
    pub fn hw(&self) -> Option<&dyn HwDecoder> {
        self.hw.get().map(|b| &**b)
    }

    /// The adapter to present on: the device's, else the one it would open on, else the first.
    pub fn luid(&self) -> LUID {
        let v = self
            .device()
            .map(|d| d.luid())
            .filter(|&v| v != 0)
            .or_else(|| gpu::device_luid(gpu::Job::H264Decode, gpu::pref(), self.ordinal))
            .unwrap_or_else(|| {
                gpu::adapters()
                    .first()
                    .map_or(0, |a| a.luid.1 as u64 | (a.luid.0 as u32 as u64) << 32)
            });
        LUID {
            LowPart: v as u32,
            HighPart: (v >> 32) as i32,
        }
    }

    /// Frame-in-flight bracket for the yielding keepalive (decode to Present or drop).
    #[inline]
    pub fn frame_begin(&self) {
        if let Some(k) = self.ka.get() {
            k.frame_begin();
        }
    }

    #[inline]
    pub fn frame_end(&self) {
        if let Some(k) = self.ka.get() {
            k.frame_end();
        }
    }

    #[inline]
    pub fn note_picture(&self) {
        if let Some(k) = self.ka.get() {
            k.note_picture();
        }
    }

    /// The keepalive waits for this fence to reach `note_gpu_work`'s value before relaunching.
    pub fn set_gpu_done_fence(&self, f: ID3D11Fence) {
        if let Some(k) = self.ka.get() {
            k.set_done_fence(f.clone());
        }
        let _ = self.done_fence.set(SendFence(f));
    }

    #[inline]
    pub fn note_gpu_work(&self, v: u64) {
        if let Some(k) = self.ka.get() {
            k.note_gpu_work(v);
        }
    }

    pub fn d3d_fence(&self) -> Option<&ID3D11Fence> {
        self.d3d_fence.get().map(|f| &f.0)
    }

    /// The D3D11 decoder's fence, set once when the D3D11 path is taken.
    pub fn set_d3d_fence(&self, f: ID3D11Fence) {
        let _ = self.d3d_fence.set(SendFence(f));
    }

    /// Joins the process keepalive; on the D3D11 path this alone holds the shared device.
    pub fn start_keepalive(&self, mode: KeepaliveMode, o: &DeviceOptions) -> Result<String, String> {
        let dev = self.open_device(Codec::H264, o)?;
        let k = dev.keepalive(&KeepaliveConfig::new("screen-mirror", mode));
        if let Some(f) = self.done_fence.get() {
            k.set_done_fence(f.0.clone());
        }
        let status = dev.keepalive_status();
        let _ = self.ka.set(k);
        Ok(format!("GPU keepalive {} (shared; {status})", mode.name()))
    }

    pub fn stop_keepalive(&self) {
        if let Some(k) = self.ka.get() {
            k.leave();
        }
    }
}

impl SurfaceEvents for GpuShared {
    fn taken_back(&self, _generation: u32) {
        self.stats.surface_drops.fetch_add(1, Ordering::Relaxed);
    }
    fn waiting(&self) {
        self.stats.surface_waits.fetch_add(1, Ordering::Relaxed);
    }
}

/// The decoder front the hardware session reports to. Runs on the decoding thread, inside the
/// parse call.
pub trait HwHost {
    /// The current output format; the session updates it on (re)configuration.
    fn fmt(&mut self) -> &mut VideoFormat;
    fn has_sink(&self) -> bool;
    fn sink(&mut self) -> &mut dyn PictureSink;
    /// After every decode submit (also failed ones), with its result.
    fn after_decode(&mut self, r: Status, pic_idx: i32, intra: bool, tag: u64, surf_gen: u32);
}

/// Hardware decode choices of the run.
#[derive(Clone, Copy, Debug, Default)]
pub struct HwOptions {
    /// Scale to the on-screen size when that is smaller than the stream.
    pub resize: bool,
    /// Decode surface ownership check (off: the behaviour before the fix, a test hook).
    pub surface_guard: bool,
}

/// The hardware front and the built-in parser's sink. Boxed: the parser keeps a pointer to it.
pub struct HwFront {
    shared: Arc<GpuShared>,
    host: Option<*mut dyn HwHost>,
    opt: HwOptions,
    /// The parser's codec, set by [`ensure_hw`](Self::ensure_hw); sequences of another
    /// codec are refused.
    codec: Codec,
    max_w: u32,
    max_h: u32,
    /// The on-screen size (`resize`).
    pub fit: (u32, u32),
}

impl ParserSink for HwFront {
    fn sequence(&mut self, f: &SeqFormat) -> i32 {
        let host = unsafe { &mut *self.host.expect("decoder host not set") };
        self.handle_sequence(f, host)
    }
    fn decode(&mut self, pic: Pic) -> i32 {
        let host = unsafe { &mut *self.host.expect("decoder host not set") };
        self.handle_decode(pic, host)
    }
}

impl HwFront {
    pub fn new(shared: Arc<GpuShared>, opt: HwOptions) -> Box<HwFront> {
        Box::new(HwFront {
            shared,
            host: None,
            opt,
            codec: Codec::H264,
            max_w: 0,
            max_h: 0,
            fit: (0, 0),
        })
    }

    /// The front the parser's callbacks report to; must outlive every parse call.
    pub fn set_host(&mut self, host: *mut dyn HwHost) {
        self.host = Some(host);
    }

    #[inline]
    fn hw(&self) -> Option<&dyn HwDecoder> {
        self.shared.hw()
    }

    pub fn has_decoder(&self) -> bool {
        self.hw().is_some_and(|h| h.has_decoder())
    }

    /// Opens the device and creates the session with a parser for `codec` (once; a later call
    /// keeps the first codec).
    pub fn ensure_hw(&mut self, o: &DeviceOptions, codec: Codec) -> Result<(), String> {
        if self.shared.hw().is_some() {
            return Ok(());
        }
        self.codec = codec;
        let dev = self.shared.open_device(codec, o)?.clone();
        if dev.wait_mode() != o.wait {
            crate::info!(
                "{} device shared with another feature: its {:?} wait mode applies",
                dev.backend().name,
                dev.wait_mode()
            );
        }
        let hw = dev.decoder()?;
        let sink = self as *mut HwFront as *mut dyn ParserSink;
        hw.create_parser(codec, sink)
            .map_err(|e| format!("{} parser ({}): {e}", hw.device().backend().name, codec.name()))?;
        let _ = self.shared.hw.set(hw);
        Ok(())
    }

    pub fn precreate(&mut self, w: u32, h: u32, host: &mut dyn HwHost) -> Result<(), String> {
        let mut f = SeqFormat::precreate(w, h);
        f.codec = self.codec; // the sequence check would keep a decoder of another codec
        let Some(dev) = self.shared.device().cloned() else {
            return Ok(());
        };
        if self.hw().is_none() {
            return Ok(());
        }
        let _cur = dev.enter();
        if self.create_decoder(&f, host) {
            Ok(())
        } else {
            Err("decoder pre-creation failed".into())
        }
    }

    pub fn flush(&mut self) {
        if let Some(h) = self.hw() {
            h.flush();
        }
    }

    /// Output size; with --nvdec-resize the on-screen size when smaller.
    fn target_size(&self, w: u32, h: u32) -> (u32, u32) {
        let (fw, fh) = self.fit;
        if !self.opt.resize || fw == 0 || fh == 0 || w == 0 || h == 0 {
            return (w, h);
        }
        let s = (fw as f64 / w as f64).min(fh as f64 / h as f64);
        if s >= 1.0 {
            return (w, h);
        }
        let even = |x: f64| ((x.round() as u32 + 1) & !1).max(2);
        (even(w as f64 * s).min(w), even(h as f64 * s).min(h))
    }

    fn create_decoder(&mut self, f: &SeqFormat, host: &mut dyn HwHost) -> bool {
        let Some(hw) = self.shared.hw() else { return false };
        hw.destroy_decoder();
        let a = f.display_area;
        let w = (a.r - a.l) as u32;
        let h = (a.b - a.t) as u32;
        let (w, h) = self.target_size(w, h);
        let t0 = qpc();
        let ci = match hw.create_decoder(f, a, (w, h), &DECODER) {
            Ok(c) => c,
            Err(e) => {
                crate::error!("{e}");
                return false;
            }
        };
        let backend = hw.device().backend().name;
        self.max_w = ci.max_w;
        self.max_h = ci.max_h;
        let fmt = host.fmt();
        fmt.coded_w = f.coded_width;
        fmt.coded_h = f.coded_height;
        fmt.width = w;
        fmt.height = h;
        fmt.full_range = f.full_range;
        fmt.matrix = f.matrix;
        fmt.surfaces = ci.num_surfaces;
        fmt.generation += 1;
        fmt.d3d11 = false;
        fmt.crop_left = 0;
        fmt.crop_top = 0;
        let fmt = *fmt;
        crate::info!(
            "{backend} decoder: coded {}x{}, output {}x{} NV12 ({} range, matrix {}), {} surfaces ({:.1} ms)",
            fmt.coded_w,
            fmt.coded_h,
            w,
            h,
            if fmt.full_range { "full" } else { "limited" },
            fmt.matrix,
            fmt.surfaces,
            ticks_to_us((qpc() - t0) as i64) / 1000.0
        );
        if host.has_sink() {
            host.sink().on_format(&fmt, None);
        }
        true
    }

    /// The parser's sequence callback (H.264 or HEVC, the parser's codec), also called for
    /// h264-config's sequence changes.
    pub fn handle_sequence(&mut self, f: &SeqFormat, host: &mut dyn HwHost) -> i32 {
        self.shared.stats.sequences.fetch_add(1, Ordering::Relaxed);
        if f.codec != self.codec || !f.is_420_8bit() {
            crate::error!(
                "unsupported stream: codec {} chroma {} bit depth {}",
                f.codec.name(),
                f.chroma_format,
                8 + f.bit_depth_luma_minus8 as u32
            );
            return 0;
        }
        let Some(hw) = self.shared.hw() else { return 0 };
        let a = f.display_area;
        let w = (a.r - a.l) as u32;
        let h = (a.b - a.t) as u32;
        let (w, h) = self.target_size(w, h);
        let need = f.min_num_decode_surfaces as u32 + 4;
        let full = f.full_range;
        let matrix = f.matrix;
        let cur = *host.fmt();
        let same_color = cur.full_range == full && cur.matrix == matrix;
        let has_dec = hw.has_decoder();
        if has_dec
            && f.coded_width == cur.coded_w
            && f.coded_height == cur.coded_h
            && w == cur.width
            && h == cur.height
            && need <= cur.surfaces
            && same_color
        {
            return cur.surfaces as i32;
        }
        hot_event(EvSrc::Ingest, Ev::SequenceChange, w, h as u64);
        if has_dec
            && need <= cur.surfaces
            && f.coded_width <= self.max_w
            && f.coded_height <= self.max_h
        {
            let mut nf = cur;
            nf.coded_w = f.coded_width;
            nf.coded_h = f.coded_height;
            nf.width = w;
            nf.height = h;
            nf.full_range = full;
            nf.matrix = matrix;
            nf.generation += 1;
            host.sink().drain(); // the presenter must be done with every surface first
            if hw.reconfigure(f, (w, h), cur.surfaces, a) {
                *host.fmt() = nf;
                host.sink().on_format(&nf, None);
                crate::info!("decoder reconfigured: {w}x{h}");
                return nf.surfaces as i32;
            }
        }
        if has_dec {
            host.sink().drain();
        }
        if !self.create_decoder(f, host) {
            return 0;
        }
        host.fmt().surfaces as i32
    }

    /// h264-config's sequence change, through the parser's sequence path.
    pub fn handle_sequence_info(
        &mut self,
        q: &h264_config::params::SequenceInfo,
        host: &mut dyn HwHost,
    ) -> i32 {
        self.handle_sequence(&SeqFormat::from_h264(q), host)
    }

    fn handle_decode(&mut self, pic: Pic, host: &mut dyn HwHost) -> i32 {
        if !self.has_decoder() {
            return 0;
        }
        self.submit(pic, host);
        1
    }

    /// One h264-config picture to the hardware decoder.
    pub fn submit_picture(
        &mut self,
        pic: &h264_config::params::Picture<'_>,
        host: &mut dyn HwHost,
    ) -> Status {
        let Some(hw) = self.shared.hw() else { return Status::FAILED };
        let pp = hw.fill_h264(pic);
        self.submit(pp, host)
    }

    /// The one submit both parsers use: the surface must be the decoder's again first.
    fn submit(&mut self, pic: Pic, host: &mut dyn HwHost) -> Status {
        let (idx, intra) = (pic.idx(), pic.intra());
        let sh = &*self.shared;
        let Some(hw) = sh.hw() else { return Status::FAILED };
        let surf = if self.opt.surface_guard {
            sh.surf.get(idx)
        } else {
            None
        };
        if let Some(s) = surf {
            sh.surf.reclaim(s, &GUARD, sh);
        }
        let r = hw.decode_picture(pic);
        let mut generation = 0;
        if r.ok()
            && let Some(s) = surf
        {
            generation = Surfaces::mark_queued(s, &GUARD);
        }
        host.after_decode(r, idx, intra, 0, generation);
        r
    }

    fn parse_error(&self, r: Option<Status>) -> bool {
        self.shared
            .stats
            .parse_errors
            .fetch_add(1, Ordering::Relaxed);
        if let Some(r) = r {
            hot_event(EvSrc::Ingest, Ev::ParseError, r.code(), 0);
        }
        false
    }

    fn feed(&mut self, p: &[u8], eop: bool, ts: i64) -> bool {
        let Some(hw) = self.shared.hw().filter(|h| h.has_parser()) else {
            return self.parse_error(None);
        };
        let r = hw.parse(p, eop, ts);
        if !r.ok() {
            return self.parse_error(Some(r));
        }
        true
    }

    pub fn feed_params_parser(&mut self, p: &[u8]) -> bool {
        self.feed(p, false, 0)
    }

    /// `seq`: the frame's sequence number, passed as the packet timestamp.
    pub fn feed_picture_parser(&mut self, p: &[u8], seq: u64) -> bool {
        self.feed(p, true, seq as i64)
    }
}

impl Drop for HwFront {
    fn drop(&mut self) {
        // destroying the decoder waits for the whole shared device to go idle (quiesced inside)
        if let Some(h) = self.shared.hw() {
            h.teardown(&mut || {});
        }
    }
}
