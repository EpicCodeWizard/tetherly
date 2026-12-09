//! gpu-nvidia as a `gpu_core` backend: the shared CUDA context as a [`Device`], NVDEC sessions,
//! readback, D3D11 copies and shared-texture imports behind the neutral traits.

use crate::context::{self, ContextOptions, Gpu, KeepaliveUser, Sched};
use crate::interop::{CopyStream, Imported, Planes};
use crate::nvdec::{self, Nvdec, OwnPics};
use crate::readback::{self, Readback};
use gpu_core::hw::*;
use gpu_core::{Backend, BackendInfo, DeviceOptions, Job, Kind, WaitMode};
use std::any::Any;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Graphics::Direct3D11::{ID3D11Fence, ID3D11Texture2D};

pub static BACKEND: NvBackend = NvBackend;

static INFO: BackendInfo = BackendInfo {
    id: "nvidia",
    name: "NVIDIA",
    kind: Kind::Vendor { pci_id: context::VENDOR_ID },
};

pub struct NvBackend;

impl Backend for NvBackend {
    fn info(&self) -> &'static BackendInfo {
        &INFO
    }

    fn probe(&self) -> Result<(), String> {
        context::probe()
    }

    fn can(&self, job: Job) -> Result<(), String> {
        match job {
            Job::H264Decode
            | Job::HevcDecode
            | Job::ReadbackToCpu
            | Job::CopyToD3d11
            | Job::SharedTexture => context::probe(),
            _ => Err(gpu_core::unsupported(INFO.name, job.name())),
        }
    }

    fn report(&self, ordinal: u32, job: Job, shared: bool) -> Result<String, String> {
        match job {
            Job::H264Decode | Job::HevcDecode => nvdec::probe(
                ordinal,
                if shared { nvdec::ProbeContext::Shared } else { nvdec::ProbeContext::Temporary },
            ),
            _ => self.can(job).map(|()| INFO.name.to_string()),
        }
    }

    fn open(&self, o: &DeviceOptions) -> Result<Arc<dyn Device>, String> {
        nvdec::init_driver()?;
        nvdec::device(o.ordinal)?;
        let sched = match o.wait {
            WaitMode::Spin => Sched::Spin,
            WaitMode::BlockingSync => Sched::BlockingSync,
        };
        let g = Gpu::acquire(&ContextOptions { ordinal: o.ordinal, sched })?;
        Ok(Arc::new(NvDevice { g }))
    }

    fn luid(&self, ordinal: u32) -> Option<u64> {
        crate::interop::device_luid(ordinal)
    }

    fn clear_thread(&self) {
        drop(context::current_scope());
    }

    fn warm(&self) -> Result<String, String> {
        context::warm_process()
    }

    fn release_warm(&self) -> bool {
        context::release_warm()
    }

    fn live_devices(&self) -> usize {
        context::live_contexts()
    }

    fn devices_created(&self) -> u64 {
        context::contexts_created()
    }

    fn wait_released(&self, timeout: Duration) -> bool {
        context::wait_released(timeout)
    }
}

/// The shared CUDA context.
pub struct NvDevice {
    g: Gpu,
}

impl NvDevice {
    /// The context itself, for this crate's own tests and tools.
    pub fn gpu(&self) -> &Gpu {
        &self.g
    }
}

impl Device for NvDevice {
    fn backend(&self) -> &'static BackendInfo {
        &INFO
    }

    fn ordinal(&self) -> u32 {
        self.g.ordinal()
    }

    fn wait_mode(&self) -> WaitMode {
        match self.g.sched() {
            Sched::Spin => WaitMode::Spin,
            Sched::BlockingSync => WaitMode::BlockingSync,
        }
    }

    fn luid(&self) -> u64 {
        crate::interop::luid_of(self.g.device())
    }

    fn error_text(&self, s: Status) -> String {
        nvdec::error_text(s.0)
    }

    fn enter(&self) -> Guard<'_> {
        Guard::new(self.g.push())
    }

    fn make_current(&self) {
        self.g.make_current();
    }

    fn quiesce(&self) -> Guard<'static> {
        Guard::new(self.g.quiesce())
    }

    fn keepalive(&self, cfg: &KeepaliveConfig) -> Box<dyn Keepalive> {
        let mode = match cfg.mode {
            KeepaliveMode::Yield => context::KeepaliveMode::Yield,
            KeepaliveMode::Kernel => context::KeepaliveMode::Kernel,
            KeepaliveMode::Copy => context::KeepaliveMode::Copy,
            KeepaliveMode::Memset => context::KeepaliveMode::Memset,
        };
        Box::new(NvKeepalive(self.g.keepalive(context::KeepaliveConfig {
            name: cfg.name.clone(),
            mode,
            warm_before_first_picture: cfg.warm_before_first_picture,
        })))
    }

    fn keepalive_status(&self) -> String {
        self.g.keepalive_status()
    }

    fn queue_priority_range(&self) -> (i32, i32) {
        self.g.stream_priority_range()
    }

    fn decoder(self: Arc<Self>) -> Result<Box<dyn HwDecoder>, String> {
        let nv = Nvdec::default();
        {
            let _cur = self.g.push();
            nv.create_lock(&self.g)?;
        }
        nv.attach(self.g.clone());
        Ok(Box::new(NvDecoder {
            any: self.clone(),
            dev: self,
            nv,
            own: UnsafeCell::new(OwnPics::default()),
            sink: UnsafeCell::new(None),
            torn: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    fn host_copy(self: Arc<Self>) -> Result<Box<dyn HostCopy>, String> {
        let rb = Readback::default();
        {
            let _cur = self.g.push();
            rb.init(&self.g)?;
        }
        Ok(Box::new(NvHostCopy { rb, _dev: self }))
    }

    fn d3d11_copy(
        self: Arc<Self>,
        high_priority: bool,
        block_wait: bool,
    ) -> Result<Box<dyn D3d11Copy>, String> {
        let cs = {
            let _cur = self.g.push();
            CopyStream::new(&self.g, high_priority, block_wait)?
        };
        Ok(Box::new(NvCopy { cs }))
    }

    fn planes(&self) -> Box<dyn PlaneSet> {
        Box::new(NvPlanes(Planes::default()))
    }

    fn shared_texture(&self, name: &str, w: u32, h: u32) -> Result<Box<dyn SharedTexture>, String> {
        let _cur = self.g.push();
        Ok(Box::new(NvShared(Imported::open(name, w, h)?)))
    }

    fn register_host(&self, slots: &[*mut u8], len: usize) -> Status {
        Status(readback::register_slots(slots, len))
    }

    unsafe fn unregister_host(&self, slots: &[*mut u8]) {
        unsafe { readback::unregister_slots(self.g.context(), slots) };
    }
}

struct NvKeepalive(KeepaliveUser);

impl Keepalive for NvKeepalive {
    #[inline]
    fn note_picture(&self) {
        self.0.note_picture();
    }
    #[inline]
    fn frame_begin(&self) {
        self.0.frame_begin();
    }
    #[inline]
    fn frame_end(&self) {
        self.0.frame_end();
    }
    fn set_done_fence(&self, f: ID3D11Fence) {
        self.0.set_done_fence(f);
    }
    #[inline]
    fn note_gpu_work(&self, v: u64) {
        self.0.note_gpu_work(v);
    }
    fn leave(&self) {
        self.0.leave();
    }
}

/// The neutral parser sink behind NVDEC's monomorphised callbacks.
struct DynSink(*mut dyn ParserSink);

impl nvdec::ParserSink for DynSink {
    unsafe fn sequence(this: *mut Self, f: &nvdec::SeqFormat) -> i32 {
        unsafe { (*(*this).0).sequence(&seq_in(f)) }
    }
    unsafe fn decode(this: *mut Self, pic: nvdec::Pic) -> i32 {
        unsafe { (*(*this).0).decode(pic_in(pic)) }
    }
}

fn codec_in(c: i32) -> Codec {
    if c == nvdec::CODEC_HEVC { Codec::Hevc } else { Codec::H264 }
}

fn codec_out(c: Codec) -> i32 {
    match c {
        Codec::H264 => nvdec::CODEC_H264,
        Codec::Hevc => nvdec::CODEC_HEVC,
    }
}

fn seq_in(f: &nvdec::SeqFormat) -> SeqFormat {
    let a = f.display_area;
    SeqFormat {
        // a codec the parser was not made for can only be refused
        codec: codec_in(f.codec),
        chroma_format: if f.codec == nvdec::CODEC_H264 || f.codec == nvdec::CODEC_HEVC {
            f.chroma_format
        } else {
            -1
        },
        bit_depth_luma_minus8: f.bit_depth_luma_minus8,
        min_num_decode_surfaces: f.min_num_decode_surfaces,
        coded_width: f.coded_width,
        coded_height: f.coded_height,
        display_area: Rect { l: a.l, t: a.t, r: a.r, b: a.b },
        full_range: f.full_range,
        matrix: f.matrix,
    }
}

fn rect_out(r: Rect) -> nvdec::Rect {
    nvdec::Rect { l: r.l, t: r.t, r: r.r, b: r.b }
}

fn seq_out(f: &SeqFormat) -> nvdec::SeqFormat {
    nvdec::SeqFormat {
        codec: codec_out(f.codec),
        chroma_format: f.chroma_format,
        bit_depth_luma_minus8: f.bit_depth_luma_minus8,
        min_num_decode_surfaces: f.min_num_decode_surfaces,
        coded_width: f.coded_width,
        coded_height: f.coded_height,
        display_area: rect_out(f.display_area),
        full_range: f.full_range,
        matrix: f.matrix,
    }
}

#[inline]
fn pic_in(p: nvdec::Pic) -> Pic {
    Pic { raw: p.raw(), idx: p.idx(), intra: p.intra() }
}

/// One NVDEC session.
struct NvDecoder {
    dev: Arc<NvDevice>,
    any: Arc<dyn Device>,
    nv: Nvdec,
    /// Decode thread only.
    own: UnsafeCell<OwnPics>,
    /// The parser's sink box (its address is the parser's user data); decode thread only.
    sink: UnsafeCell<Option<Box<DynSink>>>,
    torn: std::sync::atomic::AtomicBool,
}

impl Drop for NvDecoder {
    fn drop(&mut self) {
        if !self.torn.load(std::sync::atomic::Ordering::Acquire) {
            self.nv.teardown(|| {});
        }
    }
}

unsafe impl Send for NvDecoder {}
unsafe impl Sync for NvDecoder {}

impl HwDecoder for NvDecoder {
    fn device(&self) -> &Arc<dyn Device> {
        &self.any
    }

    #[inline]
    fn has_decoder(&self) -> bool {
        self.nv.has_decoder()
    }

    #[inline]
    fn has_parser(&self) -> bool {
        self.nv.has_parser()
    }

    fn create_parser(&self, codec: Codec, sink: *mut dyn ParserSink) -> Result<(), String> {
        let slot = unsafe { &mut *self.sink.get() };
        let b = slot.insert(Box::new(DynSink(sink)));
        let p = &mut **b as *mut DynSink;
        let _cur = self.dev.g.push();
        self.nv.create_parser(codec_out(codec), p)
    }

    fn destroy_parser(&self) {
        self.nv.destroy_parser();
    }

    fn create_decoder(
        &self,
        f: &SeqFormat,
        src: Rect,
        target: (u32, u32),
        o: &DecoderOptions,
    ) -> Result<Created, String> {
        let c = self.nv.create_decoder(
            &seq_out(f),
            rect_out(src),
            target,
            &nvdec::DecoderOptions { output_surfaces: o.output_surfaces, square_max: o.square_max },
        )?;
        Ok(Created {
            num_surfaces: c.num_surfaces,
            max_w: c.max_w,
            max_h: c.max_h,
            target_w: c.target_w,
            target_h: c.target_h,
        })
    }

    fn destroy_decoder(&self) {
        self.nv.destroy_decoder();
    }

    fn reconfigure(&self, f: &SeqFormat, target: (u32, u32), num_surfaces: u32, src: Rect) -> bool {
        self.nv.reconfigure(&seq_out(f), target, num_surfaces, rect_out(src))
    }

    #[inline]
    fn fill_h264(&self, p: &h264_config::Picture<'_>) -> Pic {
        pic_in(unsafe { &mut *self.own.get() }.fill(p))
    }

    #[inline]
    fn decode_picture(&self, pic: Pic) -> Status {
        Status(self.nv.decode_picture(nvdec::Pic::from_raw(pic.raw)))
    }

    #[inline]
    fn parse(&self, data: &[u8], eop: bool, ts: i64) -> Status {
        Status(self.nv.parse(data.as_ptr(), data.len(), eop, ts))
    }

    fn flush(&self) {
        self.nv.flush();
    }

    #[inline]
    fn wait_decode_status(&self, idx: i32, before_deadline: &dyn Fn() -> bool) -> DecodeStatus {
        match self.nv.wait_decode_status(idx, before_deadline) {
            nvdec::DECODE_STATUS_IN_PROGRESS => DecodeStatus::InProgress,
            nvdec::DECODE_STATUS_SUCCESS => DecodeStatus::Success,
            nvdec::DECODE_STATUS_ERROR => DecodeStatus::Error,
            nvdec::DECODE_STATUS_ERROR_CONCEALED => DecodeStatus::Concealed,
            s => DecodeStatus::Unknown(s),
        }
    }

    #[inline]
    fn map(&self, idx: i32, stream: StreamRef) -> (Status, DevPtr, u32) {
        let (r, p, pitch) = self.nv.map(idx, stream.0);
        (Status(r), p, pitch)
    }

    #[inline]
    fn unmap(&self, p: DevPtr) {
        self.nv.unmap(p);
    }

    fn teardown(&self, between: &mut dyn FnMut()) {
        if !self.torn.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.nv.teardown(between);
        }
    }
}

struct NvHostCopy {
    rb: Readback,
    _dev: Arc<NvDevice>,
}

impl HostCopy for NvHostCopy {
    #[inline]
    fn stream(&self) -> StreamRef {
        StreamRef(self.rb.stream())
    }

    #[inline]
    fn wait_done(&self, block: bool) -> Status {
        Status(self.rb.wait_dma_event(block))
    }

    #[inline]
    fn staging(&self) -> *mut u8 {
        self.rb.staging()
    }

    fn alloc_staging(&self, bytes: usize) -> bool {
        self.rb.alloc_staging(bytes)
    }

    #[inline]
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
    ) -> Status {
        Status(unsafe {
            self.rb
                .queue_readback(dst, src, pitch, w, h, dst_stride, uv_offset, bytes, linear, first)
        })
    }

    fn readback_ms(&self) -> Option<f32> {
        self.rb.readback_gpu_ms()
    }

    fn copy_to_shared(
        &self,
        tex: &dyn SharedTexture,
        src: DevPtr,
        pitch: u32,
        w: u32,
        h: u32,
        row: u32,
        before_deadline: &dyn Fn() -> bool,
    ) -> Status {
        let Some(t) = tex.as_any().downcast_ref::<NvShared>() else {
            return Status::FAILED;
        };
        Status(self.rb.copy_to_texture(&t.0, src, pitch, w, h, row, before_deadline))
    }

    fn destroy_events(&self) {
        self.rb.destroy_events();
    }

    fn free_staging(&self) {
        self.rb.free_staging();
    }
}

struct NvShared(Imported);

unsafe impl Send for NvShared {}

impl SharedTexture for NvShared {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct NvPlanes(Planes);

unsafe impl Send for NvPlanes {}

impl PlaneSet for NvPlanes {
    fn create_events(&mut self) {
        self.0.create_events();
    }

    fn register(&mut self, y: &ID3D11Texture2D, uv: &ID3D11Texture2D) -> Result<(), String> {
        self.0.register(y, uv)
    }

    fn import(
        &mut self,
        plane: Plane,
        handle: *mut c_void,
        w: u32,
        h: u32,
        channels: u32,
    ) -> Result<(), String> {
        let p = match plane {
            Plane::Y => crate::interop::Plane::Y,
            Plane::Uv => crate::interop::Plane::Uv,
        };
        self.0.import(p, handle, w, h, channels)
    }

    #[inline]
    fn take_copy_ms(&mut self) -> Option<f32> {
        self.0.take_copy_ms()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn release(self: Box<Self>) {
        self.0.release();
    }
}

struct NvCopy {
    cs: CopyStream,
}

impl D3d11Copy for NvCopy {
    fn priority(&self) -> i32 {
        self.cs.priority()
    }

    #[inline]
    fn stream(&self) -> StreamRef {
        StreamRef(self.cs.raw())
    }

    fn sync_token(&self) -> SyncToken {
        SyncToken { raw: self.cs.bits(), sync: crate::interop::synchronize_bits }
    }

    fn import_fences(&mut self, write: *mut c_void, read: *mut c_void) -> Result<(), String> {
        self.cs.import_fences(write, read)
    }

    fn synchronize(&self) -> Status {
        Status(self.cs.synchronize())
    }

    #[inline]
    fn wait_read(&self, value: u64) -> Status {
        Status(self.cs.wait_read(value))
    }

    #[inline]
    fn signal_write(&self, value: u64) -> Status {
        Status(self.cs.signal_write(value))
    }

    #[inline]
    fn copy(
        &self,
        p: &mut dyn PlaneSet,
        res: Status,
        src: DevPtr,
        pitch: u32,
        w: u32,
        h: u32,
        legacy: bool,
    ) -> Status {
        let Some(p) = p.as_any_mut().downcast_mut::<NvPlanes>() else {
            return Status::FAILED;
        };
        Status(self.cs.copy(&mut p.0, res.0, src, pitch, w, h, legacy))
    }

    #[inline]
    fn record_copy_done(&self) {
        self.cs.record_copy_done();
    }

    #[inline]
    fn sync_copy_done(&self) {
        self.cs.sync_copy_done();
    }

    #[inline]
    fn spin_copy_done(&self) {
        self.cs.spin_copy_done();
    }

    fn read_back(&self, p: &dyn PlaneSet, w: u32, h: u32, legacy: bool, nv12: &mut [u8]) -> bool {
        match p.as_any().downcast_ref::<NvPlanes>() {
            Some(p) => self.cs.read_back(&p.0, w, h, legacy, nv12),
            None => false,
        }
    }

    fn release(&mut self) {
        self.cs.release();
    }
}
