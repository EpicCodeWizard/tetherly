// cases.jsonl on stdin -> latency over repeated passes, one thread
use std::{io::BufRead, time::Instant};
fn main() {
    let cases: Vec<serde_json::Value> = std::io::stdin().lock().lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    let msgs: Vec<_> = cases.iter().map(|c| { let s = |k: &str| c[k].as_str().unwrap_or(""); otpnano::Message { title: s("subject"), text: s("text"), html: s("html") } }).collect();
    let t = Instant::now();
    let _ = otpnano::best(&otpnano::Message::new("a", "code 482913"));
    let first = t.elapsed().as_secs_f64() * 1e3;
    let mut best = vec![f64::MAX; msgs.len()];
    let mut all = Vec::new();
    for _ in 0..7 { for (m, b) in msgs.iter().zip(&mut best) { let t = Instant::now(); std::hint::black_box(otpnano::extract(m)); let us = t.elapsed().as_secs_f64() * 1e6; *b = b.min(us); all.push(us) } }
    let q = |v: &mut Vec<f64>, p: f64| { v.sort_by(f64::total_cmp); v[((v.len() - 1) as f64 * p) as usize] };
    println!("first call {first:.1} ms | per message, us: median {:.0} p95 {:.0} max {:.0} | best-of-7 median {:.0} p95 {:.0}", q(&mut all, 0.5), q(&mut all, 0.95), q(&mut all, 1.0), q(&mut best, 0.5), q(&mut best, 0.95));
}
