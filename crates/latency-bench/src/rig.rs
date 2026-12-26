//! The bench's world: a profile folder of its own, the mock phone in this process, the real
//! `datalink::Link` up on the mock's cable, background load, and the agents' app lock.

use crate::stat::Rec;
use datalink::{Kind, Link, Priority};
use files_ios::backend::usbmux_fs::UsbmuxFsBackend;
use files_ios::backend::FsBackend;
use files_ios::transport::channel::LinkTransport;
use mock_phone::{MockPhone, Shape};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Debug)]
pub struct Opts {
    pub suites: Vec<String>,
    /// The cable of the base suites (ideal, usb2, usb3, slow, flaky).
    pub profile: String,
    /// Multiplies every repetition count.
    pub scale: f64,
    pub rounds: usize,
    pub out: PathBuf,
    pub label: String,
    /// Background load for the base suites: none, cpu, services, all.
    pub load: String,
    /// The app suite's exe (tetherly.exe).
    pub exe: Option<PathBuf>,
    pub app_runs: usize,
    /// Seconds the app idles before its numbers are read.
    pub app_idle_s: u64,
    /// Rows the host suite starts.
    pub rows: Vec<String>,
    pub host_hold_s: u64,
    pub big_mb: u64,
    pub lock: Option<PathBuf>,
    pub child: bool,
}

impl Opts {
    pub fn n(&self, d: usize) -> usize {
        ((d as f64 * self.scale).round() as usize).max(1)
    }
}

pub struct Rig {
    pub m: Arc<MockPhone>,
    pub l: &'static Link,
    pub dir: PathBuf,
    pub base: Shape,
}

pub const T: Duration = Duration::from_secs(20);

/// Polls every 200 us: a 10 ms poll would be the measurement.
pub fn wait(t: Duration, mut f: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + t;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    f()
}

pub fn wired_up(l: &Link) -> bool {
    l.status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == Kind::Wired))
}

fn speed_test_done(l: &Link) -> bool {
    l.status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == Kind::Wired) && t.measured && !t.testing)
}

/// Nothing of the user's profile is read or written, no real phone is reached, no prompt comes
/// up. Call first, while this is the only thread.
pub fn isolate(o: &Opts) -> PathBuf {
    let dir = std::env::temp_dir().join("tetherly-latency-bench").join(format!("p{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["Roaming/Tetherly", "Local/Tetherly"] {
        let _ = std::fs::create_dir_all(dir.join(d));
    }
    // setup complete and wired: the app suite's child starts as a paired app
    let _ = std::fs::write(dir.join("Roaming/Tetherly/setup.json"), r#"{"complete":true,"wired":true,"ios_app":true}"#);
    let set = |k: &str, v: &dyn AsRef<std::ffi::OsStr>| std::env::set_var(k, v);
    set("APPDATA", &dir.join("Roaming"));
    set("LOCALAPPDATA", &dir.join("Local"));
    set("TETHERLY_PHOTOS_CACHE", &dir.join("photos-cache"));
    set("TETHERLY_LINK_KINDS", &"wired");
    set("TETHERLY_NO_BLUETOOTH", &"1");
    set("TETHERLY_NO_ADMIN", &"1");
    if std::env::var_os("TETHERLY_MOCK_PROFILE").is_none() {
        set("TETHERLY_MOCK_PROFILE", &o.profile);
    }
    if std::env::var_os("TETHERLY_MOCK_FILES_MB").is_none() {
        set("TETHERLY_MOCK_FILES_MB", &o.big_mb.to_string());
    }
    // ring and aws-lc-rs are both linked: pick one before any TLS
    linkprobe::ensure_crypto();
    mock_phone::shape::timer_1ms();
    dir
}

impl Rig {
    /// Starts the mock and brings the link up on its cable. Records the cold bring-up.
    pub fn up(dir: PathBuf, rec: &Rec) -> Result<Rig, String> {
        let t = Instant::now();
        let m = MockPhone::shared();
        rec.us("link", "cold: mock start (made-up data and files written)", t.elapsed());
        let t = Instant::now();
        let l = Link::global();
        l.allow(&[Kind::Wired]);
        // no Wi-Fi probe from a bench: it asks the router (NAT-PMP, PCP, UPnP) and opens sockets
        // on every interface, which raises a firewall prompt for a new exe
        datalink::setup::hold_probe(true);
        if std::env::var_os("LATENCY_BENCH_DEBUG").is_some() {
            let mut rx = l.events();
            l.runtime().spawn(async move {
                let t0 = Instant::now();
                while let Ok(e) = rx.recv().await {
                    let text = format!("{e:?}");
                    eprintln!("debug link event +{:.3}s: {}", t0.elapsed().as_secs_f64(), text.chars().take(260).collect::<String>());
                }
            });
        }
        datalink::setup::auto_start();
        if !wait(T, || wired_up(l)) {
            return Err(format!("the link did not come up on the mock's cable: {:?}", l.status()));
        }
        rec.us("link", "cold: auto start to the cable transport up", t.elapsed());
        let base = m.shaper.get();
        Ok(Rig { m, l, dir, base })
    }

    pub fn files(&self, p: Priority) -> Result<UsbmuxFsBackend, String> {
        let b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(p)), "iPhone");
        let until = Instant::now() + T;
        loop {
            match b.connect() {
                Ok(_) => return Ok(b),
                Err(e) if Instant::now() >= until => return Err(format!("no TetherFS connection: {e:?}")),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// The link's own speed test (2.5 s each way) would sit under every cell: waited out once.
    pub fn wait_speed_test(&self, rec: &Rec, since: Instant) {
        if wait(Duration::from_secs(15), || speed_test_done(self.l)) {
            rec.ms("link", "cold: cable up to speed test done", since.elapsed());
        } else {
            rec.note("the link's speed test did not report within 15 s; cells may include it");
        }
    }

    /// Waits for the link's own speed test to end: it runs after every bring-up and fills the
    /// cable for about 5 s.
    pub fn quiet(&self) {
        let l = self.l;
        let _ = wait(Duration::from_secs(20), || !l.status().transports.iter().any(|t| t.testing));
    }

    /// The cable as it was at the start.
    pub fn reset_shape(&self) {
        self.m.shaper.set(self.base);
    }

    /// Puts the phone back on the cable with its app open and waits for the link.
    pub fn settle(&self) -> bool {
        self.m.plug();
        self.m.set_app(true);
        self.l.hint(datalink::Hint::PhoneApp);
        let up = wait(Duration::from_secs(40), || wired_up(self.l));
        // a new bring-up measures its speed again
        std::thread::sleep(Duration::from_millis(300));
        self.quiet();
        up
    }
}

/// One line out, one line back on the phone's echo service.
pub async fn echo(l: &'static Link, n: usize, payload: usize, open: &mut Vec<u64>, rtt: &mut Vec<u64>, errors: &mut u64) {
    let line = format!("{}\n", "x".repeat(payload.max(1)));
    for _ in 0..n {
        let t = Instant::now();
        let Ok(ch) = l.open_async("_probe", Priority::Interactive).await else {
            *errors += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        };
        open.push(t.elapsed().as_micros() as u64);
        let (r, mut w) = tokio::io::split(ch);
        let mut lines = BufReader::new(r).lines();
        let t = Instant::now();
        let ok = w.write_all(line.as_bytes()).await.is_ok()
            && matches!(tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await, Ok(Ok(Some(_))));
        if ok {
            rtt.push(t.elapsed().as_micros() as u64);
        } else {
            *errors += 1;
        }
    }
}

/// Reads [0, size) of the big file in `chunk` requests. A failed request is counted and tried
/// again, up to a time limit.
pub fn read_big(b: &UsbmuxFsBackend, size: u64, chunk: usize, stop: Option<&AtomicBool>, errors: &mut u64) -> u64 {
    let mut buf = vec![0u8; chunk];
    let mut at = 0;
    let until = Instant::now() + Duration::from_secs(300);
    while at < size && !stop.is_some_and(|s| s.load(Ordering::Relaxed)) && Instant::now() < until {
        match b.read_range("/big.bin", at, &mut buf) {
            Ok(0) => break,
            Ok(k) => at += k as u64,
            Err(_) => {
                *errors += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    at
}

/// `LATENCY_BENCH_CPU=owner` or `full`; unset, the agents' `MODE.txt` beside the app lock says
/// which ("owner": the PC's owner is working). Owner mode: at most 8 workers at idle priority, for
/// at most 120 s.
pub fn owner_mode() -> bool {
    match std::env::var("LATENCY_BENCH_CPU").ok().as_deref() {
        Some("owner") => return true,
        Some("full") => return false,
        _ => {}
    }
    let Some(lock) = std::env::var_os("TETHERLY_APP_LOCK").map(PathBuf::from) else { return false };
    std::fs::read_to_string(lock.with_file_name("MODE.txt")).is_ok_and(|m| m.trim() == "owner")
}

fn idle_priority() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_IDLE);
    }
}

/// Background work that runs until dropped.
pub struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
    pub what: String,
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Load {
    /// `kind`: none, cpu (every core busy), bulk (a file copy), streams (camera and microphone),
    /// thumbs (thumbnails, eight at a time), sync (contacts syncing over and over), services (those
    /// four together), all (services and cpu).
    pub fn start(kind: &str, rig: &Rig) -> Load {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        let on = |k: &str| kind == k || kind == "all" || (kind == "services" && k != "cpu");
        if on("cpu") {
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
            // somebody is working on this PC: the load must give way to them
            let gentle = owner_mode();
            let n = if gentle { cores.min(8) } else { cores };
            let until = gentle.then(|| Instant::now() + Duration::from_secs(120));
            for i in 0..n {
                let s = stop.clone();
                threads.push(std::thread::Builder::new().name(format!("load-cpu-{i}")).spawn(move || {
                    if gentle {
                        idle_priority();
                    }
                    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ i as u64;
                    while !s.load(Ordering::Relaxed) && until.is_none_or(|u| Instant::now() < u) {
                        for _ in 0..200_000 {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                        }
                        std::hint::black_box(x);
                    }
                }).expect("spawn"));
            }
        }
        let l = rig.l;
        if on("bulk") {
            // a file copy that never ends
            if let Ok(b) = rig.files(Priority::Bulk) {
                let s = stop.clone();
                let size = b.stat("/big.bin").map(|e| e.size).unwrap_or(0);
                threads.push(std::thread::Builder::new().name("load-files".into()).spawn(move || {
                    let mut e = 0;
                    while !s.load(Ordering::Relaxed) && size > 0 {
                        read_big(&b, size, 4 << 20, Some(&s), &mut e);
                    }
                }).expect("spawn"));
            }
        }
        if on("thumbs") {
            // thumbnails past the PC's cache, eight at a time
            let s = stop.clone();
            threads.push(std::thread::Builder::new().name("load-thumbs".into()).spawn(move || {
                let p = photos_windows::api::Photos::global();
                let rt = photos_ios::rt();
                let Ok(page) = rt.block_on(p.list(None, 0, 200)) else { return };
                let ids: Vec<(String, Option<i64>)> =
                    page["items"].as_array().map(|a| a.iter().filter_map(|i| Some((i["id"].as_str()?.to_string(), i["modified"].as_i64()))).collect()).unwrap_or_default();
                let mut salt = 1_000_000i64;
                while !s.load(Ordering::Relaxed) && !ids.is_empty() {
                    rt.block_on(async {
                        let mut js = tokio::task::JoinSet::new();
                        for k in 0..8 {
                            let (id, md) = ids[(salt as usize + k) % ids.len()].clone();
                            salt += 1;
                            js.spawn(async move { p.thumb(id, Some(md.unwrap_or(0) + salt), 384, vec![]).await.map(|b| b.len()) });
                        }
                        while js.join_next().await.is_some() {}
                    });
                }
            }).expect("spawn"));
        }
        if on("sync") {
            // contacts syncing from nothing, again and again
            let s = stop.clone();
            let dir = rig.dir.join("load-contacts");
            let want = rig.m.contacts.len();
            threads.push(std::thread::Builder::new().name("load-contacts".into()).spawn(move || {
                let mut i = 0;
                while !s.load(Ordering::Relaxed) {
                    let d = dir.join(format!("{i}"));
                    i += 1;
                    let store = Arc::new(contacts_windows::store::Store::open(&d));
                    let task = l.runtime().spawn(contacts_windows::sync::run(store.clone(), Arc::new(|_l: &str| {})));
                    let until = Instant::now() + Duration::from_secs(10);
                    while !s.load(Ordering::Relaxed) && store.len() < want && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    task.abort();
                    let _ = std::fs::remove_dir_all(&d);
                }
            }).expect("spawn"));
        }
        if on("streams") {
            // the camera and microphone streams, read and thrown away
            for svc in ["camera", "microphone"] {
                if !rig.m.phone.names().iter().any(|n| n == svc) {
                    continue;
                }
                let s = stop.clone();
                threads.push(std::thread::Builder::new().name(format!("load-{svc}")).spawn(move || {
                    l.runtime().block_on(async {
                        while !s.load(Ordering::Relaxed) {
                            let Ok(mut side) = l.open_async(svc, Priority::Interactive).await else {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                continue;
                            };
                            let mut h = [0u8; 40];
                            let _ = side.read_exact(&mut h).await;
                            let Ok(mut ch) = l.open_async(svc, Priority::Realtime).await else { continue };
                            let mut buf = vec![0u8; 64 * 1024];
                            while !s.load(Ordering::Relaxed) {
                                match tokio::time::timeout(Duration::from_millis(500), ch.read(&mut buf)).await {
                                    Ok(Ok(n)) if n > 0 => {}
                                    Ok(_) => break,
                                    Err(_) => {}
                                }
                            }
                        }
                    });
                }).expect("spawn"));
            }
        }
        if !threads.is_empty() {
            // let the load reach its pace before anything is timed
            std::thread::sleep(Duration::from_millis(500));
        }
        let what = if on("cpu") && owner_mode() { format!("{kind} (cpu part: 8 idle-priority workers, 120 s at most)") } else { kind.to_string() };
        Load { stop, threads, what }
    }
}

/// The agents' lock on running Tetherly and on the display (locks/README.txt): held while the
/// host or app suite runs, removed on drop.
pub struct AppLock(Option<PathBuf>);

impl AppLock {
    pub fn acquire(path: Option<&Path>, owner: &str) -> Result<AppLock, String> {
        let Some(path) = path else { return Ok(AppLock(None)) };
        if !path.parent().is_some_and(|d| d.is_dir()) {
            return Ok(AppLock(None));
        }
        let start = Instant::now();
        loop {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = writeln!(f, "{owner} {now}");
                    return Ok(AppLock(Some(path.to_path_buf())));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let held = std::fs::read_to_string(path).unwrap_or_default();
                    let since = held.split_whitespace().last().and_then(|t| t.parse::<u64>().ok()).unwrap_or(now);
                    // older than 45 minutes: its holder is gone
                    if now.saturating_sub(since) > 45 * 60 {
                        let _ = std::fs::remove_file(path);
                        continue;
                    }
                    if start.elapsed() > Duration::from_secs(50 * 60) {
                        return Err(format!("{} stayed held by \"{}\"", path.display(), held.trim()));
                    }
                    eprintln!("waiting for {} (held by \"{}\")", path.display(), held.trim());
                    std::thread::sleep(Duration::from_secs(15));
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
    }

    /// Refreshes the time so a long run does not look stale.
    pub fn touch(&self, owner: &str) {
        if let Some(p) = &self.0 {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = std::fs::write(p, format!("{owner} {now}\n"));
        }
    }
}

impl Drop for AppLock {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}
