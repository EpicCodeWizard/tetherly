//! Latency and stress benches of the real desktop code against the mock phone's cable. Each
//! line: `bench <cell> <what>: n=.. p50=..us p95=..us p99=..us max=..us`.
//!
//! `cargo test -p mock-phone --profile fast --test bench -- --ignored --nocapture --test-threads=1`
//! The cable for every bench: `TETHERLY_MOCK_PROFILE` (ideal, usb2, usb3, slow, flaky) and the
//! other `TETHERLY_MOCK_*` variables; `BENCH_ITERS` scales the counts.

mod common;

use common::{report, up, wait, wired_up};
use datalink::Priority;
use files_ios::backend::usbmux_fs::UsbmuxFsBackend;
use files_ios::backend::FsBackend;
use files_ios::transport::channel::LinkTransport;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn iters(d: usize) -> usize {
    std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).map(|f: f64| (d as f64 * f).max(1.0) as usize).unwrap_or(d)
}

fn files() -> UsbmuxFsBackend {
    files_on(Priority::Interactive)
}

/// A TetherFS connection; on a flaky cable the connect is tried again for a while.
fn files_on(p: Priority) -> UsbmuxFsBackend {
    let b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(p)), "iPhone");
    let until = Instant::now() + Duration::from_secs(20);
    while b.connect().is_err() {
        assert!(Instant::now() < until, "no TetherFS connection");
        std::thread::sleep(Duration::from_millis(50));
    }
    b
}

/// Reads [0, size) of the big file in 4 MB requests; a failed request (a cut on a flaky cable)
/// is counted and tried again.
fn read_big(b: &UsbmuxFsBackend, size: u64, stop: Option<&AtomicBool>, errors: &mut u64) -> u64 {
    let mut buf = vec![0u8; 4 << 20];
    let mut at = 0;
    while at < size && !stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
        match b.read_range("/big.bin", at, &mut buf) {
            Ok(k) => at += k as u64,
            Err(_) => {
                *errors += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    at
}

fn stat_rtts(b: &UsbmuxFsBackend, n: usize) -> Vec<u64> {
    (0..n)
        .map(|_| {
            let t = Instant::now();
            b.stat("/hello.txt").ok().map(|_| t.elapsed().as_micros() as u64)
        })
        .flatten()
        .collect()
}

#[test]
#[ignore]
fn bench_link_open_and_echo() {
    let (m, l, _g) = up();
    println!("shape {:?}", m.shaper.get());
    let rt = l.runtime();
    let n = iters(300);
    let mut open = Vec::new();
    let mut echo = Vec::new();
    rt.block_on(async {
        for _ in 0..n {
            let t = Instant::now();
            // a cut on a flaky cable fails one; the next goes over the repaired link
            let Ok(ch) = l.open_async("_probe", Priority::Interactive).await else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            open.push(t.elapsed().as_micros() as u64);
            let (r, mut w) = tokio::io::split(ch);
            let mut lines = BufReader::new(r).lines();
            let t = Instant::now();
            if w.write_all(b"ping\n").await.is_ok() && matches!(lines.next_line().await, Ok(Some(_))) {
                echo.push(t.elapsed().as_micros() as u64);
            }
        }
    });
    report("link", "channel open (open to open_ok)", &mut open);
    report("link", "interactive echo round trip", &mut echo);
}

#[test]
#[ignore]
fn bench_files_latency_and_throughput_under_contention() {
    let (_m, _l, _g) = up();
    let b = files();
    let n = iters(300);
    report("files", "stat round trip (idle)", &mut stat_rtts(&b, n));
    let mut list = Vec::new();
    for _ in 0..iters(60) {
        let t = Instant::now();
        if b.enumerate("/Many").is_ok() {
            list.push(t.elapsed().as_micros() as u64);
        }
    }
    report("files", "listing of /Many", &mut list);
    // bulk read alone
    let bulk = files_on(Priority::Bulk);
    let size = bulk.stat("/big.bin").unwrap().size;
    let t = Instant::now();
    let mut errors = 0;
    read_big(&bulk, size, None, &mut errors);
    let secs = t.elapsed().as_secs_f64();
    println!("bench files bulk read {} MB alone: {:.0} MB/s ({errors} failed requests)", size >> 20, size as f64 / secs / 1e6);
    // stat latency while a bulk read keeps the cable busy
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let reader = std::thread::spawn(move || {
        let mut moved = 0u64;
        let mut errors = 0;
        let t = Instant::now();
        while !s2.load(Ordering::Relaxed) {
            moved += read_big(&bulk, size, Some(&s2), &mut errors);
        }
        moved as f64 / t.elapsed().as_secs_f64() / 1e6
    });
    std::thread::sleep(Duration::from_millis(200));
    report("files", "stat round trip while a bulk read runs", &mut stat_rtts(&b, n));
    stop.store(true, Ordering::Relaxed);
    println!("bench files bulk read beside it: {:.0} MB/s", reader.join().unwrap());
}

#[test]
#[ignore]
fn bench_many_concurrent_requests() {
    let (_m, _l, _g) = up();
    // 16 TetherFS connections at once, each 100 stats
    let k = 16;
    let t = Instant::now();
    let hs: Vec<_> = (0..k)
        .map(|_| {
            std::thread::spawn(|| {
                let b = files();
                stat_rtts(&b, iters(100))
            })
        })
        .collect();
    let mut all: Vec<u64> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
    println!("bench stress {k} connections x stats: {:.0} ops/s", all.len() as f64 / t.elapsed().as_secs_f64());
    report("stress", &format!("stat round trip with {k} connections at once"), &mut all);
    // photos: 200 thumbnails at once on one channel
    let p = photos_windows::api::Photos::global();
    let rt = photos_ios::rt();
    let page = rt.block_on(p.list(None, 0, 200)).unwrap();
    let ids: Vec<(String, Option<i64>)> = page["items"].as_array().unwrap().iter().map(|i| (i["id"].as_str().unwrap().to_string(), i["modified"].as_i64())).collect();
    let t = Instant::now();
    let mut us: Vec<u64> = rt.block_on(async {
        let mut js = tokio::task::JoinSet::new();
        for (id, md) in ids {
            js.spawn(async move {
                let t = Instant::now();
                // odd sizes: past the PC's disk cache
                p.thumb(id, md.map(|x| x + 7), 384, vec![]).await.map(|_| t.elapsed().as_micros() as u64)
            });
        }
        let mut v = Vec::new();
        while let Some(r) = js.join_next().await {
            if let Ok(Ok(x)) = r {
                v.push(x);
            }
        }
        v
    });
    println!("bench stress 200 thumbnails at once: all in {} ms", t.elapsed().as_millis());
    report("stress", "thumbnail (request to bytes) among 200 at once", &mut us);
}

#[test]
#[ignore]
fn bench_contacts_full_sync() {
    let (m, l, _g) = up();
    let mut us = Vec::new();
    for i in 0..iters(5) {
        let dir = common::temp().join(format!("contacts-bench-{i}"));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(contacts_windows::store::Store::open(&dir));
        let n = m.contacts.len();
        let t = Instant::now();
        let task = l.runtime().spawn(contacts_windows::sync::run(store.clone(), Arc::new(|_l: &str| {})));
        assert!(wait(Duration::from_secs(60), || store.len() == n));
        us.push(t.elapsed().as_micros() as u64);
        task.abort();
    }
    report("contacts", &format!("full sync of {} contacts (start to all in the store)", m.contacts.len()), &mut us);
}

#[test]
#[ignore]
fn bench_clipboard_copy_paste() {
    use clipboard_ios::core::TransportService;
    use clipboard_ios::usbmux::wired::{WiredOptions, WiredService};
    let (m, l, _g) = up();
    #[derive(Default)]
    struct Mem(std::sync::Mutex<clipboard_ios::core::ClipContent>);
    impl clipboard_ios::core::ClipboardAdapter for Mem {
        fn read(&self) -> clipboard_ios::core::BoxFuture<'_, clipboard_ios::core::CbResult<clipboard_ios::core::ClipContent>> {
            Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
        }
        fn write(&self, c: clipboard_ios::core::ClipContent) -> clipboard_ios::core::BoxFuture<'_, clipboard_ios::core::CbResult<()>> {
            Box::pin(async move {
                *self.0.lock().unwrap() = c;
                Ok(())
            })
        }
    }
    struct Ctx;
    impl clipboard_ios::core::BridgeContext for Ctx {
        fn mode(&self) -> clipboard_ios::core::BridgeMode {
            clipboard_ios::core::BridgeMode::Wired
        }
        fn pc_name(&self) -> String {
            "BENCH".into()
        }
        fn token(&self) -> Option<String> {
            None
        }
        fn require_pairing_on_wired(&self) -> bool {
            false
        }
    }
    let clip = Arc::new(Mem::default());
    let spill = common::temp().join("clip-bench");
    let _ = std::fs::create_dir_all(&spill);
    let svc = WiredService::new(clip.clone(), Arc::new(Ctx), None, WiredOptions { spill_directory: Some(spill.clone()), ..Default::default() });
    l.runtime().block_on(svc.start()).unwrap();
    let mrt = m.runtime();
    assert!(mrt.block_on(m.clipboard.wait_ready(Duration::from_secs(20))));
    let mut us: Vec<u64> = (0..iters(200)).map(|i| mrt.block_on(m.clipboard.copy_text(&format!("bench line {i}"))).unwrap().as_micros() as u64).collect();
    report("clipboard", "phone to pc text (hello to ack)", &mut us);
    let mut us: Vec<u64> = (0..iters(200)).map(|_| mrt.block_on(m.clipboard.paste(&spill)).unwrap().1.as_micros() as u64).collect();
    report("clipboard", "pc to phone text (hello to last byte)", &mut us);
    l.runtime().block_on(svc.stop());
}

#[test]
#[ignore]
fn bench_reconnect_storm() {
    let (m, l, _g) = up();
    let mut us = Vec::new();
    for _ in 0..iters(20) {
        m.unplug();
        assert!(wait(Duration::from_secs(20), || !wired_up(l)));
        let t = Instant::now();
        m.plug();
        assert!(wait(Duration::from_secs(30), || wired_up(l)), "no reconnect");
        us.push(t.elapsed().as_micros() as u64);
    }
    report("link", "plug-in to the cable transport up", &mut us);
    let mut us = Vec::new();
    for _ in 0..iters(20) {
        let t = Instant::now();
        m.drop_carriers();
        std::thread::sleep(Duration::from_millis(5));
        assert!(wait(Duration::from_secs(30), || wired_up(l) && l.open("_probe", Priority::Interactive).is_ok()), "no repair");
        us.push(t.elapsed().as_micros() as u64);
    }
    report("link", "carrier dropped to a channel open again (repair)", &mut us);
}
