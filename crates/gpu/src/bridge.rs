//! A [`Device`] for backends that only decode to host memory ([`Backend::frame_decoder`]: the
//! CPU, or a first cut of a vendor backend). Its sessions look like a hardware decoder with a
//! built-in parser to the features: decoded frames land in host "surfaces" (I420, the decoder's
//! own buffers when it can keep them); `map` hands out a surface; [`HostCopy`] writes NV12 rows;
//! [`D3d11Copy`] uploads on the presenter's device into dynamic textures (attached), or into the
//! presenter's shared textures from a D3D11 device of its own, ordered by the shared fences.

use crate::hw::*;
use crate::{Backend, BackendInfo, DeviceOptions, WaitMode};
use std::any::Any;
use gpu_cpu::present::Nv12Uploader;
use std::cell::{OnceCell, RefCell, UnsafeCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// The bridge device of `b`.
pub fn device(b: &'static dyn Backend, o: &DeviceOptions) -> Arc<dyn Device> {
    Arc::new(BridgeDevice { b, ordinal: o.ordinal })
}

/// The adapter uploads go to: the first hardware adapter (where the presenter draws).
fn first_luid() -> u64 {
    crate::adapters().first().map_or(0, |a| a.luid.1 as u64 | (a.luid.0 as u32 as u64) << 32)
}

struct BridgeDevice {
    b: &'static dyn Backend,
    ordinal: u32,
}

pub(crate) struct NoKeepalive;

impl Keepalive for NoKeepalive {
    fn note_picture(&self) {}
    fn frame_begin(&self) {}
    fn frame_end(&self) {}
    fn set_done_fence(&self, _f: ID3D11Fence) {}
    fn note_gpu_work(&self, _v: u64) {}
    fn leave(&self) {}
}

impl Device for BridgeDevice {
    fn backend(&self) -> &'static BackendInfo {
        self.b.info()
    }

    fn ordinal(&self) -> u32 {
        self.ordinal
    }

    fn wait_mode(&self) -> WaitMode {
        WaitMode::BlockingSync
    }

    fn luid(&self) -> u64 {
        first_luid()
    }

    fn enter(&self) -> Guard<'_> {
        Guard::none()
    }

    fn make_current(&self) {}

    fn quiesce(&self) -> Guard<'static> {
        Guard::none()
    }

    fn keepalive(&self, _cfg: &KeepaliveConfig) -> Box<dyn Keepalive> {
        Box::new(NoKeepalive)
    }

    fn keepalive_status(&self) -> String {
        format!("{}: no keepalive needed", self.b.info().name)
    }

    fn decoder(self: Arc<Self>) -> Result<Box<dyn HwDecoder>, String> {
        let b = self.b;
        Ok(Box::new(BridgeDecoder {
            b,
            any: self,
            fd: UnsafeCell::new(None),
            sink: UnsafeCell::new(None),
            st: UnsafeCell::new(State::default()),
            has_dec: AtomicBool::new(false),
        }))
    }

    fn host_copy(self: Arc<Self>) -> Result<Box<dyn HostCopy>, String> {
        Ok(host_copy())
    }

    fn d3d11_copy(
        self: Arc<Self>,
        _high_priority: bool,
        _block_wait: bool,
    ) -> Result<Box<dyn D3d11Copy>, String> {
        Ok(Box::new(Upload::new()))
    }

    fn planes(&self) -> Box<dyn PlaneSet> {
        planes()
    }

    fn shared_texture(&self, _name: &str, _w: u32, _h: u32) -> Result<Box<dyn SharedTexture>, String> {
        Err(crate::unsupported(self.b.info().name, "shared textures"))
    }

    fn register_host(&self, _slots: &[*mut u8], _len: usize) -> Status {
        Status::OK // a memcpy writes any memory
    }

    unsafe fn unregister_host(&self, _slots: &[*mut u8]) {}
}

/// A picture in a surface: I420 planes (U and V share a stride), or NV12 when `v` is null
/// (`u` the interleaved chroma), `w`x`h`.
#[derive(Clone, Copy)]
pub(crate) struct Pic420 {
    pub(crate) y: *const u8,
    pub(crate) u: *const u8,
    pub(crate) v: *const u8,
    pub(crate) sy: usize,
    pub(crate) suv: usize,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

impl Default for Pic420 {
    fn default() -> Self {
        Pic420 { y: std::ptr::null(), u: std::ptr::null(), v: std::ptr::null(), sy: 0, suv: 0, w: 0, h: 0 }
    }
}

impl Pic420 {
    fn planes(&self) -> gpu_cpu::Planes<'_> {
        let (h, ch) = (self.h as usize, self.h.div_ceil(2) as usize);
        let cw = self.w.div_ceil(2) as usize;
        unsafe {
            gpu_cpu::Planes {
                y: std::slice::from_raw_parts(self.y, (h - 1) * self.sy + self.w as usize),
                u: std::slice::from_raw_parts(self.u, (ch - 1) * self.suv + cw),
                v: std::slice::from_raw_parts(self.v, (ch - 1) * self.suv + cw),
                stride_y: self.sy,
                stride_u: self.suv,
                stride_v: self.suv,
                width: self.w,
                height: self.h,
            }
        }
    }
}

/// One decode surface: the decoder's own frame (no copy) or a scaled / converted copy.
#[derive(Default)]
struct Surface {
    kept: Option<Box<dyn KeptFrame>>,
    buf: Vec<u8>,
    pic: Pic420,
}

/// What the parser hands the front for one picture.
struct Delivered {
    f: CpuFrame<'static>,
    kept: Option<Box<dyn KeptFrame>>,
}

#[derive(Default)]
struct State {
    codec: Codec,
    /// (width, height, full_range, matrix) of the frames the decoder was made for.
    key: Option<(u32, u32, bool, u8)>,
    /// Made once per decoder (after a drain): a mapped surface keeps its address.
    surfaces: Vec<Surface>,
    pitch: usize,
    src: Rect,
    target: (u32, u32),
    next: usize,
    scratch: Vec<u8>,
    scaler: Option<gpu_cpu::scale::Scaler>,
}

/// One session: the backend's frame decoder behind a parser-shaped front.
struct BridgeDecoder {
    b: &'static dyn Backend,
    any: Arc<dyn Device>,
    /// Decode thread only.
    fd: UnsafeCell<Option<Box<dyn FrameDecoder>>>,
    sink: UnsafeCell<Option<*mut dyn ParserSink>>,
    /// Written on the decode thread; the consumer reads surfaces only between a picture's
    /// hand-off and its release (the front drains before a reconfigure).
    st: UnsafeCell<State>,
    has_dec: AtomicBool,
}

unsafe impl Send for BridgeDecoder {}
unsafe impl Sync for BridgeDecoder {}

impl BridgeDecoder {
    #[allow(clippy::mut_from_ref)]
    fn st(&self) -> &mut State {
        unsafe { &mut *self.st.get() }
    }

    fn deliver(&self, d: &mut Delivered) -> Status {
        let Some(sink) = (unsafe { *self.sink.get() }) else { return Status::FAILED };
        let f = d.f;
        let key = (f.width, f.height, f.full_range, f.matrix);
        if self.st().key != Some(key) || !self.has_decoder() {
            let seq = SeqFormat {
                codec: self.st().codec,
                chroma_format: CHROMA_420,
                bit_depth_luma_minus8: 0,
                min_num_decode_surfaces: 2,
                coded_width: f.width,
                coded_height: f.height,
                display_area: Rect { l: 0, t: 0, r: f.width as i32, b: f.height as i32 },
                full_range: f.full_range,
                matrix: f.matrix,
            };
            if unsafe { (*sink).sequence(&seq) } <= 0 {
                return Status::FAILED;
            }
            self.st().key = Some(key);
        }
        let n = self.st().surfaces.len();
        if n == 0 {
            return Status::FAILED;
        }
        let idx = self.st().next % n;
        self.st().next = self.st().next.wrapping_add(1);
        let pic = Pic { raw: d as *mut Delivered as *mut c_void, idx: idx as i32, intra: f.intra };
        unsafe { (*sink).decode(pic) };
        Status::OK
    }
}

/// `w`x`h` from (`x0`, `y0`) of `f` as packed I420 in `dst` (strides `w`, `w / 2`).
fn crop_i420(f: &CpuFrame<'_>, x0: usize, y0: usize, w: usize, h: usize, dst: &mut Vec<u8>) {
    let (cw, ch) = (w / 2, h / 2);
    dst.resize(w * h + 2 * cw * ch, 0);
    let (y, rest) = dst.split_at_mut(w * h);
    let (u, v) = rest.split_at_mut(cw * ch);
    for r in 0..h {
        let s = (y0 + r) * f.y_stride + x0;
        y[r * w..(r + 1) * w].copy_from_slice(&f.y[s..s + w]);
    }
    for r in 0..ch {
        let o = (y0 / 2 + r) * f.uv_stride;
        let (du, dv) = (&mut u[r * cw..(r + 1) * cw], &mut v[r * cw..(r + 1) * cw]);
        match f.v {
            Some(fv) => {
                du.copy_from_slice(&f.uv[o + x0 / 2..o + x0 / 2 + cw]);
                dv.copy_from_slice(&fv[o + x0 / 2..o + x0 / 2 + cw]);
            }
            None => {
                let s = &f.uv[o + x0..o + x0 + 2 * cw];
                for i in 0..cw {
                    du[i] = s[2 * i];
                    dv[i] = s[2 * i + 1];
                }
            }
        }
    }
}

/// Packed I420 `w`x`h` in `b` as a surface picture.
fn packed(b: &[u8], w: usize, h: usize) -> Pic420 {
    let (cw, ch) = (w / 2, h / 2);
    let p = b.as_ptr();
    unsafe { Pic420 { y: p, u: p.add(w * h), v: p.add(w * h + cw * ch), sy: w, suv: cw, w: w as u32, h: h as u32 } }
}

impl HwDecoder for BridgeDecoder {
    fn device(&self) -> &Arc<dyn Device> {
        &self.any
    }

    fn has_decoder(&self) -> bool {
        self.has_dec.load(Ordering::Acquire)
    }

    fn has_parser(&self) -> bool {
        unsafe { (*self.fd.get()).is_some() }
    }

    fn create_parser(&self, codec: Codec, sink: *mut dyn ParserSink) -> Result<(), String> {
        let fd = self.b.frame_decoder(codec)?;
        unsafe {
            *self.fd.get() = Some(fd);
            *self.sink.get() = Some(sink);
        }
        let st = self.st();
        st.codec = codec;
        st.key = None;
        Ok(())
    }

    fn destroy_parser(&self) {
        unsafe { *self.fd.get() = None };
    }

    fn create_decoder(&self, f: &SeqFormat, src: Rect, target: (u32, u32), o: &DecoderOptions) -> Result<Created, String> {
        let _ = o;
        let (tw, th) = (target.0.max(2) & !1, target.1.max(2) & !1);
        let n = (f.min_num_decode_surfaces as usize + 4).max(4);
        let st = self.st();
        st.surfaces = (0..n).map(|_| Surface::default()).collect();
        st.pitch = (tw as usize + 63) & !63;
        st.src = src;
        st.target = (tw, th);
        st.next = 0;
        self.has_dec.store(true, Ordering::Release);
        Ok(Created { num_surfaces: n as u32, max_w: f.coded_width, max_h: f.coded_height, target_w: tw, target_h: th })
    }

    fn destroy_decoder(&self) {
        self.has_dec.store(false, Ordering::Release);
        self.st().surfaces.clear();
    }

    fn reconfigure(&self, _f: &SeqFormat, _target: (u32, u32), _n: u32, _src: Rect) -> bool {
        false
    }

    fn fill_h264(&self, p: &h264_config::Picture<'_>) -> Pic {
        // no slice-level decode here: callers use the built-in parser with this backend
        Pic { raw: std::ptr::null_mut(), idx: p.info.curr_pic_idx, intra: p.info.intra }
    }

    fn decode_picture(&self, pic: Pic) -> Status {
        if pic.raw.is_null() || !self.has_decoder() {
            return Status::FAILED;
        }
        let d = unsafe { &mut *(pic.raw as *mut Delivered) };
        let f = d.f;
        let st = self.st();
        let ((tw, th), src) = (st.target, st.src);
        let (x0, y0) = (src.l.max(0) as usize & !1, src.t.max(0) as usize & !1);
        let w = ((src.r - src.l).max(2) as usize).min(f.width as usize - x0) & !1;
        let h = ((src.b - src.t).max(2) as usize).min(f.height as usize - y0) & !1;
        let (tw, th) = (tw as usize, th as usize);
        let Some(s) = st.surfaces.get_mut(pic.idx as usize) else { return Status::FAILED };
        s.kept = None;
        if (w, h) == (tw, th) {
            if let (Some(k), Some(fv)) = (d.kept.take(), f.v) {
                // the decoder's own buffers, cropped by offset
                let (so, co) = (y0 * f.y_stride + x0, (y0 / 2) * f.uv_stride + x0 / 2);
                s.pic = unsafe {
                    Pic420 {
                        y: f.y.as_ptr().add(so),
                        u: f.uv.as_ptr().add(co),
                        v: fv.as_ptr().add(co),
                        sy: f.y_stride,
                        suv: f.uv_stride,
                        w: w as u32,
                        h: h as u32,
                    }
                };
                s.kept = Some(k);
            } else {
                crop_i420(&f, x0, y0, w, h, &mut s.buf);
                s.pic = packed(&s.buf, w, h);
            }
            return Status::OK;
        }
        // another output size: the presenter's footprint (box) filter, bilinear when enlarging
        crop_i420(&f, x0, y0, w, h, &mut st.scratch);
        let scaler = st.scaler.get_or_insert_with(gpu_cpu::scale::Scaler::new);
        let (sy, sc, dy, dc) = (w * h, (w / 2) * (h / 2), tw * th, (tw / 2) * (th / 2));
        s.buf.resize(dy + 2 * dc, 0);
        let g = gpu_cpu::scale::Layout::Gray;
        let (w, h, tw, th) = (w as u32, h as u32, tw as u32, th as u32);
        let mut ok = scaler.scale(g, &st.scratch[..sy], w, h, &mut s.buf[..dy], tw, th, None).is_ok();
        for k in 0..2 {
            let (so, dof) = (sy + k * sc, dy + k * dc);
            ok &= scaler.scale(g, &st.scratch[so..so + sc], w / 2, h / 2, &mut s.buf[dof..dof + dc], tw / 2, th / 2, None).is_ok();
        }
        s.pic = packed(&s.buf, tw as usize, th as usize);
        if ok { Status::OK } else { Status::FAILED }
    }

    fn parse(&self, data: &[u8], eop: bool, _ts: i64) -> Status {
        let Some(fd) = (unsafe { &mut *self.fd.get() }) else { return Status::FAILED };
        if !eop {
            return if fd.params(data).is_ok() { Status::OK } else { Status::FAILED };
        }
        if let Some(r) = fd.decode_kept(data) {
            return match r {
                Ok(Some(k)) => {
                    // the frame borrows the kept buffers, which stay put when the box moves
                    let f: CpuFrame<'static> = unsafe { std::mem::transmute(k.frame()) };
                    self.deliver(&mut Delivered { f, kept: Some(k) })
                }
                Ok(None) => Status::OK,
                Err(_) => Status::FAILED,
            };
        }
        match fd.decode(data) {
            Ok(Some(f)) => {
                let f: CpuFrame<'static> = unsafe { std::mem::transmute(f) };
                self.deliver(&mut Delivered { f, kept: None })
            }
            Ok(None) => Status::OK,
            Err(_) => Status::FAILED,
        }
    }

    fn flush(&self) {}

    fn wait_decode_status(&self, _idx: i32, _before_deadline: &dyn Fn() -> bool) -> DecodeStatus {
        DecodeStatus::Success // decoded before the picture was handed over
    }

    fn map(&self, idx: i32, _stream: StreamRef) -> (Status, DevPtr, u32) {
        let st = self.st();
        match st.surfaces.get(idx as usize) {
            Some(s) if !s.pic.y.is_null() => (Status::OK, &s.pic as *const Pic420 as DevPtr, st.pitch as u32),
            _ => (Status::FAILED, 0, 0),
        }
    }

    fn unmap(&self, _p: DevPtr) {}

    fn teardown(&self, between: &mut dyn FnMut()) {
        self.destroy_parser();
        self.destroy_decoder();
        between();
    }
}

/// A texture set for [`D3d11Copy::copy`] of this module's pictures.
pub(crate) fn planes() -> Box<dyn PlaneSet> {
    Box::new(UploadPlanes::default())
}

/// The host "readback" of [`Pic420`] surfaces (also the DXVA device's mapped pictures).
pub(crate) fn host_copy() -> Box<dyn HostCopy> {
    Box::new(MemCopy { staging: UnsafeCell::new(Vec::new()), last_ms: AtomicU64::new(0) })
}

/// Host-to-host "readback": the surface's I420 written as NV12 rows (interleaved on the way).
struct MemCopy {
    staging: UnsafeCell<Vec<u8>>,
    last_ms: AtomicU64,
}

unsafe impl Send for MemCopy {}
unsafe impl Sync for MemCopy {}

impl HostCopy for MemCopy {
    fn stream(&self) -> StreamRef {
        StreamRef::NULL
    }

    fn wait_done(&self, _block: bool) -> Status {
        Status::OK
    }

    fn staging(&self) -> *mut u8 {
        let s = unsafe { &mut *self.staging.get() };
        if s.is_empty() { std::ptr::null_mut() } else { s.as_mut_ptr() }
    }

    fn alloc_staging(&self, bytes: usize) -> bool {
        unsafe { *self.staging.get() = vec![0u8; bytes] };
        true
    }

    unsafe fn queue_readback(
        &self,
        dst: *mut u8,
        src: DevPtr,
        _pitch: u32,
        w: u32,
        h: u32,
        dst_stride: u32,
        uv_offset: u32,
        _bytes: u32,
        _linear: bool,
        first: bool,
    ) -> Status {
        let t = Instant::now();
        let p = unsafe { &*(src as *const Pic420) };
        let (w, h, ds) = (w.min(p.w) as usize, h.min(p.h) as usize, dst_stride as usize);
        let cw = w.div_ceil(2);
        unsafe {
            for r in 0..h {
                std::ptr::copy_nonoverlapping(p.y.add(r * p.sy), dst.add(r * ds), w);
            }
            if p.v.is_null() {
                for r in 0..h.div_ceil(2) {
                    std::ptr::copy_nonoverlapping(p.u.add(r * p.suv), dst.add(uv_offset as usize + r * ds), 2 * cw);
                }
            }
            for r in 0..h.div_ceil(2) * !p.v.is_null() as usize {
                let u = std::slice::from_raw_parts(p.u.add(r * p.suv), cw);
                let v = std::slice::from_raw_parts(p.v.add(r * p.suv), cw);
                let d = std::slice::from_raw_parts_mut(dst.add(uv_offset as usize + r * ds), 2 * cw);
                gpu_cpu::color::interleave(u, v, d);
            }
        }
        if first {
            self.last_ms.store((t.elapsed().as_secs_f32() * 1000.0).to_bits() as u64, Ordering::Relaxed);
        }
        Status::OK
    }

    fn readback_ms(&self) -> Option<f32> {
        Some(f32::from_bits(self.last_ms.load(Ordering::Relaxed) as u32))
    }

    fn copy_to_shared(&self, _t: &dyn SharedTexture, _s: DevPtr, _p: u32, _w: u32, _h: u32, _r: u32, _d: &dyn Fn() -> bool) -> Status {
        Status::FAILED
    }

    fn destroy_events(&self) {}

    fn free_staging(&self) {
        unsafe { *self.staging.get() = Vec::new() };
    }
}

/// One texture set: the presenter's shared planes opened on the upload device, or (attached)
/// a dynamic NV12 texture of the set's own on the presenter's device.
#[derive(Default)]
struct UploadPlanes {
    y: Option<ID3D11Texture2D>,
    uv: Option<ID3D11Texture2D>,
    handles: [Option<HANDLE>; 2],
    copy_ms: Option<f32>,
    up: Option<Nv12Uploader>,
    tex: Option<ID3D11Texture2D>,
    views: Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
}

unsafe impl Send for UploadPlanes {}

impl PlaneSet for UploadPlanes {
    fn create_events(&mut self) {}

    fn register(&mut self, _y: &ID3D11Texture2D, _uv: &ID3D11Texture2D) -> Result<(), String> {
        Err("frames decoded in host memory need --sync fence or cpuwait".into())
    }

    fn import(&mut self, plane: Plane, handle: *mut c_void, _w: u32, _h: u32, _ch: u32) -> Result<(), String> {
        // opened by the upload device on the first copy (it is not known here)
        self.handles[(plane == Plane::Uv) as usize] = Some(HANDLE(handle));
        Ok(())
    }

    fn take_copy_ms(&mut self) -> Option<f32> {
        self.copy_ms.take()
    }

    fn views(&self) -> Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
        self.views.clone()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn release(self: Box<Self>) {}
}

/// A D3D11 device of the bridge's own on the presenter's adapter, ordered by shared fences.
struct Own {
    dev: ID3D11Device5,
    ctx: ID3D11DeviceContext4,
    write: Option<ID3D11Fence>,
    read: Option<ID3D11Fence>,
    done: ID3D11Fence,
    done_value: AtomicU64,
    event: HANDLE,
}

impl Own {
    fn new() -> Result<Own, String> {
        let v = first_luid();
        let (_, dev, ctx, ..) =
            gpu_general::d3d::create_device(LUID { LowPart: v as u32, HighPart: (v >> 32) as i32 })?;
        let mut done: Option<ID3D11Fence> = None;
        unsafe { dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut done) }.map_err(|e| format!("CreateFence: {e}"))?;
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| format!("CreateEvent: {e}"))?;
        Ok(Own { dev, ctx, write: None, read: None, done: done.ok_or("CreateFence")?, done_value: AtomicU64::new(0), event })
    }

    fn open(&self, p: &mut UploadPlanes) -> Result<(), String> {
        let d1: ID3D11Device1 = self.dev.cast().map_err(|e| e.to_string())?;
        for (i, slot) in [&mut p.y, &mut p.uv].into_iter().enumerate() {
            if slot.is_none() {
                let h = p.handles[i].ok_or("plane not imported")?;
                *slot = Some(unsafe { d1.OpenSharedResource1(h) }.map_err(|e| format!("OpenSharedResource1: {e}"))?);
            }
        }
        Ok(())
    }

    fn signal_done(&self) -> u64 {
        let v = self.done_value.fetch_add(1, Ordering::Relaxed) + 1;
        unsafe {
            let _ = self.ctx.Signal(&self.done, v);
            self.ctx.Flush();
        }
        v
    }

    fn wait_done(&self, v: u64) {
        unsafe {
            if self.done.GetCompletedValue() < v && self.done.SetEventOnCompletion(v, self.event).is_ok() {
                WaitForSingleObject(self.event, 1000);
            }
        }
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

/// Copies host pictures into the presenter's textures: on the presenter's device when
/// attached (dynamic textures, interleaved straight into upload memory), else on [`Own`].
struct Upload {
    att: Option<(ID3D11Device, ID3D11DeviceContext)>,
    own: OnceCell<Own>,
    uv: RefCell<Vec<u8>>,
}

unsafe impl Send for Upload {}

impl Upload {
    fn new() -> Upload {
        Upload { att: None, own: OnceCell::new(), uv: RefCell::new(Vec::new()) }
    }

    /// The own device, when not attached and opened.
    fn unattached(&self) -> Option<&Own> {
        self.own.get().filter(|_| self.att.is_none())
    }

    fn own(&self) -> Option<&Own> {
        if self.own.get().is_none() {
            let _ = self.own.set(Own::new().ok()?);
        }
        self.own.get()
    }

    fn copy_attached(&self, dev: &ID3D11Device, ctx: &ID3D11DeviceContext, p: &mut UploadPlanes, pic: &Pic420, w: u32, h: u32) -> Status {
        if p.up.as_ref().is_none_or(|u| (u.width, u.height) != ((w + 1) & !1, (h + 1) & !1)) {
            p.up = None;
            p.views = None;
            match Nv12Uploader::new(dev, w, h, 1) {
                Ok(u) => p.up = Some(u),
                Err(_) => return Status::FAILED,
            }
        }
        let Some(up) = p.up.as_mut() else { return Status::FAILED };
        let mut planes = pic.planes();
        planes.width = planes.width.min(w);
        planes.height = planes.height.min(h);
        match up.upload(ctx, &planes) {
            Ok(s) => {
                if p.views.is_none() {
                    p.views = Some((s.luma.clone(), s.chroma.clone()));
                    p.tex = Some(s.tex.clone());
                }
                Status::OK
            }
            Err(_) => Status::FAILED,
        }
    }

    fn copy_own(&self, o: &Own, p: &mut UploadPlanes, pic: &Pic420, w: u32, h: u32) -> Status {
        if o.open(p).is_err() {
            return Status::FAILED;
        }
        let (Some(y), Some(uvt)) = (&p.y, &p.uv) else { return Status::FAILED };
        let (w, h) = (w.min(pic.w), h.min(pic.h));
        let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
        let mut uv = self.uv.borrow_mut();
        uv.resize(2 * cw * ch, 0);
        for r in 0..ch {
            let u = unsafe { std::slice::from_raw_parts(pic.u.add(r * pic.suv), cw) };
            let v = unsafe { std::slice::from_raw_parts(pic.v.add(r * pic.suv), cw) };
            gpu_cpu::color::interleave(u, v, &mut uv[r * 2 * cw..(r + 1) * 2 * cw]);
        }
        let bx = |w: u32, h: u32| D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        unsafe {
            o.ctx.UpdateSubresource(y, 0, Some(&bx(w, h)), pic.y as *const c_void, pic.sy as u32, 0);
            o.ctx.UpdateSubresource(uvt, 0, Some(&bx(cw as u32, ch as u32)), uv.as_ptr() as *const c_void, 2 * cw as u32, 0);
        }
        Status::OK
    }
}

/// `t` (NV12, or one plane) read through a staging copy: `rows` rows of `row_bytes` into `out`.
fn read_texture(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, t: &ID3D11Texture2D, rows: u32, row_bytes: usize, out: &mut [u8]) -> bool {
    unsafe {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        t.GetDesc(&mut d);
        let nv12_rows = d.Height;
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.MiscFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut s: Option<ID3D11Texture2D> = None;
        if dev.CreateTexture2D(&d, None, Some(&mut s)).is_err() {
            return false;
        }
        let Some(s) = s else { return false };
        ctx.CopyResource(&s, t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        if ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_err() {
            return false;
        }
        let nv12 = d.Format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
        // NV12: luma rows, then chroma rows from `pitch * texture height`
        let luma = if nv12 { rows * 2 / 3 } else { rows };
        for r in 0..rows as usize {
            let src_row = if nv12 && r >= luma as usize { nv12_rows as usize + (r - luma as usize) } else { r };
            let from = (m.pData as *const u8).add(src_row * m.RowPitch as usize);
            std::ptr::copy_nonoverlapping(from, out.as_mut_ptr().add(r * row_bytes), row_bytes);
        }
        ctx.Unmap(&s, 0);
        true
    }
}

impl D3d11Copy for Upload {
    fn priority(&self) -> i32 {
        0
    }

    fn stream(&self) -> StreamRef {
        StreamRef::NULL
    }

    fn sync_token(&self) -> SyncToken {
        // the upload reads host memory during the call: surfaces are free once it returns
        SyncToken::NONE
    }

    fn import_fences(&mut self, write: *mut c_void, read: *mut c_void) -> Result<(), String> {
        if self.att.is_some() {
            return Ok(());
        }
        self.own().ok_or("the upload device did not open")?;
        let o = self.own.get_mut().ok_or("no upload device")?;
        let open = |h: *mut c_void| -> Result<ID3D11Fence, String> {
            let mut f: Option<ID3D11Fence> = None;
            unsafe { o.dev.OpenSharedFence(HANDLE(h), &mut f) }.map_err(|e| format!("OpenSharedFence: {e}"))?;
            f.ok_or_else(|| "OpenSharedFence: no fence".into())
        };
        let (w, r) = (open(write)?, open(read)?);
        o.write = Some(w);
        o.read = Some(r);
        Ok(())
    }

    fn attach(&mut self, dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> bool {
        self.att = Some((dev.clone(), ctx.clone()));
        true
    }

    fn synchronize(&self) -> Status {
        if let Some(o) = self.unattached() {
            o.wait_done(o.signal_done());
        }
        Status::OK
    }

    fn wait_read(&self, value: u64) -> Status {
        match self.unattached().and_then(|o| o.read.as_ref().map(|f| (o, f))) {
            Some((o, f)) => unsafe { o.ctx.Wait(f, value) }.map_or(Status::FAILED, |_| Status::OK),
            _ => Status::OK,
        }
    }

    fn signal_write(&self, value: u64) -> Status {
        match self.unattached().and_then(|o| o.write.as_ref().map(|f| (o, f))) {
            Some((o, f)) => {
                let r = unsafe { o.ctx.Signal(f, value) };
                unsafe { o.ctx.Flush() };
                r.map_or(Status::FAILED, |_| Status::OK)
            }
            _ => Status::OK,
        }
    }

    fn copy(&self, p: &mut dyn PlaneSet, res: Status, src: DevPtr, _pitch: u32, w: u32, h: u32, _legacy: bool) -> Status {
        if !res.ok() {
            return res;
        }
        let Some(p) = p.as_any_mut().downcast_mut::<UploadPlanes>() else { return Status::FAILED };
        let pic = unsafe { &*(src as *const Pic420) };
        let t = Instant::now();
        let r = match &self.att {
            Some((dev, ctx)) => self.copy_attached(dev, ctx, p, pic, w, h),
            None => match self.own() {
                Some(o) => self.copy_own(o, p, pic, w, h),
                None => Status::FAILED,
            },
        };
        p.copy_ms = Some(t.elapsed().as_secs_f32() * 1000.0);
        r
    }

    fn record_copy_done(&self) {
        if let Some(o) = self.unattached() {
            o.signal_done();
        }
    }

    fn sync_copy_done(&self) {
        if let Some(o) = self.unattached() {
            o.wait_done(o.done_value.load(Ordering::Relaxed));
        }
    }

    fn spin_copy_done(&self) {
        if let Some(o) = self.unattached() {
            let v = o.done_value.load(Ordering::Relaxed);
            while unsafe { o.done.GetCompletedValue() } < v {
                std::hint::spin_loop();
            }
        }
    }

    fn read_back(&self, p: &dyn PlaneSet, w: u32, h: u32, _legacy: bool, nv12: &mut [u8]) -> bool {
        let Some(p) = p.as_any().downcast_ref::<UploadPlanes>() else { return false };
        if let Some((dev, ctx)) = &self.att {
            let Some(t) = &p.tex else { return false };
            return read_texture(dev, ctx, t, h * 3 / 2, w as usize, nv12);
        }
        let (Some(o), Some(y), Some(uv)) = (self.own.get(), &p.y, &p.uv) else { return false };
        let (ys, rest) = nv12.split_at_mut((w * h) as usize);
        read_texture(&o.dev, &o.ctx, y, h, w as usize, ys) && read_texture(&o.dev, &o.ctx, uv, h / 2, w as usize, rest)
    }

    fn release(&mut self) {
        if let Some(o) = self.own.get_mut() {
            o.write = None;
            o.read = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Job, Kind};

    /// Frames of a gradient, `n` per call.
    struct Fake {
        buf: Vec<u8>,
        w: u32,
        h: u32,
        k: u8,
    }

    impl FrameDecoder for Fake {
        fn params(&mut self, _a: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn decode(&mut self, _a: &[u8]) -> Result<Option<CpuFrame<'_>>, String> {
            self.k = self.k.wrapping_add(1);
            let (w, h) = (self.w as usize, self.h as usize);
            self.buf = (0..w * h * 3 / 2).map(|i| (i as u8).wrapping_add(self.k)).collect();
            let (y, uv) = self.buf.split_at(w * h);
            Ok(Some(CpuFrame { width: self.w, height: self.h, y, y_stride: w, uv, uv_stride: w, v: None, full_range: false, matrix: 1, intra: true }))
        }
        fn name(&self) -> String {
            "fake".into()
        }
    }

    struct FakeBackend;
    static INFO: BackendInfo = BackendInfo { id: "fake", name: "Fake", kind: Kind::Cpu };
    impl Backend for FakeBackend {
        fn info(&self) -> &'static BackendInfo {
            &INFO
        }
        fn probe(&self) -> Result<(), String> {
            Ok(())
        }
        fn can(&self, _j: Job) -> Result<(), String> {
            Ok(())
        }
        fn frame_decoder(&self, _c: Codec) -> Result<Box<dyn FrameDecoder>, String> {
            Ok(Box::new(Fake { buf: Vec::new(), w: 64, h: 32, k: 0 }))
        }
    }
    static FAKE: FakeBackend = FakeBackend;

    /// The front's part: configure on sequence, submit on decode.
    struct Front {
        hw: *const dyn HwDecoder,
        got: Vec<i32>,
    }
    impl ParserSink for Front {
        fn sequence(&mut self, f: &SeqFormat) -> i32 {
            let hw = unsafe { &*self.hw };
            let a = f.display_area;
            hw.create_decoder(f, a, ((a.r - a.l) as u32, (a.b - a.t) as u32), &DecoderOptions { output_surfaces: 2, square_max: false })
                .map_or(0, |c| c.num_surfaces as i32)
        }
        fn decode(&mut self, pic: Pic) -> i32 {
            let hw = unsafe { &*self.hw };
            assert!(hw.decode_picture(pic).ok());
            self.got.push(pic.idx);
            1
        }
    }

    #[test]
    fn frames_reach_surfaces_and_read_back_exactly() {
        let dev = device(&FAKE, &DeviceOptions::default());
        let hw = dev.clone().decoder().unwrap();
        let mut front = Box::new(Front { hw: &*hw as *const dyn HwDecoder, got: Vec::new() });
        hw.create_parser(Codec::H264, &mut *front as *mut dyn ParserSink).unwrap();
        assert!(hw.parse(b"params", false, 0).ok());
        for _ in 0..3 {
            assert!(hw.parse(b"au", true, 0).ok());
        }
        assert_eq!(front.got, [0, 1, 2]);
        let (r, p, pitch) = hw.map(2, StreamRef::NULL);
        assert!(r.ok());
        let rb = dev.clone().host_copy().unwrap();
        let (w, h) = (64u32, 32u32);
        let mut out = vec![0u8; (w * h * 3 / 2) as usize];
        assert!(unsafe { rb.queue_readback(out.as_mut_ptr(), p, pitch, w, h, w, w * h, w * h * 3 / 2, false, true) }.ok());
        let want: Vec<u8> = (0..(w * h * 3 / 2) as usize).map(|i| (i as u8).wrapping_add(3)).collect();
        assert_eq!(out, want, "the third frame, bit-exact");
        hw.teardown(&mut || {});
    }
}
