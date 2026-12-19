//! Telemetry thread: per-stage samples, the per-second line, CSV, the p95 alarm and the
//! `latency` event. Stage names and CSV columns are parsed by regression tooling; keep them stable.

use crate::frame::*;
use crate::log::EVENTS;
use crate::qpc::{freq, qpc, ticks_to_us};
use crate::{info, warn};
use logging::percentile::rounded as pct;
pub use logging::telemetry::StageSummary;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const WARMUP: u64 = 120;

/// The ingest source's per-second status text, appended to the stats line.
pub type StatusFn = Box<dyn Fn() -> String + Send + Sync>;

#[derive(Default, Clone, Copy)]
pub struct AudioCounters {
    pub underruns: u64,
    pub dropped_ms: f64,
}

/// What telemetry reads from the audio renderer.
pub trait AudioStats: Send + Sync {
    fn counters(&self) -> AudioCounters;
    /// Calls `f` with each buffered-audio sample (us) taken since the last call.
    fn drain_buffered(&self, f: &mut dyn FnMut(u32));
}

/// The options telemetry reads.
#[derive(Clone, Debug, Default)]
pub struct TelemetryOptions {
    pub csv_path: Option<std::path::PathBuf>,
    pub stats: bool,
    pub verbose: bool,
    pub show_window: bool,
    pub windowed: bool,
}

fn set_thread_priority_below_normal() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

const ASSEMBLE: usize = 0;
const ANNEXB: usize = 1;
const PARSE: usize = 2;
const HANDOFF: usize = 3;
const DECODE: usize = 4;
const MAP: usize = 5;
const COPY_ENQ: usize = 6;
const COPY_GPU: usize = 7;
const PRESENT_CALL: usize = 8;
const RECEIVER: usize = 9;
const FLIP: usize = 10;
const TO_FLIP: usize = 11;
const PHONE_TO_LAST: usize = 12;
const PHONE_TO_FLIP: usize = 13;
const INTERVAL: usize = 14;
const AUDIO: usize = 15;
/// Per picture the decoder took back: its age from decode submit. Not a shown frame: no alarm.
const PIC_DROP: usize = 16;
const STAGES: usize = 17;

const NAMES: [&str; STAGES] = [
    "last byte -> frame complete",
    "AVCC -> Annex-B",
    "parse + decode submit",
    "hand-off to presenter",
    "NVDEC decode",
    "map",
    "copy+signal enqueue",
    "copy (GPU time)",
    "present call",
    "RECEIVER last byte -> Present",
    "Present -> flip",
    "last byte -> flip",
    "phone PTS -> last byte (+-clk)",
    "phone PTS -> flip (+-clk)",
    "frame interval",
    "audio buffered (ring+device)",
    "picture dropped (age)",
];

const EVENT_NAMES: [&str; STAGES] = [
    "assemble",
    "annexb",
    "parse and submit",
    "handoff",
    "decode",
    "map",
    "copy enqueue",
    "copy gpu",
    "present call",
    "receiver",
    "present to flip",
    "last byte to flip",
    "phone to last byte",
    "phone to flip",
    "frame interval",
    "audio buffered",
    "picture dropped",
];

const MODE_NAMES: [&str; 5] = [
    "unknown",
    "composed",
    "overlay",
    "direct",
    "composition failure",
];

struct Stage {
    all: Vec<f64>,
    window_start: usize,
    /// This second's samples for the event, warm-up included (it must not be empty while frames flow).
    win: Vec<f64>,
    baseline_p95: f64,
    alarmed: bool,
}

struct State {
    seen: u64,
    stale: u64,
    modes: [u64; 5],
    win_modes: [u32; 5],
    composed_secs: u32,
    composed_warned: bool,
    last_last_byte: u64,
    csv: Option<std::io::BufWriter<std::fs::File>>,
    st: Vec<Stage>,
}

pub struct Telemetry {
    opt: TelemetryOptions,
    decode_name: &'static str,
    trace: Arc<TraceRing>,
    audio: Option<Arc<dyn AudioStats>>,
    state: Arc<Mutex<State>>,
    frames: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Telemetry {
    pub fn new(o: &TelemetryOptions, trace: Arc<TraceRing>) -> Telemetry {
        let mut csv = None;
        if let Some(p) = &o.csv_path
            && let Ok(f) = std::fs::File::create(p)
        {
            let mut w = std::io::BufWriter::new(f);
            let _ = writeln!(
                w,
                "seq,bytes,flags,width,height,lastByteQpc,assembleUs,annexbUs,parseUs,handoffUs,decodeUs,mapUs,copyEnqUs,copyGpuUs,presentCallUs,receiverUs,flipUs,toFlipUs,phoneToLastUs,phoneToFlipUs,presentId"
            );
            csv = Some(w);
        }
        let st = (0..STAGES)
            .map(|_| Stage {
                all: Vec::new(),
                window_start: 0,
                win: Vec::new(),
                baseline_p95: -1.0,
                alarmed: false,
            })
            .collect();
        Telemetry {
            opt: o.clone(),
            decode_name: NAMES[DECODE],
            trace,
            audio: None,
            state: Arc::new(Mutex::new(State {
                seen: 0,
                stale: 0,
                modes: [0; 5],
                win_modes: [0; 5],
                composed_secs: 0,
                composed_warned: false,
                last_last_byte: 0,
                csv,
                st,
            })),
            frames: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn set_d3d11_decode(&mut self, d3d11: bool) {
        self.decode_name = if d3d11 { "D3D11 decode" } else { NAMES[DECODE] };
    }

    pub fn set_audio(&mut self, a: Arc<dyn AudioStats>) {
        self.audio = Some(a);
    }

    pub fn start(&mut self, extra: StatusFn) {
        let (state, trace, frames, stop) = (
            self.state.clone(),
            self.trace.clone(),
            self.frames.clone(),
            self.stop.clone(),
        );
        let audio = self.audio.clone();
        let print = self.opt.stats || self.opt.verbose;
        let windowed = self.opt.show_window && self.opt.windowed;
        let shown = self.opt.show_window;
        self.stop.store(false, Ordering::SeqCst);
        self.thread = Some(
            std::thread::Builder::new()
                .name("telemetry".into())
                .spawn(move || {
                    set_thread_priority_below_normal();
                    let mut last_report = qpc();
                    while !stop.load(Ordering::SeqCst) {
                        std::thread::park_timeout(std::time::Duration::from_millis(100)); // 10 Hz drain; stop unparks
                        drain(&state, &trace, &frames, audio.as_deref());
                        if qpc() - last_report >= freq() {
                            last_report = qpc();
                            report(&state, &extra, print, shown, windowed, audio.as_deref());
                        }
                    }
                })
                .expect("telemetry thread"),
        );
    }

    pub fn stop(&mut self) {
        let Some(t) = self.thread.take() else { return };
        self.stop.store(true, Ordering::SeqCst);
        t.thread().unpark();
        let _ = t.join();
        drain(
            &self.state,
            &self.trace,
            &self.frames,
            self.audio.as_deref(),
        );
        if let Some(mut c) = self.state.lock().unwrap().csv.take() {
            let _ = c.flush();
        }
    }

    pub fn summaries(&self) -> Vec<StageSummary> {
        let s = self.state.lock().unwrap();
        let mut out = Vec::new();
        for (i, st) in s.st.iter().enumerate() {
            if st.all.is_empty() {
                continue;
            }
            let mut v = st.all.clone();
            let sum: f64 = v.iter().sum();
            let mean = sum / v.len() as f64;
            let max = v.iter().cloned().fold(f64::MIN, f64::max);
            out.push(StageSummary {
                name: if i == DECODE {
                    self.decode_name
                } else {
                    NAMES[i]
                },
                count: v.len(),
                mean,
                p50: pct(&mut v, 0.5),
                p90: pct(&mut v, 0.9),
                p95: pct(&mut v, 0.95),
                p99: pct(&mut v, 0.99),
                p999: pct(&mut v, 0.999),
                max,
                baseline_p95: st.baseline_p95,
            });
        }
        out
    }

    pub fn print_full_table(&self) {
        drain(
            &self.state,
            &self.trace,
            &self.frames,
            self.audio.as_deref(),
        );
        let s = self.summaries();
        let (seen, stale, modes) = {
            let st = self.state.lock().unwrap();
            (st.seen, st.stale, st.modes)
        };
        info!(
            "\n{:<34} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}  (us, {} frames after {} warm-up, {} stale-skipped)",
            "stage",
            "p50",
            "p90",
            "p95",
            "p99",
            "p99.9",
            "max",
            "n",
            seen.saturating_sub(WARMUP),
            WARMUP,
            stale
        );
        for x in s {
            info!(
                "{:<34} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8}",
                x.name,
                x.p50,
                x.p90,
                x.p95,
                x.p99,
                x.p999,
                x.max,
                x.count
            );
        }
        if modes.iter().any(|&m| m != 0) {
            info!(
                "presentation: direct {}, overlay {}, composed {}, composition failure {}, unknown {} (flips after warm-up)",
                modes[PM_DIRECT as usize],
                modes[PM_OVERLAY as usize],
                modes[PM_COMPOSED as usize],
                modes[PM_COMPOSITION_FAILURE as usize],
                modes[PM_UNKNOWN as usize]
            );
        }
        if let Some(a) = &self.audio {
            let c = a.counters();
            info!(
                "audio: underruns {}, dropped {:.1} ms",
                c.underruns,
                c.dropped_ms
            );
        }
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn drain(state: &Mutex<State>, trace: &TraceRing, frames: &AtomicU64, audio: Option<&dyn AudioStats>) {
    for ring in EVENTS.iter() {
        while let Some(e) = ring.pop() {
            warn!("[event] {} (a={} b={})", e.code.name(), e.a, e.b);
        }
    }
    let mut s = state.lock().unwrap();
    while let Some(r) = trace.pop() {
        account(&mut s, &r, frames);
    }
    if let Some(a) = audio {
        let st = &mut s.st[AUDIO];
        a.drain_buffered(&mut |us| {
            if st.all.len() >= (4 << 20) {
                let half = st.all.len() / 2;
                st.all.drain(..half);
                st.window_start = 0;
            }
            st.all.push(us as f64);
            if st.win.len() < 4096 {
                st.win.push(us as f64);
            }
        });
    }
}

fn account(s: &mut State, r: &FrameRecord, frames: &AtomicU64) {
    let d = |a: u64, b: u64| {
        if a != 0 && b != 0 && b >= a {
            ticks_to_us((b - a) as i64)
        } else {
            -1.0
        }
    };
    if r.flags & FR_DROPPED != 0 {
        let age = d(r.t_decode_submit, r.t_present_dequeue);
        if age >= 0.0 {
            let st = &mut s.st[PIC_DROP];
            st.all.push(age);
            if st.win.len() < 4096 {
                st.win.push(age);
            }
        }
        return;
    }
    frames.fetch_add(1, Ordering::Relaxed);
    s.seen += 1;
    let warmup = s.seen <= WARMUP;
    if r.flags & FR_STALE != 0 && !warmup {
        s.stale += 1;
        return;
    }
    let mut v = [0f64; STAGES];
    v[ASSEMBLE] = d(r.t_last_byte, r.t_frame_complete);
    v[ANNEXB] = d(r.t_frame_complete, r.t_annexb);
    v[PARSE] = d(
        if r.t_annexb != 0 {
            r.t_annexb
        } else {
            r.t_frame_complete
        },
        r.t_decode_submit,
    );
    v[HANDOFF] = d(r.t_decode_submit, r.t_present_dequeue);
    v[DECODE] = d(r.t_decode_submit, r.t_decode_done);
    v[MAP] = d(r.t_decode_done, r.t_mapped);
    v[COPY_ENQ] = d(r.t_mapped, r.t_copy_queued);
    v[COPY_GPU] = if r.gpu_copy_us > 0.0 {
        r.gpu_copy_us as f64
    } else {
        -1.0
    };
    v[PRESENT_CALL] = d(r.t_copy_queued, r.t_present_queued);
    v[RECEIVER] = d(
        r.t_last_byte,
        if r.t_present_queued != 0 {
            r.t_present_queued
        } else {
            r.t_copy_done
        },
    );
    v[FLIP] = d(r.t_present_queued, r.t_flip);
    v[TO_FLIP] = d(r.t_last_byte, r.t_flip);
    let ph = r.flags & FR_PHONE_TIME != 0;
    v[PHONE_TO_LAST] = if ph {
        d(r.phone_pts_qpc, r.t_last_byte)
    } else {
        -1.0
    };
    v[PHONE_TO_FLIP] = if ph {
        d(r.phone_pts_qpc, r.t_flip)
    } else {
        -1.0
    };
    v[INTERVAL] = d(s.last_last_byte, r.t_last_byte);
    s.last_last_byte = r.t_last_byte;
    if r.flags & FR_STALE != 0 {
        return; // warm-up: stale pictures were never shown
    }
    if r.t_flip != 0 {
        let m = (r.present_mode as usize).min(4);
        if !warmup {
            s.modes[m] += 1;
        }
        s.win_modes[m] += 1;
    }
    for (i, &x) in v.iter().enumerate().take(AUDIO) {
        if x >= 0.0 && s.st[i].win.len() < 4096 {
            s.st[i].win.push(x);
        }
    }
    if warmup {
        return;
    }
    for (i, &x) in v.iter().enumerate().take(AUDIO) {
        if x >= 0.0 {
            let st = &mut s.st[i];
            if st.all.len() >= (4 << 20) {
                // ~19 h at 60 fps: keep the newest half
                let half = st.all.len() / 2;
                st.all.drain(..half);
                st.window_start = 0;
            }
            st.all.push(x);
        }
    }
    if let Some(c) = &mut s.csv {
        let _ = writeln!(
            c,
            "{},{},{},{},{},{},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{}",
            r.seq,
            r.bytes,
            r.flags,
            r.width,
            r.height,
            r.t_last_byte,
            v[ASSEMBLE],
            v[ANNEXB],
            v[PARSE],
            v[HANDOFF],
            v[DECODE],
            v[MAP],
            v[COPY_ENQ],
            v[COPY_GPU],
            v[PRESENT_CALL],
            v[RECEIVER],
            v[FLIP],
            v[TO_FLIP],
            v[PHONE_TO_LAST],
            v[PHONE_TO_FLIP],
            r.present_id
        );
    }
}

fn latency_json(s: &State, audio: Option<&dyn AudioStats>) -> String {
    let mut stages = Vec::new();
    for (i, st) in s.st.iter().enumerate() {
        let mut w = st.win.clone();
        if w.is_empty() {
            continue;
        }
        let max = w.iter().cloned().fold(f64::MIN, f64::max);
        let n = w.len();
        let p50 = pct(&mut w, 0.5);
        let p99 = pct(&mut w, 0.99);
        stages.push(format!(
            "{{\"name\":\"{}\",\"p50_us\":{:.0},\"p99_us\":{:.0},\"max_us\":{:.0},\"n\":{}}}",
            EVENT_NAMES[i], p50, p99, max, n
        ));
    }
    let wm = &s.win_modes;
    let mut j = format!(
        "{{\"feature\":\"screen-mirror\",\"stages\":[{}],\"flips\":{{\"direct\":{},\"overlay\":{},\"composed\":{},\"unknown\":{}}}",
        stages.join(","),
        wm[PM_DIRECT as usize],
        wm[PM_OVERLAY as usize],
        wm[PM_COMPOSED as usize] + wm[PM_COMPOSITION_FAILURE as usize],
        wm[PM_UNKNOWN as usize]
    );
    if let Some(a) = audio {
        let c = a.counters();
        j += &format!(
            ",\"audio\":{{\"underruns\":{},\"dropped_ms\":{:.1}}}",
            c.underruns, c.dropped_ms
        );
    }
    j.push('}');
    j
}

fn modes_fragment(wm: &[u32; 5]) -> String {
    let known: u32 = wm[1..].iter().sum();
    if known == 0 {
        return String::new();
    }
    let mut parts = Vec::new();
    for (m, name) in MODE_NAMES.iter().enumerate().skip(1) {
        if wm[m] != 0 {
            parts.push(format!("{name} {}", wm[m]));
        }
    }
    format!(" | flips {}", parts.join(", "))
}

fn report(
    state: &Mutex<State>,
    extra: &StatusFn,
    print: bool,
    shown: bool,
    windowed: bool,
    audio: Option<&dyn AudioStats>,
) {
    let mut line;
    {
        let mut s = state.lock().unwrap();
        crate::log::event("latency", &latency_json(&s, audio));
        for st in s.st.iter_mut() {
            st.win.clear();
        }
        let wm = s.win_modes;
        s.win_modes = [0; 5];
        // composed: each frame waits for the compositor's next pass and one more refresh
        let composed = wm[PM_COMPOSED as usize] + wm[PM_COMPOSITION_FAILURE as usize];
        let known: u32 = wm[1..].iter().sum();
        // DWM composes a new window for a moment before promoting it: warn only when it lasts
        s.composed_secs = if known >= 10 && composed * 2 > known {
            s.composed_secs + 1
        } else {
            0
        };
        if shown && !s.composed_warned && s.composed_secs >= 3 {
            s.composed_warned = true;
            warn!(
                "the window is composed by DWM, not flipped directly: each frame waits for the compositor (about 1.5 refreshes). {}",
                if windowed {
                    "Use fullscreen (the default), or keep the window uncovered and not resized so Windows can flip it directly."
                } else {
                    "Something covers the fullscreen window (an overlay, a notification, another topmost window) or the display uses HDR or scaling."
                }
            );
        }
        if !print {
            for st in s.st.iter_mut() {
                st.window_start = st.all.len();
            }
            return;
        }
        let window_p = |st: &Stage, p: f64| {
            let mut w = st.all[st.window_start..].to_vec();
            pct(&mut w, p)
        };
        let rx = &s.st[RECEIVER];
        let n = rx.all.len() - rx.window_start;
        if n > 0 {
            let cp = &s.st[COPY_GPU];
            // D3D11 decode has no copy: leave the field out rather than print 0
            let copy = if cp.all.len() > cp.window_start {
                format!(" | copy {:4.0}", window_p(cp, 0.5))
            } else {
                String::new()
            };
            line = format!(
                "frames {:4}/s  RECEIVER p50 {:6.0} p99 {:6.0} us | decode p50 {:5.0}{} | ->flip p50 {:6.0}{}",
                n,
                window_p(rx, 0.5),
                window_p(rx, 0.99),
                window_p(&s.st[DECODE], 0.5),
                copy,
                window_p(&s.st[TO_FLIP], 0.5),
                modes_fragment(&wm)
            );
        } else if s.seen <= WARMUP && s.seen != 0 {
            line = format!("warming up ({}/{} frames)", s.seen, WARMUP);
        } else {
            line = "no new frames (the phone sends nothing while its screen is static)".into();
        }
        // regression alarm: a stage's window p95 > baseline + 200 us
        for (i, st) in s.st.iter_mut().enumerate() {
            let k = st.all.len() - st.window_start;
            if k >= 30 && i != INTERVAL && i != AUDIO && i != PIC_DROP {
                let p95 = window_p(st, 0.95);
                if st.baseline_p95 < 0.0 && st.all.len() >= 300 {
                    st.baseline_p95 = p95;
                } else if st.baseline_p95 >= 0.0 && p95 > st.baseline_p95 + 200.0 && !st.alarmed {
                    st.alarmed = true;
                    warn!(
                        "[alarm] {} p95 {:.0} us vs baseline {:.0} us",
                        NAMES[i],
                        p95,
                        st.baseline_p95
                    );
                } else if st.alarmed && p95 <= st.baseline_p95 + 100.0 {
                    st.alarmed = false;
                }
            }
            st.window_start = st.all.len();
        }
    }
    line += "  ";
    line += &extra();
    info!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            seen: 0,
            stale: 0,
            modes: [0; 5],
            win_modes: [0; 5],
            composed_secs: 0,
            composed_warned: false,
            last_last_byte: 0,
            csv: None,
            st: (0..STAGES)
                .map(|_| Stage {
                    all: Vec::new(),
                    window_start: 0,
                    win: Vec::new(),
                    baseline_p95: -1.0,
                    alarmed: false,
                })
                .collect(),
        }
    }

    #[test]
    fn modes_are_counted_and_reported() {
        let mut s = state();
        let frames = AtomicU64::new(0);
        let f = freq();
        for i in 0..(WARMUP + 20) {
            let t = 1_000_000 + i * f / 60;
            let r = FrameRecord {
                t_last_byte: t,
                t_frame_complete: t + 10,
                t_decode_submit: t + 20,
                t_present_queued: t + 100,
                t_flip: t + 200,
                present_mode: if i % 4 == 0 { PM_COMPOSED } else { PM_DIRECT },
                ..Default::default()
            };
            account(&mut s, &r, &frames);
        }
        assert_eq!(
            s.modes[PM_DIRECT as usize] + s.modes[PM_COMPOSED as usize],
            20
        );
        assert_eq!(s.modes[PM_COMPOSED as usize], 5);
        let all = WARMUP + 20;
        let comp = all.div_ceil(4);
        assert_eq!(
            modes_fragment(&s.win_modes),
            format!(" | flips composed {comp}, direct {}", all - comp)
        );
        let j = latency_json(&s, None);
        assert!(
            j.starts_with("{\"feature\":\"screen-mirror\",\"stages\":[{\"name\":\"assemble\""),
            "{j}"
        );
        assert!(
            j.contains("\"name\":\"receiver\"") && j.contains(&format!("\"n\":{all}")),
            "{j}"
        );
        assert!(
            j.contains(&format!(
                "\"flips\":{{\"direct\":{},\"overlay\":0,\"composed\":{comp},\"unknown\":0}}",
                all - comp
            )),
            "{j}"
        );
        assert!(!j.contains("audio"));
        assert_eq!(modes_fragment(&[3, 0, 0, 0, 0]), "");
    }

    #[test]
    fn dropped_pictures_are_their_own_stage() {
        let mut s = state();
        let frames = AtomicU64::new(0);
        let f = freq();
        let r = FrameRecord {
            t_decode_submit: 1_000_000,
            t_present_dequeue: 1_000_000 + f / 50,
            flags: FR_DROPPED,
            ..Default::default()
        };
        account(&mut s, &r, &frames);
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        assert_eq!(s.seen, 0);
        assert_eq!(s.st[PIC_DROP].all.len(), 1);
        assert!((s.st[PIC_DROP].all[0] - 20_000.0).abs() < 1.0);
        let j = latency_json(&s, None);
        assert!(
            j.contains("{\"name\":\"picture dropped\",\"p50_us\":20000,"),
            "{j}"
        );
        assert!(!j.contains("receiver"), "{j}");
    }

    #[test]
    fn latency_event_has_stages_exactly_when_frames_came() {
        let mut s = state();
        let frames = AtomicU64::new(0);
        let f = freq();
        let rec = |i: u64| {
            let t = 1_000_000 + i * f / 60;
            FrameRecord {
                t_last_byte: t,
                t_frame_complete: t + 10,
                t_present_queued: t + 100,
                t_flip: t + 200,
                present_mode: PM_DIRECT,
                ..Default::default()
            }
        };
        for i in 0..10 {
            account(&mut s, &rec(i), &frames);
        }
        let j = latency_json(&s, None);
        assert!(
            j.contains("\"name\":\"receiver\"") && j.contains("\"n\":10"),
            "warm-up second: {j}"
        );
        let state = Mutex::new(s);
        report(
            &state,
            &(Box::new(String::new) as StatusFn),
            false,
            false,
            false,
            None,
        );
        let s = state.into_inner().unwrap();
        let j = latency_json(&s, None);
        assert!(
            j.contains("\"stages\":[]") && j.contains("\"direct\":0"),
            "empty second: {j}"
        );
    }
}
