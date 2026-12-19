//! The mirror pipeline: ingest (T0) -> decoder -> presenter, plus telemetry and UI threads.

use crate::audio_out::AudioOut;
use crate::decoder::{Decoder, PictureSink};
use crate::frame::{FrameRecord, TraceRing};
use crate::ingest::FrameSink;
use crate::options::{Ingest, Options, PresentThread};
use crate::presenter::{
    PresenterBack, PresenterFront, PresenterShared, spawn_present_thread, stop_present_thread,
};
use crate::qpc::{freq, qpc};
use crate::telemetry::{Telemetry, TelemetryOptions};
use crate::tuning;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

enum Holder {
    // Kept only so the decoder's sink pointer stays valid.
    #[allow(dead_code)]
    Front(Box<PresenterFront>),
    Back(Box<PresenterBack>),
    None,
}

/// Ingest to decoder, all on T0. `holder` is declared first so the inline presenter drops
/// before the decoder whose context it uses.
pub struct Pipeline {
    holder: Holder,
    pub dec: Decoder,
    pub audio: Option<Arc<AudioOut>>,
    pub audio_bytes: Arc<AtomicU64>,
    /// Zeros pushed in place of the phone's sound while playback is off ([`set_play_audio`]).
    silence: Vec<u8>,
    precreated: bool,
}

/// Plays the phone's sound (true) or drops it (false) on a mirror that negotiated audio, live.
/// Off pushes silence in its place, so the output keeps its clock and cushion and turning it
/// back on is instant. Process-wide, like the mirror (one capture per process).
static PLAY_AUDIO: AtomicBool = AtomicBool::new(true);

pub fn set_play_audio(on: bool) {
    PLAY_AUDIO.store(on, Ordering::Relaxed);
}

pub fn play_audio() -> bool {
    PLAY_AUDIO.load(Ordering::Relaxed)
}

unsafe impl Send for Pipeline {}

impl Pipeline {
    pub fn new(dec: Decoder) -> Box<Pipeline> {
        Box::new(Pipeline {
            holder: Holder::None,
            dec,
            audio: None,
            audio_bytes: Arc::new(AtomicU64::new(0)),
            silence: Vec::new(),
            precreated: false,
        })
    }

    pub fn attach_front(&mut self, sh: Arc<PresenterShared>) {
        let mut f = Box::new(PresenterFront { sh });
        let p: *mut dyn PictureSink = &mut *f;
        self.dec.set_sink(p);
        self.holder = Holder::Front(f);
    }

    pub fn attach_back(&mut self, back: PresenterBack) {
        let mut b = Box::new(back);
        let p: *mut dyn PictureSink = &mut *b;
        self.dec.set_sink(p);
        self.holder = Holder::Back(b);
    }

    pub fn back_mut(&mut self) -> Option<&mut PresenterBack> {
        match &mut self.holder {
            Holder::Back(b) => Some(b),
            _ => None,
        }
    }
}

impl FrameSink for Pipeline {
    fn on_params(&mut self, p: &[u8]) {
        self.dec.feed_params(p);
    }
    fn on_picture(&mut self, p: &[u8], r: &mut FrameRecord) {
        self.dec.feed_picture(p, r);
    }
    fn on_picture_nals(&mut self, p: &[u8], starts: &[u32], r: &mut FrameRecord) {
        self.dec.feed_picture_nals(p, starts, r);
    }
    fn on_expected_size(&mut self, w: u32, h: u32) {
        if self.precreated || self.dec.has_decoder() {
            return;
        }
        self.precreated = self.dec.precreate(w, h).is_ok();
    }
    fn on_audio(&mut self, p: &[u8]) {
        let Some(a) = &self.audio else { return };
        self.audio_bytes
            .fetch_add(p.len() as u64, Ordering::Relaxed);
        if play_audio() && !crate::audio_settings::muted() {
            a.push(p);
        } else {
            if self.silence.len() < p.len() {
                self.silence.resize(p.len(), 0);
            }
            a.push(&self.silence[..p.len()]);
        }
    }
}

pub fn run(mut o: Options) -> i32 {
    crate::info!("ContinuityScreen  (QPC {} Hz)", freq());
    crate::info!(
        "{}",
        crate::sysinfo::system_report(tuning::active_scheme_name, || {
            gpu::report(gpu::Job::H264Decode, gpu::pref(), 0, true)
        })
    );
    if o.selftest {
        return crate::api::run_selftest(&o);
    }
    if o.usb_probe {
        return crate::usb::probe::run_usb_probe();
    }
    if o.usb_restore {
        return crate::ingest::usb::run_usb_restore(&o);
    }
    if o.realtime_unsafe {
        crate::info!("--realtime-unsafe: REALTIME priority is never used; capped at HIGH");
    }

    let mut boosts = tuning::Boosts::default();
    let mut process_tuning = None;
    if o.boost {
        let (g, r) = tuning::acquire_process(&o);
        process_tuning = Some(g);
        crate::info!("process: {r}");
        crate::info!("threads: {}", tuning::plan_report(&o));
        if o.ingest == Ingest::Valeria {
            for l in boosts.refresh(true, false) {
                crate::info!("{l}");
            }
        }
    }

    let mut src = match crate::ingest::create_source(&o) {
        Ok(s) => s,
        Err(e) => {
            crate::error!("{e}");
            return 2;
        }
    };
    let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
    let dec = match Decoder::new(&o) {
        Ok(d) => d,
        Err(e) => {
            crate::error!("decoder: {e}");
            return 2;
        }
    };
    let mut dec = dec;
    let gpu = dec.shared().clone();
    let back = match PresenterBack::new(&o, gpu.clone(), trace.clone()) {
        Ok(b) => b,
        Err(e) => {
            crate::error!("presenter: {e}");
            return 2;
        }
    };
    let mut back = back;
    let (d3d_dev, d3d_ctx) = back.device();
    if let Err(e) = dec.attach_d3d(d3d_dev, d3d_ctx) {
        crate::error!("decoder: {e}");
        return 2;
    }
    if !dec.uses_d3d11()
        && let Err(e) = back.ensure_hw_copy()
    {
        crate::error!("presenter: {e}");
        return 2;
    }
    crate::info!("present: {}", back.describe());
    crate::info!("decode: {}", dec.describe());
    let d3d11_decode = dec.uses_d3d11();
    let psh = back.shared().clone();
    // --size auto: ask the phone for the on-screen size, no more
    let (cw, ch) = (
        psh.client_w.load(Ordering::Relaxed),
        psh.client_h.load(Ordering::Relaxed),
    );
    if o.req_width == 0 && !o.size_native && o.show_window && cw != 0 && ch != 0 {
        o.fit_w = cw;
        o.fit_h = ch;
    }
    if o.show_window {
        dec.set_viewport(cw, ch);
    }

    let mut pipe = Pipeline::new(dec);
    let inline = o.present_thread == PresentThread::Inline;
    let mut back_slot = None;
    if inline {
        pipe.attach_back(back);
    } else {
        pipe.attach_front(psh.clone());
        back_slot = Some(back);
    }
    if o.audio && o.ingest == Ingest::Valeria {
        match AudioOut::start(&o) {
            Ok(a) => {
                crate::info!("{}", a.describe());
                pipe.audio = Some(Arc::new(a));
            }
            Err(e) => crate::warn!("{e}; continuing without audio playback"),
        }
    }
    if let Err(e) = src.open(&o, &mut *pipe) {
        crate::error!("ingest: {e}");
        src.close(); // leaves the phone in normal mode after a partial bring-up
        return 3;
    }

    let mut tel = Telemetry::new(
        &TelemetryOptions {
            csv_path: o.csv_path.clone(),
            stats: o.stats,
            verbose: o.verbose,
            show_window: o.show_window,
            windowed: o.windowed,
        },
        trace.clone(),
    );
    tel.set_d3d11_decode(d3d11_decode);
    if let Some(a) = &pipe.audio {
        tel.set_audio(a.clone());
    }
    let status = src.status_fn();
    let audio_status = pipe.audio.clone();
    let psh2 = psh.clone();
    let gpu2 = gpu.clone();
    tel.start(Box::new(move || {
        let mut s = status();
        if let Some(a) = &audio_status {
            s += &a.status();
        }
        s += &format!(
            " | shown {} stale {} reclaimed {} waits {}",
            psh2.stats.presented.load(Ordering::Relaxed),
            psh2.stats.stale_skipped.load(Ordering::Relaxed),
            gpu2.stats.surface_drops.load(Ordering::Relaxed),
            gpu2.stats.surface_waits.load(Ordering::Relaxed)
        );
        s
    }));

    let stop = Arc::new(AtomicBool::new(false));
    match crate::decoder::start_keepalive(&gpu, &o) {
        Ok(l) => crate::info!("{l}"),
        Err(e) => crate::warn!("GPU keepalive unavailable: {e}"),
    }
    let bytes_in = if o.ingest == Ingest::Valeria {
        src.bytes_in_fn()
    } else {
        None
    };
    let audio_bytes = pipe.audio_bytes.clone();
    let has_audio = pipe.audio.is_some();
    let present = back_slot.map(spawn_present_thread);
    let t0 = {
        let (stop, o2) = (stop.clone(), o.clone());
        std::thread::Builder::new()
            .name("ingest".into())
            .spawn(move || {
                let hot = tetherly_windows::thread::hot(&tuning::hot_ingest(&o2));
                tuning::log_hot("ingest", &hot);
                let scope = gpu::thread_scope();
                pipe.dec.bind_thread();
                let r = src.run(&stop, &mut *pipe);
                stop.store(true, Ordering::SeqCst);
                drop(scope);
                drop(hot);
                (r, src, pipe)
            })
            .expect("ingest thread")
    };
    crate::log::ready("");

    let start = qpc();
    let mut next_cable = start;
    let (mut last_in, mut last_audio) = (0u64, 0u64);
    let mut cable_video: Option<usb::cable::StreamGuard<'static>> = None;
    let mut cable_audio: Option<usb::cable::StreamGuard<'static>> = None;
    while !stop.load(Ordering::SeqCst) && !crate::log::quit() && !t0.is_finished() {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if o.duration_s > 0.0 && (qpc() - start) as f64 / freq() as f64 >= o.duration_s {
            break;
        }
        if let Some(f) = &bytes_in
            && qpc() >= next_cable
        {
            // only while bytes flow; an absent or asleep phone sends none
            next_cable = qpc() + freq();
            let (now_in, now_audio) = (f(), audio_bytes.load(Ordering::Relaxed));
            let audio = now_audio.saturating_sub(last_audio);
            let video = now_in.saturating_sub(last_in).saturating_sub(audio);
            (last_in, last_audio) = (now_in, now_audio);
            if video > 0 {
                cable_video
                    .get_or_insert_with(|| usb::cable::stream("mirror video", video))
                    .set_rate(video);
            } else {
                cable_video = None;
            }
            if has_audio && audio > 0 {
                cable_audio
                    .get_or_insert_with(|| usb::cable::stream("mirror audio", audio))
                    .set_rate(audio);
            } else {
                cable_audio = None;
            }
        }
        if o.verify_no_network
            && let Err(why) = crate::net_guard::check_no_sockets()
        {
            crate::error!("--verify-no-network: {why}");
            crate::log::request_quit();
        }
    }
    stop.store(true, Ordering::SeqCst);
    drop(cable_video);
    drop(cable_audio);
    // leak rather than free objects under a T0 that did not stop
    let end = qpc() + 20 * freq();
    while !t0.is_finished() {
        if qpc() > end {
            crate::error!("ingest thread did not stop within 20 s; leaving without cleanup");
            std::mem::forget(t0);
            std::mem::forget(present);
            std::mem::forget(boosts);
            std::mem::forget(gpu);
            return 5;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let (result, mut src, pipe) = match t0.join() {
        Ok(v) => v,
        Err(_) => {
            crate::error!("ingest thread panicked");
            if let Some(t) = present {
                psh.stop.store(true, Ordering::SeqCst);
                psh.ring.notify();
                let _ = t.join();
            }
            gpu.stop_keepalive();
            tel.stop();
            return 4;
        }
    };
    src.close();
    let back = match present.map(|t| stop_present_thread(&psh, t)) {
        Some(None) => {
            crate::error!("present thread did not stop within 10 s; leaving without cleanup");
            std::mem::forget(pipe);
            std::mem::forget(src);
            std::mem::forget(gpu);
            return 7;
        }
        Some(Some(b)) => Some(b),
        None => None,
    };
    gpu.stop_keepalive(); // leaving the shared keepalive never waits on the GPU
    tel.stop();
    if let Err(e) = &result {
        crate::error!("ingest: {e}");
    }
    tel.print_full_table();
    let ps = &psh.stats;
    let ds = &gpu.stats;
    crate::info!(
        "presented {}, stale-skipped {}, map errors {}, copy errors {}, flips matched {}, decode errors {}, decode status errors {}, parse errors {}, own-parser pictures {}, parser fallbacks {}, pictures reclaimed by the decoder {}, waits for the presenter {}",
        ps.presented.load(Ordering::Relaxed),
        ps.stale_skipped.load(Ordering::Relaxed),
        ps.map_errors.load(Ordering::Relaxed),
        ps.copy_errors.load(Ordering::Relaxed),
        ps.flips_matched.load(Ordering::Relaxed),
        ds.decode_errors.load(Ordering::Relaxed),
        ps.status_errors.load(Ordering::Relaxed),
        ds.parse_errors.load(Ordering::Relaxed),
        ds.own_pictures.load(Ordering::Relaxed),
        ds.parser_fallbacks.load(Ordering::Relaxed),
        ds.surface_drops.load(Ordering::Relaxed),
        ds.surface_waits.load(Ordering::Relaxed)
    );
    if o.verify_no_network {
        crate::info!("--verify-no-network: PASS (no socket held during the run)");
    }
    drop(src);
    drop(back);
    drop(pipe);
    drop(boosts);
    drop(process_tuning);
    drop(gpu); // the last reference here releases the shared context (bounded wait)
    if result.is_ok() { 0 } else { 4 }
}
