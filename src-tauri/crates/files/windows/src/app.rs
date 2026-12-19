//! The subcommands (mount, unmount, bench, devinfo, ls, write, unregister) as
//! functions that report through a `Ctx` or return data. `api` is the public face.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tetherly_windows::Ctx;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject};
use windows::core::HSTRING;

use crate::backend::FsBackend;
use crate::backend::local_fs::LocalFsBackend;
use crate::backend::pooled::PooledBackend;
use crate::backend::priority::{Priority, PriorityBackend, PriorityGate};
use crate::backend::split::SplitBackend;
use crate::backend::usbmux_fs::UsbmuxFsBackend;
use crate::backend::{DeviceInfo, Entry};
use crate::folders;
use crate::logf;
use crate::path_util::windows_join;
use crate::transport::Transport;
use crate::transport::channel::{self, LinkTransport};
use crate::transport::socket::LoopbackTcpTransport;
use crate::volume::{IoShape, Volume, VolumeDll, VolumeRoles};

pub fn stop_event_name(letter: char) -> String {
    format!("Local\\TetherFS_Unmount_{}", letter.to_ascii_uppercase())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The phone, through the data link (it picks cable, Wi-Fi or Bluetooth).
    Phone,
    /// A local folder mirrored as the drive (no phone).
    Local(String),
    /// A TetherFS server on 127.0.0.1:<port> (the loopback fake phone in tests).
    Loopback(u16),
}

pub struct MountArgs {
    pub source: Source,
    pub letter: char,
    pub name: Option<String>,
    pub no_preload: bool,
    pub io: IoShape,
    pub lanes: usize,
}

/// EcoQoS and timer coalescing off, shared with the other features.
fn throttling_off() -> tetherly_windows::process::Shared {
    tetherly_windows::process::throttling_guard().0
}

const STAGE_NAMES: [&str; 4] = ["first byte", "read wait", "device read", "device write"];

/// None when the drive was idle that second.
pub fn latency_event(stages: &[crate::volume::TfvStage]) -> Option<String> {
    use std::fmt::Write as _;
    let mut parts = Vec::new();
    for s in stages {
        let Some(name) = STAGE_NAMES.get(s.kind as usize) else { continue };
        let mut one = format!("{{\"name\":\"{name}\",\"p50_us\":{},\"p99_us\":{},\"max_us\":{},\"n\":{}", s.p50_us, s.p99_us, s.max_us, s.n);
        if s.kind >= crate::volume::STAGE_DEVICE_READ {
            let mbs = if s.busy_us > 0 { s.bytes as f64 / s.busy_us as f64 } else { 0.0 };
            let _ = write!(one, ",\"bytes\":{},\"busy_us\":{},\"mbs\":{:.1}", s.bytes, s.busy_us, mbs);
        }
        one.push('}');
        parts.push(one);
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!("{{\"feature\":\"files\",\"stages\":[{}]}}", parts.join(",")))
}

/// Set by `unmount --letter X`. Already existing means that letter is mounted elsewhere.
struct StopEvent(HANDLE);

impl StopEvent {
    fn create(letter: char) -> Result<Self, ()> {
        let h = unsafe { CreateEventW(None, true, false, &HSTRING::from(stop_event_name(letter))) }.map_err(|_| ())?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(h);
            }
            return Err(());
        }
        Ok(Self(h))
    }
    fn signaled(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// (drive lanes, crawl lanes, phone watch connection)
type Lanes = (Arc<dyn FsBackend>, Option<Arc<dyn FsBackend>>, Option<UsbmuxFsBackend>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Meta,
    Data,
    CrawlMeta,
    CrawlData,
}

/// Requests and metadata on interactive lanes, file data on bulk ones; one pool alone when
/// the other side has no lane up.
fn split_pool(meta: Vec<Box<dyn FsBackend>>, data: Vec<Box<dyn FsBackend>>) -> Option<Arc<dyn FsBackend>> {
    match (meta.is_empty(), data.is_empty()) {
        (true, true) => None,
        (false, true) => Some(Arc::new(PooledBackend::new(meta))),
        (true, false) => Some(Arc::new(PooledBackend::new(data))),
        (false, false) => Some(Arc::new(SplitBackend::new(Box::new(PooledBackend::new(meta)), Box::new(PooledBackend::new(data))))),
    }
}

/// True once nothing is writing; false after `limit`. Reads are not waited for.
fn wait_writes(b: &dyn FsBackend, limit: Duration) -> bool {
    let t = Instant::now();
    while b.writing() {
        if t.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

pub fn run_mount(a: MountArgs, ctx: &Ctx) -> i32 {
    let name = a.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "Tether".into());
    let account = folders::sanitize_for_path(&name);
    let cache_dir = windows_join(&folders::cache_root(), &account);
    let cache_file = windows_join(&cache_dir, "tree.bin");
    folders::ensure_directory(&cache_dir);
    folders::ensure_directory(&folders::log_dir());

    let Ok(stop_event) = StopEvent::create(a.letter) else {
        ctx.out(&format!("a tether drive is already mounted at {}:", a.letter));
        return 1;
    };

    let dll = match VolumeDll::load() {
        Ok(d) => d,
        Err(e) => {
            ctx.out(&e);
            return 1;
        }
    };
    if let Err(e) = crate::bootstrap::ensure_winfsp_installed(&dll, &crate::bootstrap::default_msi_path(), crate::bootstrap::BUNDLED_MSI_SHA256) {
        ctx.out(&e);
        return 1;
    }
    // the loopback test source must not touch the shell
    if !matches!(a.source, Source::Loopback(_)) {
        let _ = crate::cfapi_cleanup::unregister_sync_root(&account);
    }

    let _throttling = throttling_off();
    crate::backend::usbmux_fs::set_paced_lanes(a.io.paced_lanes);
    let stop = ctx.stop.clone();
    // set by either stop; nothing is resent after it
    let stopping = Arc::new(AtomicBool::new(false));
    let st = stopping.clone();
    let cancel: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || stop.is_stopped() || st.load(Ordering::SeqCst));
    let lane = |t: Box<dyn Transport>| UsbmuxFsBackend::new(t, name.clone()).with_cancel(cancel.clone());
    let (backend, sweep, watch_lane): Lanes = match &a.source {
        Source::Local(dir) => (Arc::new(LocalFsBackend::new(dir)), None, None),
        Source::Phone | Source::Loopback(_) => {
            let make = |p: channel::Priority| -> Box<dyn Transport> {
                match &a.source {
                    Source::Loopback(port) => Box::new(LoopbackTcpTransport::new(*port)),
                    _ => Box::new(LinkTransport::new(p)),
                }
            };
            // the first connection says whether the phone is there; the rest dial in parallel
            let data_lanes = if a.lanes > 0 { a.lanes } else { a.io.read_depth.max(a.io.write_depth) as usize + 1 }.clamp(1, 17);
            const META_LANES: usize = 2;
            const CRAWL_LANES: usize = 2;
            let first = lane(make(channel::Priority::Interactive));
            // through the link: wait for a path instead of exiting, so a switch during start is no restart
            let waits = matches!(a.source, Source::Phone);
            if waits {
                ctx.stop.on_stop(crate::transport::link_changed);
            }
            let mut epoch = crate::transport::link_epoch();
            let mut said = false;
            while first.connect().is_err() {
                let why = match first.failure() {
                    "" => "no answer",
                    w => w,
                };
                if !waits {
                    ctx.out(&format!("could not reach Files on the phone: {why}. keep Tether Files open on the phone"));
                    return 1;
                }
                if !said {
                    ctx.out(&format!("could not reach Files on the phone: {why}. waiting for the phone"));
                    said = true;
                }
                epoch = crate::transport::wait_link_change(epoch, Duration::from_secs(5));
                if ctx.stop.is_stopped() {
                    return 0;
                }
            }
            let mut plan = vec![Role::Meta; META_LANES - 1];
            plan.extend(std::iter::repeat_n(Role::Data, data_lanes));
            plan.extend(std::iter::repeat_n(Role::CrawlMeta, CRAWL_LANES));
            plan.extend(std::iter::repeat_n(Role::CrawlData, CRAWL_LANES));
            let more: Vec<UsbmuxFsBackend> = plan
                .iter()
                .map(|r| {
                    let bulk = matches!(r, Role::Data | Role::CrawlData);
                    lane(make(if bulk { channel::Priority::Bulk } else { channel::Priority::Interactive }))
                })
                .collect();
            let up: Vec<bool> = std::thread::scope(|sc| {
                let hs: Vec<_> = more.iter().map(|b| sc.spawn(move || b.connect().is_ok())).collect();
                hs.into_iter().map(|h| h.join().unwrap_or(false)).collect()
            });
            let (mut meta, mut data, mut crawl_meta, mut crawl_data): (Vec<Box<dyn FsBackend>>, Vec<Box<dyn FsBackend>>, Vec<Box<dyn FsBackend>>, Vec<Box<dyn FsBackend>>) =
                (vec![Box::new(first)], Vec::new(), Vec::new(), Vec::new());
            let dialled = up.iter().filter(|u| **u).count();
            // a lane that missed the link at start dials on its first request, so a switch
            // during the mount costs no lanes for good
            for (b, r) in more.into_iter().zip(plan) {
                match r {
                    Role::Meta => meta.push(Box::new(b)),
                    Role::Data => data.push(Box::new(b)),
                    Role::CrawlMeta => crawl_meta.push(Box::new(b)),
                    Role::CrawlData => crawl_data.push(Box::new(b)),
                }
            }
            logf!(
                "mount: {} interactive connection(s) and {} for data, crawl {} and {} for data; {} of {} up now",
                meta.len(),
                data.len(),
                crawl_meta.len(),
                crawl_data.len(),
                dialled + 1,
                meta.len() + data.len() + crawl_meta.len() + crawl_data.len()
            );
            // a big folder may take the phone a while
            let sweep = split_pool(crawl_meta, crawl_data);
            if let Some(s) = &sweep {
                s.set_request_timeout_ms(120000);
            }
            // dialled by the watch thread
            let watch_lane = a.io.phone_watch.then(|| lane(make(channel::Priority::Interactive)));
            let drive = split_pool(meta, data).expect("the first lane is up");
            (drive, sweep, watch_lane)
        }
    };
    let shell_letter = (!matches!(a.source, Source::Loopback(_))).then_some(a.letter);

    let gate = PriorityGate::new();
    let roles = VolumeRoles {
        interactive: Arc::new(PriorityBackend::new(backend.clone(), gate.clone(), Priority::UserRead)),
        changes: Some(Arc::new(PriorityBackend::new(backend.clone(), gate.clone(), Priority::DeviceChange))),
        sweep: sweep.as_ref().map(|s| Arc::new(PriorityBackend::new(s.clone(), gate.clone(), Priority::Background)) as Arc<dyn FsBackend>),
        slow_read: sweep.as_ref().map(|s| Arc::new(PriorityBackend::new(s.clone(), gate.clone(), Priority::UserRead)) as Arc<dyn FsBackend>),
    };
    let rc = (|| {
        let volume = match Volume::create(&dll, roles, &cache_file, &name, a.io) {
            Ok(v) => v,
            Err(e) => {
                ctx.out(&e);
                return 1;
            }
        };
        let bg = tetherly_windows::cpu::plan().cpus(tetherly_windows::cpu::Role::FileCrawl);
        if a.io.background_cpus && !volume.set_background(bg, true) {
            logf!("mount: the volume DLL is older than ABI 3; background threads keep their defaults");
        }
        if !a.no_preload {
            ctx.out("loading the top folders...");
            let started = Instant::now();
            let mut last = (0, 0);
            let r = volume.preload(|d, i| last = (d, i));
            ctx.out(&format!("  {} folders, {} items", last.0, last.1));
            if r.ok {
                ctx.out(&format!(
                    "ready in {:.1}s: root and {} top folders; the rest loads in the background, opened folders first",
                    started.elapsed().as_secs_f64(),
                    if r.complete { "all" } else { "most" }
                ));
            } else {
                ctx.out(
                    "the phone did not answer. keep Tether Files open on the phone with the screen unlocked; folders load as they are opened once it responds",
                );
            }
        }
        if ctx.stop.is_stopped() {
            return 0;
        }
        if let Err(e) = volume.mount(a.letter) {
            ctx.out(&e);
            logf!("mount failed: {e}");
            return 1;
        }
        ctx.out(&format!("mounted {0}: (close with ctrl+c, or run: files-windows unmount --letter {0})", a.letter));
        ctx.ready(&format!("{}:", a.letter));
        let (dev_tx, dev_rx) = std::sync::mpsc::channel::<crate::device::Msg>();
        let mut asked = None;
        let (mut idle, mut begun, mut gone_ms, mut steps) = (true, false, 0, String::new());
        std::thread::scope(|sc| {
            if let (Some(n), Some(w)) = (volume.notifier(), watch_lane.as_ref()) {
                let stop = &*stopping;
                let _ = std::thread::Builder::new().name("phone-watch".into()).spawn_scoped(sc, move || crate::watch::run(w, n, stop));
            }
            // an ABI 3 DLL asks for the device info itself
            if let Some(sink) = volume.device_sink() {
                let app = &*backend;
                let _ = std::thread::Builder::new()
                    .name("device-info".into())
                    .spawn_scoped(sc, move || crate::device::run(app, sink, &dev_rx, shell_letter));
            }
            let mut last_stats = Instant::now();
            loop {
                if ctx.stop.wait(Duration::from_millis(50)) {
                    break;
                }
                if stop_event.signaled() {
                    logf!("unmount requested");
                    break;
                }
                if last_stats.elapsed() >= Duration::from_secs(1) {
                    last_stats = Instant::now();
                    if let Some(json) = latency_event(&volume.take_stats()) {
                        ctx.event(logging::latency::KIND, &json);
                    }
                }
            }
            asked = Some(Instant::now());
            // nothing that waits on the phone may hold the stop
            stopping.store(true, Ordering::SeqCst);
            let _ = dev_tx.send(crate::device::Msg::Stop);
            if let Some(w) = watch_lane.as_ref() {
                w.abort();
            }
            gate.open_all();
            ctx.out("unmounting");
            // order matters: crawl lanes are cut only after its threads are told to stop,
            // else a failing crawl ends its pass and saves a partial tree
            let t0 = Instant::now();
            if volume.stop_background()
                && let Some(s) = sweep.as_ref()
            {
                s.abort();
            }
            let told = t0.elapsed().as_millis();
            idle = wait_writes(&*backend, Duration::from_millis(250));
            let waited = t0.elapsed().as_millis();
            backend.abort();
            begun = volume.unmount_begin();
            gone_ms = asked.map(|t| t.elapsed().as_millis()).unwrap_or(0);
            steps = format!(
                "; threads told after {} ms, writes done after {} ms",
                told + asked.map(|t| (t0 - t).as_millis()).unwrap_or(0),
                waited + asked.map(|t| (t0 - t).as_millis()).unwrap_or(0)
            );
        });
        let asked = asked.unwrap_or_else(Instant::now);
        volume.unmount();
        logf!(
            "unmount: {} after {gone_ms} ms, done after {} ms{steps}{}",
            if begun { "drive gone" } else { "stopped" },
            asked.elapsed().as_millis(),
            if idle { "" } else { " (a write still in flight was cut)" }
        );
        0
    })();
    // the DLL goes last, after the volume and its threads
    drop(backend);
    drop(sweep);
    drop(watch_lane);
    drop(dll);
    rc
}

pub fn unmount(letter: char) -> Result<String, String> {
    match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(stop_event_name(letter))) } {
        Ok(h) => {
            unsafe {
                let _ = SetEvent(h);
                let _ = CloseHandle(h);
            }
            Ok(format!("asked {letter}: to unmount"))
        }
        Err(_) => Err(format!("no tether drive is mounted at {letter}:")),
    }
}

/// One connection to the phone's Files through the data link.
fn phone_app(p: channel::Priority) -> UsbmuxFsBackend {
    UsbmuxFsBackend::new(Box::new(LinkTransport::new(p)), "iPhone")
}

fn not_reachable(b: &UsbmuxFsBackend) -> String {
    format!("app: not reachable ({})", if b.failure().is_empty() { "is Tether Files open?" } else { b.failure() })
}

#[derive(Clone, Debug, PartialEq)]
pub struct BenchRow {
    pub write: bool,
    pub kb: u32,
    pub connections: usize,
    pub mbs: f64,
    pub errors: bool,
}

impl BenchRow {
    pub fn line(&self) -> String {
        format!(
            "{} {:4} KB x {} conn: {:6.1} MB/s{}",
            if self.write { "write" } else { "read " },
            self.kb,
            self.connections,
            self.mbs,
            if self.errors { " (errors)" } else { "" }
        )
    }
}

/// The app serves the zero path from memory and drops sink writes, so no disk work is timed.
pub fn bench(mb: u64, read_path: &str, on_line: &mut dyn FnMut(&str)) -> Result<Vec<BenchRow>, String> {
    let total = mb << 20;
    let sink = "/.tether-bench/sink";
    let mut conns: Vec<Arc<UsbmuxFsBackend>> = Vec::new();
    for i in 0..6 {
        let b = phone_app(channel::Priority::Bulk);
        if b.connect().is_err() {
            if i == 0 {
                return Err(not_reachable(&b));
            }
            break;
        }
        conns.push(Arc::new(b));
    }
    on_line(&format!("{} connections open, {} MB per run", conns.len(), total >> 20));
    let mut rows = Vec::new();
    for write in [false, true] {
        for kb in [256u32, 1024, 2048, 4096] {
            for n in [1usize, 2, 3, 4, 6] {
                if n > conns.len() {
                    continue;
                }
                let req = (kb << 10) as u64;
                let next = Arc::new(AtomicU64::new(0));
                let moved = Arc::new(AtomicU64::new(0));
                let errors = Arc::new(AtomicU64::new(0));
                let t0 = Instant::now();
                let hs: Vec<_> = (0..n)
                    .map(|c| {
                        let (b, next, moved, errors) = (conns[c].clone(), next.clone(), moved.clone(), errors.clone());
                        let rp = read_path.to_string();
                        std::thread::spawn(move || {
                            let mut buf = vec![0u8; req as usize];
                            loop {
                                let at = next.fetch_add(req, Ordering::SeqCst);
                                if at >= total {
                                    break;
                                }
                                let got = if write {
                                    b.write_range(sink, at, &buf).map(|v| v as usize)
                                } else {
                                    b.read_range(&rp, at % (8 << 20), &mut buf)
                                };
                                match got {
                                    Ok(g) if g > 0 => {
                                        moved.fetch_add(g as u64, Ordering::SeqCst);
                                    }
                                    _ => {
                                        errors.fetch_add(1, Ordering::SeqCst);
                                        break;
                                    }
                                }
                            }
                        })
                    })
                    .collect();
                for h in hs {
                    if h.join().is_err() {
                        return Err("a bench thread panicked".into());
                    }
                }
                let secs = t0.elapsed().as_secs_f64();
                let row = BenchRow {
                    write,
                    kb,
                    connections: n,
                    mbs: if secs > 0.0 { moved.load(Ordering::SeqCst) as f64 / secs / 1048576.0 } else { 0.0 },
                    errors: errors.load(Ordering::SeqCst) > 0,
                };
                on_line(&row.line());
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

#[derive(Clone, Debug)]
pub struct DevInfo {
    /// The app's device info (what the drive shows).
    pub app: Result<DeviceInfo, String>,
}

pub fn devinfo() -> DevInfo {
    let app = phone_app(channel::Priority::Interactive);
    let info = if app.connect().is_err() {
        Err(not_reachable(&app))
    } else {
        app.device_info().ok_or_else(|| "app: no device info reply".to_string())
    };
    DevInfo { app: info }
}

pub fn ls(path: &str) -> Result<Vec<Entry>, String> {
    let app = phone_app(channel::Priority::Interactive);
    app.connect().map_err(|_| not_reachable(&app))?;
    app.enumerate(path).map_err(|e| format!("phone says: {e}"))
}

pub fn listing_lines(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| {
            format!(
                "{} {:10}  {}{}",
                if e.is_dir { "d" } else if e.is_symlink { "l" } else { "-" },
                e.size,
                e.name,
                if e.read_only { "  (read-only)" } else { "" }
            )
        })
        .collect()
}

pub fn write_text(b: &dyn FsBackend, path: &str, text: &str) -> Result<u64, String> {
    b.create_node(path, false).map_err(|e| format!("create: {e}"))?;
    b.write_range(path, 0, text.as_bytes()).map_err(|e| format!("wrote -1 bytes on the phone ({e})"))
}

pub fn write(path: &str, text: &str) -> Result<u64, String> {
    let app = phone_app(channel::Priority::Interactive);
    app.connect().map_err(|_| not_reachable(&app))?;
    write_text(&app, path, text)
}

pub fn unregister(name: &str) -> Result<String, String> {
    crate::cfapi_cleanup::unregister_sync_root(&folders::sanitize_for_path(name))
        .map(|()| format!("unregistered \"{name}\""))
        .map_err(|hr| format!("could not unregister, hr {:08x}", hr as u32))
}
