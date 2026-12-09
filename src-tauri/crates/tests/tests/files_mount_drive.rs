//! A real WinFsp mount hosted by a child process (this test binary again; never touch a volume from
//! the process that serves it) over a shaped link: 1 ms first byte, 30 MB/s per connection.
//! Free letter (never P), always unmounted.

use windows_mic as windows;

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use files_windows::backend::local_fs::LocalFsBackend;
use tetherly_tests::files::testing::FakeServer;
use sha2::{Digest, Sha256};

/// Both tests pick the first free letter.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn winfsp_ready() -> bool {
    let Some(p) = files_windows::volume::BUILT_DLL_PATH else { return false };
    files_windows::volume::VolumeDll::load_from(Path::new(p)).map(|d| d.winfsp_load()).unwrap_or(false)
}

fn free_letter() -> Option<char> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    "WVUTSRQONMLK".chars().find(|&c| mask & (1 << (c as u32 - 'A' as u32)) == 0)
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

struct Mount {
    child: Child,
    stdin: Option<ChildStdin>,
    letter: char,
    lines: Arc<std::sync::Mutex<Vec<String>>>,
    name: String,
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
        let mut child = tetherly_tests::files::harness::child_mount(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start files-windows mount");
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let l2 = lines.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                l2.lock().unwrap().push(l);
            }
        });
        let m = Mount { child, stdin, letter, lines, name: name.to_string() };
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(20) {
            if m.lines.lock().unwrap().iter().any(|l| l.starts_with("ready ")) {
                return m;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("mount did not come up: {:?}", m.lines.lock().unwrap());
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        drop(self.stdin.take()); // the supervisor's stop
        let t = Instant::now();
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            if t.elapsed() > Duration::from_secs(20) {
                let _ = files_windows::api::unmount(self.letter);
                std::thread::sleep(Duration::from_secs(3));
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(files_windows::path_util::windows_join(
            &files_windows::folders::cache_root(),
            &files_windows::folders::sanitize_for_path(&self.name),
        ));
    }
}

/// (open time, first 4 KB read time, the bytes)
fn first_4k(path: &Path) -> (Duration, Duration, Vec<u8>) {
    let t = Instant::now();
    let mut f = std::fs::File::open(path).unwrap();
    let open = t.elapsed();
    let t = Instant::now();
    let mut b = vec![0u8; 4096];
    f.read_exact(&mut b).unwrap();
    (open, t.elapsed(), b)
}

fn fixture(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tfw-mount-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/small.bin"), noise(250 << 10, 1)).unwrap();
    std::fs::write(dir.join("docs/big.bin"), noise(8 << 20, 2)).unwrap();
    std::fs::write(dir.join("docs/odd.bin"), noise((3 << 20) + 12345, 3)).unwrap();
    dir
}

#[test]
fn drive_first_byte_and_data() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("data");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    server.reply_delay_us.store(1000, Ordering::SeqCst);
    server.read_kbps.store(30 * 1024, Ordering::SeqCst);

    for (round, extra) in [(0, &[][..]), (1, &["--no-kernel-cache"][..])] {
        let m = Mount::start(server.port(), letter, &format!("mount-test-{}-{round}", std::process::id()), extra);
        let docs = m.root().join("docs");
        // listing first, so the timings below are file data only
        assert!(std::fs::read_dir(&docs).unwrap().count() >= 3);

        let (small_o, small_t, small_b) = first_4k(&docs.join("small.bin"));
        let (big_o, big_t, big_b) = first_4k(&docs.join("big.bin"));
        eprintln!(
            "round {round} {extra:?}: first 4 KB of 250 KB {small_t:?} (open {small_o:?}), of 8 MB {big_t:?} (open {big_o:?})"
        );
        assert_eq!(small_b, noise(250 << 10, 1)[..4096]);
        assert_eq!(big_b, noise(8 << 20, 2)[..4096]);
        // 8 MB on one connection would be about 270 ms; one 128 KB request is about 5 ms + 1 ms
        assert!(big_t < Duration::from_millis(60), "first 4 KB of 8 MB took {big_t:?}");

        let t = Instant::now();
        let big = std::fs::read(docs.join("big.bin")).unwrap();
        let secs = t.elapsed().as_secs_f64();
        assert_eq!(sha(&big), sha(&noise(8 << 20, 2)));
        eprintln!("round {round}: 8 MB sequential read {:.1} MB/s", 8.0 / secs);
        let odd_src = noise((3 << 20) + 12345, 3);
        let mut f = std::fs::File::open(docs.join("odd.bin")).unwrap();
        for &(at, len) in &[(3usize << 20, 12345usize), (0, 1000), (1_500_000, 70_000), (100, 3 << 20)] {
            f.seek(SeekFrom::Start(at as u64)).unwrap();
            let mut b = vec![0u8; len];
            let mut got = 0;
            while got < len {
                let n = f.read(&mut b[got..]).unwrap();
                if n == 0 {
                    break;
                }
                got += n;
            }
            let want = &odd_src[at..(at + len).min(odd_src.len())];
            assert_eq!(&b[..got], want, "random read at {at}");
        }
        drop(f);

        let data = noise((5 << 20) + 777, 10 + round as u64);
        let name = format!("written-{round}.bin");
        {
            let mut w = std::fs::File::create(docs.join(&name)).unwrap();
            for c in data.chunks(64 << 10) {
                w.write_all(c).unwrap();
            }
        }
        assert_eq!(sha(&std::fs::read(dir.join("docs").join(&name)).unwrap()), sha(&data), "written bytes on the phone");
        assert_eq!(sha(&std::fs::read(docs.join(&name)).unwrap()), sha(&data), "written bytes read back through the drive");
        drop(m);
        assert!(free_letter_is(letter), "the letter is free again after unmount");
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

fn free_letter_is(c: char) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        if mask & (1 << (c as u32 - 'A' as u32)) == 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// With push (ReqWatch) at once; without, once the 10 s folder refresh notices.
#[test]
fn phone_side_change_reaches_an_open_handle() {
    phone_side_change(true);
}

#[test]
fn phone_side_change_without_push_falls_back_to_the_refresh() {
    phone_side_change(false);
}

fn phone_side_change(push: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture(if push { "change" } else { "change-old" });
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    server.watch.store(push, Ordering::SeqCst);
    let m = Mount::start(server.port(), letter, &format!("mount-change-{push}-{}", std::process::id()), &[]);
    let path = m.root().join("docs").join("small.bin");
    let mut f = std::fs::File::open(&path).unwrap();
    let mut a = vec![0u8; 4096];
    f.read_exact(&mut a).unwrap();
    assert_eq!(a, noise(250 << 10, 1)[..4096]);
    if push {
        let t = Instant::now();
        let p0 = server.watch_polls.load(Ordering::SeqCst);
        while server.watch_polls.load(Ordering::SeqCst) < p0 + 2 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(dir.join("docs/small.bin"), noise(250 << 10, 99)).unwrap();
    let t = Instant::now();
    let mut seen = false;
    while t.elapsed() < Duration::from_secs(30) {
        f.seek(SeekFrom::Start(0)).unwrap();
        f.read_exact(&mut a).unwrap();
        if a == noise(250 << 10, 99)[..4096] {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let took = t.elapsed();
    eprintln!("push {push}: change seen after {took:?}");
    assert!(seen, "the open handle never saw the phone's change");
    if push {
        assert!(took < Duration::from_secs(2), "pushed change took {took:?}");
    } else {
        assert_eq!(server.watch_polls.load(Ordering::SeqCst), 0);
    }
    drop(f);
    drop(m);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With the kernel cache on, a writer handle bypasses it: a full block reaches the phone
/// while the file is open, a partial tail 1 s later. `--cached-writes` is run for the record.
#[test]
fn writes_reach_the_phone_before_the_close() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let Some(letter) = free_letter() else {
        eprintln!("no free drive letter; skipped");
        return;
    };
    let dir = fixture("writes");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    for (round, extra) in [(0, &[][..]), (1, &["--cached-writes"][..])] {
        let m = Mount::start(server.port(), letter, &format!("mount-writes-{}-{round}", std::process::id()), extra);
        let data = noise((256 << 10) + 5000, 7 + round as u64);
        let name = format!("open-{round}.bin");
        let on_phone = dir.join("docs").join(&name);
        let phone_len = || std::fs::metadata(&on_phone).map(|m| m.len()).unwrap_or(0);
        let mut w = std::fs::File::create(m.root().join("docs").join(&name)).unwrap();
        w.write_all(&data[..256 << 10]).unwrap();
        w.write_all(&data[256 << 10..]).unwrap();
        let t = Instant::now();
        while phone_len() < 256 << 10 && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let block = t.elapsed();
        while phone_len() < data.len() as u64 && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let all = t.elapsed();
        eprintln!("round {round} {extra:?}: first block on the phone after {block:?}, the tail after {all:?}, handle open");
        if round == 0 {
            assert!(block < Duration::from_millis(500), "first block took {block:?}: writes still cached?");
            assert!(all < Duration::from_millis(2500), "the tail took {all:?} with the handle open");
            assert_eq!(sha(&std::fs::read(&on_phone).unwrap()), sha(&data));
        }
        drop(w);
        assert_eq!(sha(&std::fs::read(&on_phone).unwrap()), sha(&data), "after the close");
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
