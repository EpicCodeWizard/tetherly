//! Reporter (10 Hz, off the hot path): stage percentiles, the per-second line, latency events, CSV.
//! The records and stage tables are `camera_ios::telemetry`.

use crate::frame_types::*;
use crate::log::{EVENTS, ev_name};
use crate::pipeline::Pipeline;
use crate::publisher::Region;
use camera_ipc::{self as ipc, qpc};
pub use camera_ios::telemetry::*;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::*};

fn us(a: u64, b: u64) -> f64 {
    if a != 0 && b != 0 {
        qpc::ticks_to_us(b.wrapping_sub(a) as i64)
    } else {
        f64::NAN
    }
}

#[derive(Default)]
struct Window {
    all: Vec<f64>,
    baseline_p95: f64,
    alarmed: bool,
}

struct State {
    windows: Vec<Window>,
    post_warmup: u64,
    last_second_frames: u64,
    csv: Option<std::io::BufWriter<std::fs::File>>,
    fallback_warned: bool,
    ds_head: [u32; 8],
    mf_head: [u32; 8],
    phone_hist: Vec<PhoneTiming>,
    pending: Vec<FrameTiming>,
    phone_joined: u64,
    phone_missing: u64,
    seen_sps_version: u32,
    event_marks: [usize; S_COUNT],
}

const PHONE_HIST: usize = 4096;

pub struct Telemetry {
    st: Mutex<State>,
    frames: AtomicU64,
    has_phone: bool,
    latency_events: bool,
}

impl Telemetry {
    pub fn new(csv_path: &str, has_phone: bool) -> Telemetry {
        let mut csv = None;
        if !csv_path.is_empty() {
            match std::fs::File::create(csv_path) {
                Ok(f) => {
                    let mut w = std::io::BufWriter::new(f);
                    let _ = writeln!(
                        w,
                        "seq,phone_frame_id,bytes,slices,idr,close_reason,t_recv_first_qpc,recv_xfer_us,boundary_wait_us,to_decode_us,decode_submit_us,to_mapper_us,decode_wait_us,map_us,dma_cpu_us,dma_gpu_us,pub_ds_us,pub_mf_us,ours_last_byte_us,ours_first_byte_us,phone_isp_us,phone_app_us,phone_encode_us,phone_send_us,usb_amds_abs_us,glass_to_publish_abs_us"
                    );
                    csv = Some(w);
                }
                Err(_) => warn!("cannot open CSV {csv_path}"),
            }
        }
        Telemetry {
            st: Mutex::new(State {
                windows: (0..S_COUNT)
                    .map(|_| Window {
                        all: Vec::with_capacity(1 << 16),
                        baseline_p95: -1.0,
                        alarmed: false,
                    })
                    .collect(),
                post_warmup: 0,
                last_second_frames: 0,
                csv,
                fallback_warned: false,
                ds_head: [0; 8],
                mf_head: [0; 8],
                phone_hist: vec![PhoneTiming::default(); PHONE_HIST],
                pending: Vec::new(),
                phone_joined: 0,
                phone_missing: 0,
                seen_sps_version: 0,
                event_marks: [0; S_COUNT],
            }),
            frames: AtomicU64::new(0),
            has_phone,
            latency_events: false,
        }
    }

    pub fn with_latency_events(mut self, on: bool) -> Self {
        self.latency_events = on;
        self
    }

    fn take_latency_event(st: &mut State) -> Option<String> {
        let mut any = false;
        let slices: Vec<&[f64]> = (0..S_COUNT)
            .map(|s| {
                let a = &st.windows[s].all;
                let from = st.event_marks[s].min(a.len());
                any |= from < a.len();
                &a[from..]
            })
            .collect();
        let j = if any {
            Some(latency_event(&slices))
        } else {
            None
        };
        for s in 0..S_COUNT {
            st.event_marks[s] = st.windows[s].all.len();
        }
        j
    }

    pub fn run(&self, p: &Pipeline) {
        unsafe {
            use windows::Win32::System::Threading::*;
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        let start = qpc::now();
        let mut next = start + qpc::us_to_ticks(1e6) as u64;
        while !p.telemetry_stop.load(SeqCst) {
            // parked, not asleep: the pipeline's stop ends the wait at once
            std::thread::park_timeout(std::time::Duration::from_millis(100));
            self.log_sps(p);
            self.drain(p, false);
            let now = qpc::now();
            if now >= next {
                self.report(p, qpc::ticks_to_us((now - start) as i64) / 1e6);
                next += qpc::us_to_ticks(1e6) as u64;
                if next < now {
                    next = now + qpc::us_to_ticks(1e6) as u64;
                }
            }
        }
    }

    pub fn finish(&self, p: &Pipeline) {
        self.drain(p, true);
        if let Some(mut c) = self.st.lock().unwrap().csv.take() {
            let _ = c.flush();
        }
    }

    fn log_sps(&self, p: &Pipeline) {
        let v = p.assembler.sps_version.load(Acquire);
        {
            let mut st = self.st.lock().unwrap();
            if v == st.seen_sps_version {
                return;
            }
            st.seen_sps_version = v;
        }
        let s = *p.assembler.sps_snapshot.lock().unwrap();
        let cs1 = s.constraint_flags & 0x40 != 0;
        let name = match s.profile_idc {
            66 => {
                if cs1 {
                    "Constrained Baseline"
                } else {
                    "Baseline"
                }
            }
            77 => "Main",
            100 => "High",
            _ => "other",
        };
        info!(
            "stream SPS: profile_idc {} ({name}), constraint flags 0x{:02X}, level {}.{}, {}x{}, {} ref frame(s), POC type {}",
            s.profile_idc,
            s.constraint_flags,
            s.level_idc / 10,
            s.level_idc % 10,
            s.width,
            s.height,
            s.num_ref_frames,
            s.poc_type
        );
    }

    fn account(
        &self,
        st: &mut State,
        t: &FrameTiming,
        have_phone: bool,
        ph: &PhoneTiming,
        p: &Pipeline,
    ) {
        st.post_warmup += 1;
        if have_phone {
            st.phone_joined += 1;
        } else if self.has_phone && t.phone_frame_id != 0 {
            st.phone_missing += 1;
        }
        let off = p.clock.offset_us.load(Relaxed);
        let have_clock = p.clock.rtt_us.load(Relaxed) >= 0;
        let pub_ = if t.t_published_ds != 0 && t.t_published_mf != 0 {
            t.t_published_ds.min(t.t_published_mf)
        } else if t.t_published_ds != 0 {
            t.t_published_ds
        } else {
            t.t_published_mf
        };
        let mut v = [f64::NAN; S_COUNT];
        v[S_XFER] = us(t.t_recv_first, t.t_recv_last);
        v[S_BOUNDARY] = us(t.t_recv_last, t.t_au_complete);
        v[S_TO_DECODE] = us(t.t_au_complete, t.t_decode_dequeue);
        v[S_DECODE_SUBMIT] = us(t.t_decode_dequeue, t.t_decode_submit);
        v[S_TO_MAPPER] = us(t.t_decode_submit, t.t_map_dequeue);
        v[S_DECODE_WAIT] = us(t.t_map_dequeue, t.t_decode_done);
        v[S_MAP] = us(
            if t.t_decode_done != 0 {
                t.t_decode_done
            } else {
                t.t_map_dequeue
            },
            t.t_mapped,
        );
        v[S_DMA_CPU] = us(t.t_mapped, t.t_dma_done);
        v[S_DMA_GPU] = if t.gpu_dma_us > 0.0 {
            t.gpu_dma_us as f64
        } else {
            f64::NAN
        };
        v[S_PUB_DS] = us(t.t_mapped, t.t_published_ds);
        v[S_PUB_MF] = us(t.t_mapped, t.t_published_mf);
        v[S_OURS_LAST] = us(t.t_recv_last, pub_);
        v[S_OURS_FIRST] = us(t.t_recv_first, pub_);
        let d = |a: u64, b: u64| {
            if a != 0 && b != 0 {
                b.wrapping_sub(a) as i64 as f64
            } else {
                f64::NAN
            }
        };
        if have_phone {
            v[S_PHONE_ISP] = d(ph.capture_pts_us, ph.capture_callback_us);
            v[S_PHONE_APP] = d(ph.capture_callback_us, ph.encode_submit_us);
            v[S_PHONE_ENCODE] = d(ph.encode_submit_us, ph.encode_complete_us);
            v[S_PHONE_SEND] = d(ph.encode_complete_us, ph.last_byte_send_us);
            if have_clock {
                if ph.last_byte_send_us != 0 {
                    v[S_USB_ABS] = qpc::ticks_to_us(t.t_recv_last as i64)
                        - (ph.last_byte_send_us as f64 - off as f64);
                }
                if ph.capture_pts_us != 0 && pub_ != 0 {
                    v[S_GLASS_PUB] =
                        qpc::ticks_to_us(pub_ as i64) - (ph.capture_pts_us as f64 - off as f64);
                }
            }
        }
        for (s, x) in v.iter().enumerate() {
            if !x.is_nan() {
                st.windows[s].all.push(*x);
            }
        }
        if let Some(c) = st.csv.as_mut() {
            let _ = write!(
                c,
                "{},{},{},{},{},{},{}",
                t.seq,
                t.phone_frame_id,
                t.bytes,
                t.slices,
                (t.flags & AU_IDR != 0) as u32,
                t.close as u32,
                t.t_recv_first
            );
            for col in [
                S_XFER,
                S_BOUNDARY,
                S_TO_DECODE,
                S_DECODE_SUBMIT,
                S_TO_MAPPER,
                S_DECODE_WAIT,
                S_MAP,
                S_DMA_CPU,
                S_DMA_GPU,
                S_PUB_DS,
                S_PUB_MF,
                S_OURS_LAST,
                S_OURS_FIRST,
                S_PHONE_ISP,
                S_PHONE_APP,
                S_PHONE_ENCODE,
                S_PHONE_SEND,
                S_USB_ABS,
                S_GLASS_PUB,
            ] {
                if v[col].is_nan() {
                    let _ = write!(c, ",");
                } else {
                    let _ = write!(c, ",{:.1}", v[col]);
                }
            }
            let _ = writeln!(c);
        }
    }

    fn drain_consumers(st: &mut State, r: &Region, stage: usize, mf: bool) {
        let Some(h) = r.hdr() else { return };
        for i in 0..ipc::MAX_READERS as usize {
            let log = &h.consume[i];
            // a DirectShow reader on the MF section counts as DirectShow
            let stage = if mf && h.readers[i].kind.load(Relaxed) == ipc::KIND_DIRECTSHOW {
                S_CONS_DS
            } else {
                stage
            };
            let head = log.head.load(Acquire);
            let last = if mf { st.mf_head[i] } else { st.ds_head[i] };
            let mut from = last;
            if head.wrapping_sub(from) > ipc::CONSUME_LOG_SIZE {
                from = head.wrapping_sub(ipc::CONSUME_LOG_SIZE);
            }
            let mut k = from;
            while k != head {
                let e = log.entry(k);
                if st.post_warmup != 0 && e.published_qpc != 0 && e.consumed_qpc >= e.published_qpc
                {
                    st.windows[stage]
                        .all
                        .push(qpc::ticks_to_us((e.consumed_qpc - e.published_qpc) as i64));
                }
                k = k.wrapping_add(1);
            }
            if mf {
                st.mf_head[i] = head;
            } else {
                st.ds_head[i] = head;
            }
        }
    }

    fn drain(&self, p: &Pipeline, stopping: bool) {
        let mut st = self.st.lock().unwrap();
        while let Some(pt) = p.phone.pop() {
            st.phone_hist[(pt.frame_id % PHONE_HIST as u64) as usize] = pt;
        }
        while let Some(t) = p.timing.pop() {
            let n = self.frames.fetch_add(1, Relaxed) + 1;
            if n <= WARMUP_FRAMES {
                continue;
            }
            st.pending.push(t);
        }
        // join each frame with the phone's FrameTiming (other connection); give up after 500 ms
        let now = qpc::now();
        let max_wait = qpc::us_to_ticks(500_000.0) as u64;
        let pending = std::mem::take(&mut st.pending);
        let mut keep = Vec::new();
        for f in pending {
            let ph = st.phone_hist[(f.phone_frame_id % PHONE_HIST as u64) as usize];
            let have = f.phone_frame_id != 0 && ph.frame_id == f.phone_frame_id;
            if have
                || !self.has_phone
                || f.phone_frame_id == 0
                || stopping
                || now.wrapping_sub(f.t_au_complete) > max_wait
            {
                self.account(&mut st, &f, have, &ph, p);
            } else {
                keep.push(f);
            }
        }
        st.pending = keep;
        while let Some(t) = p.decoder.drops.pop() {
            st.windows[S_PIC_DROP].all.push(qpc::ticks_to_us(t as i64));
        }
        while let Some(t) = p.assembler.resync_times.pop() {
            st.windows[S_RESYNC].all.push(qpc::ticks_to_us(t as i64));
        }
        Self::drain_consumers(&mut st, p.publisher.ds(), S_CONS_DS, false);
        Self::drain_consumers(&mut st, p.publisher.mf(), S_CONS_MF, true);
        for ring in &EVENTS {
            while let Some(e) = ring.pop() {
                verbose!("[event] {} a={} b={}", ev_name(e.code), e.a, e.b);
            }
        }
    }

    fn report(&self, p: &Pipeline, elapsed: f64) {
        let mut st = self.st.lock().unwrap();
        let n = self.frames.load(Relaxed);
        let fps = (n - st.last_second_frames) as f64;
        st.last_second_frames = n;
        if n <= WARMUP_FRAMES {
            info!(
                "[{elapsed:5.0}s] warming up: {n}/{WARMUP_FRAMES} frames (statistics start after {WARMUP_FRAMES})"
            );
            return;
        }
        let recent = |st: &State, s: usize| {
            let a = &st.windows[s].all;
            if a.is_empty() {
                return (f64::NAN, f64::NAN);
            }
            let r = pct(a[a.len() - a.len().min(600)..].to_vec());
            (r.p50, r.p99)
        };
        let (ol50, ol99) = recent(&st, S_OURS_LAST);
        let (bw50, _) = recent(&st, S_BOUNDARY);
        let (dec50, _) = recent(&st, S_DECODE_WAIT);
        let (dma50, _) = recent(&st, S_DMA_CPU);
        let (cd50, _) = recent(&st, S_CONS_DS);
        let (cm50, _) = recent(&st, S_CONS_MF);
        let (gp50, _) = recent(&st, S_GLASS_PUB);
        let a = p.assembler.stats();
        let d = p.decoder.stats();
        let glass = if gp50.is_nan() {
            String::new()
        } else {
            format!(
                " | glass->pub {:.1} ms (+-{:.1})",
                gp50 / 1000.0,
                p.clock.rtt_us.load(Relaxed) as f64 / 2000.0
            )
        };
        info!(
            "[{elapsed:5.0}s] {fps:4.0} fps | OURS last-byte->publish p50 {ol50:6.0} p99 {ol99:6.0} us | boundary {bw50:5.0} | decode {dec50:5.0} | DMA {dma50:5.0} | DS consumed +{cd50:.0} | MF delivered +{cm50:.0}{glass} | drops pre-IDR {} ring {} | stale skipped {} | mapper behind {} | resyncs {}",
            a.dropped_before_idr.load(Relaxed),
            a.dropped_ring_full.load(Relaxed) + d.pic_ring_drops.load(Relaxed),
            d.stale_skipped.load(Relaxed),
            d.surface_drops.load(Relaxed),
            a.resyncs.load(Relaxed)
        );
        // built on the reporter thread, never on a frame path
        if self.latency_events
            && let Some(j) = Self::take_latency_event(&mut st)
        {
            crate::log::event(logging::latency::KIND, &j);
        }
        // regression alarm: p95 > 200 us above the baseline (first 600 post-warmup samples)
        #[allow(clippy::needless_range_loop)] // also indexes NAMES
        for s in 0..S_PIC_DROP {
            let w = &mut st.windows[s];
            if w.all.len() < 600 {
                continue;
            }
            if w.baseline_p95 < 0.0 {
                w.baseline_p95 = pct(w.all[..600].to_vec()).p95;
                continue;
            }
            let p95 = pct(w.all[w.all.len() - 600..].to_vec()).p95;
            if p95 > w.baseline_p95 + 200.0 {
                if !w.alarmed {
                    warn!(
                        "REGRESSION: stage '{}' p95 {p95:.0} us is {:.0} us above its baseline {:.0} us",
                        NAMES[s],
                        p95 - w.baseline_p95,
                        w.baseline_p95
                    );
                }
                w.alarmed = true;
            } else {
                w.alarmed = false;
            }
        }
        let closed_next = a.closed_by[CloseReason::NextSlice as usize].load(Relaxed);
        let closed_all = a.aus.load(Relaxed);
        if !st.fallback_warned && closed_all > 300 && closed_next * 2 > closed_all {
            st.fallback_warned = true;
            let body = format!(
                "{closed_next} of {closed_all} access units were closed only when the NEXT frame's first slice arrived.\nMeasured cost (boundary wait p50): {:.2} ms per frame, added to every frame.\nThe sender must end each frame with an AUD (00 00 00 01 09 F0) written immediately after the\nlast slice, or send the frame's byte length on the sideband.",
                bw50 / 1000.0
            );
            crate::log::banner("FRAME-BOUNDARY FALLBACK IN USE", &body);
        }
    }

    pub fn summaries(&self) -> Vec<StageSummary> {
        let st = self.st.lock().unwrap();
        (0..S_COUNT)
            .map(|s| {
                let r = pct(st.windows[s].all.clone());
                StageSummary {
                    name: NAMES[s],
                    mean: r.mean,
                    p50: r.p50,
                    p90: r.p90,
                    p95: r.p95,
                    p99: r.p99,
                    p999: r.p999,
                    max: r.max,
                    count: st.windows[s].all.len(),
                    baseline_p95: st.windows[s].baseline_p95,
                }
            })
            .collect()
    }

    pub fn print_full_table(&self, p: &Pipeline) {
        let rows = self.summaries();
        let post = self.st.lock().unwrap().post_warmup;
        info!(
            "\nPer-stage latency, microseconds (first {WARMUP_FRAMES} frames discarded; {post} frames counted)"
        );
        info!(
            "{:<28} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7}",
            "stage", "mean", "p50", "p95", "p99", "p99.9", "max", "n"
        );
        for r in rows.iter().filter(|r| r.count > 0) {
            info!(
                "{:<28} {:8.1} {:8.1} {:8.1} {:8.1} {:8.1} {:8.1} {:7}",
                r.name, r.mean, r.p50, r.p95, r.p99, r.p999, r.max, r.count
            );
        }
        let d = p.decoder.stats();
        info!(
            "Decoder: {} pictures, {} through the own H.264 parser; parse errors {}, decode errors {} (submit) {} (status), map errors {}; parser now: {}",
            d.decoded.load(Relaxed),
            d.own_parser_pictures.load(Relaxed),
            d.parse_errors.load(Relaxed),
            d.decode_errors.load(Relaxed),
            d.status_errors.load(Relaxed),
            d.map_errors.load(Relaxed),
            p.decoder.h264_parser_name()
        );
        info!(
            "Decoder behind: {} pictures dropped (surface needed again before the mapper took it), {} waits for the mapper; {} AUs dropped (AU ring full), {} resyncs at an IDR",
            d.surface_drops.load(Relaxed),
            d.surface_waits.load(Relaxed),
            p.assembler.stats().dropped_ring_full.load(Relaxed),
            p.assembler.stats().resyncs.load(Relaxed)
        );
        if p.opt.mf_gpu {
            info!(
                "--mf-gpu: {} frames into the media source's texture, {} MF readbacks skipped, {} frames with every slot held",
                d.mf_gpu_frames.load(Relaxed),
                d.mf_readback_skipped.load(Relaxed),
                d.mf_gpu_busy.load(Relaxed)
            );
        }
        let a = p.assembler.stats();
        info!(
            "AU closed by: AUD {}, next-AU non-VCL {}, next frame's slice (fallback) {}, length {}, EOS {}",
            a.closed_by[CloseReason::Aud as usize].load(Relaxed),
            a.closed_by[CloseReason::NonVcl as usize].load(Relaxed),
            a.closed_by[CloseReason::NextSlice as usize].load(Relaxed),
            a.closed_by[CloseReason::Length as usize].load(Relaxed),
            a.closed_by[CloseReason::EndOfStream as usize].load(Relaxed)
        );
        info!(
            "Our share is the OURS rows. Phone sensor/ISP (~16-35 ms) and the consuming app's own pipeline (~16-50 ms) are outside this receiver and dominate any glass-to-glass figure."
        );
        let rtt = p.clock.rtt_us.load(Relaxed);
        if rtt >= 0 {
            info!(
                "Absolute (abs) rows depend on clock correlation: offset error is bounded by RTT/2 = +-{:.2} ms.",
                rtt as f64 / 2000.0
            );
        }
    }
}
