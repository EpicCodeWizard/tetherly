//! Latency pass 2026-12: the window's first screen of photos against the data link's fake phone.
//! Each round starts with no open channels (the transport is pulled and plugged back), then does
//! what the panel does: albums and the first page at once, then the first visible thumbnail (a
//! cache miss). Host-only: the link's framing plus the PC side, not a real transport.
//! `cargo test -p photos-windows --release --test bench -- --ignored --nocapture`

use datalink::testing::{Accepted, FakePhone};
use photos_ios::wire::{self, Frame};
use photos_windows::api::Photos;
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

async fn phone(a: Accepted) {
    let mut io = a.io;
    loop {
        let m = match wire::read(&mut io).await {
            Ok(Some(Frame::Json(m))) => m,
            Ok(Some(Frame::Data(_))) => continue,
            _ => return,
        };
        let rid = m["rid"].as_u64().unwrap_or(0);
        let out = match m["op"].as_str().unwrap_or("") {
            "albums" => wire::json(&json!({"t": "albums", "rid": rid, "albums": [{"id": "", "title": "Library", "kind": "library", "count": 200}]})),
            "list" => {
                let items: Vec<_> = (0..200)
                    .map(|i| json!({"id": format!("A{i}/L0/001"), "kind": "photo", "created": 1_700_000_000_000i64 + i, "modified": i, "w": 4032, "h": 3024, "fav": false}))
                    .collect();
                wire::json(&json!({"t": "list", "rid": rid, "total": 200, "offset": 0, "items": items}))
            }
            "subscribe" => wire::json(&json!({"t": "subscribed", "rid": rid})),
            "thumb" => {
                let mut b = wire::json(&json!({"t": "thumb", "rid": rid, "w": 256, "h": 192, "px": m["px"], "data": true}));
                b.extend(wire::data(&vec![0x5a; 12_000]));
                b
            }
            _ => continue,
        };
        if io.write_all(&out).await.is_err() {
            return;
        }
    }
}

fn report(what: &str, us: &mut [u64]) {
    us.sort_unstable();
    let n = us.len();
    let p = |q: f64| us[((n as f64 * q).ceil() as usize).clamp(1, n) - 1];
    println!("bench photos {what}: n={n} p50={}us p95={}us p99={}us max={}us", p(0.5), p(0.95), p(0.99), us[n - 1]);
}

#[test]
#[ignore]
fn bench_first_screen() {
    let tmp = std::env::temp_dir().join(format!("photos-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("TETHERLY_PHOTOS_CACHE", tmp.join("cache"));
    let p = FakePhone::start().expect("fake phone");
    let _g = p.lock();
    let mut svc = p.serve(photos_ios::SERVICE);
    std::thread::spawn(move || {
        while let Some(a) = svc.accept(Duration::from_secs(600)) {
            photos_ios::rt().spawn(phone(a));
        }
    });
    let rt = photos_ios::rt();
    let photos = Photos::global();
    let n: usize = std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(100);
    let (mut list, mut thumb, mut warm) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..n + 3 {
        p.unplug();
        p.plug().unwrap();
        let t0 = Instant::now();
        let (a, l) = rt.block_on(async { tokio::join!(photos.albums(), photos.list(None, 0, 200)) });
        a.unwrap();
        assert_eq!(l.unwrap()["total"], 200);
        let t1 = t0.elapsed();
        let t = rt.block_on(photos.thumb(format!("R{i}/L0/001"), Some(i as i64), 256, vec![])).unwrap();
        assert_eq!(t.len(), 12_000);
        let t2 = t0.elapsed();
        let t3 = Instant::now();
        rt.block_on(photos.thumb(format!("W{i}/L0/001"), Some(i as i64), 256, vec![])).unwrap();
        if i >= 3 {
            list.push(t1.as_micros() as u64);
            thumb.push(t2.as_micros() as u64);
            warm.push(t3.elapsed().as_micros() as u64);
        }
    }
    report("cold albums and first page", &mut list);
    report("cold start to first thumbnail", &mut thumb);
    report("warm thumbnail miss", &mut warm);
    p.unserve(photos_ios::SERVICE);
    let _ = std::fs::remove_dir_all(&tmp);
}
