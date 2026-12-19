//! Hardware decode (own H.264 parser or the backend's built-in one) and the mapper: wait, map,
//! DMA, publish. Every device call goes through the `gpu` crate: `gpu::hw::HwDecoder` (decode)
//! and `gpu::hw::HostCopy` (DMA), on the device `gpu::open` picks.

use crate::arena::Arena;
use crate::frame_types::*;
use crate::log::{Ev, EvSource, hot_event};
use crate::options::{CopyMode, GpuWait, Keepalive, Options};
use crate::precise_sleep::PreciseSleeper;
use crate::publisher::{Publisher, Region};
use crate::spsc::SpscRing;
use crate::tuning;
use camera_ipc::{self as ipc, qpc};
use gpu::hw::{
    Codec, DecoderOptions, DevPtr, Device, HostCopy, HwDecoder, Keepalive as HwKeepalive, KeepaliveConfig,
    KeepaliveMode, ParserSink, Pic, Rect, SeqFormat, Status,
};
use gpu::surfaces::{SURF_FREE, SURF_MAPPING, SURF_QUEUED, SurfaceEvents, SurfaceGuard, Surfaces};
use gpu::{DeviceOptions, Job, WaitMode};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub struct DecoderStats {
    pub decoded: AtomicU64,
    pub published: AtomicU64,
    pub parse_errors: AtomicU64,
    pub decode_errors: AtomicU64,
    pub map_errors: AtomicU64,
    pub status_errors: AtomicU64,
    pub own_parser_with_starts: AtomicU64,
    pub mf_gpu_frames: AtomicU64,
    pub mf_readback_skipped: AtomicU64,
    pub mf_gpu_busy: AtomicU64,
    pub pic_ring_drops: AtomicU64,
    pub stale_skipped: AtomicU64,
    pub sequence_callbacks: AtomicU64,
    pub own_parser_pictures: AtomicU64,
    /// 1 once the own H.264 parser refused an AU and the session moved to the CUVID parser.
    pub own_parser_fallbacks: AtomicU64,
    /// Pictures dropped because the decoder needed their surface before the mapper took them.
    pub surface_drops: AtomicU64,
    pub surface_waits: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub surface_height: AtomicU32,
    pub pitch: AtomicU32,
    pub native_width: AtomicU32,
    pub native_height: AtomicU32,
    pub decode_surfaces: AtomicU32,
}

#[derive(Default)]
struct RecentMin {
    v: [u64; 32],
    n: u32,
}

impl RecentMin {
    fn add(&mut self, d: u64) {
        self.v[(self.n & 31) as usize] = d;
        self.n = self.n.wrapping_add(1);
    }
    fn min(&self) -> u64 {
        let k = self.n.min(32) as usize;
        let mut m = 0u64;
        for &x in &self.v[..k] {
            if m == 0 || x < m {
                m = x;
            }
        }
        if k >= 4 { m } else { 0 }
    }
}

/// Two output surfaces; no size headroom: a larger format recreates the decoder.
const DECODER: DecoderOptions = DecoderOptions {
    output_surfaces: 2,
    square_max: false,
};

/// Never decode into a surface the mapper holds; 200 us sleeps after the spins and yields.
const GUARD: SurfaceGuard = SurfaceGuard {
    wait_sleep: std::time::Duration::from_micros(200),
    nonzero_gen: false,
};

/// Age (QPC ticks, decode submit to drop) of each picture the mapper found taken back.
pub type DropRing = SpscRing<u64, 1024>;

struct DecodeState {
    codec: Codec,
    coded_w: u32,
    coded_h: u32,
    max_w: u32,
    max_h: u32,
    src_rect: Rect,
    num_surfaces: u32,
    cur: FrameTiming,
    au_hash: u64,
}

struct MapState {
    decode_dur: RecentMin,
    dma_dur: RecentMin,
    sleeper: PreciseSleeper,
    staging_seq: u64,
    dumped: u32,
    gpu: crate::mf_gpu::MfGpu,
}

pub struct Decoder {
    opt: Options,
    arena: *const Arena,
    aus: *const AuRing,
    params: *const ParamRing,
    timing: *const TimingRing,
    publ: *const Publisher,

    dev: OnceLock<Arc<dyn Device>>,
    nv: OnceLock<Box<dyn HwDecoder>>,
    rb: OnceLock<Box<dyn HostCopy>>,
    ka: OnceLock<Box<dyn HwKeepalive>>,
    /// The parser's callbacks land here (its address is the parser's user data).
    psink: UnsafeCell<CamSink>,

    // written by the decode side, read by the mapper after a picture of that sequence
    disp_w: AtomicU32,
    disp_h: AtomicU32,
    full_range: AtomicBool,

    ds: UnsafeCell<DecodeState>,
    ms: UnsafeCell<MapState>,
    pics: Box<PicRing>,
    pics_pushed: AtomicU64,
    pics_mapped: AtomicU64,
    /// Owner word per decode surface; `consumer_alive`: the mapper loop is running.
    surf: Surfaces,
    pub drops: Box<DropRing>,
    aus_seen: AtomicU64,
    gpu_stuck: AtomicBool,
    last_au_qpc: AtomicU64,
    stats: DecoderStats,
    /// The decoder's codec: 0 H.264, 1 HEVC.
    dec_codec: AtomicU8,
    h264: UnsafeCell<Option<Box<h264_config::Parser>>>,
    pub want_idr: AtomicBool,
    frame_hashes: Option<std::sync::Mutex<Vec<(u64, u64, u64)>>>,
}

// Thread ownership is by role (see DecodeState/MapState); shared fields are atomics.
unsafe impl Send for Decoder {}
unsafe impl Sync for Decoder {}

impl Decoder {
    /// # Safety
    /// The rings, arena and publisher must outlive the decoder.
    pub unsafe fn new(
        o: &Options,
        arena: *const Arena,
        aus: *const AuRing,
        params: *const ParamRing,
        timing: *const TimingRing,
        publ: *const Publisher,
    ) -> Box<Decoder> {
        Box::new(Decoder {
            opt: o.clone(),
            arena,
            aus,
            params,
            timing,
            publ,
            dev: OnceLock::new(),
            nv: OnceLock::new(),
            rb: OnceLock::new(),
            ka: OnceLock::new(),
            psink: UnsafeCell::new(CamSink(std::ptr::null())),
            disp_w: AtomicU32::new(0),
            disp_h: AtomicU32::new(0),
            full_range: AtomicBool::new(false),
            ds: UnsafeCell::new(DecodeState {
                codec: Codec::H264,
                coded_w: 0,
                coded_h: 0,
                max_w: 0,
                max_h: 0,
                src_rect: Rect::default(),
                num_surfaces: 0,
                cur: FrameTiming::default(),
                au_hash: 0,
            }),
            ms: UnsafeCell::new(MapState {
                decode_dur: RecentMin::default(),
                dma_dur: RecentMin::default(),
                sleeper: PreciseSleeper::new(),
                staging_seq: u64::MAX,
                dumped: 0,
                gpu: Default::default(),
            }),
            pics: PicRing::boxed(),
            pics_pushed: AtomicU64::new(0),
            pics_mapped: AtomicU64::new(0),
            surf: Surfaces::default(),
            drops: DropRing::boxed(),
            aus_seen: AtomicU64::new(0),
            gpu_stuck: AtomicBool::new(false),
            last_au_qpc: AtomicU64::new(0),
            stats: DecoderStats::default(),
            dec_codec: AtomicU8::new(0),
            h264: UnsafeCell::new(
                o.own_h264_parser
                    .then(|| Box::new(h264_config::Parser::new())),
            ),
            want_idr: AtomicBool::new(false),
            frame_hashes: o
                .hash_frames
                .then(|| std::sync::Mutex::new(Vec::with_capacity(4096))),
        })
    }

    #[allow(clippy::mut_from_ref)]
    fn dstate(&self) -> &mut DecodeState {
        unsafe { &mut *self.ds.get() }
    }
    #[allow(clippy::mut_from_ref)]
    fn mstate(&self) -> &mut MapState {
        unsafe { &mut *self.ms.get() }
    }
    fn aus(&self) -> &AuRing {
        unsafe { &*self.aus }
    }
    fn publ(&self) -> &Publisher {
        unsafe { &*self.publ }
    }

    pub fn frame_hashes(&self) -> Vec<(u64, u64)> {
        self.frame_records()
            .into_iter()
            .map(|(s, _, h)| (s, h))
            .collect()
    }

    pub fn frame_records(&self) -> Vec<(u64, u64, u64)> {
        self.frame_hashes
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default()
    }

    pub fn backlog(&self) -> u64 {
        self.pics_pushed
            .load(Relaxed)
            .saturating_sub(self.pics_mapped.load(Ordering::Acquire))
    }

    pub fn stats(&self) -> &DecoderStats {
        &self.stats
    }
    /// The hardware device, once [`init`](Self::init) opened it.
    pub fn device(&self) -> Option<&Arc<dyn Device>> {
        self.dev.get()
    }

    /// The decode session (after a successful init).
    #[inline]
    fn nv(&self) -> &dyn HwDecoder {
        &**self.nv.get().expect("decoder used before init")
    }

    #[inline]
    fn rb(&self) -> &dyn HostCopy {
        &**self.rb.get().expect("readback used before init")
    }

    fn has_decoder(&self) -> bool {
        self.nv.get().is_some_and(|n| n.has_decoder())
    }

    /// The parser sink, pointing at this decoder (boxed, so the address is stable).
    fn sink_ptr(&self) -> *mut dyn ParserSink {
        let s = unsafe { &mut *self.psink.get() };
        s.0 = self;
        s as *mut CamSink as *mut dyn ParserSink
    }

    fn codec_of(&self) -> Codec {
        if self.dec_codec.load(Relaxed) == 1 { Codec::Hevc } else { Codec::H264 }
    }

    pub fn bind_thread(&self) {
        if let Some(g) = self.dev.get() {
            g.make_current();
        }
    }

    /// Joins the shared GPU keepalive (not with `--keepalive off`); clocks held near AUs only.
    pub fn start_keepalive(&self) -> String {
        let mode = match self.opt.keepalive {
            Keepalive::Off => return "GPU keepalive off".into(),
            Keepalive::Kernel => KeepaliveMode::Kernel,
            Keepalive::Memset => KeepaliveMode::Memset,
        };
        let Some(g) = self.dev.get() else {
            return "GPU keepalive: no device".into();
        };
        let k = g.keepalive(&KeepaliveConfig {
            warm_before_first_picture: false,
            ..KeepaliveConfig::new("camera", mode)
        });
        let _ = self.ka.set(k);
        format!(
            "GPU keepalive {} (shared; {})",
            mode.name(),
            g.keepalive_status()
        )
    }

    pub fn stop_keepalive(&self) {
        if let Some(k) = self.ka.get() {
            k.leave();
        }
    }
    pub fn gpu_stuck(&self) -> bool {
        self.gpu_stuck.load(Relaxed)
    }

    pub fn h264_parser_name(&self) -> &'static str {
        if self.codec_of() == Codec::Hevc {
            "built-in parser (HEVC stream)"
        } else if self.stats.own_parser_fallbacks.load(Relaxed) != 0 {
            "built-in parser (own parser refused the stream)"
        } else if self.opt.own_h264_parser {
            "own parser (h264-params) straight to the hardware decoder"
        } else {
            "built-in parser (--h264-parser cuvid)"
        }
    }

    pub fn copy_path_name(&self) -> &'static str {
        let reg = self.publ().host_register_works() || self.opt.host_register;
        match (self.opt.copy_mode, reg) {
            (CopyMode::Linear, true) => "one linear DMA straight into the registered IPC slot",
            (CopyMode::Linear, false) => "linear DMA into pinned staging + memcpy",
            (_, true) => "two 2D DMAs (Y, UV) straight into the registered IPC slot",
            (_, false) => "two 2D DMAs into pinned staging + memcpy",
        }
    }

    /// Device, session, readback queue, events and parser; the device is left uncurrent
    /// (threads make it current).
    pub fn init(&self) -> Result<(), String> {
        tuning::mem_checkpoint("decoder init start");
        // blocking sync: GPU waits sleep; the mapper times its own hot waits
        let wait = if self.opt.gpu_wait == GpuWait::Spin {
            WaitMode::Spin
        } else {
            WaitMode::BlockingSync
        };
        // host readback: with no vendor backend and no CPU allowed, Direct3D 11 video decodes
        let g = gpu::open_host(
            Job::H264Decode,
            gpu::pref(),
            &DeviceOptions { ordinal: self.opt.gpu_ordinal, wait },
        )?;
        if g.wait_mode() != wait {
            info!(
                "{} device shared with another feature: its {:?} wait mode applies",
                g.backend().name,
                g.wait_mode()
            );
        }
        let g = self.dev.get_or_init(|| g).clone();
        tuning::mem_checkpoint("after device open");
        if g.backend().kind == gpu::Kind::Cpu {
            // a host-memory decoder parses whole access units itself
            unsafe { *self.h264.get() = None };
            info!("decoding on the CPU ({})", g.backend().name);
        }
        let _cur = g.enter();
        let _ = self.nv.set(g.clone().decoder()?);
        let _ = self.rb.set(g.clone().host_copy()?);
        self.nv()
            .create_parser(self.dstate().codec, self.sink_ptr())
            .map_err(|e| format!("{} parser: {e}", g.backend().name))?;
        tuning::mem_checkpoint("after parser create");
        Ok(())
    }

    pub fn precreate(&self, w: u32, h: u32) -> Result<(), String> {
        let f = SeqFormat::precreate(w, h);
        let Some(g) = self.dev.get() else {
            return Err("decoder pre-creation: no device".into());
        };
        let _cur = g.enter();
        if self.create_decoder(&f) {
            Ok(())
        } else {
            Err("decoder pre-creation failed".into())
        }
    }

    fn crop_for(&self, f: &SeqFormat) -> Rect {
        let mut r = f.display_area;
        let (dw, dh) = (
            self.disp_w.load(Relaxed) as i64,
            self.disp_h.load(Relaxed) as i64,
        );
        if dw == 0 || dh == 0 {
            return r;
        }
        let sw = (r.r - r.l) as i64;
        let sh = (r.b - r.t) as i64;
        if sw * dh > sh * dw {
            let w = ((sh * dw / dh) & !1) as i32;
            r.l += (((sw - w as i64) / 2) & !1) as i32;
            r.r = r.l + w;
        } else if sw * dh < sh * dw {
            let h = ((sw * dh / dw) & !1) as i32;
            r.t += (((sh - h as i64) / 2) & !1) as i32;
            r.b = r.t + h;
        }
        r
    }

    fn create_decoder(&self, f: &SeqFormat) -> bool {
        self.nv().destroy_decoder();
        let native_w = (f.display_area.r - f.display_area.l) as u32;
        let native_h = (f.display_area.b - f.display_area.t) as u32;
        let (dw, dh) = (self.disp_w.load(Relaxed), self.disp_h.load(Relaxed));
        let locked = dw != 0 && dh != 0;
        let src = self.crop_for(f);
        let target = if locked { (dw, dh) } else { (native_w, native_h) };
        let t0 = qpc::now();
        let ci = match self.nv().create_decoder(f, src, target, &DECODER) {
            Ok(c) => c,
            Err(e) => {
                error!("{e}");
                return false;
            }
        };
        let s = self.dstate();
        s.coded_w = f.coded_width;
        s.coded_h = f.coded_height;
        s.max_w = ci.max_w;
        s.max_h = ci.max_h;
        s.src_rect = src;
        s.num_surfaces = ci.num_surfaces;
        self.disp_w.store(ci.target_w, Relaxed);
        self.disp_h.store(ci.target_h, Relaxed);
        self.full_range.store(f.full_range, Relaxed);
        self.stats.width.store(ci.target_w, Relaxed);
        self.stats.height.store(ci.target_h, Relaxed);
        self.stats.surface_height.store(ci.target_h, Relaxed);
        self.stats.native_width.store(native_w, Relaxed);
        self.stats.native_height.store(native_h, Relaxed);
        self.stats.decode_surfaces.store(s.num_surfaces, Relaxed);
        tuning::mem_checkpoint("after decoder create");
        self.dec_codec.store((f.codec == Codec::Hevc) as u8, Relaxed);
        info!(
            "{} {} decoder created: coded {}x{}, output {}x{} NV12, {} decode surfaces, max {}x{} ({:.1} ms)",
            self.nv().device().backend().name,
            f.codec.name(),
            s.coded_w,
            s.coded_h,
            ci.target_w,
            ci.target_h,
            s.num_surfaces,
            s.max_w,
            s.max_h,
            qpc::ticks_to_us((qpc::now() - t0) as i64) / 1000.0
        );
        true
    }

    fn switch_codec(&self, codec: Codec) {
        self.nv().destroy_parser();
        self.dstate().codec = codec;
        if codec == Codec::H264
            && let Some(own) = unsafe { &mut *self.h264.get() }
        {
            own.reset();
        }
        match self.nv().create_parser(codec, self.sink_ptr()) {
            Ok(()) => info!("decoder: stream is {} now; new parser", codec.name()),
            Err(e) => error!("decoder: cannot create the {} parser: {}", codec.name(), e),
        }
    }

    fn handle_sequence(&self, f: &SeqFormat) -> i32 {
        self.stats.sequence_callbacks.fetch_add(1, Relaxed);
        if !f.is_420_8bit() {
            error!(
                "unsupported stream: codec {} chroma {} bit depth {}",
                f.codec.name(),
                f.chroma_format,
                8 + f.bit_depth_luma_minus8 as u32
            );
            return 0;
        }
        let dw = (f.display_area.r - f.display_area.l) as u32;
        let dh = (f.display_area.b - f.display_area.t) as u32;
        let need = f.min_num_decode_surfaces as u32 + 4;
        let src = self.crop_for(f);
        let has_dec = self.has_decoder();
        let codec_changed = self.codec_of() != f.codec;
        {
            let s = self.dstate();
            if has_dec
                && !codec_changed
                && f.coded_width == s.coded_w
                && f.coded_height == s.coded_h
                && src == s.src_rect
                && need <= s.num_surfaces
            {
                return s.num_surfaces as i32;
            }
        }
        hot_event(EvSource::Decode, Ev::SequenceChange, dw, dh as u64);
        if has_dec {
            self.drain_mapper();
        }
        self.stats.native_width.store(dw, Relaxed);
        self.stats.native_height.store(dh, Relaxed);
        let s = self.dstate();
        if has_dec
            && !codec_changed
            && need <= s.num_surfaces
            && f.coded_width <= s.max_w
            && f.coded_height <= s.max_h
        {
            // the output size stays locked; only the coded size and the source crop change
            let target = (self.disp_w.load(Relaxed), self.disp_h.load(Relaxed));
            if self.nv().reconfigure(f, target, s.num_surfaces, src) {
                s.coded_w = f.coded_width;
                s.coded_h = f.coded_height;
                s.src_rect = src;
                return s.num_surfaces as i32;
            }
        }
        if !self.create_decoder(f) {
            return 0;
        }
        self.dstate().num_surfaces as i32
    }

    fn surface(&self, idx: i32) -> Option<&AtomicU32> {
        if self.opt.test_no_surface_guard {
            None
        } else {
            self.surf.get(idx)
        }
    }

    /// Decode side: takes back a picture queued in `s`, or waits while the mapper maps it.
    #[inline]
    fn reclaim_surface(&self, s: &AtomicU32) {
        self.surf.reclaim(s, &GUARD, self);
    }

    fn handle_decode(&self, pp: Pic) -> i32 {
        if !self.has_decoder() {
            return 0;
        }
        let surf = self.surface(pp.idx());
        if let Some(s) = surf {
            self.reclaim_surface(s);
        }
        let r = self.nv().decode_picture(pp);
        let mut it = PicItem {
            pic_idx: pp.idx(),
            // another AU already waits (a burst after a stall): stale, but decoded as a reference
            stale: (self.opt.catch_up && !self.aus().empty_approx()) as u32,
            surf_gen: 0,
            au_hash: self.dstate().au_hash,
            t: self.dstate().cur,
        };
        it.t.t_decode_submit = qpc::now();
        if !r.ok() {
            self.stats.decode_errors.fetch_add(1, Relaxed);
            hot_event(EvSource::Decode, Ev::DecodeError, r.code(), 0);
            return 1;
        }
        self.stats.decoded.fetch_add(1, Relaxed);
        if let Some(s) = surf {
            it.surf_gen = Surfaces::mark_queued(s, &GUARD);
        }
        if !self.pics.push(it) {
            if let Some(s) = surf {
                s.store(it.surf_gen << 2 | SURF_FREE, Ordering::Release);
            }
            self.stats.pic_ring_drops.fetch_add(1, Relaxed);
            hot_event(EvSource::Decode, Ev::PicRingFull, 0, 0);
        } else {
            self.pics_pushed.fetch_add(1, Relaxed);
            if !self.opt.spin_stages {
                self.pics.notify();
            }
        }
        1
    }

    fn drain_mapper(&self) {
        let want = self.pics_pushed.load(Relaxed);
        let end = qpc::now() + qpc::us_to_ticks(500_000.0) as u64;
        while self.pics_mapped.load(Ordering::Acquire) < want {
            if qpc::now() > end {
                warn!("format change: mapper did not drain within 500 ms; reconfiguring anyway");
                return;
            }
            unsafe { windows::Win32::System::Threading::Sleep(0) };
        }
    }

    pub fn decode_buffer(&self, data: &[u8], eop: bool) -> bool {
        let r = self.nv().parse(data, eop, self.dstate().cur.seq as i64);
        if !r.ok() {
            self.stats.parse_errors.fetch_add(1, Relaxed);
            hot_event(EvSource::Decode, Ev::ParseError, r.code(), 0);
            return false;
        }
        true
    }

    fn process_au(&self, au: &mut AuItem) {
        if self.opt.test_decode_delay_us != 0 {
            std::thread::sleep(std::time::Duration::from_micros(
                self.opt.test_decode_delay_us as u64,
            ));
        }
        if self.opt.test_decode_stall.0 != 0
            && self.aus_seen.fetch_add(1, Relaxed) + 1 == self.opt.test_decode_stall.0
        {
            std::thread::sleep(std::time::Duration::from_millis(
                self.opt.test_decode_stall.1 as u64,
            ));
        }
        au.t.t_decode_dequeue = qpc::now();
        self.last_au_qpc.store(au.t.t_decode_dequeue, Relaxed);
        if let Some(k) = self.ka.get() {
            k.note_picture();
        }
        let arena = unsafe { &*self.arena };
        if au.t.flags & AU_SKIP != 0 {
            arena.release.0.store(au.end, Ordering::Release);
            return;
        }
        let codec = if au.t.flags & AU_HEVC != 0 {
            Codec::Hevc
        } else {
            Codec::H264
        };
        if codec != self.dstate().codec {
            self.switch_codec(codec);
        }
        let blob = if au.t.flags & AU_NEEDS_PARAMS != 0 {
            unsafe { &*self.params }.pop()
        } else {
            None
        };
        self.dstate().cur = au.t;
        if self.frame_hashes.is_some() {
            self.dstate().au_hash = hash_bytes(unsafe {
                std::slice::from_raw_parts(arena.at(au.start), (au.end - au.start) as usize)
            });
        }
        if codec == Codec::H264
            && unsafe { &*self.h264.get() }.is_some()
            && self.decode_own(au, blob.as_ref())
        {
            // the decode submit returned: the driver has the bitstream
            self.scribble(arena, au);
            arena.release.0.store(au.end, Ordering::Release);
            return;
        }
        if let Some(b) = &blob {
            self.decode_buffer(&b.bytes[..b.len as usize], false);
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(arena.at(au.start), (au.end - au.start) as usize) };
        self.decode_buffer(bytes, true);
        // the parser has copied the bitstream; the arena bytes may be reused
        self.scribble(arena, au);
        arena.release.0.store(au.end, Ordering::Release);
    }

    #[inline]
    fn scribble(&self, arena: &Arena, au: &AuItem) {
        if self.opt.test_scribble_bitstream {
            unsafe {
                std::ptr::write_bytes(arena.at(au.start), 0xA5, (au.end - au.start) as usize)
            };
        }
    }

    /// false: refused; the built-in parser now has the parameter sets and takes this AU and the rest.
    fn decode_own(&self, au: &AuItem, blob: Option<&ParamBlob>) -> bool {
        let Some(own) = (unsafe { &mut *self.h264.get() }) else {
            return false;
        };
        let arena = unsafe { &*self.arena };
        let bytes =
            unsafe { std::slice::from_raw_parts(arena.at(au.start), (au.end - au.start) as usize) };
        let starts = &au.nals[..au.n_nals as usize];
        if let Some(b) = blob
            && let Err(e) = own.put_params(&b.bytes[..b.len as usize])
        {
            self.fall_back_to_parser(&e);
            return false;
        }
        // raw pointer: the parameters stay in the parser's boxes until the next parse call
        let parsed = if starts.is_empty() {
            own.parse_annexb(bytes)
        } else {
            own.parse_annexb_with_starts(bytes, starts)
        };
        let nv = self.nv();
        let (mut pp, changed, seq, curr) = match parsed {
            Ok(Some(p)) => (
                nv.fill_h264(&p),
                p.info.sequence_changed,
                *p.sequence,
                p.info.curr_pic_idx,
            ),
            Ok(None) => return true,
            Err(e) => {
                self.fall_back_to_parser(&e);
                return false;
            }
        };
        if changed {
            let n = self.handle_sequence(&SeqFormat::from_h264(&seq));
            if n <= 0 {
                self.stats.decode_errors.fetch_add(1, Relaxed);
                hot_event(EvSource::Decode, Ev::DecodeError, 0, 0);
                return true;
            }
            own.set_num_surfaces(n as u32);
            if curr >= n {
                // fewer surfaces after a sequence change: restart the IDR at surface 0
                own.reset();
                own.set_num_surfaces(n as u32);
                let again = if starts.is_empty() {
                    own.parse_annexb(bytes)
                } else {
                    own.parse_annexb_with_starts(bytes, starts)
                };
                match again {
                    Ok(Some(p)) => pp = nv.fill_h264(&p),
                    Ok(None) => return true,
                    Err(e) => {
                        self.fall_back_to_parser(&e);
                        return false;
                    }
                }
            }
        }
        self.handle_decode(pp);
        self.stats.own_parser_pictures.fetch_add(1, Relaxed);
        if !starts.is_empty() {
            self.stats.own_parser_with_starts.fetch_add(1, Relaxed);
        }
        true
    }

    /// Permanent: primes the built-in parser with the own parser's SPS and PPS, requests an IDR.
    #[cold]
    fn fall_back_to_parser(&self, e: &h264_config::Reject) {
        let Some(own) = (unsafe { &mut *self.h264.get() }).take() else {
            return;
        };
        self.stats.own_parser_fallbacks.store(1, Relaxed);
        warn!(
            "H.264: own parser refused a picture ({e}); using the built-in parser for the rest of the session"
        );
        let ps = own.params_annexb();
        if !ps.is_empty() {
            self.decode_buffer(&ps, false);
        }
        self.want_idr.store(true, Relaxed);
    }

    #[inline]
    pub fn drain_aus(&self) {
        while let Some(mut au) = self.aus().pop() {
            self.process_au(&mut au);
        }
    }

    pub fn run_decode_loop(&self, stop: &AtomicBool) {
        let _scope = gpu::thread_scope();
        self.bind_thread();
        loop {
            let au = if self.opt.spin_stages {
                self.aus().pop_spin(stop)
            } else {
                self.aus().pop_blocking(stop)
            };
            let Some(mut au) = au else { break };
            self.process_au(&mut au);
        }
    }

    pub fn run_mapper_loop(&self, stop: &AtomicBool) {
        let _scope = gpu::thread_scope();
        self.bind_thread();
        struct Alive<'a>(&'a AtomicBool);
        impl Drop for Alive<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.surf.consumer_alive.store(true, Ordering::Release);
        let _alive = Alive(&self.surf.consumer_alive);
        loop {
            let it = if self.opt.spin_stages {
                self.pics.pop_spin(stop)
            } else {
                self.pics.pop_blocking(stop)
            };
            let Some(mut it) = it else { break };
            if self.opt.test_map_delay_us != 0 {
                std::thread::sleep(std::time::Duration::from_micros(
                    self.opt.test_map_delay_us as u64,
                ));
            }
            it.t.t_map_dequeue = qpc::now();
            let surf = self.surface(it.pic_idx);
            let held = it.surf_gen << 2;
            if let Some(s) = surf
                && s.compare_exchange(
                    held | SURF_QUEUED,
                    held | SURF_MAPPING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                let _ = self
                    .drops
                    .push(it.t.t_map_dequeue.saturating_sub(it.t.t_decode_submit));
                self.pics_mapped.fetch_add(1, Ordering::Release);
                continue;
            }
            // catch-up: publish only the newest of a burst, never skipping the last one queued
            if self.opt.catch_up && (it.stale != 0 || !self.pics.empty_approx()) {
                self.stats.stale_skipped.fetch_add(1, Relaxed);
            } else {
                if self.opt.test_map_hold_us != 0 {
                    std::thread::sleep(std::time::Duration::from_micros(
                        self.opt.test_map_hold_us as u64,
                    ));
                }
                self.map_and_publish(&mut it);
            }
            if let Some(s) = surf {
                s.store(held | SURF_FREE, Ordering::Release);
            }
            self.pics_mapped.fetch_add(1, Ordering::Release);
        }
    }

    fn wait_decode(&self, it: &mut PicItem) {
        if self.opt.gpu_wait == GpuWait::Block {
            return; // the map blocks in the driver
        }
        let ms = self.mstate();
        let t = &mut it.t;
        if self.opt.gpu_wait == GpuWait::Hybrid {
            let m = ms.decode_dur.min();
            if m != 0 {
                let margin = qpc::us_to_ticks(ms.sleeper.margin_us()) as u64;
                if m > margin {
                    ms.sleeper.sleep_until_min(t.t_decode_submit + m - margin, 60.0);
                }
            }
        }
        let deadline = qpc::now() + qpc::us_to_ticks(100_000.0) as u64;
        let status = self
            .nv()
            .wait_decode_status(it.pic_idx, &|| qpc::now() < deadline);
        t.t_decode_done = qpc::now();
        if t.t_decode_submit != 0 && t.t_decode_done > t.t_decode_submit {
            ms.decode_dur.add(t.t_decode_done - t.t_decode_submit);
        }
        if status.is_error() {
            self.stats.status_errors.fetch_add(1, Relaxed);
            hot_event(EvSource::Mapper, Ev::DecodeError, status.code(), t.seq);
        }
    }

    fn wait_dma(&self, enqueued: u64) -> bool {
        let ms = self.mstate();
        let block = self.opt.gpu_wait == GpuWait::Block;
        if !block && self.opt.gpu_wait == GpuWait::Hybrid {
            let m = ms.dma_dur.min();
            if m != 0 {
                let margin = qpc::us_to_ticks(ms.sleeper.margin_us()) as u64;
                if m > margin {
                    ms.sleeper.sleep_until_min(enqueued + m - margin, 60.0);
                }
            }
        }
        let r = self.rb().wait_done(block);
        if r.ok() {
            ms.dma_dur.add(qpc::now() - enqueued);
        }
        r.ok()
    }

    fn copy_to_region(
        &self,
        r: &Region,
        src: DevPtr,
        pitch: u32,
        t: &mut FrameTiming,
        first: bool,
    ) -> bool {
        let base = r.base();
        let Some(h) = r.hdr() else { return false };
        let slot = unsafe { ipc::pick_write_slot(h, base) };
        let s = unsafe { ipc::slot_header(base, slot) };
        let payload = unsafe { ipc::slot_payload(base, slot) };
        let (w, hh) = (self.disp_w.load(Relaxed), self.disp_h.load(Relaxed));
        let linear = self.opt.copy_mode == CopyMode::Linear;
        let dst_stride = if linear { pitch } else { w };
        let uv_offset = dst_stride * hh;
        let bytes = dst_stride * hh * 3 / 2;
        if bytes > ipc::PAYLOAD_CAPACITY {
            return false;
        }
        // pin only the bytes a frame uses, on the first frame
        self.publ().ensure_registered(r, bytes as usize);
        let direct =
            r.registered.load(Relaxed) && bytes as usize <= r.registered_bytes.load(Relaxed);
        let ms = self.mstate();
        let rb = self.rb();
        if !direct
            && rb.staging().is_null()
            && !rb.alloc_staging(ipc::PAYLOAD_CAPACITY as usize)
        {
            hot_event(EvSource::Mapper, Ev::CopyError, 0, 0);
            return false;
        }

        ipc::begin_write(s);
        // registered: the DMA writes the slot itself; else pinned staging, memcpy'd per slot
        let dst = if direct { payload } else { rb.staging() };
        let need_dma = direct || ms.staging_seq != t.seq;
        let mut res = Status::OK;
        if need_dma {
            let enq = qpc::now();
            res = unsafe {
                rb.queue_readback(
                    dst, src, pitch, w, hh, dst_stride, uv_offset, bytes, linear, first,
                )
            };
            if res.ok() && !self.wait_dma(enq) {
                res = Status::FAILED;
            }
            if !direct && res.ok() {
                ms.staging_seq = t.seq;
            }
        }
        if !res.ok() {
            hot_event(EvSource::Mapper, Ev::CopyError, res.code(), 0);
            ipc::end_write(s);
            return false;
        }
        if !direct {
            unsafe { std::ptr::copy_nonoverlapping(rb.staging(), payload, bytes as usize) };
        }
        let now = qpc::now();
        if first {
            t.t_dma_done = now;
            if let Some(ms_) = rb.readback_ms() {
                t.gpu_dma_us = ms_ * 1000.0;
            }
        }
        s.frame_id.store(
            if t.phone_frame_id != 0 {
                t.phone_frame_id
            } else {
                t.seq
            },
            Relaxed,
        );
        s.phone_capture_us.store(t.phone_capture_us, Relaxed);
        s.phone_encode_out_us.store(t.phone_encode_out_us, Relaxed);
        s.win_recv_qpc.store(t.t_recv_first, Relaxed);
        s.win_au_complete_qpc.store(t.t_au_complete, Relaxed);
        s.win_decoded_qpc.store(t.t_mapped, Relaxed);
        s.width.store(w, Relaxed);
        s.height.store(hh, Relaxed);
        s.stride_y.store(dst_stride, Relaxed);
        s.stride_uv.store(dst_stride, Relaxed);
        s.offset_uv.store(uv_offset, Relaxed);
        s.payload_bytes.store(bytes, Relaxed);
        let flags = (if t.flags & AU_IDR != 0 {
            ipc::FLAG_IDR
        } else {
            0
        }) | (if self.full_range.load(Relaxed) {
            ipc::FLAG_FULL_RANGE
        } else {
            0
        });
        s.flags.store(flags, Relaxed);
        let pub_qpc = qpc::now();
        s.win_published_qpc.store(pub_qpc, Relaxed);
        ipc::end_write(s);
        ipc::publish(h, slot, pub_qpc);
        r.signal_sleepers();
        if r.is_mf {
            t.t_published_mf = pub_qpc;
        } else {
            t.t_published_ds = pub_qpc;
        }
        true
    }

    fn publish_gpu(&self, r: &Region, src: DevPtr, pitch: u32, t: &mut FrameTiming) -> bool {
        let Some(h) = r.hdr() else { return false };
        let Some(dev) = self.dev.get() else { return false };
        let b = unsafe { ipc::gpu_block(r.base()) };
        let ms = self.mstate();
        let (w, hh) = (self.disp_w.load(Relaxed), self.disp_h.load(Relaxed));
        if !ms.gpu.sync(&**dev, b, w, hh) {
            return false;
        }
        let reader = b.reader.load(Relaxed) as usize;
        if reader >= ipc::MAX_READERS as usize || h.readers[reader].in_use.load(Relaxed) == 0 {
            return false;
        }
        let Some(i) = ms.gpu.acquire(b) else {
            self.stats.mf_gpu_busy.fetch_add(1, Relaxed);
            return false;
        };
        // a device-to-device copy of one frame takes tens of microseconds: spin
        let end = qpc::now() + qpc::us_to_ticks(100_000.0) as u64;
        let res = self.rb().copy_to_shared(
            ms.gpu.texture(),
            src,
            pitch,
            w,
            hh,
            i as u32 * ms.gpu.stride,
            &|| qpc::now() <= end,
        );
        if !res.ok() {
            ms.gpu.abandon(b, i);
            hot_event(EvSource::Mapper, Ev::CopyError, res.code(), 1);
            return false;
        }
        let now = qpc::now();
        ms.gpu.publish(
            b,
            i,
            if t.phone_frame_id != 0 {
                t.phone_frame_id
            } else {
                t.seq
            },
            now,
        );
        r.signal_sleepers();
        t.t_published_mf = now;
        self.stats.mf_gpu_frames.fetch_add(1, Relaxed);
        true
    }

    fn mf_has_cpu_reader(&self, r: &Region) -> bool {
        let Some(h) = r.hdr() else { return false };
        let gpu_reader = unsafe { ipc::gpu_block(r.base()) }.reader.load(Relaxed) as usize;
        h.readers
            .iter()
            .enumerate()
            .any(|(i, rd)| i != gpu_reader && rd.in_use.load(Relaxed) != 0)
    }

    pub fn release_mf_gpu(&self) {
        let ms = self.mstate();
        if !ms.gpu.active() {
            return;
        }
        let Some(g) = self.dev.get() else { return };
        let _cur = g.enter();
        let mf = self.publ().mf();
        if mf.hdr().is_some() {
            ms.gpu.withdraw(unsafe { ipc::gpu_block(mf.base()) });
        } else {
            ms.gpu.release();
        }
    }

    fn map_and_publish(&self, it: &mut PicItem) {
        self.wait_decode(it);
        // another feature's yielding keepalive steps aside while this frame is in flight
        struct FrameEnd<'a>(Option<&'a dyn HwKeepalive>);
        impl Drop for FrameEnd<'_> {
            fn drop(&mut self) {
                if let Some(k) = self.0 {
                    k.frame_end();
                }
            }
        }
        let ka = self.ka.get().map(|k| &**k);
        if let Some(k) = ka {
            k.frame_begin();
        }
        let _frame = FrameEnd(ka);
        let (r, dptr, pitch) = self.nv().map(it.pic_idx, self.rb().stream());
        let t = &mut it.t;
        t.t_mapped = qpc::now();
        if !r.ok() {
            self.stats.map_errors.fetch_add(1, Relaxed);
            hot_event(EvSource::Mapper, Ev::MapError, r.code(), t.seq);
            return;
        }
        self.stats.pitch.store(pitch, Relaxed);

        // DS first (lower latency); with no readers at all DS is still written, to keep measuring
        let publ = self.publ();
        let (ds, mf) = (publ.ds(), publ.mf());
        let ds_ready = ds.ready.load(Ordering::Acquire);
        let mf_ready = mf.ready.load(Ordering::Acquire);
        // the cached flags lag up to 100 ms; a reader that just joined is seen live
        let mf_live = mf_ready && (mf.any_reader.load(Relaxed) || mf.has_live_reader());
        let ds_live =
            ds_ready && (!mf_live || ds.any_reader.load(Relaxed) || ds.has_live_reader());
        if ds_live {
            ds.wake_ahead();
        }
        if mf_live {
            mf.wake_ahead();
        }
        let mut first = true;
        if ds_live {
            self.copy_to_region(ds, dptr, pitch, t, first);
            first = false;
        }
        let gpu = self.opt.mf_gpu && mf_ready && self.publish_gpu(mf, dptr, pitch, t);
        if mf_live {
            if gpu && !self.mf_has_cpu_reader(mf) {
                self.stats.mf_readback_skipped.fetch_add(1, Relaxed);
            } else {
                self.copy_to_region(mf, dptr, pitch, t, first);
            }
        }
        self.nv().unmap(dptr);
        if self.stats.published.fetch_add(1, Relaxed) == 600 {
            tuning::mem_checkpoint("after 600 frames");
        }
        if let Some(m) = &self.frame_hashes
            && ds_live
            && let Some(h) = ds.hdr()
        {
            let latest = h.latest.load(Relaxed);
            let g = unsafe { ipc::slot_header(ds.base(), latest) }.geom();
            let v = hash_nv12(unsafe { ipc::slot_payload(ds.base(), latest) }, &g);
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((t.seq, it.au_hash, v));
        }
        let ms = self.mstate();
        if ms.dumped < self.opt.dump_frames
            && ds_live
            && let Some(h) = ds.hdr()
        {
            let latest = h.latest.load(Relaxed);
            let g = unsafe { ipc::slot_header(ds.base(), latest) }.geom();
            self.dump_frame(unsafe { ipc::slot_payload(ds.base(), latest) }, &g, t.seq);
        }
        if !unsafe { &*self.timing }.push(*t) {
            hot_event(EvSource::Mapper, Ev::TelemetryRingFull, 0, 0);
        }
    }

    fn dump_frame(&self, payload: *const u8, g: &ipc::SlotGeom, seq: u64) {
        let path = std::path::Path::new(&self.opt.dump_dir).join(format!("frame_{seq:05}.nv12"));
        let Ok(f) = std::fs::File::create(&path) else {
            return;
        };
        let mut f = std::io::BufWriter::new(f);
        use std::io::Write;
        unsafe {
            for y in 0..g.height as usize {
                let _ = f.write_all(std::slice::from_raw_parts(
                    payload.add(y * g.stride_y as usize),
                    g.width as usize,
                ));
            }
            for y in 0..(g.height / 2) as usize {
                let _ = f.write_all(std::slice::from_raw_parts(
                    payload.add(g.offset_uv as usize + y * g.stride_y as usize),
                    g.width as usize,
                ));
            }
        }
        self.mstate().dumped += 1;
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.gpu_stuck() {
            // GPU work never finished: teardown would block; exit frees it
            if let Some(n) = self.nv.take() {
                std::mem::forget(n);
            }
            return;
        }
        if let Some(k) = self.ka.get() {
            k.leave();
        }
        let ms = self.ms.get();
        let (Some(nv), Some(rb)) = (self.nv.get(), self.rb.get()) else { return };
        nv.teardown(&mut || {
            rb.destroy_events();
            unsafe { (*ms).gpu.release() };
            rb.free_staging();
        });
    }
}

fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &x in b {
        h = (h ^ x as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn hash_nv12(payload: *const u8, g: &ipc::SlotGeom) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut row = |off: usize| {
        let r = unsafe { std::slice::from_raw_parts(payload.add(off), g.width as usize) };
        let mut w = r.chunks_exact(8);
        for c in &mut w {
            h = (h ^ u64::from_le_bytes(c.try_into().unwrap_or_default()))
                .wrapping_mul(0x100_0000_01b3);
            h ^= h >> 29;
        }
        for &b in w.remainder() {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    };
    for y in 0..g.height as usize {
        row(y * g.stride_y as usize);
    }
    for y in 0..(g.height / 2) as usize {
        row(g.offset_uv as usize + y * g.stride_y as usize);
    }
    h
}

/// The built-in parser's callbacks, into the decoder (whose state is by role and atomics).
struct CamSink(*const Decoder);

impl ParserSink for CamSink {
    fn sequence(&mut self, f: &SeqFormat) -> i32 {
        unsafe { (*self.0).handle_sequence(f) }
    }
    fn decode(&mut self, pic: Pic) -> i32 {
        unsafe { (*self.0).handle_decode(pic) }
    }
}

impl SurfaceEvents for Decoder {
    fn taken_back(&self, generation: u32) {
        self.stats.surface_drops.fetch_add(1, Relaxed);
        hot_event(EvSource::Decode, Ev::SurfaceReclaimed, generation, 0);
    }
    fn waiting(&self) {
        self.stats.surface_waits.fetch_add(1, Relaxed);
    }
}

pub fn env_u(name: &str, def: u32) -> u32 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() && v.len() < 32 => {
            v.trim().parse::<i64>().map(|x| x as u32).unwrap_or(0)
        }
        _ => def,
    }
}
