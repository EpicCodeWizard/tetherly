//! A [`Device`] over Direct3D 11 video (DXVA) on any GPU, for features that read pictures back
//! to host memory (the camera): H.264 through h264-config's parser into
//! [`gpu_general::d3d_decoder`], a mapped picture is its crop copied into a staging texture
//! (scaled first by the device's video processor when the output size differs).
//! HEVC (no DXVA path here) goes to the CPU through the [`bridge`](crate::bridge) when the
//! preference allows it.

use crate::bridge::{self, NoKeepalive, Pic420};
use crate::hw::*;
use crate::{Backend, BackendInfo, DeviceOptions, Kind, WaitMode};
use gpu_general::d3d_decoder::{D3dDecoder, MAX_SURFACES};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::core::Interface;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// The DXVA device on adapter `o.ordinal` (else the first); Err if it has no H.264 decoder.
pub fn device(o: &DeviceOptions) -> Result<Arc<dyn Device>, String> {
    let ads = crate::adapters();
    let a = ads.get(o.ordinal as usize).or(ads.first()).ok_or("no hardware adapter")?;
    let luid = LUID { LowPart: a.luid.1, HighPart: a.luid.0 };
    let (_, dev, ctx, ..) = gpu_general::d3d::create_device(luid)?;
    D3dDecoder::new(&dev, &ctx)?; // H.264 VLD with NV12 output, or Err
    let cpu = crate::pref()
        .allows(Kind::Cpu)
        .then(|| bridge::device(&gpu_cpu::BACKEND, o));
    Ok(Arc::new(DxvaDevice {
        dev,
        ctx,
        luid: a.luid.1 as u64 | (a.luid.0 as u32 as u64) << 32,
        ordinal: o.ordinal,
        cpu,
    }))
}

struct DxvaDevice {
    dev: ID3D11Device5,
    ctx: ID3D11DeviceContext4,
    luid: u64,
    ordinal: u32,
    /// HEVC sessions decode here.
    cpu: Option<Arc<dyn Device>>,
}

unsafe impl Send for DxvaDevice {}
unsafe impl Sync for DxvaDevice {}

impl Device for DxvaDevice {
    fn backend(&self) -> &'static BackendInfo {
        gpu_general::BACKEND.info()
    }

    fn ordinal(&self) -> u32 {
        self.ordinal
    }

    fn wait_mode(&self) -> WaitMode {
        WaitMode::BlockingSync
    }

    fn luid(&self) -> u64 {
        self.luid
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
        "Direct3D 11: no keepalive".into()
    }

    fn decoder(self: Arc<Self>) -> Result<Box<dyn HwDecoder>, String> {
        let mut cf: Option<ID3D11Fence> = None;
        unsafe { self.dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut cf) }.map_err(|e| format!("CreateFence: {e}"))?;
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| format!("CreateEvent: {e}"))?;
        Ok(Box::new(DxvaSession {
            dev: self.dev.clone(),
            ctx: self.ctx.clone(),
            cpu: self.cpu.clone(),
            any: self,
            d3d: UnsafeCell::new(None),
            inner: UnsafeCell::new(None),
            parser: UnsafeCell::new(None),
            sink: UnsafeCell::new(None),
            tags: (0..MAX_SURFACES).map(|_| AtomicU64::new(0)).collect(),
            ctags: (0..MAX_SURFACES).map(|_| AtomicU64::new(0)).collect(),
            has_dec: AtomicBool::new(false),
            st: UnsafeCell::new(St { copy_fence: cf, ..St::default() }),
            mp: UnsafeCell::new(MapSt {
                event,
                buf: Vec::new(),
                packed: Vec::new(),
                scaler: None,
                pic: Pic420::default(),
                mapped: None,
            }),
        }))
    }

    fn host_copy(self: Arc<Self>) -> Result<Box<dyn HostCopy>, String> {
        Ok(bridge::host_copy())
    }

    fn d3d11_copy(self: Arc<Self>, _hp: bool, _bw: bool) -> Result<Box<dyn D3d11Copy>, String> {
        Err(crate::unsupported("Direct3D 11 (readback device)", "copies to D3D11"))
    }

    fn planes(&self) -> Box<dyn PlaneSet> {
        bridge::planes()
    }

    fn shared_texture(&self, _name: &str, _w: u32, _h: u32) -> Result<Box<dyn SharedTexture>, String> {
        Err(crate::unsupported("Direct3D 11 (readback device)", "shared textures"))
    }

    fn register_host(&self, _slots: &[*mut u8], _len: usize) -> Status {
        Status::OK // the readback is a memcpy
    }

    unsafe fn unregister_host(&self, _slots: &[*mut u8]) {}
}

/// Decode-thread state the mapper reads between a picture's hand-off and its release.
#[derive(Default)]
struct St {
    tex: Option<ID3D11Texture2D>,
    fence: Option<ID3D11Fence>,
    /// Even crop (l, t, w, h) and output size.
    crop: (u32, u32, u32, u32),
    target: (u32, u32),
    /// Per surface: the crop, copied right after its decode (a copy queued later would wait
    /// for every decode queued before it, the array being one resource).
    staging: Vec<ID3D11Texture2D>,
    /// Size of the staging textures: the crop, or the output size when `scale` is up.
    staged: (u32, u32),
    /// Crop to output size on the GPU; None: same size, or the CPU scales in `map`.
    scale: Option<GpuScale>,
    copy_fence: Option<ID3D11Fence>,
    copy_value: u64,
}

/// The video processor scaling a decoded slice into `out` (NV12 at the output size). Reading
/// back 12 MP and box-scaling it on the CPU took the mapper about 1 s a picture in a debug
/// build (photo-mode 4032x3024 to 1080p) and still ~20 ms optimized.
struct GpuScale {
    vctx: ID3D11VideoContext,
    vp: ID3D11VideoProcessor,
    inputs: Vec<ID3D11VideoProcessorInputView>,
    out: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
}

impl GpuScale {
    /// Slices of `tex` (`n` surfaces, coded size `cw` x `ch`), crop `(l, t, w, h)`, to `tw` x `th`.
    #[allow(clippy::too_many_arguments)]
    fn new(
        dev: &ID3D11Device5,
        ctx: &ID3D11DeviceContext4,
        tex: &ID3D11Texture2D,
        n: u32,
        (cw, ch): (u32, u32),
        (l, t, w, h): (u32, u32, u32, u32),
        (tw, th): (u32, u32),
    ) -> Result<GpuScale, String> {
        unsafe {
            let vdev: ID3D11VideoDevice = dev.cast().map_err(|e| format!("no video device: {e}"))?;
            let vctx: ID3D11VideoContext = ctx.cast().map_err(|e| format!("no video context: {e}"))?;
            let rate = DXGI_RATIONAL { Numerator: 30, Denominator: 1 };
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: cw,
                InputHeight: ch,
                OutputFrameRate: rate,
                OutputWidth: tw,
                OutputHeight: th,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&cd).map_err(|e| format!("video processor enumerator: {e}"))?;
            let fs = en.CheckVideoProcessorFormat(DXGI_FORMAT_NV12).map_err(|e| format!("video processor NV12: {e}"))?;
            let need = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
            if fs & need != need {
                return Err("the video processor cannot scale NV12 to NV12".into());
            }
            let vp = vdev.CreateVideoProcessor(&en, 0).map_err(|e| format!("video processor: {e}"))?;
            let mut inputs = Vec::with_capacity(n as usize);
            for k in 0..n {
                let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: k } },
                };
                let mut v = None;
                vdev.CreateVideoProcessorInputView(tex, &en, &d, Some(&mut v)).map_err(|e| format!("video processor input view {k}: {e}"))?;
                inputs.push(v.ok_or("no input view")?);
            }
            let od = D3D11_TEXTURE2D_DESC {
                Width: tw,
                Height: th,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut out = None;
            dev.CreateTexture2D(&od, None, Some(&mut out)).map_err(|e| format!("scaled texture {tw}x{th}: {e}"))?;
            let out: ID3D11Texture2D = out.ok_or("no scaled texture")?;
            let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut ov = None;
            vdev.CreateVideoProcessorOutputView(&out, &en, &ovd, Some(&mut ov)).map_err(|e| format!("video processor output view: {e}"))?;
            let out_view = ov.ok_or("no output view")?;
            // same colour space in and out: a pure resample, no conversion or enhancement
            let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &cs);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            let src = RECT { left: l as i32, top: t as i32, right: (l + w) as i32, bottom: (t + h) as i32 };
            let dst = RECT { left: 0, top: 0, right: tw as i32, bottom: th as i32 };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst));
            Ok(GpuScale { vctx, vp, inputs, out, out_view })
        }
    }

    /// Queues slice `idx` scaled into `out`.
    fn blt(&self, idx: usize) -> bool {
        let Some(input) = self.inputs.get(idx) else { return false };
        let s = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: gpu_general::d3d::borrowed(input),
            ..Default::default()
        };
        unsafe { self.vctx.VideoProcessorBlt(&self.vp, &self.out_view, 0, &[s]) }.is_ok()
    }
}

/// Mapper-thread state.
struct MapSt {
    event: HANDLE,
    buf: Vec<u8>,
    packed: Vec<u8>,
    scaler: Option<gpu_cpu::scale::Scaler>,
    pic: Pic420,
    /// The surface whose staging texture is mapped.
    mapped: Option<usize>,
}

struct DxvaSession {
    any: Arc<dyn Device>,
    dev: ID3D11Device5,
    ctx: ID3D11DeviceContext4,
    cpu: Option<Arc<dyn Device>>,
    /// Decode thread.
    d3d: UnsafeCell<Option<D3dDecoder>>,
    /// The HEVC session on the CPU, while the stream is HEVC.
    inner: UnsafeCell<Option<Box<dyn HwDecoder>>>,
    parser: UnsafeCell<Option<Box<h264_config::Parser>>>,
    sink: UnsafeCell<Option<*mut dyn ParserSink>>,
    tags: Vec<AtomicU64>,
    /// Copy fence value per surface.
    ctags: Vec<AtomicU64>,
    has_dec: AtomicBool,
    st: UnsafeCell<St>,
    mp: UnsafeCell<MapSt>,
}

unsafe impl Send for DxvaSession {}
unsafe impl Sync for DxvaSession {}

impl Drop for DxvaSession {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.mp.get_mut().event);
        }
    }
}

impl DxvaSession {
    fn inner(&self) -> Option<&dyn HwDecoder> {
        unsafe { (*self.inner.get()).as_deref() }
    }

    #[allow(clippy::mut_from_ref)]
    fn st(&self) -> &mut St {
        unsafe { &mut *self.st.get() }
    }

    #[allow(clippy::mut_from_ref)]
    fn mp(&self) -> &mut MapSt {
        unsafe { &mut *self.mp.get() }
    }

    #[allow(clippy::mut_from_ref)]
    fn d3d(&self) -> Result<&mut D3dDecoder, String> {
        let d = unsafe { &mut *self.d3d.get() };
        if d.is_none() {
            *d = Some(D3dDecoder::new(&self.dev, &self.ctx)?);
        }
        Ok(d.as_mut().unwrap())
    }

    /// The built-in parser's picture: fill, sequence change, decode (the camera's own order).
    fn parse_picture(&self, au: &[u8]) -> Status {
        let (Some(parser), Some(sink)) = (unsafe { (*self.parser.get()).as_deref_mut() }, unsafe { *self.sink.get() }) else {
            return Status::FAILED;
        };
        let (mut pic, changed, seq, curr) = match parser.parse_annexb(au) {
            Ok(Some(p)) => (self.fill_h264(&p), p.info.sequence_changed, *p.sequence, p.info.curr_pic_idx),
            Ok(None) => return Status::OK,
            Err(_) => return Status::FAILED,
        };
        if changed {
            let n = unsafe { (*sink).sequence(&SeqFormat::from_h264(&seq)) };
            if n <= 0 {
                return Status::FAILED;
            }
            parser.set_num_surfaces(n as u32);
            if curr >= n {
                // fewer surfaces than the picture index: restart the IDR at surface 0
                parser.reset();
                parser.set_num_surfaces(n as u32);
                pic = match parser.parse_annexb(au) {
                    Ok(Some(p)) => self.fill_h264(&p),
                    Ok(None) => return Status::OK,
                    Err(_) => return Status::FAILED,
                };
            }
        }
        unsafe { (*sink).decode(pic) };
        Status::OK
    }

    fn staging(&self, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
        let d = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut t: Option<ID3D11Texture2D> = None;
        unsafe { self.dev.CreateTexture2D(&d, None, Some(&mut t)) }.map_err(|e| format!("staging texture {w}x{h}: {e}"))?;
        t.ok_or_else(|| "CreateTexture2D returned nothing".into())
    }
}

impl HwDecoder for DxvaSession {
    fn device(&self) -> &Arc<dyn Device> {
        &self.any
    }

    fn has_decoder(&self) -> bool {
        match self.inner() {
            Some(i) => i.has_decoder(),
            None => self.has_dec.load(Ordering::Acquire),
        }
    }

    fn has_parser(&self) -> bool {
        match self.inner() {
            Some(i) => i.has_parser(),
            None => unsafe { (*self.parser.get()).is_some() },
        }
    }

    fn create_parser(&self, codec: Codec, sink: *mut dyn ParserSink) -> Result<(), String> {
        if let Some(i) = unsafe { (*self.inner.get()).take() } {
            i.teardown(&mut || {});
        }
        self.has_dec.store(false, Ordering::Release);
        if codec == Codec::Hevc {
            let cpu = self.cpu.clone().ok_or("Direct3D 11: no HEVC decoder (and the CPU is not allowed)")?;
            let i = cpu.decoder()?;
            i.create_parser(codec, sink)?;
            unsafe { *self.inner.get() = Some(i) };
            return Ok(());
        }
        self.d3d()?;
        unsafe {
            *self.parser.get() = Some(Box::new(h264_config::Parser::new()));
            *self.sink.get() = Some(sink);
        }
        Ok(())
    }

    fn destroy_parser(&self) {
        match self.inner() {
            Some(i) => i.destroy_parser(),
            None => unsafe { *self.parser.get() = None },
        }
    }

    fn create_decoder(&self, f: &SeqFormat, src: Rect, target: (u32, u32), o: &DecoderOptions) -> Result<Created, String> {
        if let Some(i) = self.inner() {
            return i.create_decoder(f, src, target, o);
        }
        self.has_dec.store(false, Ordering::Release);
        let n = (f.min_num_decode_surfaces as u32 + 4).clamp(4, MAX_SURFACES as u32);
        let d = self.d3d()?;
        let tex = d.configure(f.coded_width, f.coded_height, n)?;
        let (l, t) = (src.l.max(0) as u32 & !1, src.t.max(0) as u32 & !1);
        let w = ((src.r - src.l).max(2) as u32).min(f.coded_width - l) & !1;
        let h = ((src.b - src.t).max(2) as u32).min(f.coded_height - t) & !1;
        let (tw, th) = (target.0.max(2) & !1, target.1.max(2) & !1);
        let fence = d.fence().clone();
        let st = self.st();
        st.scale = None;
        // another output size: scale on the GPU, else (no video processor) on the CPU in `map`
        if (tw, th) != (w, h) {
            st.scale = GpuScale::new(&self.dev, &self.ctx, &tex, n, (f.coded_width, f.coded_height), (l, t, w, h), (tw, th)).ok();
        }
        let staged = if st.scale.is_some() { (tw, th) } else { (w, h) };
        st.staging = (0..n).map(|_| self.staging(staged.0, staged.1)).collect::<Result<Vec<_>, _>>()?;
        st.staged = staged;
        st.tex = Some(tex);
        st.fence = Some(fence);
        st.crop = (l, t, w, h);
        st.target = (tw, th);
        for t in &self.tags {
            t.store(0, Ordering::Relaxed);
        }
        self.has_dec.store(true, Ordering::Release);
        Ok(Created { num_surfaces: n, max_w: f.coded_width, max_h: f.coded_height, target_w: tw, target_h: th })
    }

    fn destroy_decoder(&self) {
        if let Some(i) = self.inner() {
            return i.destroy_decoder();
        }
        self.has_dec.store(false, Ordering::Release);
    }

    fn reconfigure(&self, f: &SeqFormat, target: (u32, u32), n: u32, src: Rect) -> bool {
        self.inner().is_some_and(|i| i.reconfigure(f, target, n, src))
    }

    fn fill_h264(&self, p: &h264_config::Picture<'_>) -> Pic {
        let ok = self.d3d().and_then(|d| d.fill(p)).is_ok();
        // non-null: filled (the buffers live in the D3D11 decoder)
        let raw = if ok { std::ptr::NonNull::<c_void>::dangling().as_ptr() } else { std::ptr::null_mut() };
        Pic { raw, idx: p.info.curr_pic_idx, intra: p.info.intra }
    }

    fn decode_picture(&self, pic: Pic) -> Status {
        if let Some(i) = self.inner() {
            return i.decode_picture(pic);
        }
        if pic.raw.is_null() || !self.has_decoder() {
            return Status::FAILED;
        }
        if self.d3d().and_then(|d| d.submit(&self.tags)).is_err() {
            return Status::FAILED;
        }
        let st = self.st();
        let (Some(tex), Some(cf), Some(sg)) = (&st.tex, &st.copy_fence, st.staging.get(pic.idx as usize)) else {
            return Status::FAILED;
        };
        let (l, t, w, h) = st.crop;
        st.copy_value += 1;
        unsafe {
            match &st.scale {
                Some(s) => {
                    if !s.blt(pic.idx as usize) {
                        return Status::FAILED;
                    }
                    self.ctx.CopyResource(sg, &s.out);
                }
                None => {
                    let bx = D3D11_BOX { left: l, top: t, front: 0, right: l + w, bottom: t + h, back: 1 };
                    self.ctx.CopySubresourceRegion(sg, 0, 0, 0, 0, tex, pic.idx as u32, Some(&bx));
                }
            }
            let _ = self.ctx.Signal(cf, st.copy_value);
            self.ctx.Flush();
        }
        self.ctags[pic.idx as usize].store(st.copy_value, Ordering::Release);
        Status::OK
    }

    fn parse(&self, data: &[u8], eop: bool, ts: i64) -> Status {
        if let Some(i) = self.inner() {
            return i.parse(data, eop, ts);
        }
        if !eop {
            let Some(parser) = (unsafe { (*self.parser.get()).as_deref_mut() }) else { return Status::FAILED };
            return if parser.put_params(data).is_ok() { Status::OK } else { Status::FAILED };
        }
        self.parse_picture(data)
    }

    fn flush(&self) {
        if let Some(i) = self.inner() {
            i.flush();
        }
    }

    fn wait_decode_status(&self, idx: i32, before_deadline: &dyn Fn() -> bool) -> DecodeStatus {
        if let Some(i) = self.inner() {
            return i.wait_decode_status(idx, before_deadline);
        }
        let (Some(f), Some(tag)) = (&self.st().fence, self.tags.get(idx as usize)) else { return DecodeStatus::Error };
        let want = tag.load(Ordering::Acquire);
        loop {
            if unsafe { f.GetCompletedValue() } >= want {
                return DecodeStatus::Success;
            }
            if !before_deadline() {
                return DecodeStatus::InProgress;
            }
            std::thread::yield_now();
        }
    }

    fn map(&self, idx: i32, stream: StreamRef) -> (Status, DevPtr, u32) {
        if let Some(i) = self.inner() {
            return i.map(idx, stream);
        }
        let st = self.st();
        let ((w, h), (tw, th)) = (st.staged, st.target);
        let (Some(cf), Some(sg), Some(want)) = (&st.copy_fence, st.staging.get(idx as usize), self.ctags.get(idx as usize)) else {
            return (Status::FAILED, 0, 0);
        };
        let want = want.load(Ordering::Acquire);
        let mp = self.mp();
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            // sleep on the copy here, so the Map below does not wait inside the device lock
            if cf.GetCompletedValue() < want && cf.SetEventOnCompletion(want, mp.event).is_ok() {
                WaitForSingleObject(mp.event, 1000);
            }
            if self.ctx.Map(sg, 0, D3D11_MAP_READ, 0, Some(&mut m)).is_err() {
                return (Status::FAILED, 0, 0);
            }
        }
        let (p, pitch) = (m.pData as *const u8, m.RowPitch as usize);
        if (tw, th) == (w, h) {
            mp.pic = Pic420 { y: p, u: unsafe { p.add(pitch * h as usize) }, v: std::ptr::null(), sy: pitch, suv: pitch, w, h };
            mp.mapped = Some(idx as usize);
            return (Status::OK, &mp.pic as *const Pic420 as DevPtr, pitch as u32);
        }
        // another output size: the presenter's footprint (box) filter on the CPU
        let (wu, hu, twu, thu) = (w as usize, h as usize, tw as usize, th as usize);
        mp.packed.resize(wu * hu * 3 / 2, 0);
        unsafe {
            // NV12: chroma rows follow luma at pitch * h
            for r in 0..hu * 3 / 2 {
                std::ptr::copy_nonoverlapping(p.add(r * pitch), mp.packed.as_mut_ptr().add(r * wu), wu);
            }
            self.ctx.Unmap(sg, 0);
        }
        mp.buf.resize(twu * thu * 3 / 2, 0);
        let scaler = mp.scaler.get_or_insert_with(gpu_cpu::scale::Scaler::new);
        let (y, uv) = mp.packed.split_at(wu * hu);
        let (dy, duv) = mp.buf.split_at_mut(twu * thu);
        if scaler.scale_nv12(y, uv, w, h, dy, duv, tw, th).is_err() {
            return (Status::FAILED, 0, 0);
        }
        let b = mp.buf.as_ptr();
        mp.pic = Pic420 { y: b, u: unsafe { b.add(twu * thu) }, v: std::ptr::null(), sy: twu, suv: twu, w: tw, h: th };
        (Status::OK, &mp.pic as *const Pic420 as DevPtr, twu as u32)
    }

    fn unmap(&self, p: DevPtr) {
        if let Some(i) = self.inner() {
            return i.unmap(p);
        }
        let mp = self.mp();
        if let Some(t) = mp.mapped.take().and_then(|i| self.st().staging.get(i)) {
            unsafe { self.ctx.Unmap(t, 0) };
        }
    }

    fn teardown(&self, between: &mut dyn FnMut()) {
        if let Some(i) = unsafe { (*self.inner.get()).take() } {
            i.teardown(&mut || {});
        }
        self.destroy_parser();
        self.destroy_decoder();
        between();
        unsafe { *self.d3d.get() = None };
        self.st().scale = None;
        self.st().staging.clear();
    }
}
