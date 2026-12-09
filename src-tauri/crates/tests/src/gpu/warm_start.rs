//! Mirror replay start-to-ready, alternating cold rounds and rounds after `warm_process()`.
//! Direction only. (Was the gpu-shared `warm_start` example.)

use super::Sink;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tetherly_windows::{Ctx, Host, Stream};

#[derive(Default)]
struct Ready {
    at: Mutex<Option<Instant>>,
}

impl Host for Ready {
    fn log(&self, _s: Stream, _line: &str) {}
    fn ready(&self, _d: &str) {
        let mut a = self.at.lock().unwrap();
        if a.is_none() {
            *a = Some(Instant::now());
        }
    }
}

fn one(rec: &str) -> f64 {
    let mut o = screen_mirror_windows::api::Options::from_args(&[
        "--replay".into(),
        rec.into(),
        "--no-window".into(),
    ])
    .unwrap();
    o.boost = false;
    o.mmcss = false;
    o.pin_threads = false;
    let host = Arc::new(Ready::default());
    let (ctx, ctl) = Ctx::new(host.clone());
    let t0 = Instant::now();
    let t = std::thread::spawn(move || screen_mirror_windows::api::run(o, ctx));
    let end = t0 + Duration::from_secs(30);
    let ms = loop {
        if let Some(r) = *host.at.lock().unwrap() {
            break r.duration_since(t0).as_secs_f64() * 1000.0;
        }
        if Instant::now() > end {
            break f64::NAN;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    ctl.stop.stop();
    let _ = t.join();
    ms
}

/// `rec`: the recording (default: live18.vrec of the test captures); `rounds` (the old default was 4).
pub fn run(rec: Option<String>, rounds: usize, out: Sink) {
    let rec = rec.unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(r"..\..\..\..\screen-mirror\testdata\captures\live18.vrec")
            .display()
            .to_string()
    });
    // the first driver DLL load is a one-time cost either way
    let _ = gpu_nvidia::probe();
    let (mut cold, mut warm) = (Vec::new(), Vec::new());
    for r in 0..rounds {
        gpu_nvidia::wait_released(Duration::from_secs(5));
        let c = one(&rec);
        let t = Instant::now();
        let w = gpu_nvidia::warm_process().unwrap_or_else(|e| e);
        let warm_ms = t.elapsed().as_secs_f64() * 1000.0;
        let h = one(&rec);
        gpu_nvidia::release_warm();
        out(&format!("round {r}: cold start-to-ready {c:.1} ms; warm call {warm_ms:.0} ms ({w}); warm start-to-ready {h:.1} ms"));
        cold.push(c);
        warm.push(h);
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    };
    out(&format!(
        "median start-to-ready: cold {:.1} ms, warm {:.1} ms (direction only; shared machine)",
        med(&mut cold),
        med(&mut warm)
    ));
    gpu_nvidia::wait_released(Duration::from_secs(5));
    out(&format!("contexts left: {}", gpu_nvidia::live_contexts()));
}
