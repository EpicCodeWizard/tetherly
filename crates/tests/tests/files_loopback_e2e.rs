//! The client pipeline against a fake TetherFS server on 127.0.0.1, and the volume
//! DLL through its C ABI (create, preload, destroy; never mounts).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use files_windows::backend::local_fs::LocalFsBackend;
use files_windows::backend::pooled::PooledBackend;
use files_windows::backend::priority::{Priority, PriorityBackend, PriorityGate};
use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
use files_windows::backend::{DeviceInfo, Entry, FsBackend, TreeChunkFn};
use files_windows::error::FsError;
use files_windows::proto::SET_ATTR_FLAG_READ_ONLY;
use tetherly_tests::files::testing::FakeServer;
use files_windows::transport::socket::LoopbackTcpTransport;

fn fixture(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tfw-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("docs/deep")).unwrap();
    std::fs::write(dir.join("hello.txt"), b"hello world").unwrap();
    std::fs::write(dir.join("docs/caf\u{e9}.txt"), b"unicode").unwrap();
    std::fs::write(dir.join("docs/deep/x.bin"), [1u8, 2, 3]).unwrap();
    let big: Vec<u8> = (0..(5u32 << 20)).map(|i| (i * 31 % 251) as u8).collect();
    std::fs::write(dir.join("big.bin"), &big).unwrap();
    dir
}

fn client(port: u16) -> UsbmuxFsBackend {
    let b = UsbmuxFsBackend::new(Box::new(LoopbackTcpTransport::new(port)), "iPhone");
    b.connect().unwrap();
    b
}

#[test]
fn usbmux_backend_loopback_roundtrip() {
    let dir = fixture("rt");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let b = client(server.port());

    let mut names: Vec<String> = b.enumerate("/").unwrap().into_iter().map(|e| e.name).collect();
    names.sort();
    assert_eq!(names, vec!["big.bin", "docs", "hello.txt"]);
    let docs = b.enumerate("/docs").unwrap();
    assert!(docs.iter().any(|e| e.name == "caf\u{e9}.txt" && e.size == 7));
    assert_eq!(b.enumerate("/missing"), Err(FsError::NotFound));
    assert_eq!(b.stat("/hello.txt").unwrap().size, 11);
    assert!(b.stat("/docs").unwrap().is_dir);

    let mut buf = [0u8; 5];
    assert_eq!(b.read_range("/hello.txt", 6, &mut buf).unwrap(), 5);
    assert_eq!(&buf, b"world");
    assert_eq!(b.read_range("/hello.txt", 100, &mut buf).unwrap(), 0);
    let want = std::fs::read(dir.join("big.bin")).unwrap();
    let mut got = vec![0u8; want.len()];
    let mut at = 0;
    while at < got.len() {
        let end = (at + (4 << 20)).min(got.len());
        at += b.read_range("/big.bin", at as u64, &mut got[at..end]).unwrap();
    }
    assert!(got == want);

    b.create_node("/docs/new", true).unwrap();
    b.create_node("/docs/new/n.txt", false).unwrap();
    assert_eq!(b.write_range("/docs/new/n.txt", 0, b"0123456789").unwrap(), 10);
    assert_eq!(b.write_range("/docs/new/n.txt", 10, b"AB").unwrap(), 2);
    b.truncate("/docs/new/n.txt", 11).unwrap();
    assert_eq!(std::fs::read(dir.join("docs/new/n.txt")).unwrap(), b"0123456789A");
    b.rename_node("/docs/new/n.txt", "/docs/new/m.txt").unwrap();
    b.set_attr("/docs/new/m.txt", 0x01DA_0000_0000_0000, SET_ATTR_FLAG_READ_ONLY).unwrap();
    let st = b.stat("/docs/new/m.txt").unwrap();
    assert!(st.read_only && st.modified == 0x01DA_0000_0000_0000);
    b.remove_node("/docs/new/m.txt").unwrap();
    assert_eq!(b.remove_node("/docs/new/m.txt"), Err(FsError::NotFound));
    b.remove_node("/docs/new").unwrap();

    let mut dirs = Vec::new();
    b.enumerate_tree("/", &mut |d: &str, _e: &[Entry], _p: bool| {
        dirs.push(d.to_string());
        true
    })
    .unwrap();
    assert_eq!(dirs, vec!["/", "/docs", "/docs/deep"]);

    let di = b.device_info().unwrap();
    assert_eq!(di, DeviceInfo { name: "iPhone-Sim".into(), total_capacity: 0x2000000000, free_capacity: 0x1000000000 });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn request_is_resent_after_the_pipe_drops() {
    let dir = fixture("drop");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let b = client(server.port());
    assert!(b.stat("/hello.txt").is_ok());
    server.drop_connections();
    let mut buf = [0u8; 11];
    assert_eq!(b.read_range("/hello.txt", 0, &mut buf).unwrap(), 11);
    assert_eq!(&buf, b"hello world");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pooled_priority_lanes_concurrent_reads_and_responsive_browse() {
    let dir = fixture("pool");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let lanes: Vec<Box<dyn FsBackend>> = (0..4).map(|_| Box::new(client(server.port())) as Box<dyn FsBackend>).collect();
    let pool: Arc<dyn FsBackend> = Arc::new(PooledBackend::new(lanes));
    let gate = PriorityGate::new();
    let user = Arc::new(PriorityBackend::new(pool.clone(), gate.clone(), Priority::UserRead));
    let want = Arc::new(std::fs::read(dir.join("big.bin")).unwrap());
    let hs: Vec<_> = (0..8)
        .map(|i| {
            let (u, want) = (user.clone(), want.clone());
            std::thread::spawn(move || {
                let off = (i as usize) * 600_000;
                let mut buf = vec![0u8; 256 * 1024];
                let n = u.read_range("/big.bin", off as u64, &mut buf).unwrap();
                assert_eq!(&buf[..n], &want[off..off + n]);
            })
        })
        .collect();
    hs.into_iter().for_each(|h| h.join().unwrap());

    server.tree_chunk_delay_ms.store(400, Ordering::SeqCst);
    let crawl = PriorityBackend::new(pool.clone(), gate.clone(), Priority::Background);
    let t = std::thread::spawn(move || {
        crawl.enumerate_tree("/", &mut |_d: &str, _e: &[Entry], _p: bool| true).unwrap();
    });
    std::thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    assert!(user.enumerate("/docs").is_ok());
    assert!(t0.elapsed() < Duration::from_millis(300), "browse waited {:?}", t0.elapsed());
    t.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

struct Counting {
    inner: LocalFsBackend,
    calls: AtomicU32,
}

impl FsBackend for Counting {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.enumerate(path)
    }
    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.stat(path)
    }
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        self.inner.read_range(path, offset, out)
    }
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.enumerate_tree(root, on_chunk)
    }
    fn display_name(&self) -> String {
        "counting".into()
    }
    fn connected(&self) -> bool {
        true
    }
}

#[test]
fn volume_dll_abi_preload_without_mount() {
    let Some(path) = files_windows::volume::BUILT_DLL_PATH else {
        eprintln!("tetherfs_volume.dll was not built (no WinFsp SDK); skipped");
        return;
    };
    let dll = files_windows::volume::VolumeDll::load_from(std::path::Path::new(path)).unwrap();
    if !dll.winfsp_load() {
        eprintln!("WinFsp runtime not installed; skipped");
        return;
    }
    let dir = fixture("dll");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let remote: Arc<dyn FsBackend> = Arc::new(client(server.port()));
    let counting = Arc::new(Counting { inner: LocalFsBackend::new(&dir.to_string_lossy()), calls: AtomicU32::new(0) });
    let roles = files_windows::volume::VolumeRoles {
        interactive: remote.clone(),
        sweep: Some(counting.clone()),
        changes: None,
        slow_read: None,
    };
    let cache = dir.join("tree.bin");
    {
        let vol = files_windows::volume::Volume::create(&dll, roles, &cache.to_string_lossy(), "iPhone-Test", Default::default()).unwrap();
        let mut progress = 0;
        let r = vol.preload(|_d, _i| progress += 1);
        assert!(r.ok, "root listed through the ABI");
        assert!(r.complete, "top folder (docs) crawled through the ABI");
        assert!(progress > 0);
        assert!(server.requests.load(Ordering::SeqCst) >= 1);
        assert!(counting.calls.load(Ordering::SeqCst) >= 1, "crawl lane used");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn phone_test_opts(port: u16, report: &std::path::Path) -> tetherly_tests::files::phonetest::Options {
    // the DLL and icons sit in target/<profile>, one level above the test exe
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().to_path_buf();
    tetherly_tests::files::phonetest::Options {
        non_interactive: true,
        letter: 'P',
        name: "Tether".into(),
        loopback_port: Some(port),
        report_dir: Some(report.to_string_lossy().into_owned()),
        exe_dir: Some(exe_dir),
        ..Default::default()
    }
}

#[test]
fn phone_test_flow_against_fake_phone() {
    let dir = fixture("pt");
    let report = std::env::temp_dir().join(format!("tfw-pt-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&report);
    let mut server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let o = phone_test_opts(server.port(), &report);
    assert_eq!(tetherly_tests::files::phonetest::run(&o), 0);
    let files: Vec<_> = std::fs::read_dir(&report).unwrap().flatten().collect();
    assert_eq!(files.len(), 1);
    let text = std::fs::read_to_string(files[0].path()).unwrap();
    for (n, want) in [(2, "PASS"), (3, "PASS"), (4, "PASS"), (5, "PASS"), (6, "PASS"), (7, "PASS"), (1, "SKIP"), (8, "SKIP"), (11, "SKIP")] {
        let line = text.lines().find(|l| l.contains(&format!("\"step\": {n},"))).unwrap();
        assert!(line.contains(&format!("\"result\": \"{want}\"")), "{line}");
    }
    assert!(text.contains("\"bench_read_mbs\""));
    assert!(!std::fs::read_dir(dir.join("docs")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("tetherly-")));

    let one = tetherly_tests::files::phonetest::Options { step: Some(4), ..o.clone() };
    assert_eq!(tetherly_tests::files::phonetest::run(&one), 0);
    server.stop();
    assert_eq!(tetherly_tests::files::phonetest::run(&one), 1);
    assert_eq!(tetherly_tests::files::phonetest::run(&tetherly_tests::files::phonetest::Options { preflight_only: true, ..o }), 1);
    let _ = std::fs::remove_dir_all(&report);
    let _ = std::fs::remove_dir_all(&dir);
}
