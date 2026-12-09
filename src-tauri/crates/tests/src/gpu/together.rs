//! The camera and/or the screen mirror through their `api::run` in one process, with the host's
//! real-time hold, each line prefixed with the feature's name. Replays only. (Was the gpu-shared
//! `together` example.)

use super::Sink;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tetherly_windows::{Ctx, Host, Stream};

struct Out(&'static str, Sink);

impl Host for Out {
    fn log(&self, _s: Stream, line: &str) {
        (self.1)(&format!("[{}] {line}", self.0));
    }
    fn ready(&self, d: &str) {
        (self.1)(&format!("[{}] ready {d}", self.0));
    }
    fn event(&self, kind: &str, json: &str) {
        (self.1)(&format!("[{}] event {kind} {json}", self.0));
    }
}

/// Whitespace split that keeps double-quoted parts together (for the feature flag strings).
pub fn split(s: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    let mut any = false;
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                any = true;
            }
            c if c.is_whitespace() && !q => {
                if any {
                    v.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        v.push(cur);
    }
    v
}

/// Runs for `secs` (the old default was 20): the camera with `camera` flags and/or the mirror with
/// `mirror` flags (see [`split`]), under the real-time hold unless `realtime` is false.
pub fn run(secs: f64, cam: Option<Vec<String>>, mir: Option<Vec<String>>, realtime: bool, out: Sink) {
    let _hold = realtime.then(|| tetherly_windows::process::realtime("together example"));
    if let Some(h) = &_hold {
        out(&format!("[host] {}", h.report));
    }
    let mut running = Vec::new();
    if let Some(a) = cam {
        let mut o = camera_windows::api::Options::from_args(&a).expect("camera flags");
        o.abort_on_foreign_sockets = false;
        let (ctx, ctl) = Ctx::new(Arc::new(Out("camera", out.clone())));
        running.push((
            "camera",
            ctl,
            std::thread::spawn(move || camera_windows::api::run(o, ctx)),
        ));
    }
    if let Some(a) = mir {
        let o = screen_mirror_windows::api::Options::from_args(&a).expect("mirror flags");
        let (ctx, ctl) = Ctx::new(Arc::new(Out("screen-mirror", out.clone())));
        running.push((
            "screen-mirror",
            ctl,
            std::thread::spawn(move || screen_mirror_windows::api::run(o, ctx)),
        ));
    }
    let t0 = Instant::now();
    while t0.elapsed().as_secs_f64() < secs && running.iter().any(|r| !r.2.is_finished()) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (_, ctl, _) in &running {
        ctl.stop.stop();
    }
    for (name, _, t) in running {
        let s = Instant::now();
        let code = t.join().unwrap_or(-1);
        out(&format!(
            "[host] {name} returned {code} after {} ms",
            s.elapsed().as_millis()
        ));
    }
}
