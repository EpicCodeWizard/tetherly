//! The decoder front: h264-config (default) or the backend's built-in parser, decoding on the
//! hardware decoder `gpu::open` gives (driven by `crate::hwdec`) or Direct3D 11 video
//! (`gpu::d3d11`). Runs on T0, one picture per parse call; decode order = display order.

use crate::frame::*;
use crate::log::{Ev, EvSrc, hot_event};
use crate::options::{DecoderBackend, GpuWait, H264Parser, Keepalive, Options};
use crate::qpc::qpc;
use crate::hwdec::{HwFront, HwHost, HwOptions};
pub use crate::hwdec::Codec;
use gpu::d3d11::d3d_decoder::{D3dDecoder, MAX_SURFACES};
use gpu::hw::{Device, KeepaliveMode, Status};
use gpu::{DeviceOptions, WaitMode};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device5, ID3D11DeviceContext4};

pub use crate::hwdec::GpuShared;
pub use gpu::surfaces::{SURF_FREE, SURF_MAPPING, SURF_QUEUED};
pub use gpu::video::{DecoderStats, PicItem, PictureSink, SendFence, VideoFormat};

/// Joins the process keepalive; on the D3D11 path this alone holds the shared device.
pub fn start_keepalive(gpu: &GpuShared, o: &Options) -> Result<String, String> {
    let mode = match o.keepalive {
        Keepalive::Off => return Ok("GPU keepalive off".into()),
        Keepalive::Yield => KeepaliveMode::Yield,
        Keepalive::Kernel => KeepaliveMode::Kernel,
        Keepalive::Memset => KeepaliveMode::Memset,
        Keepalive::Copy => KeepaliveMode::Copy,
    };
    gpu.start_keepalive(mode, &device_options(o))
}

pub fn device_options(o: &Options) -> DeviceOptions {
    DeviceOptions {
        ordinal: o.gpu_ordinal,
        // blocking sync: no driver thread spins; the presenter times the hot waits
        wait: if o.gpu_wait == GpuWait::Spin {
            WaitMode::Spin
        } else {
            WaitMode::BlockingSync
        },
    }
}

/// Everything but the hardware session: the format, the sink, the own parser and the D3D11 path.
struct Front {
    opt: Options,
    sink: Option<*mut dyn PictureSink>,
    shared: Arc<GpuShared>,
    fmt: VideoFormat,
    cur: FrameRecord,
    own: Option<Box<h264_config::params::Parser>>,
    d3d: Option<D3dDecoder>,
    codec: Codec,
}

/// `nv` first: the hardware session is torn down before the rest.
struct Inner {
    nv: Box<HwFront>,
    f: Front,
}

pub struct Decoder {
    inner: Box<Inner>,
}

unsafe impl Send for Decoder {}

impl HwHost for Front {
    fn fmt(&mut self) -> &mut VideoFormat {
        &mut self.fmt
    }

    fn has_sink(&self) -> bool {
        self.sink.is_some()
    }

    fn sink(&mut self) -> &mut dyn PictureSink {
        unsafe { &mut *self.sink.expect("decoder sink not set") }
    }

    fn after_decode(&mut self, r: Status, pic_idx: i32, intra: bool, tag: u64, surf_gen: u32) {
        let mut it = PicItem {
            pic_idx,
            stale: 0,
            tag,
            surf_gen,
            rec: self.cur,
        };
        it.rec.t_decode_submit = qpc();
        it.rec.width = self.fmt.width as u16;
        it.rec.height = self.fmt.height as u16;
        if intra {
            it.rec.flags |= FR_IDR;
        }
        if !r.ok() {
            self.shared
                .stats
                .decode_errors
                .fetch_add(1, Ordering::Relaxed);
            hot_event(EvSrc::Ingest, Ev::DecodeError, r.code(), 0);
            return;
        }
        self.shared.stats.submitted.fetch_add(1, Ordering::Relaxed);
        self.shared
            .last_pic_qpc
            .store(it.rec.t_decode_submit, Ordering::Relaxed);
        self.shared.note_picture();
        it.stale = (self.opt.catch_up && self.sink().backlog()) as u32;
        if !self.opt.keepalive_late_yield {
            self.shared.frame_begin();
        }
        self.sink().on_picture(&it);
    }
}

impl Decoder {
    /// Takes the shared device and parser (not on the D3D11 path); leaves no thread current.
    pub fn new(o: &Options) -> Result<Decoder, String> {
        Decoder::with_codec(o, Codec::H264)
    }

    /// As [`new`](Self::new) for `codec`. HEVC always takes the built-in parser and the
    /// hardware decoder (the own parser and the D3D11 decoder are H.264 only), whatever `o`
    /// asks for. Errs when no backend under the user's preference can decode `codec`.
    pub fn with_codec(o: &Options, codec: Codec) -> Result<Decoder, String> {
        Self::with_codec_shared(o, codec, GpuShared::create(o.gpu_ordinal)?)
    }

    /// [`Decoder::with_codec`] on a [`GpuShared`] made earlier (AirPlay builds its presenter on
    /// one before the phone says which codec it sends).
    pub fn with_codec_shared(o: &Options, codec: Codec, shared: Arc<GpuShared>) -> Result<Decoder, String> {
        let best = gpu::choose(codec.job(), gpu::pref())?;
        let mut o = o.clone();
        // a host-memory decoder (the CPU) takes whole access units: its own parser, no DXVA
        if best.info().kind == gpu::Kind::Cpu {
            o.parser = H264Parser::BuiltIn;
            o.decoder = DecoderBackend::Vendor;
        }
        let own = (codec == Codec::H264 && o.parser == H264Parser::Own)
            .then(|| Box::new(h264_config::params::Parser::new()));
        // no vendor decoder here (an AMD or Intel GPU today): DXVA decodes the own parser's pictures
        if best.info().kind == gpu::Kind::AnyGpu && own.is_some() && o.decoder == DecoderBackend::Vendor {
            crate::info!("no vendor decoder on this GPU: Direct3D 11 video decodes");
            o.decoder = DecoderBackend::D3d11;
        }
        let o = &o;
        let nv = HwFront::new(
            shared.clone(),
            HwOptions {
                resize: o.hw_resize,
                surface_guard: !o.test_no_surface_guard,
            },
        );
        let mut d = Decoder {
            inner: Box::new(Inner {
                nv,
                f: Front {
                    opt: o.clone(),
                    sink: None,
                    shared,
                    fmt: VideoFormat::default(),
                    cur: FrameRecord::default(),
                    own,
                    d3d: None,
                    codec,
                },
            }),
        };
        let host: *mut dyn HwHost = &mut d.inner.f;
        d.inner.nv.set_host(host);
        if d.inner.wants_hw_now() {
            d.inner.ensure_hw()?;
        }
        Ok(d)
    }

    /// The presenter. Must outlive every parse call.
    pub fn set_sink(&mut self, sink: *mut dyn PictureSink) {
        self.inner.f.sink = Some(sink);
    }

    pub fn shared(&self) -> &Arc<GpuShared> {
        &self.inner.f.shared
    }
    /// The hardware device, once opened.
    pub fn device(&self) -> Option<&Arc<dyn Device>> {
        self.inner.f.shared.device()
    }
    pub fn has_decoder(&self) -> bool {
        self.inner.nv.has_decoder() || self.inner.f.d3d.as_ref().is_some_and(|d| d.configured())
    }
    pub fn format(&self) -> VideoFormat {
        self.inner.f.fmt
    }
    pub fn effective_keepalive(&self) -> Keepalive {
        self.inner.f.opt.keepalive
    }
    pub fn describe(&self) -> String {
        let i = &self.inner.f;
        format!(
            "{}{} parser, {} decode",
            if i.codec == Codec::Hevc { "HEVC, " } else { "" },
            if i.own.is_some() {
                "own (h264-params)"
            } else {
                i.shared.device().map_or("built-in", |d| d.backend().name)
            },
            if i.d3d.is_some() {
                "Direct3D 11 video"
            } else {
                i.shared.device().map_or("hardware", |d| d.backend().name)
            }
        )
    }
    pub fn uses_d3d11(&self) -> bool {
        self.inner.f.d3d.is_some()
    }

    /// Call before any thread uses the device. Auto falls back to the vendor decoder when it
    /// cannot; d3d11 fails.
    pub fn attach_d3d(
        &mut self,
        dev: &ID3D11Device5,
        ctx: &ID3D11DeviceContext4,
    ) -> Result<(), String> {
        let i = &mut *self.inner;
        if i.f.opt.decoder == DecoderBackend::Vendor {
            return Ok(());
        }
        if i.f.own.is_none() {
            if i.f.codec == Codec::H264 {
                crate::info!("--decoder auto: the built-in parser was chosen, so the vendor decoder decodes");
            }
            return i.ensure_hw();
        }
        match D3dDecoder::new(dev, ctx) {
            Ok(d) => {
                i.f.shared.set_d3d_fence(d.fence().clone());
                i.f.d3d = Some(d);
                Ok(())
            }
            Err(e) if i.f.opt.decoder == DecoderBackend::Auto => {
                crate::warn!("Direct3D 11 video decode unavailable ({e}); using the vendor decoder");
                i.ensure_hw()
            }
            Err(e) => Err(format!("Direct3D 11 video decode: {e}")),
        }
    }

    pub fn set_viewport(&mut self, w: u32, h: u32) {
        self.inner.nv.fit = (w, h);
    }

    /// Makes the device current once; the decoding thread must hold a `gpu::thread_scope()`.
    pub fn bind_thread(&self) {
        if let Some(g) = self.inner.f.shared.device() {
            g.make_current();
        }
    }

    pub fn precreate(&mut self, w: u32, h: u32) -> Result<(), String> {
        let i = &mut *self.inner;
        if i.f.d3d.is_some() {
            return Ok(());
        }
        i.nv.precreate(w, h, &mut i.f)
    }

    pub fn feed_params(&mut self, p: &[u8]) -> bool {
        let i = &mut *self.inner;
        if let Some(own) = i.f.own.as_mut() {
            match own.put_params(p) {
                Ok(()) => return true,
                Err(e) => {
                    let own = i.f.own.take().unwrap();
                    i.fall_back(&e.to_string(), &own);
                }
            }
        }
        i.nv.feed_params_parser(p)
    }

    pub fn feed_picture(&mut self, p: &[u8], rec: &FrameRecord) -> bool {
        self.feed_picture_nals(p, &[], rec)
    }

    pub fn feed_picture_nals(&mut self, p: &[u8], starts: &[u32], rec: &FrameRecord) -> bool {
        let i = &mut *self.inner;
        i.f.cur = *rec;
        if i.f.own.is_some() {
            // None: refused, the picture goes to the built-in parser
            if let Some(ok) = i.feed_own(p, starts) {
                return ok;
            }
        }
        i.nv.feed_picture_parser(p, rec.seq)
    }

    pub fn flush(&mut self) {
        if self.inner.f.own.is_some() {
            return;
        }
        self.inner.nv.flush();
    }
}

impl Inner {
    /// The vendor session is needed from the start: asked for, or no own parser to feed DXVA.
    fn wants_hw_now(&self) -> bool {
        self.f.opt.decoder == DecoderBackend::Vendor || self.f.own.is_none()
    }

    fn ensure_hw(&mut self) -> Result<(), String> {
        self.nv.ensure_hw(&device_options(&self.f.opt), self.f.codec)?;
        // fell back to a host-memory decoder: it parses whole access units itself
        if self.f.own.is_some()
            && self.f.shared.device().is_some_and(|d| d.backend().kind == gpu::Kind::Cpu)
        {
            crate::info!("decoding on the CPU: its own parser takes the stream");
            self.f.own = None;
        }
        Ok(())
    }

    /// None: refused; the run has switched to the CUVID parser and the caller feeds it this picture.
    fn feed_own(&mut self, p: &[u8], starts: &[u32]) -> Option<bool> {
        enum Out {
            Keep(bool, Option<u32>),
            Refused(String),
        }
        let mut own = self.f.own.take()?;
        let res = if starts.is_empty() {
            own.parse_annexb(p)
        } else {
            own.parse_annexb_with_starts(p, starts)
        };
        let out = match res {
            Ok(None) => Out::Keep(true, None),
            // nothing decoded yet, no reference state to lose: drop it as the built-in parser would
            Err(e)
                if e.kind == h264_config::params::RejectKind::NeedIdr
                    && self.f.shared.stats.own_pictures.load(Ordering::Relaxed) == 0 =>
            {
                Out::Keep(true, None)
            }
            Err(e) => Out::Refused(e.to_string()),
            Ok(Some(pic)) => match self.decode_own(&pic) {
                Ok((ok, n)) => Out::Keep(ok, n),
                Err(why) => Out::Refused(why),
            },
        };
        match out {
            Out::Keep(ok, n) => {
                if let Some(n) = n {
                    own.set_num_surfaces(n);
                }
                self.f.own = Some(own);
                Some(ok)
            }
            Out::Refused(why) => {
                self.fall_back(&why, &own);
                None
            }
        }
    }

    fn decode_own(
        &mut self,
        pic: &h264_config::params::Picture<'_>,
    ) -> Result<(bool, Option<u32>), String> {
        let mut surfaces = None;
        if pic.info.sequence_changed {
            if self.f.d3d.is_some() {
                surfaces = Some(self.f.sequence_d3d(pic.sequence)?);
            } else {
                let n = self.nv.handle_sequence_info(pic.sequence, &mut self.f);
                if n <= 0 {
                    self.f
                        .shared
                        .stats
                        .parse_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok((false, None));
                }
                surfaces = Some(n as u32);
            }
        }
        let (idx, intra) = (pic.info.curr_pic_idx, pic.info.intra);
        if let Some(d3d) = self.f.d3d.as_mut() {
            match d3d.decode(pic, &self.f.shared.surface_tag) {
                Ok(tag) => {
                    self.f
                        .shared
                        .stats
                        .own_pictures
                        .fetch_add(1, Ordering::Relaxed);
                    self.f.after_decode(Status::OK, idx, intra, tag, 0);
                    Ok((true, surfaces))
                }
                Err(e) => {
                    self.f
                        .shared
                        .stats
                        .decode_errors
                        .fetch_add(1, Ordering::Relaxed);
                    hot_event(EvSrc::Ingest, Ev::DecodeError, 0, 1);
                    Err(format!("Direct3D 11 decode failed: {e}"))
                }
            }
        } else {
            if !self.nv.has_decoder() || idx < 0 || idx as u32 >= self.f.fmt.surfaces {
                self.f
                    .shared
                    .stats
                    .decode_errors
                    .fetch_add(1, Ordering::Relaxed);
                return Ok((false, surfaces));
            }
            let r = self.nv.submit_picture(pic, &mut self.f);
            if r.ok() {
                self.f
                    .shared
                    .stats
                    .own_pictures
                    .fetch_add(1, Ordering::Relaxed);
            }
            Ok((r.ok(), surfaces))
        }
    }

    fn fall_back(&mut self, why: &str, own: &h264_config::params::Parser) {
        self.f
            .shared
            .stats
            .parser_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        let d3d = self.f.d3d.is_some();
        crate::warn!(
            "h264-params refused the stream ({why}); {} over for the rest of the run",
            if d3d {
                "the built-in parser and the vendor decoder take"
            } else {
                "the built-in parser takes"
            }
        );
        if d3d {
            if self.f.sink.is_some() {
                self.f.sink().drain();
            }
            self.f.d3d = None;
            match self.ensure_hw() {
                Ok(()) => {
                    if let Some(g) = self.f.shared.device() {
                        g.make_current();
                    }
                }
                Err(e) => crate::error!("vendor decoder fallback: {e}"),
            }
        }
        let params = own.params_annexb();
        if !params.is_empty() {
            self.nv.feed_params_parser(&params);
        }
    }
}

impl Front {
    fn sequence_d3d(&mut self, q: &h264_config::params::SequenceInfo) -> Result<u32, String> {
        self.shared.stats.sequences.fetch_add(1, Ordering::Relaxed);
        let w = q.display_right - q.display_left;
        let h = q.display_bottom - q.display_top;
        let need = (q.min_num_decode_surfaces + 4).clamp(8, MAX_SURFACES as u32);
        let full = q.video_full_range_flag;
        let matrix = q.matrix_coefficients;
        let d = self.d3d.as_ref().expect("d3d backend");
        let f = &self.fmt;
        if d.configured()
            && f.d3d11
            && d.coded_w == q.coded_width
            && d.coded_h == q.coded_height
            && f.width == w
            && f.height == h
            && f.crop_left == q.display_left
            && f.crop_top == q.display_top
            && need <= d.surfaces
            && f.full_range == full
            && f.matrix == matrix
        {
            return Ok(d.surfaces);
        }
        hot_event(EvSrc::Ingest, Ev::SequenceChange, w, h as u64);
        if d.configured() {
            self.sink().drain();
        }
        let tex = self.d3d.as_mut().expect("d3d backend").configure(
            q.coded_width,
            q.coded_height,
            need,
        )?;
        for t in &self.shared.surface_tag {
            t.store(0, Ordering::Relaxed);
        }
        let n = self.d3d.as_ref().map_or(0, |d| d.surfaces);
        self.fmt = VideoFormat {
            coded_w: q.coded_width,
            coded_h: q.coded_height,
            width: w,
            height: h,
            full_range: full,
            matrix,
            surfaces: n,
            generation: self.fmt.generation + 1,
            d3d11: true,
            crop_left: q.display_left,
            crop_top: q.display_top,
        };
        crate::info!(
            "D3D11 output {w}x{h} NV12 ({} range, matrix {matrix}), sampled in place",
            if full { "full" } else { "limited" }
        );
        let f = self.fmt;
        self.sink().on_format(&f, Some(&tex));
        Ok(n)
    }
}
