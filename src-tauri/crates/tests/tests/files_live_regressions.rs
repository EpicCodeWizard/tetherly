//! Regressions found with the real phone, each on a real WinFsp mount hosted by a child
//! process (this test binary again) over the loopback fake phone. A free letter (never P), always
//! unmounted; the child never logs to tetherfs.log.

use windows_mic as windows;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use files_windows::backend::local_fs::LocalFsBackend;
use files_windows::proto;
use tetherly_tests::files::testing::{FAKE_DEVICE_NAME, FAKE_TOTAL, FakeServer};
use sha2::{Digest, Sha256};

static SERIAL: Mutex<()> = Mutex::new(());

fn winfsp_ready() -> bool {
    let Some(p) = files_windows::volume::BUILT_DLL_PATH else { return false };
    files_windows::volume::VolumeDll::load_from(Path::new(p)).map(|d| d.winfsp_load()).unwrap_or(false)
}

fn free_letter() -> Option<char> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    "WVUTSRQONMLK".chars().find(|&c| mask & (1 << (c as u32 - 'A' as u32)) == 0)
}

fn letter_present(c: char) -> bool {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    mask & (1 << (c as u32 - 'A' as u32)) != 0
}

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn sha(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

fn cache_dir(name: &str) -> PathBuf {
    PathBuf::from(files_windows::path_util::windows_join(
        &files_windows::folders::cache_root(),
        &files_windows::folders::sanitize_for_path(name),
    ))
}

struct Mount {
    child: Child,
    stdin: Option<ChildStdin>,
    letter: char,
    out: Arc<Mutex<Vec<String>>>,
    log: Arc<Mutex<Vec<String>>>,
    name: String,
    log_file: PathBuf,
    ready_after: Duration,
}

impl Mount {
    fn start(port: u16, letter: char, name: &str, extra: &[&str]) -> Mount {
        let mut args = vec![
            "--loopback-port".to_string(),
            port.to_string(),
            "--letter".into(),
            letter.to_string(),
            "--name".into(),
            name.into(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        let log_file = std::env::temp_dir().join(format!("tfw-live-{}-{name}.log", std::process::id()));
        let t0 = Instant::now();
        let mut child = tetherly_tests::files::harness::child_mount(&args)
            .env("TETHERFS_LOG_FILE", &log_file)
            .env_remove("TETHERFS_TRACE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start files-windows mount");
        let stdin = child.stdin.take();
        let out = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        for (pipe, sink) in [
            (Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, out.clone()),
            (Box::new(child.stderr.take().unwrap()) as Box<dyn Read + Send>, log.clone()),
        ] {
            std::thread::spawn(move || {
                // lossy: one non-UTF-8 line must not end the capture
                let mut r = BufReader::new(pipe);
                let mut buf = Vec::new();
                while matches!(r.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
                    sink.lock().unwrap().push(String::from_utf8_lossy(&buf).trim_end().to_string());
                    buf.clear();
                }
            });
        }
        let mut m = Mount { child, stdin, letter, out, log, name: name.to_string(), log_file, ready_after: Duration::ZERO };
        while t0.elapsed() < Duration::from_secs(20) {
            if m.out.lock().unwrap().iter().any(|l| l.starts_with("ready ")) {
                m.ready_after = t0.elapsed();
                return m;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("mount did not come up: {:?} {:?}", m.out.lock().unwrap(), m.log.lock().unwrap());
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }

    fn log_has(&self, needle: &str) -> Vec<String> {
        self.log.lock().unwrap().iter().filter(|l| l.contains(needle)).cloned().collect()
    }

    /// By the named event or a closed stdin; returns the time until the letter is gone.
    fn unmount(&mut self, by_event: bool) -> Duration {
        let t = Instant::now();
        if by_event {
            let r = files_windows::api::unmount(self.letter);
            assert!(r.is_ok(), "unmount: {r:?}");
        } else {
            drop(self.stdin.take());
        }
        while letter_present(self.letter) && t.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(5));
        }
        t.elapsed()
    }

    fn wait_exit(&mut self, limit: Duration) -> Option<Duration> {
        let t = Instant::now();
        while t.elapsed() < limit {
            if let Ok(Some(st)) = self.child.try_wait() {
                assert!(st.success(), "mount exit {st:?}");
                return Some(t.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.wait_exit(Duration::from_secs(20)).is_none() {
            let _ = files_windows::api::unmount(self.letter);
            std::thread::sleep(Duration::from_secs(3));
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(cache_dir(&self.name));
        let _ = std::fs::remove_file(&self.log_file);
    }
}

fn fixture(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tfw-live-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::create_dir_all(dir.join("fresh")).unwrap();
    std::fs::write(dir.join("docs/small.bin"), noise(250 << 10, 1)).unwrap();
    std::fs::write(dir.join("fresh/new.txt"), b"made on the phone after the tree was saved").unwrap();
    dir
}

fn label_and_size(root: &Path) -> Option<(String, u64)> {
    use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};
    use windows::core::HSTRING;
    let h = HSTRING::from(root.to_string_lossy().as_ref());
    let mut label = [0u16; 261];
    unsafe { GetVolumeInformationW(&h, Some(&mut label), None, None, None, None) }.ok()?;
    let mut total = 0u64;
    unsafe { GetDiskFreeSpaceExW(&h, None, Some(&mut total), None) }.ok()?;
    let n = label.iter().position(|&c| c == 0).unwrap_or(0);
    Some((String::from_utf16_lossy(&label[..n]), total))
}

/// It took 7 to 10 s while background threads sat in slow requests or the gate.
#[test]
fn unmount_is_prompt() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("unmount");
    for i in 0..30 {
        std::fs::create_dir_all(dir.join(format!("docs/sub{i}"))).unwrap();
    }
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    for (case, by_event, stalled) in [("idle", true, false), ("slow", true, false), ("half-open", true, true), ("stdin", false, false)] {
        let slow = if case == "idle" { 0 } else { 4000 };
        server.enumerate_delay_ms.store(slow, Ordering::SeqCst);
        server.device_info_delay_ms.store(slow, Ordering::SeqCst);
        server.stall.store(false, Ordering::SeqCst);
        let mut m = Mount::start(server.port(), letter, &format!("live-unmount-{case}-{}", std::process::id()), &[]);
        std::thread::sleep(Duration::from_millis(700));
        if stalled {
            server.stall.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
        }
        let gone = m.unmount(by_event);
        let exit = m.wait_exit(Duration::from_secs(10));
        eprintln!("{case}: drive gone after {gone:?}, process exit {exit:?} later");
        std::thread::sleep(Duration::from_millis(100));
        let all = m.log.lock().unwrap().clone();
        eprintln!("  {} log lines, {} out lines", all.len(), m.out.lock().unwrap().len());
        for l in all.iter().chain(m.out.lock().unwrap().iter()) {
            eprintln!("  {l}");
        }
        assert!(gone < Duration::from_millis(1000), "{case}: the drive took {gone:?} to go");
        let exit = exit.unwrap_or_else(|| panic!("{case}: the mount process did not exit"));
        assert!(gone + exit < Duration::from_millis(2000), "{case}: the process took {:?} to exit", gone + exit);
        drop(m);
    }
    server.stall.store(false, Ordering::SeqCst);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The next mount shows the saved values at once (the .device file).
#[test]
fn label_and_size_arrive_after_mount() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("label");
    for i in 0..40 {
        std::fs::create_dir_all(dir.join(format!("docs/sub{i}/deeper"))).unwrap();
    }
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    // slow listings keep the crawl busy on the link; DeviceInfo answers after the mount
    server.enumerate_delay_ms.store(150, Ordering::SeqCst);
    server.device_info_delay_ms.store(1500, Ordering::SeqCst);
    let name = format!("live-label-{}", std::process::id());
    let _ = std::fs::remove_dir_all(cache_dir(&name));
    for round in 0..2 {
        let m = Mount::start(server.port(), letter, &name, &[]);
        let t = Instant::now();
        let mut seen = None;
        let mut first = None;
        while t.elapsed() < Duration::from_secs(10) {
            let v = label_and_size(&m.root());
            if first.is_none() {
                first = v.clone();
            }
            if v.as_ref().is_some_and(|(l, s)| l == FAKE_DEVICE_NAME && *s == FAKE_TOTAL) {
                seen = Some(t.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("round {round}: first seen {first:?}, right after {seen:?}; {:?}", m.log_has("device"));
        let took = seen.unwrap_or_else(|| panic!("round {round}: label and size never arrived: {:?}", label_and_size(&m.root())));
        // the 1.5 s DeviceInfo plus at most WinFsp's 1 s volume info cache
        assert!(took < Duration::from_millis(3000), "round {round}: label and size after {took:?}");
        if round == 0 {
            assert_ne!(first.as_ref().map(|f| f.0.as_str()), Some(FAKE_DEVICE_NAME), "round 0 has no saved device info");
        }
        if round == 1 {
            assert_eq!(first, Some((FAKE_DEVICE_NAME.to_string(), FAKE_TOTAL)), "round 1 starts from the saved device info");
        }
        let mut m = m;
        m.name = format!("{name}-keep");
        drop(m);
    }
    let _ = std::fs::remove_dir_all(cache_dir(&name));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 185,148 folders made the mount wait 1.4 s.
#[test]
fn large_saved_tree_does_not_hold_the_mount() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("tree");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    let name = format!("live-tree-{}", std::process::id());
    let cdir = cache_dir(&name);
    let _ = std::fs::remove_dir_all(&cdir);
    std::fs::create_dir_all(&cdir).unwrap();
    let t = Instant::now();
    let bytes = synthetic_tree(185_148);
    std::fs::write(cdir.join("tree.bin"), &bytes).unwrap();
    eprintln!("synthetic tree: {} MB in {:?}", bytes.len() >> 20, t.elapsed());

    let m = Mount::start(server.port(), letter, &name, &[]);
    // before the restore can be done: a folder the saved tree lacks
    let t = Instant::now();
    let fresh = std::fs::read(m.root().join("fresh").join("new.txt"));
    let first_lookup = t.elapsed();
    let small = std::fs::read(m.root().join("docs").join("small.bin"));
    let restored_at = Instant::now();
    let mut restored = Vec::new();
    while restored_at.elapsed() < Duration::from_secs(20) {
        restored = m.log_has("restored");
        if !restored.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let up = m.log_has("mount: ");
    eprintln!("ready after {:?}; first lookup {first_lookup:?}; {restored:?}; {up:?}", m.ready_after);
    assert_eq!(fresh.expect("a folder missing from the saved tree, before the restore"), b"made on the phone after the tree was saved");
    assert_eq!(sha(&small.unwrap()), sha(&noise(250 << 10, 1)));
    assert!(!restored.is_empty(), "the saved tree was never restored");
    // from the lanes being up to the drive being up
    let lanes = stamp_of(&m.log_has("interactive connection(s)")).expect("lanes line");
    let mounted = stamp_of(&m.log_has(": up")).expect("up line");
    let mount_ms = mounted - lanes;
    eprintln!("lanes up to drive up: {mount_ms} ms");
    assert!(mount_ms < 300, "the mount waited {mount_ms} ms with a large saved tree");
    // a folder only the saved tree has proves the restore landed
    assert!(m.root().join("t1").join("d1").exists(), "a folder from the saved tree");
    drop(m);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Milliseconds since midnight of the first line's `HH:MM:SS.mmm` stamp.
fn stamp_of(lines: &[String]) -> Option<i64> {
    let l = lines.first()?;
    let s = l.split_whitespace().next()?;
    let mut it = s.split([':', '.']).map(|p| p.parse::<i64>().ok());
    let (h, m, sec, ms) = (it.next()??, it.next()??, it.next()??, it.next()??);
    Some(((h * 60 + m) * 60 + sec) * 1000 + ms)
}

/// tree.bin as the volume writes it: the root, 100 top folders, the rest under them.
fn synthetic_tree(folders: usize) -> Vec<u8> {
    let dir_entry = |n: String| proto::Entry { name: n, is_dir: true, modified: 133_000_000_000_000_000, ..Default::default() };
    let file_entry =
        |n: String| proto::Entry { name: n, size: 123_456, modified: 133_000_000_000_000_000, ..Default::default() };
    let tops = 100usize;
    let per_top = (folders - 1 - tops).div_ceil(tops);
    let mut out = Vec::with_capacity(folders * 300);
    let root: Vec<proto::Entry> = (0..tops).map(|t| dir_entry(format!("t{t}"))).collect();
    out.extend(proto::encode_tree_chunk("/", &root, 0));
    let mut made = 1 + tops;
    for t in 0..tops {
        let n = per_top.min(folders.saturating_sub(made));
        made += n;
        let subs: Vec<proto::Entry> = (0..n).map(|d| dir_entry(format!("d{d}"))).collect();
        out.extend(proto::encode_tree_chunk(&format!("/t{t}"), &subs, 0));
        for d in 0..n {
            let files: Vec<proto::Entry> = (0..4).map(|f| file_entry(format!("IMG_{t:03}{d:05}{f}.HEIC"))).collect();
            out.extend(proto::encode_tree_chunk(&format!("/t{t}/d{d}"), &files, 0));
        }
    }
    out.extend(proto::encode_tree_end(proto::Status::Ok, 0));
    out
}

/// It used to wait 400 ms and log "link dropped".
#[test]
fn a_cut_reply_is_logged_as_such_and_resent_at_once() {
    use files_windows::backend::FsBackend;
    use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
    use files_windows::transport::socket::LoopbackTcpTransport;
    let dir = fixture("cut");
    let data = noise(3 << 20, 77);
    std::fs::write(dir.join("docs/big.bin"), &data).unwrap();
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    server.phone_like_reads.store(true, Ordering::SeqCst);
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let l2 = lines.clone();
    let token = files_windows::log::set_sink(Arc::new(move |l: &str| l2.lock().unwrap().push(l.to_string())));
    let b = UsbmuxFsBackend::new(Box::new(LoopbackTcpTransport::new(server.port())), "test");
    b.connect().unwrap();
    let mut out = vec![0u8; 1 << 20];
    assert_eq!(b.read_range("/docs/big.bin", 0, &mut out).unwrap(), 1 << 20); // warm
    server.cut_reads.store(1, Ordering::SeqCst);
    let t = Instant::now();
    let n = b.read_range("/docs/big.bin", 1 << 20, &mut out).unwrap();
    let took = t.elapsed();
    files_windows::log::clear_sink(token);
    let lines = lines.lock().unwrap().clone();
    eprintln!("cut reply: resent in {took:?}; {lines:?}");
    assert_eq!(n, 1 << 20);
    assert_eq!(sha(&out), sha(&data[1 << 20..2 << 20]));
    assert!(
        lines.iter().any(|l| l.contains("by the phone during READ /docs/big.bin at 1048576 (1048576 bytes)") && l.contains("reply bytes in")),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains("went through on a new connection")), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("link dropped")), "{lines:?}");
    assert!(took < Duration::from_millis(300), "the resend waited: {took:?}");
    drop(b);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each file read used to cost a dropped connection and a re-dial.
#[test]
fn reads_never_redial() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("reads");
    let files: Vec<(String, usize)> =
        (0..8).map(|i| (format!("f{i}.bin"), (3 << 20) + i * 7777)).chain([("big.bin".to_string(), 60 << 20)]).collect();
    for (i, (n, len)) in files.iter().enumerate() {
        std::fs::write(dir.join("docs").join(n), noise(*len, 100 + i as u64)).unwrap();
    }
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    server.phone_like_reads.store(true, Ordering::SeqCst);
    for (round, extra) in [(0, &[][..]), (1, &["--no-kernel-cache"][..])] {
        let m = Mount::start(server.port(), letter, &format!("live-reads-{round}-{}", std::process::id()), extra);
        assert!(std::fs::read_dir(m.root().join("docs")).unwrap().count() >= files.len());
        std::thread::sleep(Duration::from_millis(500)); // the watch lane and the crawl are up
        let before = server.connections.load(Ordering::SeqCst);
        for (i, (n, len)) in files.iter().enumerate() {
            // Explorer's copy: 1 MB reads, front to back
            let mut f = std::fs::File::open(m.root().join("docs").join(n)).unwrap();
            let mut got = Vec::with_capacity(*len);
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let k = f.read(&mut buf).unwrap();
                if k == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..k]);
            }
            assert_eq!(sha(&got), sha(&noise(*len, 100 + i as u64)), "{n}");
        }
        for _ in 0..5 {
            assert_eq!(sha(&std::fs::read(m.root().join("docs").join("small.bin")).unwrap()), sha(&noise(250 << 10, 1)));
        }
        let after = server.connections.load(Ordering::SeqCst);
        let redials: Vec<String> =
            m.log.lock().unwrap().iter().filter(|l| l.contains("re-dial") || l.contains("link dropped")).cloned().collect();
        let io: Vec<String> = m.log_has(" io ");
        eprintln!("round {round}: connections {before} -> {after}; {redials:?}; {} io lines", io.len());
        assert!(redials.is_empty(), "round {round}: {redials:?}");
        assert_eq!(after, before, "round {round}: new connections while reading");
        drop(m);
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The child mount: this test binary started again by `Mount::start`.
#[test]
#[ignore = "the child mount; started by the tests in this file"]
fn child_mount_host() {
    tetherly_tests::files::harness::child_mount_host();
}
