//! Decode and present through the shared GPU path: the screen mirror's decoder front for H.264
//! and HEVC (h264-config's parser with the backend's built-in parser as fallback for H.264,
//! the built-in parser for HEVC; the device from `gpu::open`, so the user's hardware
//! acceleration preference and vendor fallback apply), and the screen mirror's presenter and
//! window for both.
//!
//! Lowest latency, as the screen mirror does it: every picture goes to the presenter as soon
//! as it is submitted (decode order, no timestamps, no reorder hold: iOS never sends B
//! frames), the present thread skips a picture when a newer one is queued (newest wins), and
//! the swap chain is flip model with tearing. Nothing is drawn during silence, so the last
//! frame stays on screen.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;

use gpu::ThreadScope;
use screen_mirror_windows::decoder::{self, Decoder, GpuShared, PictureSink};
use screen_mirror_windows::frame::{FR_IDR, FrameRecord, TraceRing};
use screen_mirror_windows::options::{DecoderBackend, H264Parser, Options, PresentThread};
use screen_mirror_windows::presenter::{PresenterBack, PresenterFront, PresenterShared, spawn_present_thread, stop_present_thread};
use tetherly_windows::cpu::Role;
use tetherly_windows::thread::{HotGuard, HotThread};

use crate::protocol::mirror::{Codec, CodecConfig, StreamFormat};
use crate::server::{FrameInfo, VideoSink};

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct VideoOptions {
    pub show_window: bool,
    /// Present on the reading thread (tests read the last picture back); off: a present thread.
    pub inline_present: bool,
    pub gpu_ordinal: u32,
    /// Raise the reading thread (MMCSS Pro Audio, the mirror's ingest CPUs).
    pub hot_thread: bool,
}

impl Default for VideoOptions {
    fn default() -> VideoOptions {
        VideoOptions { show_window: true, inline_present: false, gpu_ordinal: 0, hot_thread: true }
    }
}

/// The screen mirror's options for its decoder and presenter, as AirPlay uses them.
pub fn mirror_options(v: &VideoOptions) -> Options {
    Options {
        show_window: v.show_window,
        windowed: true,
        present_thread: if v.inline_present { PresentThread::Inline } else { PresentThread::Separate },
        decoder: DecoderBackend::Auto,
        parser: H264Parser::Own,
        gpu_ordinal: v.gpu_ordinal,
        catch_up: true,
        ..Options::default()
    }
}

/// Whether this PC has a decoder for AirPlay under the user's hardware acceleration setting.
pub fn decoder_available() -> Result<(), String> {
    gpu::choose(gpu::Job::H264Decode, gpu::pref()).map(|_| ())
}

fn codec_of(c: Codec) -> decoder::Codec {
    match c {
        Codec::H264 => decoder::Codec::H264,
        Codec::Hevc => decoder::Codec::Hevc,
    }
}

enum Present {
    Thread(Box<PresenterFront>, Option<JoinHandle<PresenterBack>>),
    Inline(Box<PresenterBack>),
}

/// One codec's decoder plus the presenter and window. Field order is drop order where it
/// matters; [`Drop`] does the rest in the screen mirror's order.
struct Pipe {
    codec: Codec,
    front: Option<Decoder>,
    present: Option<Present>,
    psh: Arc<PresenterShared>,
    gpu: Arc<GpuShared>,
    trace: Arc<TraceRing>,
    _scope: ThreadScope,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // the present thread first (it maps decoder surfaces), then the keepalive, then the
        // presenter, then the decoder whose context it used
        let back = match self.present.take() {
            Some(Present::Thread(front, t)) => {
                let b = t.and_then(|t| stop_present_thread(&self.psh, t));
                drop(front);
                b.map(Box::new)
            }
            Some(Present::Inline(b)) => Some(b),
            None => None,
        };
        self.gpu.stop_keepalive();
        drop(back);
        drop(self.front.take());
    }
}

/// The codec-independent half of a [`Pipe`]: the presenter's device, window and swap chain
/// (about 100 to 300 ms), built while the phone is still connecting.
struct Prepared {
    back: PresenterBack,
    gpu: Arc<GpuShared>,
    trace: Arc<TraceRing>,
    /// The adapter the presenter is on.
    luid: (u32, i32),
    scope: ThreadScope,
}

fn luid_of(g: &GpuShared) -> (u32, i32) {
    let l = g.luid();
    (l.LowPart, l.HighPart)
}

impl Prepared {
    fn new(v: &VideoOptions) -> Result<Prepared, String> {
        decoder_available()?;
        let o = mirror_options(v);
        let scope = gpu::thread_scope();
        let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
        let gpu = GpuShared::create(o.gpu_ordinal)?;
        let back = PresenterBack::new(&o, gpu.clone(), trace.clone())?;
        Ok(Prepared { back, luid: luid_of(&gpu), gpu, trace, scope })
    }
}

impl Pipe {
    fn new(codec: Codec, v: &VideoOptions, log: &LogFn, prepared: Option<Prepared>) -> Result<Pipe, String> {
        decoder_available()?;
        let o = mirror_options(v);
        let (trace, scope, mut front, early) = match prepared {
            Some(p) => {
                let front = Decoder::with_codec_shared(&o, codec_of(codec), p.gpu.clone())?;
                // the decoder opened its device on another adapter: a presenter there instead
                let early = (luid_of(&p.gpu) == p.luid).then_some(p.back);
                (p.trace, p.scope, front, early)
            }
            None => (Arc::from(TraceRing::boxed()), gpu::thread_scope(), Decoder::with_codec(&o, codec_of(codec))?, None),
        };
        let gpu = front.shared().clone();
        let mut back = match early {
            Some(b) => b,
            None => PresenterBack::new(&o, gpu.clone(), trace.clone())?,
        };
        let (dv, cx) = back.device();
        front.attach_d3d(dv, cx)?;
        if !front.uses_d3d11() {
            back.ensure_hw_copy()?;
        }
        let psh = back.shared().clone();
        let mut pipe = Pipe { codec, front: Some(front), present: None, psh: psh.clone(), gpu: gpu.clone(), trace, _scope: scope };
        let sink: *mut dyn PictureSink;
        if v.inline_present {
            let mut b = Box::new(back);
            sink = &mut *b;
            pipe.present = Some(Present::Inline(b));
        } else {
            let mut f = Box::new(PresenterFront { sh: psh.clone() });
            sink = &mut *f;
            pipe.present = Some(Present::Thread(f, None));
            // spawned below, once the decoder knows its sink
            if let Some(Present::Thread(_, t)) = pipe.present.as_mut() {
                *t = Some(spawn_present_thread(back));
            }
        }
        if let Some(d) = pipe.front.as_mut() {
            d.set_sink(sink);
            d.bind_thread();
            log(&format!("decode: {}", d.describe()));
        }
        match decoder::start_keepalive(&gpu, &o) {
            Ok(l) => log(&l),
            Err(e) => log(&format!("GPU keepalive unavailable: {e}")),
        }
        Ok(pipe)
    }

    fn params(&mut self, annexb: &[u8]) -> bool {
        self.front.as_mut().is_some_and(|d| d.feed_params(annexb))
    }

    fn picture(&mut self, annexb: &[u8], starts: &[u32], rec: &FrameRecord) -> bool {
        self.front.as_mut().is_some_and(|d| d.feed_picture_nals(annexb, starts, rec))
    }
}

/// The real [`VideoSink`]: the pipeline comes up at the first codec packet (so the window opens
/// when mirroring starts) and is rebuilt only if the codec changes.
/// One black picture per codec (128x128 H.264; 256x256 HEVC, as NVDEC's HEVC minimum is
/// 144), an x264 / x265 IDR with its parameter sets, decoded through the same pipeline to
/// blank the window while the phone's screen is off: the presenter has no clear call, and the
/// phone resends its parameter sets on wake.
const BLACK_H264: &[u8] = include_bytes!("../assets/black_h264.h264");
const BLACK_HEVC: &[u8] = include_bytes!("../assets/black_hevc.hevc");

/// Parameter sets and the picture of an Annex B access unit, SEI dropped; the picture's
/// `00 00 01` offsets for h264-config.
pub fn split_black(es: &[u8], codec: Codec) -> (Vec<u8>, Vec<u8>, Vec<u32>) {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= es.len() {
        if es[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let (mut params, mut pic, mut pic_starts) = (Vec::new(), Vec::new(), Vec::new());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(es.len(), |&n| n - 3);
        while e > s && es[e - 1] == 0 {
            e -= 1;
        }
        let nal = &es[s..e];
        if nal.is_empty() {
            continue;
        }
        let t = crate::protocol::mirror::nal_type(codec, nal[0]);
        let (is_param, is_sei) = match codec {
            Codec::H264 => ((7..=8).contains(&t), t == 6),
            Codec::Hevc => ((32..=34).contains(&t), t == 39 || t == 40),
        };
        if is_sei {
            continue;
        }
        let out = if is_param { &mut params } else { &mut pic };
        if !is_param {
            pic_starts.push(out.len() as u32 + 1);
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    (params, pic, pic_starts)
}

pub struct GpuVideo {
    opts: VideoOptions,
    log: LogFn,
    pipe: Option<Pipe>,
    failed: Option<String>,
    /// The black picture is up; frames wait for parameter sets or a keyframe.
    blanked: bool,
    /// The phone's parameter sets, to restore after a blank if a keyframe comes without them.
    params: Vec<u8>,
    /// Built ahead by [`VideoSink::prepare`], taken by the first pipe.
    prepared: Option<Prepared>,
    _hot: Option<HotGuard>,
}

impl GpuVideo {
    /// Call on the thread that will feed it.
    pub fn new(opts: VideoOptions, log: LogFn) -> GpuVideo {
        let hot = opts.hot_thread.then(|| tetherly_windows::thread::hot(&HotThread::pro_audio().role(Role::MirrorIngest)));
        GpuVideo { opts, log, pipe: None, failed: None, blanked: false, params: Vec::new(), prepared: None, _hot: hot }
    }

    pub fn presented(&self) -> u64 {
        self.pipe.as_ref().map_or(0, |p| p.psh.stats.presented.load(Ordering::Relaxed))
    }

    pub fn decode_errors(&self) -> u64 {
        self.pipe.as_ref().map_or(0, |p| {
            let s = &p.gpu.stats;
            s.decode_errors.load(Ordering::Relaxed) + s.parse_errors.load(Ordering::Relaxed) + p.psh.stats.status_errors.load(Ordering::Relaxed)
        })
    }

    /// Per-picture timestamps (QPC) from the presenter, oldest first; the caller is the ring's
    /// only reader. Benches only: nothing else drains it, so it fills after 4096 pictures.
    pub fn drain_trace(&self, mut f: impl FnMut(FrameRecord)) {
        if let Some(p) = &self.pipe {
            while let Some(r) = p.trace.pop() {
                f(r);
            }
        }
    }

    /// Inline presenter only: the last presented picture as NV12 (data, width, height).
    pub fn readback(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        match self.pipe.as_mut()?.present.as_mut()? {
            Present::Inline(b) => b.readback_last(),
            Present::Thread(..) => None,
        }
    }
}

impl VideoSink for GpuVideo {
    /// The presenter and its window come up now, before the codec packet, so the first picture
    /// does not wait for them. A failure here is retried at the codec packet.
    fn prepare(&mut self) {
        if self.pipe.is_some() || self.prepared.is_some() || self.failed.is_some() {
            return;
        }
        match Prepared::new(&self.opts) {
            Ok(p) => self.prepared = Some(p),
            Err(e) => (self.log)(&format!("video: presenter not ready ahead of the stream: {e}")),
        }
    }

    fn codec(&mut self, cfg: &CodecConfig, fmt: StreamFormat) -> Result<(), String> {
        if self.pipe.as_ref().is_some_and(|p| p.codec != cfg.codec) {
            (self.log)(&format!("the phone switched to {}; restarting the decoder", cfg.codec.name()));
            self.pipe = None;
        }
        if self.pipe.is_none() {
            if let Some(e) = &self.failed {
                return Err(e.clone());
            }
            match Pipe::new(cfg.codec, &self.opts, &self.log, self.prepared.take()) {
                Ok(p) => self.pipe = Some(p),
                Err(e) => {
                    let e = format!("{} decoder: {e}", cfg.codec.name());
                    self.failed = Some(e.clone());
                    return Err(e);
                }
            }
        }
        let p = self.pipe.as_mut().expect("pipe");
        self.params.clone_from(&cfg.annexb);
        self.blanked = false;
        if !p.params(&cfg.annexb) {
            return Err(format!("the {} parameter sets were refused ({}x{})", cfg.codec.name(), fmt.width, fmt.height));
        }
        Ok(())
    }

    fn frame(&mut self, annexb: &[u8], starts: &[u32], info: &FrameInfo) {
        let Some(p) = self.pipe.as_mut() else { return };
        if self.blanked {
            // the decoder holds the black picture's format: only a keyframe can follow it
            if !info.keyframe {
                return;
            }
            p.params(&self.params);
            self.blanked = false;
        }
        let rec = FrameRecord {
            seq: info.seq,
            bytes: info.bytes as u32,
            flags: if info.keyframe { FR_IDR } else { 0 },
            t_last_byte: info.t_last_byte,
            t_frame_complete: info.t_last_byte,
            t_annexb: info.t_annexb,
            ..Default::default()
        };
        p.picture(annexb, starts, &rec);
    }

    /// Screen off (codec packet `56 01` / `5e 01`): show black until video returns. Silence
    /// with the screen on keeps the last frame.
    fn paused(&mut self, paused: bool) {
        if !paused || self.blanked {
            return;
        }
        let Some(p) = self.pipe.as_mut() else { return };
        let codec = p.codec;
        let (params, pic, starts) = split_black(if codec == Codec::H264 { BLACK_H264 } else { BLACK_HEVC }, codec);
        let rec = FrameRecord { seq: u64::MAX, flags: FR_IDR, ..Default::default() };
        if p.params(&params) && p.picture(&pic, &starts, &rec) {
            self.blanked = true;
            (self.log)("screen off on the phone: showing black");
        }
    }

    fn closed(&self) -> bool {
        self.pipe.as_ref().is_some_and(|p| p.psh.closed.load(Ordering::Relaxed))
    }
}
