// cases.jsonl on stdin -> {"id","out","p","ms"} per case, in the benchmark's result format
use std::io::BufRead;
fn main() {
    let cases: Vec<serde_json::Value> = std::io::stdin().lock().lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    for c in &cases {
        let s = |k: &str| c[k].as_str().unwrap_or("");
        let m = otpnano::Message { title: s("subject"), text: s("text"), html: s("html") };
        let t = std::time::Instant::now();
        let r = otpnano::extract(&m);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let b = otpnano::best(&m);
        println!("{}", serde_json::json!({"id": c["id"], "out": r.map(|o| o.code), "best": b.as_ref().map(|o| &o.code), "p": b.as_ref().map(|o| o.confidence), "ms": ms, "err": null}));
    }
}
