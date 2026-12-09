//! Host-only latency benches for the datafeatures cells (latency pass 2026-12).
//!
//! Everything runs through the data link's fake phone (`wifi:loopback`), so the numbers are the
//! PC side plus the link's framing, not a real transport. Run one at a time:
//! `cargo test -p tetherly-tests --features clipboard,files,status --test latency_datafeatures -- --ignored --nocapture --test-threads=1`
//! Each line: `bench <cell> <what>: n=.. p50=..us p95=..us p99=..us max=..us`.
//! Written against APIs that predate the pass, so the same file runs on the backup tree.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipboard_windows::core::*;
use clipboard_windows::usbmux::wired::{WiredOptions, WiredService};
use tetherly_tests::clipboard::fake;

/// Benches share the process-wide link and fake phone.
static ONE: Mutex<()> = Mutex::new(());

fn one() -> std::sync::MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

fn report(cell: &str, what: &str, us: &mut [u64]) {
    us.sort_unstable();
    let n = us.len();
    if n == 0 {
        println!("bench {cell} {what}: n=0");
        return;
    }
    let p = |q: f64| us[((n as f64 * q).ceil() as usize).clamp(1, n) - 1];
    println!(
        "bench {cell} {what}: n={n} p50={}us p95={}us p99={}us max={}us",
        p(0.50),
        p(0.95),
        p(0.99),
        us[n - 1]
    );
}

fn iters(default: usize) -> usize {
    std::env::var("BENCH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

// ---------------------------------------------------------------- clipboard

#[derive(Default)]
struct MemClipboard {
    content: Mutex<ClipContent>,
}

impl ClipboardAdapter for MemClipboard {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async move { Ok(self.content.lock().unwrap().clone()) })
    }
    fn write(&self, c: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            *self.content.lock().unwrap() = c;
            Ok(())
        })
    }
}

struct Ctx;

impl BridgeContext for Ctx {
    fn mode(&self) -> BridgeMode {
        BridgeMode::Wired
    }
    fn pc_name(&self) -> String {
        "BENCH-PC".into()
    }
    fn token(&self) -> Option<String> {
        None
    }
    fn require_pairing_on_wired(&self) -> bool {
        false
    }
}

fn clip_text() -> ClipContent {
    ClipContent::new(vec![ClipItem::new(vec![
        ClipRepresentation::from_text("<p>Hello <b>bench</b></p>", uti::HTML, false),
        ClipRepresentation::from_text("Hello bench, a line of copied text.", uti::PLAIN_TEXT, false),
    ])])
}

fn clip_image() -> ClipContent {
    // about the PNG of a screenshot
    let png: Vec<u8> = (0..1_500_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::PNG, png, None, None, false))])
}

fn clip_file() -> ClipContent {
    let b: Vec<u8> = (0..4 * 1024 * 1024u32).map(|i| (i * 7 % 253) as u8).collect();
    ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, b, Some("bench.bin".into()), None, false))])
}

#[test]
#[ignore]
fn bench_clipboard_over_the_link() {
    let _one = one();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    rt.block_on(async {
        let mut phone = fake::phone();
        let clip = Arc::new(MemClipboard::default());
        let spill = tempfile::tempdir().unwrap();
        let svc = WiredService::new(
            clip.clone(),
            Arc::new(Ctx),
            None,
            WiredOptions { spill_directory: Some(spill.path().to_path_buf()), ..Default::default() },
        );
        svc.start().await.unwrap();
        // one held channel, sessions back to back, as the phone app does
        let (mut r, mut w) = phone.accept().await;
        let dir = tempfile::tempdir().unwrap();
        let cases = [("text", clip_text(), 300usize), ("image 1.5MB", clip_image(), 40), ("file 4MB", clip_file(), 30)];
        for (label, content, n) in &cases {
            let n = iters(*n);
            let mut us = Vec::with_capacity(n);
            for i in 0..n + 5 {
                let t0 = Instant::now();
                w.write_hello(&Hello { intent: Hello::INTENT_SEND, role: Hello::ROLE_PHONE, features: 3, token_hash: Hello::hash_token(None) })
                    .await
                    .unwrap();
                write_bundle(&mut w, content).await.unwrap();
                w.flush().await.unwrap();
                let h = r.read_header().await.unwrap().unwrap();
                assert_eq!(h.ty, FrameType::Ack);
                if i >= 5 {
                    us.push(t0.elapsed().as_micros() as u64);
                }
            }
            report("clipboard", &format!("phone to pc {label} (hello to ack)"), &mut us);
        }
        for (label, content, n) in &cases {
            *clip.content.lock().unwrap() = content.clone();
            let n = iters(*n);
            let mut us = Vec::with_capacity(n);
            for i in 0..n + 5 {
                let t0 = Instant::now();
                w.write_hello(&Hello { intent: Hello::INTENT_RECEIVE, role: Hello::ROLE_PHONE, features: 3, token_hash: Hello::hash_token(None) })
                    .await
                    .unwrap();
                w.flush().await.unwrap();
                let h = r.read_header().await.unwrap().unwrap();
                assert_eq!(h.ty, FrameType::Hello);
                r.read_hello().await.unwrap();
                let got = read_bundle(&mut r, dir.path()).await.unwrap();
                let el = t0.elapsed();
                w.write_control(FrameType::Ack, 0).await.unwrap();
                w.flush().await.unwrap();
                assert_eq!(got.items.len(), content.items.len());
                for p in backing_paths(&got) {
                    let _ = std::fs::remove_file(p);
                }
                if i >= 5 {
                    us.push(el.as_micros() as u64);
                }
            }
            report("clipboard", &format!("pc to phone {label} (hello to last byte)"), &mut us);
        }
        drop((r, w));
        svc.stop().await;
    });
}

// ---------------------------------------------------------------- files

mod files_bench {
    use super::*;
    use files_windows::backend::local_fs::LocalFsBackend;
    use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
    use files_windows::backend::FsBackend;
    use files_windows::transport::channel::{LinkTransport, Priority};
    use files_windows::transport::socket::LoopbackTcpTransport;
    use tetherly_tests::files::testing::FakeServer;

    fn fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tfw-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("many")).unwrap();
        std::fs::create_dir_all(dir.join("small")).unwrap();
        std::fs::write(dir.join("hello.txt"), b"hello world").unwrap();
        for i in 0..200 {
            std::fs::write(dir.join("many").join(format!("photo_{i:04}.jpg")), [i as u8; 100]).unwrap();
        }
        for i in 0..400 {
            let b: Vec<u8> = (0..300_000u32).map(|x| (x.wrapping_add(i) * 31 % 251) as u8).collect();
            std::fs::write(dir.join("small").join(format!("f{i}.bin")), if i < 200 { &b[..16 * 1024] } else { &b[..] }).unwrap();
        }
        let big: Vec<u8> = (0..(64u32 << 20)).map(|i| (i * 31 % 251) as u8).collect();
        std::fs::write(dir.join("big.bin"), &big).unwrap();
        dir
    }

    /// The fake phone's "files" service bridged to the fake TetherFS server.
    fn bridge() -> datalink::testing::Service {
        let phone = datalink::testing::FakePhone::start().unwrap();
        phone.plug().unwrap();
        phone.serve(files_windows::transport::channel::SERVICE)
    }

    fn run_bridge(mut svc: datalink::testing::Service, port: u16) {
        datalink::Link::global().runtime().spawn(async move {
            while let Some(a) = svc.next().await {
                tokio::spawn(async move {
                    let mut io = a.io;
                    let Ok(mut s) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                    let _ = s.set_nodelay(true);
                    let _ = tokio::io::copy_bidirectional(&mut io, &mut s).await;
                });
            }
        });
    }

    fn ops(label: &str, b: &UsbmuxFsBackend, n: usize) {
        let mut us = Vec::new();
        for i in 0..n + 10 {
            let t = Instant::now();
            assert_eq!(b.stat("/hello.txt").unwrap().size, 11);
            if i >= 10 {
                us.push(t.elapsed().as_micros() as u64);
            }
        }
        report("files", &format!("{label} metadata round trip (stat)"), &mut us);

        let mut us = Vec::new();
        for i in 0..n / 2 + 5 {
            let t = Instant::now();
            assert_eq!(b.enumerate("/many").unwrap().len(), 200);
            if i >= 5 {
                us.push(t.elapsed().as_micros() as u64);
            }
        }
        report("files", &format!("{label} directory listing (200 entries)"), &mut us);

        let mut us = Vec::new();
        let mut buf = vec![0u8; 4096];
        for i in 200..400 {
            let t = Instant::now();
            assert_eq!(b.read_range(&format!("/small/f{i}.bin"), 0, &mut buf).unwrap(), 4096);
            us.push(t.elapsed().as_micros() as u64);
        }
        report("files", &format!("{label} first 4 KB of a 300 KB file"), &mut us);

        let mut us = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        for i in 0..200 {
            let t = Instant::now();
            assert_eq!(b.read_range(&format!("/small/f{i}.bin"), 0, &mut buf).unwrap(), 16 * 1024);
            us.push(t.elapsed().as_micros() as u64);
        }
        report("files", &format!("{label} small file read (16 KB whole)"), &mut us);
    }

    fn bulk(label: &str, b: &UsbmuxFsBackend) {
        let mut buf = vec![0u8; 4 << 20];
        let mut us = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let mut at = 0u64;
            while at < (64 << 20) {
                at += b.read_range("/big.bin", at, &mut buf).unwrap() as u64;
            }
            us.push(t.elapsed().as_micros() as u64);
        }
        us.sort_unstable();
        let best = us[0].max(1);
        println!("bench files {label} bulk read 64 MB in 4 MB requests: best {} MB/s, median {} MB/s", 64_000_000 / best, 64_000_000 / us[1].max(1));
    }

    #[test]
    #[ignore]
    fn bench_files_over_the_link() {
        let _one = one();
        let dir = fixture();
        let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
        let n = iters(300);

        let direct = UsbmuxFsBackend::new(Box::new(LoopbackTcpTransport::new(server.port())), "iPhone");
        direct.connect().unwrap();
        ops("direct tcp (reference)", &direct, n);
        drop(direct);

        let phone = datalink::testing::FakePhone::start().unwrap();
        let _g = phone.lock();
        let svc = bridge();
        run_bridge(svc, server.port());
        let b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(Priority::Interactive)), "iPhone");
        b.connect().unwrap();
        ops("link interactive", &b, n);
        drop(b);
        let bulk_b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(Priority::Bulk)), "iPhone");
        bulk_b.connect().unwrap();
        bulk("link bulk lane", &bulk_b);
        drop(bulk_b);
        phone.unserve(files_windows::transport::channel::SERVICE);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------- status

mod status_bench {
    use super::*;
    use tetherly_ios::{Config, Logger};
    use tetherly_tests::status::fake as common;

    async fn first(addr: &str, want: impl Fn(&tetherly_ios::Snapshot) -> bool) -> Duration {
        let t0 = Instant::now();
        let mut at = None;
        let cfg = Config { lockdown_mux: addr.into() };
        let r = tetherly_ios::watch(
            cfg,
            Logger::default(),
            |s| {
                if want(s) {
                    at = Some(t0.elapsed());
                    return false;
                }
                true
            },
            tokio::time::sleep(Duration::from_secs(10)),
        )
        .await;
        assert!(r.is_ok());
        at.expect("no snapshot with the fields in 10 s")
    }

    #[test]
    #[ignore]
    fn bench_status_to_ui_ready() {
        let _one = one();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
        rt.block_on(async {
            let n = iters(40);
            {
                let fake = common::start(common::Opts::wifi_only()).await;
                let mut us = Vec::new();
                for i in 0..n + 3 {
                    let d = first(&fake.addr, |s| s.connected && s.via == Some("wifi") && s.app.is_some()).await;
                    if i >= 3 {
                        us.push(d.as_micros() as u64);
                    }
                }
                report("status", "wifi app status, start to first full snapshot", &mut us);
            }
            {
                let fake = common::start(common::Opts::cable_only()).await;
                let mut us = Vec::new();
                for i in 0..n + 3 {
                    let d = first(&fake.addr, |s| s.connected && s.name.is_some() && s.percent.is_some() && s.storage_total.is_some()).await;
                    if i >= 3 {
                        us.push(d.as_micros() as u64);
                    }
                }
                report("status", "cable lockdown general info (TLS), start to name+battery+storage", &mut us);
            }
            {
                let fake = common::start(common::Opts { wifi: false, tls: false, ..Default::default() }).await;
                let mut us = Vec::new();
                for i in 0..n + 3 {
                    let d = first(&fake.addr, |s| s.connected && s.name.is_some() && s.percent.is_some() && s.storage_total.is_some()).await;
                    if i >= 3 {
                        us.push(d.as_micros() as u64);
                    }
                }
                report("status", "cable lockdown general info (plain), start to name+battery+storage", &mut us);
            }
        });
    }
}
