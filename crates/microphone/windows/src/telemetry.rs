//! Reporter thread, off the audio path (10 Hz): per-stage percentiles, the per-second line and
//! latency event, CSV, and the regression alarm.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::console::{EVENTS, ev_name};
use crate::frame_types::{ClockEstimate, HwRing, PacketRing};
use crate::hwout::HwStats;
use crate::ingest::IngestStats;
use crate::ipc;
use crate::options::Options;
use crate::publisher::Publisher;
use crate::qpc::{qpc, ticks_to_us, us_to_ticks};

pub const WARMUP_PACKETS: u64 = 200;

const PHONE_CAPTURE: usize = 0;
const PHONE_SEND: usize = 1;
const USB_ABS: usize = 2;
const OURS: usize = 3;
const DS: usize = 4;
const HW_WRITTEN: usize = 5;
const HW_QUEUE: usize = 6;
const CAPTURE_PUB: usize = 7;
const CAPTURE_DS: usize = 8;
const CAPTURE_HW: usize = 9;
const INTERVAL: usize = 10;
const HW_FILL: usize = 11;
const COUNT: usize = 12;

const NAMES: [&str; COUNT] = [
    "phone capture->callback",
    "phone callback->send",
    "USB+usbmuxd (abs, +-clk)",
    "OURS recv->publish",
    "publish->DS delivered",
    "publish->hw written",
    "hw device queue",
    "CAPTURE->publish (abs)",
    "CAPTURE->DS app (abs)",
    "CAPTURE->hw out (abs)",
    "packet interval",
    "hw jitter fill",
];

pub use logging::percentile::{Pct, pct};
pub use logging::telemetry::StageSummary;

#[derive(Default)]
struct Window {
    all: Vec<f64>,
    baseline_p95: f64,
    alarmed: bool,
}

struct State {
    win: Vec<Window>,
    csv: Option<BufWriter<File>>,
    last_second_packets: u64,
    last_recv_qpc: u64,
    consume_head: [u32; 8],
    event_from: [usize; COUNT],
    last_underruns: u64,
}

pub struct Sources {
    pub packets: Arc<PacketRing>,
    pub hw: Arc<HwRing>,
    pub publ: Arc<Publisher>,
    pub clock: Arc<ClockEstimate>,
    pub ingest: Option<Arc<IngestStats>>,
    pub hw_stats: Option<Arc<HwStats>>,
}

struct Inner {
    src: Sources,
    state: Mutex<State>,
    packets: AtomicU64,
    stop: AtomicBool,
    usb: AtomicBool,
}

pub struct Telemetry {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
    hw_info: Mutex<String>,
}

fn fmt_opt(v: f64) -> String {
    if v.is_nan() {
        String::new()
    } else {
        format!("{v:.1}")
    }
}

impl Telemetry {
    pub fn new(o: &Options, src: Sources) -> Self {
        let mut csv = None;
        if !o.csv_path.is_empty() {
            match File::create(&o.csv_path) {
                Ok(f) => {
                    let mut w = BufWriter::new(f);
                    let _ = writeln!(
                        w,
                        "kind,seq,frames,sample_rate,channels,flags,recv_qpc_us,phone_capture_to_callback_us,phone_callback_to_send_us,usb_abs_us,recv_to_publish_us,capture_to_publish_abs_us,consumer,publish_to_delivered_us,capture_to_delivered_abs_us,hw_device_queue_us,hw_fill_ms,hw_ppm,hw_silent_frames"
                    );
                    csv = Some(w);
                }
                Err(_) => crate::log_warn!("cannot open CSV {}", o.csv_path),
            }
        }
        let win = (0..COUNT)
            .map(|_| Window {
                all: Vec::with_capacity(1 << 16),
                baseline_p95: -1.0,
                alarmed: false,
            })
            .collect();
        let inner = Inner {
            src,
            state: Mutex::new(State {
                win,
                csv,
                last_second_packets: 0,
                last_recv_qpc: 0,
                consume_head: [0; 8],
                event_from: [0; COUNT],
                last_underruns: 0,
            }),
            packets: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            usb: AtomicBool::new(false),
        };
        Self {
            inner: Arc::new(inner),
            thread: None,
            hw_info: Mutex::new(String::new()),
        }
    }

    pub fn set_hw_info(&self, s: &str) {
        *self.hw_info.lock().unwrap() = s.to_string();
        self.inner.usb.store(s.contains("USB/IP"), Ordering::SeqCst);
    }

    pub fn start(&mut self) {
        let inner = self.inner.clone();
        self.thread = Some(std::thread::spawn(move || {
            let _w = crate::console::WorkerGuard;
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            }
            let start = qpc();
            let second = us_to_ticks(1e6) as u64;
            let mut next = start + second;
            while !inner.stop.load(Ordering::SeqCst) {
                // parked, not asleep: `stop` ends the wait at once
                std::thread::park_timeout(Duration::from_millis(100));
                inner.drain();
                let now = qpc();
                if now >= next {
                    inner.report(ticks_to_us((now - start) as i64) / 1e6);
                    next += second;
                    if next < now {
                        next = now + second;
                    }
                }
            }
        }));
    }

    pub fn stop(&mut self) {
        if self.inner.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
        self.inner.drain();
        if let Some(mut c) = self.inner.state.lock().unwrap().csv.take() {
            let _ = c.flush();
        }
    }

    pub fn packets_seen(&self) -> u64 {
        self.inner.packets.load(Ordering::SeqCst)
    }

    pub fn summaries(&self) -> Vec<StageSummary> {
        let st = self.inner.state.lock().unwrap();
        (0..COUNT)
            .map(|s| {
                let p = pct(&st.win[s].all[..]);
                StageSummary {
                    name: NAMES[s],
                    mean: p.mean,
                    p50: p.p50,
                    p90: p.p90,
                    p95: p.p95,
                    p99: p.p99,
                    p999: p.p999,
                    max: p.max,
                    count: st.win[s].all.len(),
                    baseline_p95: st.win[s].baseline_p95,
                }
            })
            .collect()
    }

    pub fn print_full_table(&self) {
        let rows = self.summaries();
        let n = self.packets_seen();
        crate::log_info!(
            "\nPer-stage latency, microseconds (first {WARMUP_PACKETS} packets discarded; {} packets counted)",
            n.saturating_sub(WARMUP_PACKETS)
        );
        crate::log_info!(
            "{:<28} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7}",
            "stage",
            "mean",
            "p50",
            "p95",
            "p99",
            "p99.9",
            "max",
            "n"
        );
        for r in rows.iter().filter(|r| r.count > 0) {
            crate::log_info!(
                "{:<28} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>7}",
                r.name,
                r.mean,
                r.p50,
                r.p95,
                r.p99,
                r.p999,
                r.max,
                r.count
            );
        }
        let src = &self.inner.src;
        if let Some(i) = &src.ingest {
            let s = i;
            crate::log_info!(
                "Packets {}, lost {} (in {} gaps), discontinuities {}, format changes {}, protocol errors {}, muted {}",
                s.packets.load(Ordering::SeqCst),
                s.lost_packets.load(Ordering::SeqCst),
                s.seq_gaps.load(Ordering::SeqCst),
                s.discontinuities.load(Ordering::SeqCst),
                s.format_changes.load(Ordering::SeqCst),
                s.protocol_errors.load(Ordering::SeqCst),
                s.muted_packets.load(Ordering::SeqCst)
            );
        }
        if let Some(s) = &src.hw_stats
            && s.periods.load(Ordering::SeqCst) != 0
        {
            crate::log_info!("hw output: {}", self.hw_info.lock().unwrap());
            crate::log_info!(
                "hw output: underruns {} ({} silent frames), catch-ups {}, device errors {}, target now {:.1} ms, drift correction {:.0} ppm",
                s.underruns.load(Ordering::SeqCst),
                s.underrun_frames.load(Ordering::SeqCst),
                s.catch_ups.load(Ordering::SeqCst),
                s.device_errors.load(Ordering::SeqCst),
                s.target_ms.load(),
                s.ppm.load()
            );
            crate::log_info!(
                "The hw rows stop where the audio enters the cable; the cable's own buffer (set in its control panel) comes on top."
            );
        }
        let hdr = src.publ.header();
        for (i, r) in hdr.readers.iter().enumerate() {
            let d = r.delivered.load(Ordering::SeqCst);
            if d == 0 {
                continue;
            }
            crate::log_info!(
                "DirectShow reader slot {i}: {d} samples, {} catch-ups, {} overruns",
                r.catch_ups.load(Ordering::SeqCst),
                r.overruns.load(Ordering::SeqCst)
            );
        }
        let rtt = src.clock.rtt_us.load(Ordering::SeqCst);
        if rtt >= 0 {
            crate::log_info!(
                "Absolute (abs) rows depend on clock correlation: offset error is bounded by RTT/2 = +-{:.2} ms.",
                rtt as f64 / 2000.0
            );
        }
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn us(a: u64, b: u64) -> f64 {
    if a != 0 && b != 0 {
        ticks_to_us(b.wrapping_sub(a) as i64)
    } else {
        f64::NAN
    }
}

impl Inner {
    fn drain(&self) {
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        while let Some(t) = self.src.packets.pop() {
            let n = self.packets.fetch_add(1, Ordering::SeqCst) + 1;
            let prev = st.last_recv_qpc;
            st.last_recv_qpc = t.recv_qpc;
            if n <= WARMUP_PACKETS {
                continue;
            }
            let mut v = [f64::NAN; COUNT];
            let d = |a: u64, b: u64| {
                if a != 0 && b != 0 {
                    b.wrapping_sub(a) as i64 as f64
                } else {
                    f64::NAN
                }
            };
            v[PHONE_CAPTURE] = d(t.capture_us, t.callback_us);
            v[PHONE_SEND] = d(t.callback_us, t.send_us);
            v[OURS] = us(t.recv_qpc, t.publish_qpc);
            if prev != 0 && t.recv_qpc >= prev {
                v[INTERVAL] = us(prev, t.recv_qpc);
            }
            if t.rtt_us >= 0 {
                // phone us to PC us: subtract the offset (phone - PC)
                if t.send_us != 0 {
                    v[USB_ABS] =
                        ticks_to_us(t.recv_qpc as i64) - (t.send_us as f64 - t.offset_us as f64);
                }
                if t.capture_us != 0 {
                    v[CAPTURE_PUB] = ticks_to_us(t.publish_qpc as i64)
                        - (t.capture_us as f64 - t.offset_us as f64);
                }
            }
            for (s, x) in v.iter().enumerate() {
                if !x.is_nan() {
                    st.win[s].all.push(*x);
                }
            }
            if let Some(c) = st.csv.as_mut() {
                let mut line = format!(
                    "packet,{},{},{},{},{},{:.1}",
                    t.seq,
                    t.frames,
                    t.sample_rate,
                    t.channels,
                    t.flags,
                    ticks_to_us(t.recv_qpc as i64)
                );
                for k in [PHONE_CAPTURE, PHONE_SEND, USB_ABS, OURS, CAPTURE_PUB] {
                    line += ",";
                    line += &fmt_opt(v[k]);
                }
                let _ = writeln!(c, "{line},,,,,,,");
            }
        }
        let counting = self.packets.load(Ordering::SeqCst) > WARMUP_PACKETS;
        while let Some(h) = self.src.hw.pop() {
            if !counting {
                continue;
            }
            let queue_us =
                (h.padding_frames + h.written_frames) as f64 * 1e6 / h.device_rate as f64;
            let pub_to_written = us(h.published_qpc, h.written_qpc);
            st.win[HW_WRITTEN].all.push(pub_to_written);
            st.win[HW_QUEUE].all.push(queue_us);
            st.win[HW_FILL].all.push(h.fill_ms as f64 * 1000.0);
            let abs = if h.capture_qpc != 0 {
                ticks_to_us(h.written_qpc.wrapping_sub(h.capture_qpc as u64) as i64) + queue_us
            } else {
                f64::NAN
            };
            if !abs.is_nan() {
                st.win[CAPTURE_HW].all.push(abs);
            }
            if let Some(c) = st.csv.as_mut() {
                let _ = writeln!(
                    c,
                    "hw,,,{},,,{:.1},,,,,,hw,{:.1},{},{:.1},{:.3},{:.1},{}",
                    h.device_rate,
                    ticks_to_us(h.written_qpc as i64),
                    pub_to_written,
                    if abs.is_nan() {
                        String::new()
                    } else {
                        format!("{abs:.1}")
                    },
                    queue_us,
                    h.fill_ms,
                    h.ppm,
                    h.underrun_frames
                );
            }
        }
        let hdr = self.src.publ.header();
        for i in 0..ipc::MAX_READERS as usize {
            let head = hdr.consume[i].head.load(Ordering::Acquire);
            let mut from = st.consume_head[i];
            if head.wrapping_sub(from) > ipc::CONSUME_LOG_SIZE {
                from = head.wrapping_sub(ipc::CONSUME_LOG_SIZE);
            }
            let mut k = from;
            while k != head {
                let e = hdr.consume_entry(i, k);
                k = k.wrapping_add(1);
                if !counting || e.published_qpc == 0 || e.consumed_qpc < e.published_qpc {
                    continue;
                }
                let v = ticks_to_us((e.consumed_qpc - e.published_qpc) as i64);
                st.win[DS].all.push(v);
                let abs = if e.capture_qpc != 0 {
                    let a = ticks_to_us(e.consumed_qpc.wrapping_sub(e.capture_qpc as u64) as i64);
                    st.win[CAPTURE_DS].all.push(a);
                    a
                } else {
                    f64::NAN
                };
                if let Some(c) = st.csv.as_mut() {
                    let _ = writeln!(
                        c,
                        "ds,,{},,,,{:.1},,,,,,ds{i},{v:.1},{},,,,",
                        e.frames,
                        ticks_to_us(e.consumed_qpc as i64),
                        if abs.is_nan() {
                            String::new()
                        } else {
                            format!("{abs:.1}")
                        }
                    );
                }
            }
            st.consume_head[i] = head;
        }
        for ring in EVENTS.iter() {
            while let Some(e) = ring.pop() {
                crate::log_verbose!("[event] {} a={} b={}", ev_name(e.code), e.a, e.b);
            }
        }
    }

    /// Every stage's samples since the last event.
    fn latency_event(&self, st: &mut State) -> String {
        use logging::latency::{Stage, json};
        let hw_name = if self.usb.load(Ordering::SeqCst) {
            "publish to usb transfer"
        } else {
            "publish to hw out"
        };
        let wanted: [(&str, usize); 6] = [
            ("capture to publish", CAPTURE_PUB),
            ("usb and usbmuxd", USB_ABS),
            ("receive to publish", OURS),
            ("publish to ds delivered", DS),
            (hw_name, HW_WRITTEN),
            ("jitter buffer fill", HW_FILL),
        ];
        let mut stages = Vec::new();
        for (name, s) in wanted {
            let all = &st.win[s].all;
            let from = st.event_from[s].min(all.len());
            let mut us: Vec<u64> = all[from..]
                .iter()
                .filter(|v| v.is_finite())
                .map(|v| v.max(0.0).round() as u64)
                .collect();
            st.event_from[s] = all.len();
            if !us.is_empty() {
                stages.push(Stage::from_samples(name, &mut us));
            }
        }
        if let Some(h) = &self.src.hw_stats
            && h.periods.load(Ordering::SeqCst) != 0
        {
            // a count, not a time: n is the underruns in the last second
            let u = h.underruns.load(Ordering::SeqCst);
            stages.push(Stage::new(
                "hw underruns",
                0,
                0,
                0,
                u.saturating_sub(st.last_underruns),
            ));
            st.last_underruns = u;
        }
        json("microphone", &stages)
    }

    fn report(&self, elapsed: f64) {
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        let n = self.packets.load(Ordering::SeqCst);
        let pps = (n - st.last_second_packets) as f64;
        st.last_second_packets = n;
        if n <= WARMUP_PACKETS {
            if n != 0 {
                crate::log_info!("[{elapsed:5.0}s] warming up: {n}/{WARMUP_PACKETS} packets");
            }
            return;
        }
        let recent = |s: usize| {
            let a = &st.win[s].all;
            if a.is_empty() {
                return (f64::NAN, f64::NAN);
            }
            let p = pct(&a[a.len() - a.len().min(1000)..]);
            (p.p50, p.p99)
        };
        let (o50, o99) = recent(OURS);
        let (ds50, ds99) = recent(DS);
        let (hw50, hw99) = recent(HW_WRITTEN);
        let (c50, _) = recent(CAPTURE_PUB);
        let (f50, _) = recent(HW_FILL);
        let mut line = format!(
            "[{elapsed:5.0}s] {pps:4.0} pkt/s | OURS recv->publish p50 {o50:4.0} p99 {o99:4.0} us"
        );
        if !ds50.is_nan() {
            line += &format!(" | DS +{ds50:.0}/{ds99:.0} us");
        }
        if !hw50.is_nan() {
            line += &format!(" | hw +{hw50:.0}/{hw99:.0} us fill {:.1} ms", f50 / 1000.0);
        }
        if !c50.is_nan() {
            line += &format!(
                " | capture->publish {:.1} ms (+-{:.1})",
                c50 / 1000.0,
                self.src.clock.rtt_us.load(Ordering::SeqCst) as f64 / 2000.0
            );
        }
        if let Some(i) = &self.src.ingest {
            line += &format!(" | lost {}", i.lost_packets.load(Ordering::SeqCst));
        }
        if let Some(h) = &self.src.hw_stats
            && h.periods.load(Ordering::SeqCst) != 0
        {
            line += &format!(" | hw underruns {}", h.underruns.load(Ordering::SeqCst));
        }
        crate::log_info!("{line}");
        let ev = self.latency_event(st);
        crate::console::event(logging::latency::KIND, &ev);

        // p95 more than 200 us above the first 1000 post-warm-up samples
        for (s, w) in st.win.iter_mut().enumerate() {
            if s == INTERVAL || s == HW_FILL || w.all.len() < 1000 {
                continue;
            }
            if w.baseline_p95 < 0.0 {
                w.baseline_p95 = pct(&w.all[..1000]).p95;
                continue;
            }
            let p95 = pct(&w.all[w.all.len() - 1000..]).p95;
            if p95 > w.baseline_p95 + 200.0 {
                if !w.alarmed {
                    crate::log_warn!(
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
    }
}
