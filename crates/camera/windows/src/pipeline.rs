//! Owns every hot-path object (allocated once at startup) and the worker threads.

use crate::arena::Arena;
use crate::assembler::{Assembler, Ctx};
use crate::decoder::Decoder;
use crate::frame_types::*;
use crate::h264::{self, Sps};
use crate::link::LinkStream;
use crate::log::{Ev, EvSource, hot_event};
use crate::nal_scan::*;
use crate::options::{BoundaryMode, Keepalive, Options};
use crate::precise_sleep::PreciseSleeper;
use crate::publisher::Publisher;
use crate::sideband::Stream;
use crate::telemetry::{ClockEstimate, PhoneTimingRing, Telemetry};
use crate::tuning::{self, Role};
use camera_ipc::qpc;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 16 MB holds several 4K IDRs; every page is resident (locked).
const ARENA_BYTES: usize = 16 << 20;
const RECV_CHUNK: usize = 256 * 1024;

struct Replay {
    file: Vec<u8>,
    cuts: Vec<usize>,
    first_aud: usize,
    first_aud_end: usize,
    fps: f64,
    sps: Sps,
}

pub struct Pipeline {
    pub opt: Options,
    /// Dropped before the arena: NVDEC reads access units straight from it.
    pub decoder: Box<Decoder>,
    pub arena: Box<Arena>,
    pub aus: Box<AuRing>,
    pub params: Box<ParamRing>,
    pub lengths: Box<LengthRing>,
    pub chunks: Box<ChunkRing>,
    pub timing: Box<TimingRing>,
    pub phone: Box<PhoneTimingRing>,
    pub clock: ClockEstimate,
    pub assembler: Assembler,
    pub publisher: Arc<Publisher>,
    pub telemetry: Telemetry,
    pub telemetry_stop: AtomicBool,
    pub plan_report: String,
    pub arena_info: String,
    pub publisher_info: String,
    stop: AtomicBool,
    source_ended: AtomicBool,
    stopped: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
    recv_thread: Mutex<Option<JoinHandle<()>>>,
    telemetry_thread: Mutex<Option<JoinHandle<()>>>,
    video: Mutex<Option<LinkStream>>,
    write_pos: AtomicU64,
    replay: OnceLock<Replay>,
    panicked: AtomicBool,
    /// Wakes the run loop at once when the stream ends (a move or a loss), not at its next tick.
    pub wake: tokio::sync::Notify,
}

impl Pipeline {
    pub fn new(o: &Options) -> Result<Arc<Pipeline>, String> {
        let (arena, arena_info) = Arena::new(ARENA_BYTES)?;
        let arena = Box::new(arena);
        let publisher = Arc::new(Publisher::with_features(
            !o.no_ds,
            !o.no_mf,
            o.reader_spin_us,
            o.shared_slot,
            o.ds_zero_copy,
        ));
        let publisher_info = publisher.init()?;
        publisher.start();
        let aus = AuRing::boxed();
        let params = ParamRing::boxed();
        let lengths = LengthRing::boxed();
        let chunks = ChunkRing::boxed();
        let timing = TimingRing::boxed();
        let phone = PhoneTimingRing::boxed();
        let decoder = unsafe { Decoder::new(o, &*arena, &*aus, &*params, &*timing, &*publisher) };
        if let Err(e) = decoder.init() {
            publisher.stop(true);
            return Err(e);
        }
        publisher.attach_device(decoder.device().cloned(), o.host_register);
        if o.mf_gpu && !o.no_mf {
            match crate::mf_gpu::device_luid(o.gpu_ordinal) {
                Some(l) => publisher.set_mf_gpu(l),
                None => warn!(
                    "--mf-gpu: this driver has no CUDA external memory interop; Media Foundation samples stay in system memory"
                ),
            }
        }
        let plan_report = tuning::plan_report(o);
        let p = Pipeline {
            opt: o.clone(),
            arena,
            aus,
            params,
            lengths,
            chunks,
            timing,
            phone,
            clock: ClockEstimate::default(),
            assembler: Assembler::new(o.boundary, pick_scanner()),
            decoder,
            publisher,
            telemetry: Telemetry::new(&o.csv_path, true).with_latency_events(o.latency_events),
            telemetry_stop: AtomicBool::new(false),
            plan_report,
            arena_info,
            publisher_info,
            stop: AtomicBool::new(false),
            source_ended: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
            recv_thread: Mutex::new(None),
            telemetry_thread: Mutex::new(None),
            video: Mutex::new(None),
            write_pos: AtomicU64::new(0),
            replay: OnceLock::new(),
            panicked: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        };
        tuning::mem_checkpoint("pipeline initialised");
        Ok(Arc::new(p))
    }

    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            arena: &self.arena,
            aus: &self.aus,
            params: &self.params,
            lengths: Some(&self.lengths),
        }
    }

    fn decode_inline(&self) -> bool {
        self.opt.inline_assembler && self.opt.inline_decode && !self.opt.spin_stages
    }

    pub fn worker_panicked(&self) -> bool {
        self.panicked.load(SeqCst) || self.publisher.panicked()
    }

    pub fn note_panic(&self) {
        self.panicked.store(true, SeqCst);
    }

    pub fn source_ended(&self) -> bool {
        self.source_ended.load(SeqCst)
    }

    pub fn replay_fps(&self) -> f64 {
        self.replay.get().map(|r| r.fps).unwrap_or(60.0)
    }

    pub fn replay_sps(&self) -> Sps {
        self.replay.get().map(|r| r.sps).unwrap_or_default()
    }

    fn spawn(
        self: &Arc<Self>,
        name: &str,
        f: impl FnOnce(Arc<Pipeline>) + Send + 'static,
    ) -> Result<JoinHandle<()>, String> {
        let me = self.clone();
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(1 << 20)
            .spawn(move || {
                let p = me.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(me))).is_err() {
                    p.panicked.store(true, SeqCst);
                }
            })
            .map_err(|e| format!("CreateThread failed: {e}"))
    }

    fn start_workers(self: &Arc<Self>) -> Result<(), String> {
        self.stop.store(false, SeqCst);
        self.source_ended.store(false, SeqCst);
        self.telemetry_stop.store(false, SeqCst);
        *self.telemetry_thread.lock().unwrap() =
            Some(self.spawn("cf-telemetry", |p| p.telemetry.run(&p))?);
        let mut th = Vec::new();
        if self.opt.keepalive != Keepalive::Off {
            info!("{}", self.decoder.start_keepalive());
        }
        if !self.decode_inline() {
            th.push(self.spawn("cf-decode", |p| {
                let _hot =
                    tuning::enter_hot("decode", Role::CameraDecode, p.opt.spin_stages, &p.opt);
                p.decoder.run_decode_loop(&p.stop);
            })?);
        }
        th.push(self.spawn("cf-mapper", |p| {
            let _hot = tuning::enter_hot("mapper", Role::CameraMapper, p.opt.spin_stages, &p.opt);
            p.decoder.run_mapper_loop(&p.stop);
        })?);
        if !self.opt.inline_assembler {
            th.push(self.spawn("cf-assembler", |p| p.assembler_loop())?);
        }
        self.threads.lock().unwrap().extend(th);
        Ok(())
    }

    /// Only while no thread feeds bytes: before `start_socket`, or through `reconnect`.
    pub fn set_hevc(&self, hevc: bool) {
        self.assembler.hevc.store(hevc, SeqCst);
    }

    pub fn is_hevc(&self) -> bool {
        self.assembler.hevc.load(SeqCst)
    }

    pub fn drop_video(&self) {
        if let Some(v) = self.video.lock().unwrap().take() {
            v.shutdown();
        }
    }

    /// Starts receiving from the data link's realtime "camera" channel.
    pub fn start_stream(self: &Arc<Self>, video: LinkStream) -> Result<(), String> {
        let rs = video.clone();
        *self.video.lock().unwrap() = Some(video);
        self.start_workers()?;
        *self.recv_thread.lock().unwrap() = Some(self.spawn("cf-recv", move |p| p.recv_loop(rs))?);
        Ok(())
    }

    pub fn reconnect(self: &Arc<Self>, video: LinkStream, hevc: bool) -> Result<(), String> {
        self.drop_video();
        if let Some(t) = self.recv_thread.lock().unwrap().take() {
            join_timeout(t, Duration::from_millis(2000));
        }
        self.set_hevc(hevc);
        let rs = video.clone();
        *self.video.lock().unwrap() = Some(video);
        // the new connection starts with an IDR; drop any half-received AU
        let w = self.write_pos.load(SeqCst);
        if self.opt.inline_assembler {
            self.assembler.resync(w);
        } else {
            while !self.chunks.push(RecvChunk { end: w, qpc: 1 }) {
                std::hint::spin_loop();
            }
        }
        self.source_ended.store(false, SeqCst);
        *self.recv_thread.lock().unwrap() = Some(self.spawn("cf-recv", move |p| p.recv_loop(rs))?);
        Ok(())
    }

    pub fn start_replay(self: &Arc<Self>) -> Result<(), String> {
        let r = self.load_replay()?;
        let _ = self.replay.set(r);
        self.start_workers()?;
        let t = self.spawn("cf-replay", |p| p.replay_loop())?;
        self.threads.lock().unwrap().push(t);
        Ok(())
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, SeqCst) {
            return;
        }
        self.stop.store(true, SeqCst);
        self.decoder.stop_keepalive();
        if let Some(v) = self.video.lock().unwrap().take() {
            v.shutdown();
        }
        let mut all_exited = true;
        let mut list: Vec<JoinHandle<()>> = self.threads.lock().unwrap().drain(..).collect();
        if let Some(t) = self.recv_thread.lock().unwrap().take() {
            list.push(t);
        }
        for t in list {
            all_exited &= join_timeout(t, Duration::from_millis(3000));
        }
        self.telemetry_stop.store(true, SeqCst);
        if let Some(t) = self.telemetry_thread.lock().unwrap().take() {
            t.thread().unpark();
            join_timeout(t, Duration::from_millis(3000));
        }
        self.telemetry.finish(self);
        // undoing imports and host registrations waits for the context to idle
        let _quiet = self.decoder.device().map(|g| g.quiesce());
        if all_exited {
            self.decoder.release_mf_gpu();
        }
        // a thread still inside CUDA would make cuMemHostUnregister wait forever
        self.publisher.stop(all_exited && !self.decoder.gpu_stuck());
    }

    fn assembler_loop(&self) {
        let _hot = tuning::enter_hot(
            "assembler",
            Role::CameraAssembler,
            self.opt.spin_stages,
            &self.opt,
        );
        let cx = self.ctx();
        loop {
            let c = if self.opt.spin_stages {
                self.chunks.pop_spin(&self.stop)
            } else {
                self.chunks.pop_blocking(&self.stop)
            };
            let Some(c) = c else { break };
            match c.qpc {
                0 => self.assembler.flush(&cx, qpc::now()),
                1 => self.assembler.resync(c.end),
                q => {
                    self.assembler.on_bytes(&cx, c.end, q);
                    if !self.opt.spin_stages {
                        self.aus.notify();
                    }
                }
            }
        }
    }

    #[inline]
    fn deliver(&self, w: &mut u64, n: usize) {
        *w += n as u64;
        let t = qpc::now();
        self.arena.write.0.store(*w, Release);
        if self.opt.inline_assembler {
            self.assembler.on_bytes(&self.ctx(), *w, t);
            if self.decode_inline() {
                self.decoder.drain_aus(); // parse + submit right here, no hand-off
            } else if !self.opt.spin_stages {
                self.aus.notify();
            }
            return;
        }
        while !self.chunks.push(RecvChunk { end: *w, qpc: t }) {
            if self.stop.load(Relaxed) {
                return;
            }
            std::hint::spin_loop();
        }
        if !self.opt.spin_stages {
            self.chunks.notify();
        }
    }

    fn recv_loop(&self, mut sock: LinkStream) {
        // blocking recv wakes on data arrival: MMCSS, unless the stages spin
        let _hot = tuning::enter_hot("recv", Role::CameraReceive, self.opt.spin_stages, &self.opt);
        let _scope = gpu::thread_scope();
        if self.decode_inline() {
            self.decoder.bind_thread();
        }
        let mut w = self.write_pos.load(SeqCst);
        let cap = self.arena.capacity();
        let mut overflow_logged = false;
        while !self.stop.load(Relaxed) {
            let rel = self.arena.release.0.load(Acquire);
            let free = cap - (w - rel) as usize;
            if free < RECV_CHUNK {
                // never overwrite unreleased bytes; the channel's flow control pushes back on the phone
                if !overflow_logged {
                    hot_event(EvSource::Recv, Ev::ArenaOverflow, free as u32, w);
                }
                overflow_logged = true;
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            overflow_logged = false;
            // magic ring: RECV_CHUNK bytes from any position are contiguous
            let buf = unsafe { std::slice::from_raw_parts_mut(self.arena.at(w), RECV_CHUNK) };
            match sock.read(buf) {
                Ok(n) if n > 0 => self.deliver(&mut w, n),
                r => {
                    if !self.stop.load(SeqCst) {
                        let code = match r {
                            Err(e) => e.raw_os_error().unwrap_or(0) as u32,
                            _ => 0,
                        };
                        hot_event(EvSource::Recv, Ev::RecvError, code, 0);
                    }
                    break;
                }
            }
        }
        self.write_pos.store(w, SeqCst);
        self.source_ended.store(true, SeqCst);
        self.wake.notify_one();
    }

    fn load_replay(&self) -> Result<Replay, String> {
        let path = &self.opt.replay_path;
        let file = std::fs::read(path).map_err(|_| format!("cannot open {path}"))?;
        let n = file.len();
        let mut au_starts: Vec<usize> = Vec::new();
        let mut starts_with_aud: Vec<bool> = Vec::new();
        let (mut have_vcl, mut open) = (false, false);
        let mut sps = Sps::default();
        // HEVC when the first NAL is a VPS, SPS, AUD or prefix SEI (40 01, 42 01, 46 01, 4E 01):
        // no H.264 stream from the phone starts with those bytes
        let first = unsafe { find_start_code_scalar(file.as_ptr(), 0, n) };
        let hevc = first + 4 < n
            && matches!(file[first + 3], 0x40 | 0x42 | 0x46 | 0x4E)
            && file[first + 4] == 0x01;
        self.set_hevc(hevc);
        let hdr = if hevc { 2 } else { 1 };
        let mut i = 0usize;
        loop {
            let s = unsafe { find_start_code_scalar(file.as_ptr(), i, n) };
            if s + 3 + hdr >= n {
                break;
            }
            let prefix = if s > 0 && file[s - 1] == 0 { s - 1 } else { s };
            let ty = if hevc {
                hevc_class((file[s + 3] >> 1) & 0x3F)
            } else {
                file[s + 3] & 0x1F
            };
            let mut new_au = !open;
            if open && have_vcl {
                if ty == NAL_AUD || ty == NAL_SPS || ty == NAL_PPS || ty == NAL_SEI || ty == NAL_VPS
                {
                    new_au = true;
                }
                if is_vcl(ty) {
                    let mut rb = [0u8; 16];
                    let m = h264::unescape(&file[s + 3 + hdr..(s + 16).min(n)], &mut rb);
                    if h264::BitReader::new(&rb[..m]).ue() == 0 {
                        new_au = true;
                    }
                }
            }
            if new_au {
                au_starts.push(prefix);
                starts_with_aud.push(ty == NAL_AUD);
                open = true;
                have_vcl = false;
            }
            if is_vcl(ty) {
                have_vcl = true;
            }
            if ty == NAL_SPS && !sps.valid {
                let mut rb = [0u8; 512];
                let m = h264::unescape(
                    &file[s + 3 + hdr..s + 3 + hdr + 400.min(n - s - 3 - hdr)],
                    &mut rb,
                );
                if hevc {
                    if let Some((w, h)) = h264::hevc_sps_size(&rb[..m]) {
                        sps = Sps {
                            valid: true,
                            width: w,
                            height: h,
                            ..Default::default()
                        };
                    }
                } else if let Some(x) = h264::parse_sps(&rb[..m]) {
                    sps = x;
                }
            }
            i = s + 3;
        }
        if au_starts.len() < 2 || !sps.valid {
            return Err(format!(
                "no decodable {} access units / SPS in {path}",
                if hevc { "HEVC" } else { "H.264" }
            ));
        }
        // each cut is a frame plus, unless --replay-naive, the next frame's AUD, as the phone sends
        let aud_end = |c: usize| {
            let sc = if file[c] == 0 && file[c + 1] == 0 && file[c + 2] == 0 {
                c + 4
            } else {
                c + 3
            };
            sc + 1 + hdr // through the AUD's pic_type byte
        };
        let mut cuts = vec![au_starts[0]];
        for k in 1..au_starts.len() {
            let c = au_starts[k];
            cuts.push(if !self.opt.replay_naive && starts_with_aud[k] {
                aud_end(c)
            } else {
                c
            });
        }
        cuts.push(n);
        // when looping, the file's leading AUD terminates its last frame
        let (mut first_aud, mut first_aud_end) = (0, 0);
        if !self.opt.replay_naive && starts_with_aud[0] {
            first_aud = au_starts[0];
            first_aud_end = aud_end(au_starts[0]);
        }
        let fps = if self.opt.replay_fps > 0.0 {
            self.opt.replay_fps
        } else if sps.timing_info_present && sps.num_units_in_tick != 0 {
            sps.time_scale as f64 / (2.0 * sps.num_units_in_tick as f64)
        } else {
            60.0
        };
        info!(
            "replay: {path}, {}{} frames, {}x{}, {fps:.2} fps, AUDs {}, delivery {}",
            if hevc { "HEVC, " } else { "" },
            au_starts.len(),
            sps.width,
            sps.height,
            if starts_with_aud[1] {
                "present"
            } else {
                "absent"
            },
            if self.opt.replay_naive || !starts_with_aud[1] {
                "AU-only (fallback boundary detection)"
            } else {
                "AU + next AUD (sender-style end-of-frame marker)"
            }
        );
        Ok(Replay {
            file,
            cuts,
            first_aud,
            first_aud_end,
            fps,
            sps,
        })
    }

    fn replay_loop(&self) {
        let _hot = tuning::enter_hot("recv", Role::CameraReceive, self.opt.spin_stages, &self.opt);
        let _scope = gpu::thread_scope();
        if self.decode_inline() {
            self.decoder.bind_thread();
        }
        let r = self.replay.get().expect("replay loaded");
        let mut sleeper = PreciseSleeper::new();
        let interval = qpc::us_to_ticks(1e6 / r.fps) as u64;
        let mut w = 0u64;
        let mut next = qpc::now() + interval;
        let cap = self.arena.capacity();
        let mut wrapped = false;
        // frames due inside a stall window are all delivered at its end
        let t0 = next;
        let stall_period = if self.opt.replay_stall_every_s > 0.0 {
            qpc::us_to_ticks(self.opt.replay_stall_every_s * 1e6) as u64
        } else {
            0
        };
        let stall_len = qpc::us_to_ticks(self.opt.replay_stall_ms * 1e3) as u64;
        let margin = qpc::us_to_ticks(300.0) as u64;
        loop {
            let mut k = 0;
            while k + 1 < r.cuts.len() && !self.stop.load(Relaxed) {
                let mut a = r.cuts[k];
                let b = r.cuts[k + 1];
                if k == 0 && wrapped && r.first_aud_end != 0 {
                    a = r.first_aud_end; // its AUD already went out
                }
                if b <= a {
                    k += 1;
                    continue;
                }
                while cap - ((w - self.arena.release.0.load(Acquire)) as usize) < b - a {
                    if self.stop.load(SeqCst) {
                        break;
                    }
                    std::hint::spin_loop();
                }
                // paced like a camera: sleep to just before the due time, spin the rest
                let mut due = next;
                if stall_period != 0 && stall_len != 0 {
                    let ph = (next - t0) % stall_period;
                    if next - t0 >= stall_period && ph < stall_len {
                        due = next - ph + stall_len;
                    }
                }
                if due > qpc::now() + margin {
                    sleeper.sleep_until_min(due - margin, 60.0);
                }
                qpc::spin_until(due);
                next += interval;
                if stall_period == 0 && qpc::now() > next {
                    next = qpc::now() + interval; // fell behind: do not burst
                }
                let mut off = a;
                while off < b {
                    let n = (b - off).min(64 * 1024);
                    unsafe {
                        std::ptr::copy_nonoverlapping(r.file.as_ptr().add(off), self.arena.at(w), n)
                    };
                    self.deliver(&mut w, n);
                    off += n;
                }
                if k + 2 == r.cuts.len() && self.opt.replay_loop && r.first_aud_end != 0 {
                    let n = r.first_aud_end - r.first_aud;
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            r.file.as_ptr().add(r.first_aud),
                            self.arena.at(w),
                            n,
                        )
                    };
                    self.deliver(&mut w, n);
                }
                k += 1;
            }
            wrapped = true;
            if !(self.opt.replay_loop && !self.stop.load(SeqCst)) {
                break;
            }
        }
        if !self.opt.inline_assembler {
            while !self.chunks.push(RecvChunk { end: w, qpc: 0 }) && !self.stop.load(SeqCst) {
                std::hint::spin_loop();
            }
        } else {
            self.assembler.flush(&self.ctx(), qpc::now());
            if self.decode_inline() {
                self.decoder.drain_aus();
            }
        }
        self.source_ended.store(true, SeqCst);
    }

    pub fn boundary(&self) -> BoundaryMode {
        self.opt.boundary
    }
}

/// Waits up to `d` for a thread; a thread that does not exit is left running (detached).
pub fn join_timeout(t: JoinHandle<()>, d: Duration) -> bool {
    let end = Instant::now() + d;
    while !t.is_finished() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = t.join();
    true
}

impl camera_ios::sideband::SidebandHost for Pipeline {
    fn enter_hot(&self) -> tetherly_windows::thread::HotGuard {
        // a hot thread: the pong's t4 must be stamped promptly
        tuning::enter_hot("sideband", Role::CameraSideband, false, &self.opt)
    }
    fn note_panic(&self) {
        Pipeline::note_panic(self);
    }
    fn phone(&self) -> &PhoneTimingRing {
        &self.phone
    }
    fn clock(&self) -> &ClockEstimate {
        &self.clock
    }
    fn want_idr(&self) -> [&AtomicBool; 2] {
        [&self.assembler.want_idr, &self.decoder.want_idr]
    }
}
