// cases.jsonl on stdin -> what the library reads from each html body
use std::io::BufRead;
fn main() {
    for l in std::io::stdin().lock().lines() {
        let c: serde_json::Value = serde_json::from_str(&l.unwrap()).unwrap();
        println!("=== {}\n{}", c["id"], otpnano::html_to_text(c["html"].as_str().unwrap_or("")).lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"));
    }
}
