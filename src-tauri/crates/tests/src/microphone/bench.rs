//! --bench: measurements that need no phone, through the real ingest, ring, DirectShow filter,
//! WASAPI output and USB/IP iso scheduler.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use microphone_windows::frame_types::{ClockEstimate, HwRing, PacketRing};
use microphone_windows::hwout::{HwOutput, choose_output, list_outputs};
use microphone_windows::ids;
use microphone_windows::ingest::Ingest;
use microphone_windows::ipc;
use microphone_windows::jitter::{JitterBuffer, JitterConfig};
use microphone_windows::options::Options;
use microphone_windows::publisher::Publisher;
use microphone_windows::qpc::ticks_to_us;
use microphone_windows::rng::Mt19937;
use super::selftest::usbip_loopback;
use microphone_windows::vmic::{DsMicrophone, exe_dir};

#[derive(Clone, Copy)]
pub struct P {
    pub p50: f64,
    pub p99: f64,
    pub max: f64,
    pub n: usize,
}

pub fn pct(v: &[f64]) -> P {
    if v.is_empty() {
        return P {
            p50: f64::NAN,
            p99: f64::NAN,
            max: f64::NAN,
            n: 0,
        };
    }
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    P {
        p50: v[n / 2],
        p99: v[(n - 1).min(n * 99 / 100)],
        max: v[n - 1],
        n,
    }
}

pub fn sim_underruns(
    target_ms: f64,
    jitter_ms: f64,
    pkt: u32,
    period: u32,
    seconds: f64,
    seed: u32,
) -> u64 {
    let mut jb = JitterBuffer::default();
    jb.configure(
        48000,
        1,
        48000,
        2,
        &JitterConfig {
            target_ms,
            auto_grow: false,
            ..Default::default()
        },
    );
    let mut rng = Mt19937::new(seed);
    let pkt_period = pkt as f64 / (48000.0 * (1.0 + 200e-6));
    let cons_period = period as f64 / 48000.0;
    let (mut next_pkt, mut last_arrival, mut next_cons) = (0.0, 0.0f64, 0.05);
    let input = vec![0.1f32; pkt as usize];
    let mut out = vec![0f32; period as usize * 2];
    while next_cons < seconds {
        let arrival = last_arrival.max(next_pkt + rng.uniform(0.0, jitter_ms / 1000.0));
        if arrival <= next_cons {
            jb.push(&input, pkt);
            last_arrival = arrival;
            next_pkt += pkt_period;
        } else {
            jb.render(&mut out, period);
            next_cons += cons_period;
        }
    }
    jb.underruns()
}

fn bench_simulated() {
    microphone_windows::log_info!(
        "1. Jitter buffer, simulated (two clocks, +200 ppm, 60 s per cell, 3 seeds): smallest target with no underrun, ms"
    );
    microphone_windows::log_info!(
        "   {:<28} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "packet / device period",
        "0 ms",
        "0.5 ms",
        "1 ms",
        "2 ms",
        "4 ms"
    );
    for (pkt, period) in [(128u32, 128u32), (128, 480), (256, 480), (480, 480)] {
        let mut line = format!("   {pkt:4} frames / {period:4} frames      ");
        for j in [0.0, 0.5, 1.0, 2.0, 4.0] {
            let mut best = -1.0;
            let mut t = 0.5;
            while t <= 30.0 {
                if (1..=3).all(|s| sim_underruns(t, j, pkt, period, 60.0, s) == 0) {
                    best = t;
                    break;
                }
                t += 0.5;
            }
            line += &format!(" {best:8.1}");
        }
        microphone_windows::log_info!("{line}");
    }
    microphone_windows::log_info!("   (columns: arrival jitter 0..N ms per packet, in order as TCP delivers)\n");
}

fn bench_hw(base: &Options) {
    let outs = list_outputs().unwrap_or_default();
    if outs.is_empty() {
        microphone_windows::log_info!("2. hw output: skipped (no audio output endpoint)\n");
        return;
    }
    let ep = choose_output(&base.hw_device).unwrap_or_else(|_| outs[0].clone());
    microphone_windows::log_info!(
        "2. hw output on \"{}\"{}: synthetic packets (128 frames, 48 kHz, arrival jitter 0..{:.1} ms), 8 s per target, fixed target",
        ep.name,
        if ep.cable {
            ""
        } else {
            " (no cable installed: the first output, rendering silence)"
        },
        base.syn_jitter_ms
    );
    microphone_windows::log_info!(
        "   {:<8} {:>10} {:>14} {:>14} {:>14} {:>12}",
        "target",
        "underruns",
        "pub->written",
        "p99",
        "device queue",
        "fill p50"
    );
    let mut recommended = -1.0;
    for t in [0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0] {
        let o = Options {
            synthetic: true,
            syn_silent: true,
            jitter_ms: t,
            jitter_fixed: true,
            ..base.clone()
        };
        let publ = match Publisher::create() {
            Ok(p) => Arc::new(p),
            Err(e) => {
                microphone_windows::log_error!("{e}");
                return;
            }
        };
        let ring = Arc::<PacketRing>::from(PacketRing::boxed());
        let hring = Arc::<HwRing>::from(HwRing::boxed());
        let clock = Arc::new(ClockEstimate::default());
        clock.rtt_us.store(0, Ordering::SeqCst);
        let mut ing = Ingest::new(&o, publ.clone(), ring.clone(), clock);
        ing.start_synthetic();
        let mut hw = HwOutput::default();
        if let Err(e) = hw.start(&o, &ep, publ.clone(), hring.clone()) {
            ing.stop();
            microphone_windows::log_error!("hw output: {e}");
            return;
        }
        let (mut lat, mut queue, mut fill) = (Vec::new(), Vec::new(), Vec::new());
        let mut under_at_start = 0;
        for i in 0..80 {
            std::thread::sleep(Duration::from_millis(100));
            if i == 10 {
                under_at_start = hw.stats().underruns.load(Ordering::SeqCst);
            }
            while let Some(h) = hring.pop() {
                if i <= 10 {
                    continue;
                }
                lat.push(ticks_to_us((h.written_qpc - h.published_qpc) as i64));
                queue.push(
                    (h.padding_frames + h.written_frames) as f64 * 1e6 / h.device_rate as f64,
                );
                fill.push(h.fill_ms as f64);
            }
            while ring.pop().is_some() {}
        }
        let under = hw.stats().underruns.load(Ordering::SeqCst) - under_at_start;
        let info = hw.info().to_string();
        hw.stop();
        ing.stop();
        let (l, q, f) = (pct(&lat), pct(&queue), pct(&fill));
        microphone_windows::log_info!(
            "   {t:5.1} ms {under:10} {:11.0} us {:11.0} us {:11.0} us {:9.2} ms",
            l.p50,
            l.p99,
            q.p50,
            f.p50
        );
        if t == 0.5 {
            microphone_windows::log_info!("   output: {info}");
        }
        if under == 0 && recommended < 0.0 {
            recommended = t;
        }
    }
    microphone_windows::log_info!("   smallest target with no underrun after warm-up: {recommended:.1} ms\n");
}

fn bench_ds(base: &Options) {
    if !exe_dir().join(ids::DS_DLL_NAME).exists() {
        microphone_windows::log_info!(
            "3. sw output: skipped (continuitymicrophone_ds.dll not next to the exe)\n"
        );
        return;
    }
    let o = Options {
        synthetic: true,
        ..base.clone()
    };
    let Ok(publ) = Publisher::create().map(Arc::new) else {
        return;
    };
    publ.set_reader_policy(4800, 1);
    let ring = Arc::<PacketRing>::from(PacketRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    clock.rtt_us.store(0, Ordering::SeqCst);
    let mut ing = Ingest::new(&o, publ.clone(), ring.clone(), clock);
    ing.start_synthetic();
    let mut ds = DsMicrophone::default();
    let dev = "ContinuityMicrophone Bench Microphone";
    if let Err(e) = ds.create(dev, true) {
        microphone_windows::log_error!("3. sw output: {e}");
        return;
    }
    // the ds_probe sink, in this process
    let child = std::thread::spawn(move || microphone_windows::ds_check::probe(dev, 10.0).1);
    let (mut lat, mut abs, mut ours) = (Vec::new(), Vec::new(), Vec::new());
    let mut heads = [0u32; 8];
    let mut seconds = 0;
    let out = loop {
        std::thread::sleep(Duration::from_secs(1));
        seconds += 1;
        let h = publ.header();
        for i in 0..ipc::MAX_READERS as usize {
            let head = h.consume[i].head.load(Ordering::SeqCst);
            while heads[i] != head {
                let e = h.consume_entry(i, heads[i]);
                heads[i] = heads[i].wrapping_add(1);
                if seconds < 2 || e.published_qpc == 0 {
                    continue;
                }
                lat.push(ticks_to_us((e.consumed_qpc - e.published_qpc) as i64));
                if e.capture_qpc != 0 {
                    abs.push(ticks_to_us(
                        e.consumed_qpc.wrapping_sub(e.capture_qpc as u64) as i64,
                    ));
                }
            }
        }
        while let Some(t) = ring.pop() {
            if seconds >= 2 {
                ours.push(ticks_to_us((t.publish_qpc - t.recv_qpc) as i64));
            }
        }
        if child.is_finished() {
            break child.join().unwrap_or_default();
        }
    };
    ds.remove();
    ing.stop();
    let (l, a, u) = (pct(&lat), pct(&abs), pct(&ours));
    microphone_windows::log_info!(
        "3. sw output: synthetic packets -> shared ring -> DirectShow filter -> ds_probe sink, 10 s"
    );
    microphone_windows::log_info!("   {}", out.trim());
    microphone_windows::log_info!(
        "   OURS recv->publish        p50 {:6.0} us  p99 {:6.0} us  max {:6.0} us  (n {})",
        u.p50,
        u.p99,
        u.max,
        u.n
    );
    microphone_windows::log_info!(
        "   publish->DS delivered     p50 {:6.0} us  p99 {:6.0} us  max {:6.0} us  (n {})",
        l.p50,
        l.p99,
        l.max,
        l.n
    );
    microphone_windows::log_info!(
        "   capture->DS delivered     p50 {:6.0} us  p99 {:6.0} us  max {:6.0} us  (synthetic capture = one 128-frame buffer before the callback)\n",
        a.p50,
        a.p99,
        a.max
    );
}

/// 300 loopback transfers of 10 x 1 ms, kept 6 deep as usbaudio.sys does.
pub fn bench_iso(base: &Options) {
    match usbip_loopback(base, 300, 6, false) {
        Err(e) => microphone_windows::log_error!("4. USB/IP iso scheduler: {e}"),
        Ok(r) if !r.fail.is_empty() => microphone_windows::log_error!("4. USB/IP iso scheduler: {}", r.fail),
        Ok(r) => {
            let steady: Vec<f64> = r.gaps_ms.iter().skip(10).copied().collect();
            let p = pct(&steady);
            let min = steady.iter().cloned().fold(f64::INFINITY, f64::min);
            let mean = steady.iter().sum::<f64>() / steady.len().max(1) as f64;
            microphone_windows::log_info!(
                "4. USB/IP iso scheduler (loopback client, 300 transfers of 10 ms, 6 queued): RET_SUBMIT interval mean {mean:.3} ms, p50 {:.3} ms, p99 {:.3} ms, min {min:.3} ms, max {:.3} ms (n {}); tone in {} of 300\n",
                p.p50,
                p.p99,
                p.max,
                p.n,
                r.loud
            );
        }
    }
}

pub fn run_bench(o: &Options) -> i32 {
    microphone_windows::log_info!("continuitymicrophone bench (no phone, no usbmuxd)\n");
    bench_simulated();
    let mut ho = o.clone();
    if ho.syn_jitter_ms == 0.0 {
        ho.syn_jitter_ms = 0.5;
    }
    bench_hw(&ho);
    bench_ds(o);
    bench_iso(o);
    0
}
