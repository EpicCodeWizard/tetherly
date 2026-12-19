//! Present latency of the mirror's presenter in the mirror window, from a replayed H.264 file
//! (no phone): `mirror_latency <composition|child|standalone> <file.h264> [seconds]`.
//! Prints the medians and 95th percentiles of the presenter's stages from its CSV, and the
//! presentation modes DXGI reported.

use std::sync::Arc;

use mirror_window::{Events, outline};
use screen_mirror_windows::options::{Ingest, Options};
use screen_mirror_windows::presenter::{self, EmbedKind};

struct NoEvents;
impl Events for NoEvents {
    fn remote(&self) {}
    fn audio(&self) {}
    fn mode(&self, _wired: bool) {}
    fn closed(&self) {}
}

fn stats(mut v: Vec<f64>) -> String {
    if v.is_empty() {
        return "n/a".into();
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let q = |p: f64| v[((v.len() - 1) as f64 * p) as usize];
    format!("median {:7.1} us  p95 {:7.1} us  (n {})", q(0.5), q(0.95), v.len())
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mode = a.get(1).map(String::as_str).unwrap_or("composition");
    let file = a.get(2).cloned().unwrap_or_default();
    let secs: f64 = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(10.0);
    let _win = match mode {
        "standalone" => None,
        m => {
            let kind = if m == "child" { EmbedKind::ChildHwnd } else { EmbedKind::Composition };
            let w = mirror_window::open(
                mirror_window::Options { kind, model: outline::find("iPhone14,8"), title: "mirror latency".into() },
                Arc::new(NoEvents),
            )
            .expect("window");
            presenter::set_embed(Some(w.embed_host()));
            Some(w)
        }
    };
    let csv = std::env::temp_dir().join(format!("mirror_latency_{mode}.csv"));
    let o = Options {
        ingest: Ingest::Replay,
        replay_path: file.into(),
        replay_fps: 60.0,
        replay_loop: true,
        duration_s: secs,
        csv_path: Some(csv.clone()),
        show_window: true,
        windowed: true,
        ..Options::default()
    };
    let (code, text) = screen_mirror_windows::api::captured(|| screen_mirror_windows::app::run(o));
    for l in text.lines().filter(|l| {
        let l = l.to_ascii_lowercase();
        l.contains("present:") || l.contains("direct") || l.contains("composed") || l.contains("overlay") || l.contains("error")
    }) {
        println!("  {l}");
    }
    println!("exit {code}");
    let body = std::fs::read_to_string(&csv).unwrap_or_default();
    let mut cols: [Vec<f64>; 4] = Default::default();
    // presentCallUs, flipUs, receiverUs, toFlipUs; the first second is warm-up
    for row in body.lines().skip(61) {
        let f: Vec<&str> = row.split(',').collect();
        if f.len() < 18 {
            continue;
        }
        for (k, i) in [14usize, 16, 15, 17].into_iter().enumerate() {
            if let Ok(x) = f[i].parse::<f64>()
                && x >= 0.0
            {
                cols[k].push(x);
            }
        }
    }
    let [call, flip, recv, total] = cols;
    println!("{mode}:");
    println!("  draw + Present call   {}", stats(call));
    println!("  Present -> flip       {}", stats(flip));
    println!("  input -> Present      {}", stats(recv));
    println!("  input -> flip         {}", stats(total));
}
