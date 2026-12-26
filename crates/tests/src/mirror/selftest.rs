//! --selftest: one line per check; the pair record is only checked for existence.

use screen_mirror_windows::app::Pipeline;
use screen_mirror_windows::decoder::Decoder;
use screen_mirror_windows::frame::{FR_DROPPED, FrameRecord, TraceRing};
use screen_mirror_windows::ingest::FrameSink;
use screen_mirror_windows::nal::*;
use screen_mirror_windows::options::{DecoderBackend, H264Parser, Keepalive, Options, PresentThread, Sync};
use screen_mirror_windows::precise_sleep::PreciseSleeper;
use screen_mirror_windows::presenter::{PresenterBack, spawn_present_thread, stop_present_thread};
use screen_mirror_windows::qpc::{freq, qpc};
use std::sync::Arc;
use std::sync::atomic::Ordering;

struct Tally {
    pass: u32,
    fail: u32,
    warn: u32,
}

impl Tally {
    fn result(&mut self, ok: bool, name: &str, detail: &str, warn_only: bool) {
        if ok {
            self.pass += 1;
        } else if warn_only {
            self.warn += 1;
        } else {
            self.fail += 1;
        }
        let tag = if ok {
            "PASS"
        } else if warn_only {
            "WARN"
        } else {
            "FAIL"
        };
        screen_mirror_windows::info!("  [{tag}] {name:<38} {detail}");
    }
}

fn read_head(p: &std::path::Path) -> Vec<u8> {
    use std::io::Read;
    let mut v = Vec::new();
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.take(8 << 20).read_to_end(&mut v); // first 8 MB is plenty
    }
    v
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// (presented, copy errors, readback) of up to 30 access units through the full GPU path.
type Readback = Option<(Vec<u8>, u32, u32)>;

pub fn decode_and_readback(o: &Options, es: &[u8]) -> Result<(u64, u64, Readback), String> {
    let mut dec = Decoder::new(o)?;
    let gpu = dec.shared().clone();
    let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
    let mut back = PresenterBack::new(o, gpu, trace)?;
    let (dv, cx) = back.device();
    dec.attach_d3d(dv, cx)?;
    if !dec.uses_d3d11() {
        back.ensure_hw_copy()?;
    }
    let sh = back.shared().clone();
    let mut pipe = Pipeline::new(dec);
    pipe.attach_back(back);
    let _scope = gpu_nvidia::context::current_scope(); // the binding ends with this function
    pipe.dec.bind_thread();
    let mut nals = Vec::new();
    let mut p = 0;
    loop {
        p = find_start_code(es, p, es.len());
        if p >= es.len() {
            break;
        }
        nals.push(p);
        p += 3;
    }
    let (mut au_start, mut pics, mut saw_vcl) = (0usize, 0u64, false);
    for &n in &nals {
        if pics >= 30 {
            break;
        }
        if n + 4 >= es.len() {
            break;
        }
        let s0 = if n > 0 && es[n - 1] == 0 { n - 1 } else { n };
        let t = es[n + 3] & 0x1F;
        if saw_vcl && (t == NAL_AUD || t == NAL_SPS || (is_vcl(t) && es[n + 4] & 0x80 != 0)) {
            let q = qpc();
            let r = FrameRecord {
                seq: pics,
                t_last_byte: q,
                t_frame_complete: q,
                ..Default::default()
            };
            pipe.dec.feed_picture(&es[au_start..s0], &r);
            pics += 1;
            au_start = s0;
            saw_vcl = false;
        }
        if is_vcl(t) {
            saw_vcl = true;
        }
    }
    let rb = pipe.back_mut().and_then(|b| b.readback_last());
    let presented = sh.stats.presented.load(Ordering::Relaxed);
    let copy_errors = sh.stats.copy_errors.load(Ordering::Relaxed);
    drop(pipe);
    Ok((presented, copy_errors, rb))
}

pub struct ParityRun {
    pub name: &'static str,
    pub checksums: Vec<u64>,
    pub decode_errors: u64,
    pub status_errors: u64,
    pub parse_errors: u64,
    pub parser_fallbacks: u64,
    pub own_pictures: u64,
    pub d3d11: bool,
    /// The run took the shared CUDA context (the D3D11 path must not, unless it fell back).
    pub cuda_used: bool,
}

impl ParityRun {
    pub fn errors(&self) -> u64 {
        self.decode_errors + self.status_errors + self.parse_errors + self.parser_fallbacks
    }
}

pub fn decode_checksums(
    base: &Options,
    path: &std::path::Path,
    parser: H264Parser,
    decoder: DecoderBackend,
) -> Result<ParityRun, String> {
    let mut o = base.clone();
    o.show_window = false;
    o.present_thread = PresentThread::Inline;
    o.keepalive = Keepalive::Off;
    o.catch_up = false;
    o.parser = parser;
    o.decoder = decoder;
    let mut dec = Decoder::new(&o)?;
    let gpu = dec.shared().clone();
    let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
    let mut back = PresenterBack::new(&o, gpu.clone(), trace)?;
    let (dv, cx) = back.device();
    dec.attach_d3d(dv, cx)?;
    back.enable_checksums();
    let sh = back.shared().clone();
    let mut pipe = Pipeline::new(dec);
    pipe.attach_back(back);
    let _scope = gpu_nvidia::context::current_scope(); // the binding ends with this function
    pipe.dec.bind_thread();
    screen_mirror_windows::ingest::replay::feed_unpaced(path, &o, &mut *pipe)?;
    let checksums = pipe
        .back_mut()
        .map(|b| b.take_checksums())
        .unwrap_or_default();
    let d3d11 = pipe.dec.uses_d3d11();
    let cuda_used = gpu.hw().is_some();
    drop(pipe);
    let s = &gpu.stats;
    Ok(ParityRun {
        name: match (parser, decoder) {
            (H264Parser::BuiltIn, _) => "cuvid parser + nvdec",
            (_, DecoderBackend::Vendor) => "own parser + nvdec",
            _ => "own parser + d3d11",
        },
        checksums,
        decode_errors: s.decode_errors.load(Ordering::Relaxed),
        status_errors: sh.stats.status_errors.load(Ordering::Relaxed),
        parse_errors: s.parse_errors.load(Ordering::Relaxed),
        parser_fallbacks: s.parser_fallbacks.load(Ordering::Relaxed),
        own_pictures: s.own_pictures.load(Ordering::Relaxed),
        d3d11,
        cuda_used,
    })
}

/// Both parsers and both decoders must decode the recording with no error and agree.
pub fn decoder_parity(base: &Options, path: &std::path::Path) -> Result<String, String> {
    let file = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let reference = decode_checksums(base, path, H264Parser::BuiltIn, DecoderBackend::Vendor)?;
    let mut ok = reference.errors() == 0 && !reference.checksums.is_empty();
    let mut parts = vec![format!(
        "{}: {} pictures, {} errors",
        reference.name,
        reference.checksums.len(),
        reference.errors()
    )];
    for (p, d) in [
        (H264Parser::Own, DecoderBackend::Vendor),
        (H264Parser::Own, DecoderBackend::D3d11),
    ] {
        let r = decode_checksums(base, path, p, d)?;
        let first_diff = (0..r.checksums.len().max(reference.checksums.len()))
            .find(|&i| r.checksums.get(i) != reference.checksums.get(i));
        let same = first_diff.is_none();
        let full =
            r.own_pictures == r.checksums.len() as u64 && (d == DecoderBackend::Vendor || r.d3d11);
        ok &= d == DecoderBackend::Vendor || !r.cuda_used;
        ok &= same && r.errors() == 0 && full;
        parts.push(format!(
            "{}: {} pictures, {} errors, {}{}",
            r.name,
            r.checksums.len(),
            r.errors(),
            match first_diff {
                None => "identical".to_string(),
                Some(i) => format!("differs from picture {i}"),
            },
            if full {
                ""
            } else {
                ", not all pictures took this path"
            }
        ));
        if d != DecoderBackend::Vendor && r.cuda_used {
            parts.push("the D3D11 run took a CUDA context".into());
        }
    }
    let line = format!("{file}: {}", parts.join("; "));
    if ok { Ok(line) } else { Err(line) }
}

pub fn run_selftest(base: &Options) -> i32 {
    screen_mirror_windows::info!("self-test:");
    let mut t = Tally {
        pass: 0,
        fail: 0,
        warn: 0,
    };
    match gpu_nvidia::nvdec::probe(base.gpu_ordinal, gpu_nvidia::nvdec::ProbeContext::Shared) {
        Ok(rep) => t.result(true, "CUDA + NVDEC H.264", &cut(&rep, 100), false),
        Err(e) => t.result(false, "CUDA + NVDEC H.264", &e, false),
    }

    let mut o = base.clone();
    o.show_window = false;
    o.present_thread = PresentThread::Inline;
    o.keepalive = Keepalive::Off;
    let sample = std::path::PathBuf::from(
        r"C:\Users\<user>\Downloads\camerafywin\testdata\1080p60_cbp_1slice_aud.h264",
    );
    let src = if !base.replay_path.as_os_str().is_empty() {
        base.replay_path.clone()
    } else {
        sample.clone()
    };
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let recording = ext == "vrec" || ext == "csrec";
    // a recording is not Annex-B: the copy check uses the default sample
    let es = read_head(if recording { &sample } else { &src });
    // these checks are of the vendor decoder's copy into the presenter's textures
    o.decoder = screen_mirror_windows::options::DecoderBackend::Vendor;
    for s in [Sync::CpuWait, Sync::Fence] {
        o.sync = s;
        let sname = if s == Sync::Fence { "fence" } else { "cpuwait" };
        let probe = Decoder::new(&o).and_then(|d| {
            let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
            let b = PresenterBack::new(&o, d.shared().clone(), trace)?;
            let desc = b.describe().to_string();
            drop(b);
            drop(d);
            Ok(desc)
        });
        match (&probe, s) {
            (Ok(d), Sync::CpuWait) => t.result(
                true,
                "D3D11 device on the CUDA adapter",
                &cut(d, 110),
                false,
            ),
            (Ok(_), _) => t.result(
                true,
                "D3D11 fence <-> CUDA semaphore import",
                "ID3D11Fence shared + cuImportExternalSemaphore OK",
                false,
            ),
            (Err(e), Sync::CpuWait) => {
                t.result(false, "D3D11 device on the CUDA adapter", e, false)
            }
            (Err(e), _) => t.result(false, "D3D11 fence <-> CUDA semaphore import", e, false),
        }
        if probe.is_err() {
            continue;
        }
        let name = format!("decode + copy + readback ({sname})");
        if es.len() < 1000 {
            t.result(
                false,
                &name,
                "no H.264 sample (pass --replay FILE.h264)",
                true,
            );
            continue;
        }
        match decode_and_readback(&o, &es) {
            Ok((presented, copy_errors, rb)) => {
                let (w, h, mean) = match &rb {
                    Some((nv12, w, h)) => {
                        let n = (*w * *h) as usize;
                        let sum: f64 = (0..n).step_by(97).map(|i| nv12[i] as f64).sum();
                        (*w, *h, sum / (n as f64 / 97.0))
                    }
                    None => (0, 0, 0.0),
                };
                let ok = rb.is_some() && presented >= 20 && mean > 5.0 && mean < 250.0;
                t.result(
                    ok,
                    &name,
                    &format!("{presented} pictures, {w}x{h}, mean luma {mean:.0}, copy errors {copy_errors}"),
                    false,
                );
            }
            Err(e) => t.result(false, &name, &e, false),
        }
    }

    if recording {
        match decoder_parity(base, &src) {
            Ok(d) => t.result(true, "decoder parity (recording)", &d, false),
            Err(e) => t.result(false, "decoder parity (recording)", &e, false),
        }
        match decoder_lag_check(
            base,
            &src,
            H264Parser::Own,
            DecoderBackend::Vendor,
            PresentThread::Separate,
            true,
            240,
        ) {
            Ok(d) => t.result(true, "lagging presenter (recording)", &d, false),
            Err(e) => t.result(false, "lagging presenter (recording)", &e, false),
        }
    }

    match screen_mirror_windows::audio_cushion::self_check() {
        Ok(d) => t.result(true, "audio cushion (synthetic streams)", &d, false),
        Err(e) => t.result(false, "audio cushion (synthetic streams)", &e, false),
    }

    let devs = screen_mirror_windows::usb::probe::find_apple_devices(true);
    if let Some(d) = devs.first() {
        t.result(
            true,
            "iPhone on USB",
            &format!("{}, {}, {}", d.serial, d.speed, d.controller),
            false,
        );
        t.result(
            d.service == "libusb0",
            "libusb0 bound to the phone",
            &format!(
                "service '{}'{}",
                d.service,
                if d.service == "libusb0" {
                    ""
                } else {
                    " (run Set up on the screen mirror row)"
                }
            ),
            false,
        );
        let mut udid = d.serial.clone();
        if udid.len() == 24 {
            udid.insert(8, '-');
        }
        let present = screen_mirror_windows::usb::lockdown::pair_record_path(&udid).exists();
        t.result(
            present,
            "pair record (phone trusts this PC)",
            if present {
                "present"
            } else {
                "missing: trust this PC once with Apple Devices / iTunes"
            },
            false,
        );
    } else {
        t.result(false, "iPhone on USB", "none attached", true);
    }
    match screen_mirror_windows::net_guard::check_no_sockets() {
        Ok(()) => t.result(true, "no sockets held (USB only)", "none", false),
        Err(why) => t.result(false, "no sockets held (USB only)", &why, false),
    }
    screen_mirror_windows::info!(
        "self-test: {} passed, {} failed, {} warnings",
        t.pass,
        t.fail,
        t.warn
    );
    if t.fail != 0 { 1 } else { 0 }
}

struct Paced<'a> {
    inner: &'a mut dyn FrameSink,
    period: u64,
    next: u64,
    left: u64,
    sleeper: PreciseSleeper,
}

impl Paced<'_> {
    fn admit(&mut self) -> bool {
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        if self.period != 0 {
            if self.next == 0 {
                self.next = qpc();
            }
            self.sleeper.sleep_until(self.next);
            self.next += self.period;
        }
        true
    }
}

impl FrameSink for Paced<'_> {
    fn on_params(&mut self, p: &[u8]) {
        self.inner.on_params(p);
    }
    fn on_picture(&mut self, p: &[u8], r: &mut FrameRecord) {
        if self.admit() {
            self.inner.on_picture(p, r);
        }
    }
    fn on_picture_nals(&mut self, p: &[u8], starts: &[u32], r: &mut FrameRecord) {
        if self.admit() {
            self.inner.on_picture_nals(p, starts, r);
        }
    }
    fn on_expected_size(&mut self, w: u32, h: u32) {
        self.inner.on_expected_size(w, h);
    }
}

#[derive(Debug, Default)]
pub struct LagRun {
    pub records: Vec<(u64, u64)>,
    pub submitted: u64,
    pub ring_full: u64,
    pub reclaimed: u64,
    pub waits: u64,
    pub stale: u64,
    pub dropped_records: u64,
    pub errors: u64,
    pub d3d11: bool,
}

/// No window, paced at `fps` (0: unpaced), at most `limit` pictures; catch-up only via `tweak`.
#[allow(clippy::too_many_arguments)]
pub fn lag_run(
    base: &Options,
    path: &std::path::Path,
    parser: H264Parser,
    decoder: DecoderBackend,
    thread: PresentThread,
    fps: f64,
    limit: u64,
    tweak: impl FnOnce(&mut Options),
) -> Result<LagRun, String> {
    let mut o = base.clone();
    o.show_window = false;
    o.keepalive = Keepalive::Off;
    o.catch_up = false;
    o.parser = parser;
    o.decoder = decoder;
    o.present_thread = thread;
    tweak(&mut o);
    let mut dec = Decoder::new(&o)?;
    let gpu = dec.shared().clone();
    let trace: Arc<TraceRing> = Arc::from(TraceRing::boxed());
    let mut back = PresenterBack::new(&o, gpu.clone(), trace.clone())?;
    let (dv, cx) = back.device();
    dec.attach_d3d(dv, cx)?;
    if !dec.uses_d3d11() {
        back.ensure_hw_copy()?;
    }
    back.enable_checksums();
    let sh = back.shared().clone();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drainer = {
        let (t, d) = (trace.clone(), done.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            loop {
                let fin = d.load(Ordering::SeqCst);
                while let Some(r) = t.pop() {
                    if r.flags & FR_DROPPED != 0 && r.t_present_dequeue >= r.t_decode_submit {
                        n += 1;
                    }
                }
                if fin {
                    break n;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        })
    };
    let mut pipe = Pipeline::new(dec);
    let mut present = None;
    if thread == PresentThread::Inline {
        pipe.attach_back(back);
    } else {
        pipe.attach_front(sh.clone());
        present = Some(spawn_present_thread(back));
    }
    let _scope = gpu_nvidia::context::current_scope(); // the binding ends with this function
    pipe.dec.bind_thread();
    let period = if fps > 0.0 {
        (freq() as f64 / fps) as u64
    } else {
        0
    };
    let fed = {
        let mut paced = Paced {
            inner: &mut *pipe,
            period,
            next: 0,
            left: limit,
            sleeper: PreciseSleeper::new(),
        };
        screen_mirror_windows::ingest::replay::feed_unpaced(path, &o, &mut paced)
    };
    let mut back = None;
    if let Some(t) = present {
        let end = qpc() + 60 * freq();
        while sh.processed.load(Ordering::Acquire) < sh.pushed.load(Ordering::Relaxed)
            && qpc() < end
            && !t.is_finished()
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        match stop_present_thread(&sh, t) {
            Some(b) => back = Some(b),
            None => {
                std::mem::forget(pipe);
                return Err("the present thread did not stop".into());
            }
        }
    }
    let records = match back.as_mut() {
        Some(b) => b.take_checksum_records(),
        None => pipe
            .back_mut()
            .map(|b| b.take_checksum_records())
            .unwrap_or_default(),
    };
    let d3d11 = pipe.dec.uses_d3d11();
    drop(back);
    drop(pipe);
    done.store(true, Ordering::SeqCst);
    let dropped_records = drainer.join().unwrap_or(0);
    fed?;
    let (s, p) = (&gpu.stats, &sh.stats);
    let submitted = s.submitted.load(Ordering::Relaxed);
    Ok(LagRun {
        records,
        submitted,
        ring_full: if thread == PresentThread::Inline {
            0
        } else {
            submitted.saturating_sub(sh.pushed.load(Ordering::Relaxed))
        },
        reclaimed: s.surface_drops.load(Ordering::Relaxed),
        waits: s.surface_waits.load(Ordering::Relaxed),
        stale: p.stale_skipped.load(Ordering::Relaxed),
        dropped_records,
        errors: s.decode_errors.load(Ordering::Relaxed)
            + s.parse_errors.load(Ordering::Relaxed)
            + s.parser_fallbacks.load(Ordering::Relaxed)
            + p.status_errors.load(Ordering::Relaxed)
            + p.map_errors.load(Ordering::Relaxed)
            + p.copy_errors.load(Ordering::Relaxed),
        d3d11,
    })
}

type Tweak = fn(&mut Options, bool);

/// Lag scenarios; `guard` false turns the NVDEC surface check off.
pub fn decoder_lag_check(
    base: &Options,
    path: &std::path::Path,
    parser: H264Parser,
    decoder: DecoderBackend,
    thread: PresentThread,
    guard: bool,
    limit: u64,
) -> Result<String, String> {
    let inline = thread == PresentThread::Inline;
    let which = format!(
        "{} parser + {}, {} present thread",
        if parser == H264Parser::Own {
            "own"
        } else {
            "CUVID"
        },
        if decoder == DecoderBackend::Vendor {
            "NVDEC"
        } else {
            "D3D11"
        },
        if inline { "inline" } else { "separate" }
    );
    let reference = lag_run(
        base,
        path,
        parser,
        decoder,
        PresentThread::Inline,
        0.0,
        limit,
        |_| {},
    )?;
    let refmap: std::collections::HashMap<u64, u64> = reference.records.iter().copied().collect();
    if reference.errors != 0
        || refmap.len() != reference.records.len()
        || reference.records.len() < 100
        || reference.records.len() as u64 != reference.submitted
    {
        return Err(format!(
            "{which}: reference decode: {} pictures shown of {} submitted ({} distinct), {} errors",
            reference.records.len(),
            reference.submitted,
            refmap.len(),
            reference.errors
        ));
    }
    if (decoder == DecoderBackend::Vendor) == reference.d3d11 {
        return Err(format!(
            "{which}: the reference did not decode on the requested decoder"
        ));
    }
    let mut last: Vec<u64> = refmap.keys().copied().collect();
    last.sort_unstable();
    let last: Vec<u64> = last[last.len() - 60..].to_vec();
    let compare = |r: &LagRun| {
        let (mut same, mut differ, mut unknown) = (0usize, Vec::new(), 0usize);
        for &(seq, h) in &r.records {
            match refmap.get(&seq) {
                Some(&x) if x == h => same += 1,
                Some(_) => differ.push(seq),
                None => unknown += 1,
            }
        }
        (same, differ, unknown)
    };
    let nvdec_sep = decoder == DecoderBackend::Vendor && !inline;
    let mut detail = Vec::new();
    let mut failed = Vec::new();
    let scenarios: [(&str, u64, Tweak); 3] = [
        // 25 ms late for every picture of a 120 fps stream: a whole surface ring behind
        (
            "presenter behind",
            if inline { 60 } else { limit },
            |x, g| {
                x.test_map_delay_us = 25_000;
                x.test_no_surface_guard = !g;
            },
        ),
        // catch-up on, each mapped surface held 150 ms: the decoder needs it again before the map
        (
            "presenter holds the surface",
            if inline { 20 } else { limit },
            |x, g| {
                x.catch_up = true;
                x.test_map_hold_us = 150_000;
                x.test_no_surface_guard = !g;
            },
        ),
        ("presenter stalls once", limit, |x, g| {
            x.test_present_stall = (30, 400);
            x.test_no_surface_guard = !g;
        }),
    ];
    for (i, (name, n, tweak)) in scenarios.into_iter().enumerate() {
        let r = match lag_run(base, path, parser, decoder, thread, 120.0, n, |x| {
            tweak(x, guard)
        }) {
            Ok(r) => r,
            Err(e) => {
                failed.push(format!("{name}: {e}"));
                continue;
            }
        };
        let (same, differ, unknown) = compare(&r);
        let line = format!(
            "{name}: {same} identical, {} differ, {unknown} unknown, {} reclaimed, {} waits, {} stale, {} ring full, {} errors",
            differ.len(),
            r.reclaimed,
            r.waits,
            r.stale,
            r.ring_full,
            r.errors
        );
        let mut bad = Vec::new();
        if !differ.is_empty() || unknown != 0 {
            bad.push(format!(
                "{} pictures differ from the unlagged decode (first seq {:?})",
                differ.len(),
                differ.first()
            ));
        }
        if guard {
            if r.errors != 0 {
                bad.push("errors".into());
            }
            if same as u64 + r.reclaimed + r.ring_full + r.stale != r.submitted {
                bad.push(format!(
                    "{same} shown + {} reclaimed + {} ring full + {} stale != {} submitted",
                    r.reclaimed, r.ring_full, r.stale, r.submitted
                ));
            }
            if r.dropped_records != r.reclaimed {
                bad.push(format!(
                    "{} picture-dropped records for {} reclaimed",
                    r.dropped_records, r.reclaimed
                ));
            }
            if inline && (r.reclaimed != 0 || r.waits != 0) {
                bad.push("inline: the decoder reclaimed or waited".into());
            }
            if decoder != DecoderBackend::Vendor && (r.reclaimed != 0 || r.waits != 0) {
                bad.push("D3D11: the NVDEC surface check ran".into());
            }
            if nvdec_sep && i != 1 && r.reclaimed == 0 {
                bad.push("no picture was reclaimed: the scenario did not lag".into());
            }
            if nvdec_sep && i == 1 && r.waits == 0 {
                bad.push("the decoder never waited: the scenario did not lag".into());
            }
            if decoder != DecoderBackend::Vendor && !inline && i == 0 && r.stale == 0 {
                bad.push("no reused slice was skipped: the scenario did not lag".into());
            }
            // recovery needs a presenter faster than the feed, which a debug build is not
            if i == 2 && !inline && !cfg!(debug_assertions) {
                let shown: std::collections::HashSet<u64> = r.records.iter().map(|x| x.0).collect();
                let missing = last.iter().filter(|s| !shown.contains(s)).count();
                if missing != 0 {
                    bad.push(format!(
                        "did not recover: {missing} of the last 60 pictures not shown"
                    ));
                }
            }
        }
        if bad.is_empty() {
            detail.push(line);
        } else {
            failed.push(format!("{line}: {}", bad.join("; ")));
        }
    }
    if failed.is_empty() {
        Ok(format!("{which}: {}", detail.join("; ")))
    } else {
        Err(format!(
            "{which}: {}{}",
            failed.join("; "),
            if detail.is_empty() {
                String::new()
            } else {
                format!("; ok: {}", detail.join("; "))
            }
        ))
    }
}
