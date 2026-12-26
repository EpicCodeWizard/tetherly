// cases.jsonl on stdin -> one JSON line per case with candidates and feature ids (training)
use std::io::{BufRead, Write};
fn main() {
    let out = std::io::stdout();
    let mut out = std::io::BufWriter::new(out.lock());
    for line in std::io::stdin().lock().lines() {
        let c: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let s = |k: &str| c[k].as_str().unwrap_or("").to_string();
        let (title, text, html) = (s("subject"), s("text"), s("html"));
        let v = otpnano::dump(&otpnano::Message { title: &title, text: &text, html: &html });
        let v: Vec<_> = v.into_iter().map(|d| serde_json::json!({"tokens": d.tokens, "shared": d.shared, "cands": d.cands})).collect();
        writeln!(out, "{}", serde_json::json!({"id": c["id"], "views": v})).unwrap();
    }
}
