//! ReqWatch against the loopback fake phone: a new app reports changes as they happen;
//! an old app drops the connection and the client reads that as "no push".

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use files_windows::backend::local_fs::LocalFsBackend;
use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
use files_windows::backend::FsBackend;
use files_windows::proto::WATCH_CAP_PUSH;
use tetherly_tests::files::testing::FakeServer;
use files_windows::transport::socket::LoopbackTcpTransport;

fn fixture(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tfw-watch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/a.txt"), b"one").unwrap();
    dir
}

#[test]
fn watch_reports_changes_as_they_happen() {
    let dir = fixture("new");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let b = UsbmuxFsBackend::new(Box::new(LoopbackTcpTransport::new(server.port())), "iPhone");
    b.connect().unwrap();
    let paths = vec!["/docs".to_string(), "/docs/a.txt".to_string()];

    // nothing changed: the phone holds the poll for the wait
    let t = Instant::now();
    let r = b.watch(WATCH_CAP_PUSH, 300, &paths).unwrap();
    assert_eq!((r.status, r.caps & WATCH_CAP_PUSH), (0, WATCH_CAP_PUSH));
    assert!(r.changes.is_empty());
    assert!(t.elapsed() >= Duration::from_millis(250), "held {:?}", t.elapsed());

    let d2 = dir.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write(d2.join("docs/b.txt"), b"new").unwrap();
    });
    let t = Instant::now();
    let r = b.watch(WATCH_CAP_PUSH, 3000, &paths).unwrap();
    writer.join().unwrap();
    assert!(t.elapsed() < Duration::from_millis(1500), "answered after {:?}", t.elapsed());
    assert!(r.changes.iter().any(|c| c.kind == 0 && c.path == "/docs"), "{:?}", r.changes);

    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(dir.join("docs/a.txt"), b"one two").unwrap();
    let r = b.watch(WATCH_CAP_PUSH, 3000, &paths).unwrap();
    assert!(r.changes.iter().any(|c| c.kind == 1 && c.path == "/docs/a.txt"), "{:?}", r.changes);

    std::fs::remove_file(dir.join("docs/a.txt")).unwrap();
    let r = b.watch(WATCH_CAP_PUSH, 3000, &paths).unwrap();
    assert!(r.changes.iter().any(|c| c.kind == 2 && c.path == "/docs/a.txt"), "{:?}", r.changes);

    assert!(b.enumerate("/docs").unwrap().iter().any(|e| e.name == "b.txt"));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_old_app_drops_the_poll_and_is_not_resent() {
    let dir = fixture("old");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    server.watch.store(false, Ordering::SeqCst);
    let b = UsbmuxFsBackend::new(Box::new(LoopbackTcpTransport::new(server.port())), "iPhone");
    b.connect().unwrap();
    let before = server.requests.load(Ordering::SeqCst);
    let t = Instant::now();
    assert!(b.watch(WATCH_CAP_PUSH, 500, &["/docs".to_string()]).is_err());
    assert!(t.elapsed() < Duration::from_secs(2), "no resend loop: {:?}", t.elapsed());
    assert_eq!(server.requests.load(Ordering::SeqCst) - before, 1, "sent once");
    assert!(b.enumerate("/docs").unwrap().iter().any(|e| e.name == "a.txt"));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
