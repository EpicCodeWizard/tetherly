//! Latency pass 2026-12: contacts' first page against the data link's fake phone. The phone sends
//! 2000 cards in batches of 200 (as the app does); measured from the sync's start to the first
//! batch in the store, to the whole list, and the window's first page query after it.
//! `cargo test -p contacts-windows --release --test bench -- --ignored --nocapture`

use std::sync::Arc;
use std::time::{Duration, Instant};

use contacts_ios::wire::{self, ty, Begin, Token, HEADER_LEN, SERVICE};
use contacts_ios::{Labeled, Record};
use contacts_windows::store::Store;
use datalink::testing::FakePhone;
use datalink::Link;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn rec(n: usize) -> Record {
    Record {
        i: format!("id{n:05}"),
        g: format!("Given{}", n % 97),
        f: format!("Family{n}"),
        t: vec![Labeled("Mobile".into(), format!("+44 20 7946 {:04}", n % 10_000))],
        im: true,
        ..Default::default()
    }
}

fn report(what: &str, us: &mut [u64]) {
    us.sort_unstable();
    let n = us.len();
    let p = |q: f64| us[((n as f64 * q).ceil() as usize).clamp(1, n) - 1];
    println!("bench contacts {what}: n={n} p50={}us p95={}us p99={}us max={}us", p(0.5), p(0.95), p(0.99), us[n - 1]);
}

#[test]
#[ignore]
fn bench_first_page() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    let mut svc = phone.serve(SERVICE);
    let rt = Link::global().runtime();
    let batches: Vec<Vec<u8>> = (0..10)
        .map(|b| wire::encode_json(ty::RECORDS, &(b * 200..(b + 1) * 200).map(rec).collect::<Vec<_>>()))
        .collect();
    let n: usize = std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let (mut first, mut all, mut page) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..n + 2 {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()));
        let mut changes = store.subscribe();
        let t0 = Instant::now();
        let task = rt.spawn(contacts_windows::sync::run(store.clone(), Arc::new(|_: &str| {})));
        // skip the thumbnail channel the last round's sync opened after its list
        let mut io = loop {
            let a = svc.accept(Duration::from_secs(5)).expect("list channel");
            if a.priority == datalink::Priority::Interactive {
                break a.io;
            }
        };
        let batches = batches.clone();
        let phone_side = rt.spawn(async move {
            let mut h = [0u8; HEADER_LEN];
            io.read_exact(&mut h).await.unwrap();
            let hd = wire::Header::parse(&h).unwrap();
            let mut b = vec![0; hd.len];
            io.read_exact(&mut b).await.unwrap();
            io.write_all(&wire::encode_json(ty::BEGIN, &Begin { e: "E".into(), g: 1, full: true, n: Some(2000) })).await.unwrap();
            for b in &batches {
                io.write_all(b).await.unwrap();
            }
            io.write_all(&wire::encode_json(ty::SYNCED, &Token { e: Some("E".into()), g: 1 })).await.unwrap();
            io
        });
        let (t1, t2) = rt.block_on(async {
            let mut t1 = None;
            loop {
                // a lagged receiver only means changes came faster than this loop
                let _ = tokio::time::timeout(Duration::from_secs(10), changes.recv()).await.expect("store change");
                let total = store.len();
                if t1.is_none() && total >= 200 {
                    t1 = Some(t0.elapsed());
                }
                if total >= 2000 {
                    return (t1.unwrap(), t0.elapsed());
                }
            }
        });
        let t3 = Instant::now();
        let p = contacts_windows::api::list_in(&store, "", 0, 100);
        let t3 = t3.elapsed();
        assert_eq!(p.items.len(), 100);
        task.abort();
        let _ = rt.block_on(phone_side);
        if i >= 2 {
            first.push(t1.as_micros() as u64);
            all.push(t2.as_micros() as u64);
            page.push(t3.as_micros() as u64);
        }
    }
    report("start to first 200 cards in the store", &mut first);
    report("start to all 2000 cards in the store", &mut all);
    report("first page query after the sync (100 of 2000)", &mut page);
    phone.unserve(SERVICE);
}
