//! The suites that drive the real PC side of each cable service against the mock phone:
//! the data link, files, photos, contacts, clipboard, device status, the camera and microphone
//! streams, reconnect storms, shaped cables and contention.

use crate::rig::{echo, read_big, wait, wired_up, Load, Opts, Rig, T};
use crate::stat::Rec;
use clipboard_ios::core::{BoxFuture, BridgeContext, BridgeMode, CbResult, ClipContent, ClipItem, ClipRepresentation, ClipboardAdapter, TransportService};
use clipboard_ios::usbmux::wired::{WiredOptions, WiredService};
use datalink::Priority;
use files_ios::backend::FsBackend;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Where a suite is, on stderr: the last line before a crash says which step it was.
fn step(what: &str) {
    eprintln!("  step {what}");
}

fn us(d: Duration) -> u64 {
    d.as_micros() as u64
}

/// Thumbnail requests that miss the PC's cache: a different `modified` every time.
static SALT: AtomicI64 = AtomicI64::new(1);

fn salt() -> i64 {
    SALT.fetch_add(1, Ordering::Relaxed) + (std::process::id() as i64) * 100_000
}

// ---- data link ---------------------------------------------------------------------------

/// Right after the first bring-up the link measures its speed for about 5 s (2.5 s each way) and
/// fills the cable. This is what a feature that starts with the app sees meanwhile.
pub fn during_speed_test(rig: &Rig, rec: &Rec) {
    let s = "link";
    let l = rig.l;
    let testing = || l.status().transports.iter().any(|t| t.testing);
    if !wait(Duration::from_secs(3), testing) {
        rec.note("link: no speed test started within 3 s of the first bring-up");
        return;
    }
    let (mut open, mut rtt, mut e) = (Vec::new(), Vec::new(), 0u64);
    l.runtime().block_on(echo(l, 40, 64, &mut open, &mut rtt, &mut e));
    rec.us_all(s, "during the first speed test: channel open", &open);
    rec.us_all(s, "during the first speed test: echo round trip, 64 B", &rtt);
    if let Ok(b) = rig.files(Priority::Interactive) {
        for _ in 0..40 {
            let t = Instant::now();
            if b.stat("/hello.txt").is_ok() {
                rec.us(s, "during the first speed test: files stat", t.elapsed());
            }
        }
    }
    let p = photos_windows::api::Photos::global();
    for (id, md, _) in photo_ids(8) {
        if !testing() {
            break;
        }
        let t = Instant::now();
        if photos_ios::rt().block_on(p.thumb(id, Some(md.unwrap_or(0) + salt()), 256, vec![])).is_ok() {
            rec.us(s, "during the first speed test: thumbnail, not cached", t.elapsed());
        }
    }
    if testing() {
        if let Some((_, task, d)) = contacts_sync(rig, &rig.dir.join(format!("contacts-speedtest-{}", salt()))) {
            rec.us(s, "during the first speed test: contacts full sync", d);
            task.abort();
        }
    }
}

pub fn link(rig: &Rig, rec: &Rec, o: &Opts) {
    let l = rig.l;
    let rt = l.runtime();
    let (mut open, mut rtt, mut e) = (Vec::new(), Vec::new(), 0u64);
    // the first channel of the process: nothing is warm yet
    rt.block_on(echo(l, 1, 64, &mut open, &mut rtt, &mut e));
    rec.us_all("link", "cold: first channel open", &open);
    rec.us_all("link", "cold: first echo round trip", &rtt);
    let (mut open, mut rtt) = (Vec::new(), Vec::new());
    rt.block_on(echo(l, o.n(500), 64, &mut open, &mut rtt, &mut e));
    rec.us_all("link", "channel open, interactive (open to open_ok)", &open);
    rec.us_all("link", "echo round trip, 64 B", &rtt);
    let (mut open, mut rtt) = (Vec::new(), Vec::new());
    rt.block_on(echo(l, o.n(200), 4096, &mut open, &mut rtt, &mut e));
    rec.us_all("link", "echo round trip, 4 KiB", &rtt);
    for (p, name) in [(Priority::Realtime, "channel open, realtime (own stream)"), (Priority::Bulk, "channel open, bulk")] {
        let v: Vec<u64> = rt.block_on(async {
            let mut v = Vec::new();
            for _ in 0..o.n(200) {
                let t = Instant::now();
                match l.open_async("_probe", p).await {
                    Ok(_) => v.push(us(t.elapsed())),
                    Err(_) => e += 1,
                }
            }
            v
        });
        rec.us_all("link", name, &v);
    }
    // many channels at once on one carrier
    let k = 32;
    let per = o.n(50);
    let t = Instant::now();
    let all: Vec<u64> = rt.block_on(async {
        let mut js = tokio::task::JoinSet::new();
        for _ in 0..k {
            js.spawn(async move {
                let (mut open, mut rtt, mut e) = (Vec::new(), Vec::new(), 0u64);
                echo(l, per, 64, &mut open, &mut rtt, &mut e).await;
                rtt
            });
        }
        let mut v = Vec::new();
        while let Some(Ok(x)) = js.join_next().await {
            v.extend(x);
        }
        v
    });
    rec.rate("link", "echo, 32 channels at once", "ops/s", all.len() as f64 / t.elapsed().as_secs_f64());
    rec.us_all("link", "echo round trip among 32 channels at once", &all);
    rec.val("link", "failed opens or echoes", "count", e as f64);
}

// ---- files -------------------------------------------------------------------------------

pub fn files(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "files";
    // a new connection each time: connect, then the first request on it
    let mut first = None;
    for _ in 0..o.n(30) {
        let t = Instant::now();
        let Ok(b) = rig.files(Priority::Interactive) else { continue };
        rec.us(s, "cold: connect (new TetherFS connection)", t.elapsed());
        let t = Instant::now();
        if b.stat("/hello.txt").is_ok() {
            rec.us(s, "cold: first stat on a new connection", t.elapsed());
        }
        first.get_or_insert(b);
    }
    let Some(b) = first else {
        rec.note("files: no TetherFS connection");
        return;
    };
    for _ in 0..o.n(500) {
        let t = Instant::now();
        if b.stat("/hello.txt").is_ok() {
            rec.us(s, "stat round trip", t.elapsed());
        }
    }
    for _ in 0..o.n(60) {
        let t = Instant::now();
        if b.enumerate("/Many").is_ok() {
            rec.us(s, "listing of /Many", t.elapsed());
        }
    }
    let size = b.stat("/big.bin").map(|e| e.size).unwrap_or(0);
    if size == 0 {
        rec.note("files: no /big.bin on the mock (TETHERLY_MOCK_FILES_MB=0)");
        return;
    }
    // what Explorer does to a file it sniffs: a small read somewhere new
    let mut small = vec![0u8; 4096];
    for i in 0..o.n(200) as u64 {
        let at = (i * 1_048_583) % size.saturating_sub(4096).max(1);
        let t = Instant::now();
        if b.read_range("/big.bin", at, &mut small).is_ok() {
            rec.us(s, "first 4 KB of a file (one small read)", t.elapsed());
        }
    }
    for (kb, n) in [(64usize, 100), (1024, 40), (4096, 12)] {
        let mut buf = vec![0u8; kb << 10];
        let name = format!("read of {} in one request", if kb >= 1024 { format!("{} MB", kb >> 10) } else { format!("{kb} KB") });
        for i in 0..o.n(n) as u64 {
            let at = (i * (kb as u64) << 10) % size.saturating_sub((kb as u64) << 10).max(1);
            let t = Instant::now();
            if let Ok(k) = b.read_range("/big.bin", at, &mut buf) {
                rec.us(s, &name, t.elapsed());
                if kb >= 1024 {
                    rec.rate(s, &format!("{name}, speed"), "MB/s", k as f64 / t.elapsed().as_secs_f64() / 1e6);
                }
            }
        }
    }
    // a large transfer down, alone on the cable
    if let Ok(bulk) = rig.files(Priority::Bulk) {
        for _ in 0..o.n(3) {
            let mut e = 0;
            let t = Instant::now();
            let got = read_big(&bulk, size, 4 << 20, None, &mut e);
            rec.rate(s, &format!("large read, {} MB in 4 MB requests", size >> 20), "MB/s", got as f64 / t.elapsed().as_secs_f64() / 1e6);
            rec.val(s, "large read, failed requests", "count", e as f64);
        }
        for chunk in [1usize << 20, 256 << 10] {
            let mut e = 0;
            let t = Instant::now();
            let got = read_big(&bulk, size, chunk, None, &mut e);
            rec.rate(s, &format!("large read in {} KB requests", chunk >> 10), "MB/s", got as f64 / t.elapsed().as_secs_f64() / 1e6);
        }
        // a large transfer up
        let name = format!("/bench-up-{}.bin", std::process::id());
        let up = (size.min(32 << 20)) as usize;
        for chunk in [1usize << 20, 256 << 10] {
            let data = vec![0xA5u8; chunk];
            if bulk.create_node(&name, false).is_ok() {
                let t = Instant::now();
                let mut at = 0u64;
                let mut failed = 0;
                while (at as usize) < up && failed < 20 {
                    match bulk.write_range(&name, at, &data) {
                        Ok(k) if k > 0 => at += k,
                        _ => failed += 1,
                    }
                }
                rec.rate(s, &format!("large write, {} MB in {} KB requests", up >> 20, chunk >> 10), "MB/s", at as f64 / t.elapsed().as_secs_f64() / 1e6);
                let _ = bulk.remove_node(&name);
            }
        }
        // small requests while a copy keeps the cable busy
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let reader = std::thread::spawn(move || {
            let (mut moved, mut e) = (0u64, 0);
            let t = Instant::now();
            while !s2.load(Ordering::Relaxed) {
                moved += read_big(&bulk, size, 4 << 20, Some(&s2), &mut e);
            }
            moved as f64 / t.elapsed().as_secs_f64() / 1e6
        });
        std::thread::sleep(Duration::from_millis(200));
        for _ in 0..o.n(300) {
            let t = Instant::now();
            if b.stat("/hello.txt").is_ok() {
                rec.us(s, "stat round trip while a large read runs", t.elapsed());
            }
        }
        for i in 0..o.n(100) as u64 {
            let at = (i * 1_048_583) % size.saturating_sub(4096).max(1);
            let t = Instant::now();
            if b.read_range("/big.bin", at, &mut small).is_ok() {
                rec.us(s, "first 4 KB while a large read runs", t.elapsed());
            }
        }
        stop.store(true, Ordering::Relaxed);
        if let Ok(mbs) = reader.join() {
            rec.rate(s, "large read beside the small requests", "MB/s", mbs);
        }
    }
    // create, write, rename, delete: one small file each time
    for i in 0..o.n(60) {
        let name = format!("/bench-{}-{i}.txt", std::process::id());
        let t = Instant::now();
        let ok = b.create_node(&name, false).is_ok()
            && b.write_range(&name, 0, b"written over the mock cable").is_ok()
            && b.rename_node(&name, &format!("{name}.moved")).is_ok()
            && b.remove_node(&format!("{name}.moved")).is_ok();
        if ok {
            rec.us(s, "create, write, rename, delete a small file", t.elapsed());
        }
    }
}

// ---- photos ------------------------------------------------------------------------------

type PhotoEvents = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

fn photo_events() -> &'static PhotoEvents {
    static E: OnceLock<PhotoEvents> = OnceLock::new();
    E.get_or_init(|| {
        let ev: PhotoEvents = Arc::default();
        let e2 = ev.clone();
        photos_windows::api::Photos::global().set_sink(Arc::new(move |name, v| {
            let mut g = e2.lock().unwrap_or_else(|e| e.into_inner());
            g.push((name.to_string(), v));
            let extra = g.len().saturating_sub(4096);
            g.drain(..extra);
        }));
        ev
    })
}

fn photo_ids(n: u32) -> Vec<(String, Option<i64>, String)> {
    let p = photos_windows::api::Photos::global();
    let Ok(page) = photos_ios::rt().block_on(p.list(None, 0, n)) else { return Vec::new() };
    page["items"]
        .as_array()
        .map(|a| a.iter().filter_map(|i| Some((i["id"].as_str()?.to_string(), i["modified"].as_i64(), i["kind"].as_str().unwrap_or("").to_string()))).collect())
        .unwrap_or_default()
}

pub fn photos(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "photos";
    let p = photos_windows::api::Photos::global();
    let rt = photos_ios::rt();
    let events = photo_events();
    let t = Instant::now();
    if rt.block_on(p.albums()).is_err() {
        rec.note("photos: the albums request failed");
        return;
    }
    rec.us(s, "cold: first albums request (channel open and hello)", t.elapsed());
    for _ in 0..o.n(100) {
        let t = Instant::now();
        if rt.block_on(p.albums()).is_ok() {
            rec.us(s, "albums", t.elapsed());
        }
    }
    let total = rig.m.photos.len() as u32;
    for i in 0..o.n(60) as u32 {
        let t = Instant::now();
        if rt.block_on(p.list(None, 0, 200)).is_ok() {
            rec.us(s, "list, first page of 200", t.elapsed());
        }
        let off = (i * 200) % total.saturating_sub(200).max(1);
        let t = Instant::now();
        if rt.block_on(p.list(None, off, 200)).is_ok() {
            rec.us(s, "list, a page of 200 further in", t.elapsed());
        }
    }
    let ids = photo_ids(200);
    if ids.is_empty() {
        rec.note("photos: the list is empty");
        return;
    }
    for i in 0..o.n(150) {
        let (id, md, _) = ids[i % ids.len()].clone();
        let md = Some(md.unwrap_or(0) + salt());
        let t = Instant::now();
        if rt.block_on(p.thumb(id.clone(), md, 256, vec![])).is_ok() {
            rec.us(s, "thumbnail, not cached (request to bytes)", t.elapsed());
            let t = Instant::now();
            if rt.block_on(p.thumb(id, md, 256, vec![])).is_ok() {
                rec.us(s, "thumbnail, cached on the PC", t.elapsed());
            }
        }
    }
    // a screen of thumbnails asked for at once
    for _ in 0..o.n(3) {
        let batch = ids.clone();
        let t = Instant::now();
        let v: Vec<u64> = rt.block_on(async {
            let mut js = tokio::task::JoinSet::new();
            for (id, md, _) in batch {
                let md = Some(md.unwrap_or(0) + salt());
                js.spawn(async move {
                    let t = Instant::now();
                    p.thumb(id, md, 384, vec![]).await.map(|_| us(t.elapsed()))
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
        rec.ms(s, &format!("{} thumbnails asked at once, all done", ids.len()), t.elapsed());
        rec.us_all(s, "thumbnail among 200 at once (request to bytes)", &v);
    }
    for i in 0..o.n(60) {
        let t = Instant::now();
        if rt.block_on(p.info(ids[i % ids.len()].0.clone())).is_ok() {
            rec.us(s, "info", t.elapsed());
        }
    }
    // an original, saved to a folder
    let folder = rig.dir.join("photos-out");
    let pics: Vec<String> = ids.iter().filter(|i| i.2 == "photo").map(|i| i.0.clone()).collect();
    for i in 0..o.n(15).min(pics.len()) {
        let _ = std::fs::remove_dir_all(&folder);
        let t = Instant::now();
        let Ok(job) = photos_windows::jobs::download(vec![pics[i].clone()], photos_windows::jobs::DownloadOptions { folder: Some(folder.display().to_string()), ..Default::default() }) else { continue };
        let done = |st: &str| events.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(n, v)| n == "photos://progress" && v["job"] == job && v["state"] == st);
        if wait(T, || done("finished") || done("failed")) && done("finished") {
            rec.us(s, "download of one original (job start to finished)", t.elapsed());
        }
    }
}

// ---- contacts ----------------------------------------------------------------------------

fn contacts_sync(rig: &Rig, dir: &std::path::Path) -> Option<(Arc<contacts_windows::store::Store>, tokio::task::JoinHandle<()>, Duration)> {
    let _ = std::fs::remove_dir_all(dir);
    let store = Arc::new(contacts_windows::store::Store::open(dir));
    let n = rig.m.contacts.len();
    let t = Instant::now();
    let task = rig.l.runtime().spawn(contacts_windows::sync::run(store.clone(), Arc::new(|_l: &str| {})));
    if !wait(Duration::from_secs(60), || store.len() == n) {
        task.abort();
        return None;
    }
    Some((store, task, t.elapsed()))
}

pub fn contacts(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "contacts";
    let n = rig.m.contacts.len();
    let mut last = None;
    for i in 0..o.n(10) {
        let Some((store, task, d)) = contacts_sync(rig, &rig.dir.join(format!("contacts-{i}"))) else {
            rec.note("contacts: a full sync did not finish in 60 s");
            continue;
        };
        rec.us(s, &format!("full sync of {n} contacts (start to all in the store)"), d);
        if let Some((_, t)) = last.replace((store, task)) {
            let t: tokio::task::JoinHandle<()> = t;
            t.abort();
        }
    }
    let Some((store, task)) = last else { return };
    // thumbnails follow the list
    let t = Instant::now();
    if wait(T, || store.photo_token().g == rig.m.contacts.generation()) {
        rec.us(s, "contact photos synced after the list", t.elapsed());
    }
    // a change on the phone reaches the open channel
    for _ in 0..o.n(40) {
        let t = Instant::now();
        rig.m.contacts.add(5);
        let want = rig.m.contacts.len();
        if wait(T, || store.len() == want && store.token().g == rig.m.contacts.generation()) {
            rec.us(s, "live change on the phone to the store (5 added)", t.elapsed());
        }
    }
    // what the Phone window asks
    for _ in 0..o.n(200) {
        let t = Instant::now();
        std::hint::black_box(contacts_windows::api::list_in(&store, "", 0, 200));
        rec.us(s, "first page of 200 from the store", t.elapsed());
        let t = Instant::now();
        std::hint::black_box(contacts_windows::api::list_in(&store, "an", 0, 200));
        rec.us(s, "search \"an\", first page", t.elapsed());
        let t = Instant::now();
        std::hint::black_box(store.name_for_number("+15550100"));
        rec.us(s, "caller name for a number", t.elapsed());
    }
    task.abort();
}

// ---- clipboard ---------------------------------------------------------------------------

#[derive(Default)]
struct Mem(Mutex<ClipContent>);

impl ClipboardAdapter for Mem {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async move { Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()) })
    }
    fn write(&self, c: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = c;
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
        "BENCH".into()
    }
    fn token(&self) -> Option<String> {
        None
    }
    fn require_pairing_on_wired(&self) -> bool {
        false
    }
}

/// The real wired clipboard service over a clipboard held in memory: the bench never reads or
/// writes the Windows clipboard.
struct Clip {
    mem: Arc<Mem>,
    spill: std::path::PathBuf,
    _svc: Arc<WiredService>,
    ready: bool,
}

fn clip(rig: &Rig, rec: &Rec) -> &'static Clip {
    static C: OnceLock<Clip> = OnceLock::new();
    C.get_or_init(|| {
        let mem = Arc::new(Mem::default());
        let spill = rig.dir.join("clip-spill");
        let _ = std::fs::create_dir_all(&spill);
        let svc = Arc::new(WiredService::new(mem.clone(), Arc::new(Ctx), None, WiredOptions { spill_directory: Some(spill.clone()), ..Default::default() }));
        let t = Instant::now();
        let started = rig.l.runtime().block_on(svc.start()).is_ok();
        let ready = started && rig.m.runtime().block_on(rig.m.clipboard.wait_ready(T));
        if ready {
            rec.us("clipboard", "cold: service start to the held channel ready", t.elapsed());
        }
        Clip { mem, spill, _svc: svc, ready }
    })
}

fn blob(bytes: usize) -> ClipContent {
    let mut v = vec![0u8; bytes];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for b in v.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes("public.png", v, None, None, false))])
}

fn clip_text(rig: &Rig, rec: &Rec, suite: &str, prefix: &str, n: usize) {
    let c = clip(rig, rec);
    if !c.ready {
        return;
    }
    let mrt = rig.m.runtime();
    if !mrt.block_on(rig.m.clipboard.wait_ready(T)) {
        return;
    }
    let until = Instant::now() + BUDGET * 2;
    for i in 0..n {
        if Instant::now() > until {
            break;
        }
        if let Ok(d) = mrt.block_on(rig.m.clipboard.copy_text(&format!("bench line {i}"))) {
            rec.us(suite, &format!("{prefix}clipboard text, phone to PC (hello to ack)"), d);
        }
    }
    *c.mem.0.lock().unwrap_or_else(|e| e.into_inner()) =
        ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text("from the PC", clipboard_ios::core::uti::PLAIN_TEXT, false))]);
    let until = Instant::now() + BUDGET * 2;
    for _ in 0..n {
        if Instant::now() > until {
            break;
        }
        if let Ok((_, d)) = mrt.block_on(rig.m.clipboard.paste(&c.spill)) {
            rec.us(suite, &format!("{prefix}clipboard text, PC to phone (hello to last byte)"), d);
        }
    }
}

pub fn clipboard(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "clipboard";
    let c = clip(rig, rec);
    if !c.ready {
        rec.note("clipboard: the PC did not open the clipboard channel");
        return;
    }
    clip_text(rig, rec, s, "", o.n(300));
    let mrt = rig.m.runtime();
    for (bytes, name) in [(1_500_000usize, "1.5 MB picture"), (8_000_000, "8 MB picture")] {
        let content = blob(bytes);
        for _ in 0..o.n(20) {
            if let Ok(d) = mrt.block_on(rig.m.clipboard.copy(&content)) {
                rec.us(s, &format!("{name}, phone to PC"), d);
            }
        }
        *c.mem.0.lock().unwrap_or_else(|e| e.into_inner()) = content;
        for _ in 0..o.n(20) {
            if let Ok((_, d)) = mrt.block_on(rig.m.clipboard.paste(&c.spill)) {
                rec.us(s, &format!("{name}, PC to phone"), d);
            }
        }
    }
}

// ---- device status -----------------------------------------------------------------------

pub fn status(_rig: &Rig, rec: &Rec, o: &Opts) {
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return rec.note(format!("status: no runtime: {e}")),
    };
    for i in 0..o.n(30) {
        let cfg = tetherly_ios::Config { lockdown_mux: usb::usbmux::endpoint().to_string() };
        let t = Instant::now();
        let mut got = None;
        // the sleep needs the runtime's timer: made inside it
        let r = rt.block_on(async {
            tetherly_ios::watch(
                cfg,
                tetherly_ios::Logger::default(),
                |s| {
                    if s.name.is_some() && s.percent.is_some() && s.storage_total.is_some() {
                        got = Some(t.elapsed());
                        return false;
                    }
                    true
                },
                tokio::time::sleep(T),
            )
            .await
        });
        match (r, got) {
            (Ok(_), Some(d)) => rec.us("status", if i == 0 { "cold: first snapshot over lockdown (name, battery, storage)" } else { "start to a full snapshot over lockdown (TLS session, name, battery, storage)" }, d),
            (r, _) => rec.note(format!("status: no full snapshot: {r:?}")),
        }
    }
}

// ---- camera and microphone streams --------------------------------------------------------

pub fn media(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "media";
    let l = rig.l;
    let secs = 3.0 * o.scale.clamp(0.3, 5.0);
    l.runtime().block_on(async {
        for _ in 0..o.n(20) {
            let t = Instant::now();
            let Ok(mut side) = l.open_async("microphone", Priority::Interactive).await else { continue };
            let mut h = [0u8; 40];
            if side.read_exact(&mut h).await.is_err() {
                continue;
            }
            rec.us(s, "microphone: sideband open to Hello", t.elapsed());
            let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize + 4;
            let mut rest = vec![0u8; len.saturating_sub(40)];
            let _ = side.read_exact(&mut rest).await;
            let t = Instant::now();
            let Ok(mut audio) = l.open_async("microphone", Priority::Realtime).await else { continue };
            let mut p = vec![0u8; 64 + 480];
            if tokio::time::timeout(Duration::from_secs(5), audio.read_exact(&mut p)).await.is_ok() {
                rec.us(s, "microphone: audio channel open to the first packet", t.elapsed());
            }
        }
        // the clock ping on the sideband, and the audio packets' spacing (5 ms on the phone)
        if let Ok(mut side) = l.open_async("microphone", Priority::Interactive).await {
            let mut h = [0u8; 40];
            if side.read_exact(&mut h).await.is_ok() {
                let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize + 4;
                let mut rest = vec![0u8; len.saturating_sub(40)];
                let _ = side.read_exact(&mut rest).await;
                for i in 0..o.n(300) as u64 {
                    let mut ping = [0u8; 24];
                    ping[0..4].copy_from_slice(&20u32.to_le_bytes());
                    ping[4..6].copy_from_slice(&3u16.to_le_bytes());
                    ping[8..12].copy_from_slice(&9u32.to_le_bytes());
                    ping[16..24].copy_from_slice(&i.to_le_bytes());
                    let t = Instant::now();
                    let mut pong = [0u8; 40];
                    if side.write_all(&ping).await.is_ok() && tokio::time::timeout(Duration::from_secs(5), side.read_exact(&mut pong)).await.is_ok_and(|r| r.is_ok()) {
                        rec.us(s, "microphone: clock ping to pong", t.elapsed());
                    }
                }
            }
            if let Ok(mut audio) = l.open_async("microphone", Priority::Realtime).await {
                let mut p = vec![0u8; 64 + 480];
                let until = Instant::now() + Duration::from_secs_f64(secs);
                let mut last = None;
                while Instant::now() < until {
                    if !tokio::time::timeout(Duration::from_secs(2), audio.read_exact(&mut p)).await.is_ok_and(|r| r.is_ok()) {
                        break;
                    }
                    let now = Instant::now();
                    if let Some(prev) = last.replace(now) {
                        rec.us(s, "microphone: gap between audio packets (5 ms nominal)", now - prev);
                    }
                }
            }
        }
        if !rig.m.phone.names().iter().any(|n| n == "camera") {
            rec.note("media: the mock serves no camera (the repo's 1080p60 clip is missing)");
            return;
        }
        for _ in 0..o.n(10) {
            let t = Instant::now();
            let Ok(mut side) = l.open_async("camera", Priority::Interactive).await else { continue };
            let mut h = [0u8; 44];
            if side.read_exact(&mut h).await.is_err() {
                continue;
            }
            rec.us(s, "camera: sideband open to Hello", t.elapsed());
            let t = Instant::now();
            let Ok(mut video) = l.open_async("camera", Priority::Realtime).await else { continue };
            let mut v = vec![0u8; 256 * 1024];
            if tokio::time::timeout(Duration::from_secs(5), video.read(&mut v)).await.is_ok_and(|r| r.is_ok_and(|n| n > 0)) {
                rec.us(s, "camera: video channel open to the first byte", t.elapsed());
            }
        }
        if let (Ok(mut side), Ok(mut video)) = (l.open_async("camera", Priority::Interactive).await, l.open_async("camera", Priority::Realtime).await) {
            let mut h = [0u8; 44];
            let _ = side.read_exact(&mut h).await;
            let mut v = vec![0u8; 256 * 1024];
            let start = Instant::now();
            let until = start + Duration::from_secs_f64(secs);
            let (mut bytes, mut last) = (0u64, None);
            while Instant::now() < until {
                match tokio::time::timeout(Duration::from_secs(2), video.read(&mut v)).await {
                    Ok(Ok(n)) if n > 0 => {
                        bytes += n as u64;
                        let now = Instant::now();
                        if let Some(prev) = last.replace(now) {
                            rec.us(s, "camera: gap between video reads", now - prev);
                        }
                    }
                    _ => break,
                }
            }
            rec.rate(s, "camera: video stream received", "MB/s", bytes as f64 / start.elapsed().as_secs_f64() / 1e6);
        }
    });
}

// ---- reconnect storms --------------------------------------------------------------------

pub fn storm(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "storm";
    let (m, l) = (&rig.m, rig.l);
    let probe = || l.open("_probe", Priority::Interactive).is_ok();
    step("storm: replugs");
    for _ in 0..o.n(30) {
        let t = Instant::now();
        m.unplug();
        if !wait(T, || !wired_up(l)) {
            rec.note("storm: the link stayed up with the cable out");
            break;
        }
        rec.us(s, "unplug to the cable transport gone", t.elapsed());
        let t = Instant::now();
        m.plug();
        if !wait(Duration::from_secs(30), || wired_up(l)) {
            rec.note("storm: no reconnect after a replug in 30 s");
            break;
        }
        rec.us(s, "plug-in to the cable transport up", t.elapsed());
        if wait(T, probe) {
            rec.us(s, "plug-in to a channel open", t.elapsed());
        }
    }
    step("storm: carrier drops");
    for _ in 0..o.n(30) {
        let t = Instant::now();
        m.drop_carriers();
        std::thread::sleep(Duration::from_millis(5));
        if wait(Duration::from_secs(30), || wired_up(l) && probe()) {
            rec.us(s, "carrier dropped to a channel open again (repair)", t.elapsed());
        } else {
            rec.note("storm: no repair after a carrier drop in 30 s");
            break;
        }
    }
    step("storm: phone app closed and reopened");
    // the phone app closed and opened again
    for _ in 0..o.n(8) {
        m.set_app(false);
        if !wait(T, || !wired_up(l)) {
            break;
        }
        let t = Instant::now();
        m.set_app(true);
        l.hint(datalink::Hint::PhoneApp);
        if wait(Duration::from_secs(40), || wired_up(l) && probe()) {
            rec.us(s, "phone app reopened to a channel open", t.elapsed());
        } else {
            rec.note("storm: the link did not come back with the app open in 40 s");
            break;
        }
    }
    rig.settle();
    step("storm: flaps");
    // a cable that flaps ten times, 50 ms apart, then holds
    for _ in 0..o.n(5) {
        for _ in 0..10 {
            m.unplug();
            std::thread::sleep(Duration::from_millis(50));
            m.plug();
            std::thread::sleep(Duration::from_millis(50));
        }
        let t = Instant::now();
        if wait(Duration::from_secs(40), || wired_up(l) && probe()) {
            rec.us(s, "after 10 flaps: last plug-in to a channel open", t.elapsed());
        } else {
            rec.note("storm: the link did not settle after 10 flaps in 40 s");
            break;
        }
    }
    rig.settle();
    step("storm: files through a replug");
    // a feature through a replug: a files connection made before works again after
    if let Ok(b) = rig.files(Priority::Interactive) {
        for _ in 0..o.n(10) {
            m.unplug();
            let _ = wait(T, || !wired_up(l));
            let t = Instant::now();
            m.plug();
            if wait(Duration::from_secs(40), || b.stat("/hello.txt").is_ok() || (b.connect().is_ok() && b.stat("/hello.txt").is_ok())) {
                rec.us(s, "plug-in to files answering again", t.elapsed());
            }
        }
    }
    step("storm: knock rate");
    // how hard the PC knocks while the phone app is closed (connects per second at the mock)
    m.set_app(false);
    let _ = wait(T, || !wired_up(l));
    std::thread::sleep(Duration::from_millis(500));
    let a = m.stats.snapshot();
    let hold = Duration::from_secs_f64(5.0 * o.scale.clamp(0.4, 3.0));
    std::thread::sleep(hold);
    let b = m.stats.snapshot();
    rec.val(s, "usbmux connects per second while the phone app is closed", "ops/s", (b.connects - a.connects) as f64 / hold.as_secs_f64());
    rec.val(s, "usbmux requests per second while the phone app is closed", "ops/s", (b.usbmux_requests - a.usbmux_requests) as f64 / hold.as_secs_f64());
    rig.settle();
    let _ = wait(T, probe);
}

// ---- the same few cells under another cable or under load ---------------------------------

/// One cell of each service, short: what a shape or a load does to every area. Each cell stops
/// after `BUDGET`, so a cable or a load that makes requests take seconds still ends.
const BUDGET: Duration = Duration::from_secs(6);

fn mini(rig: &Rig, rec: &Rec, suite: &str, prefix: &str, o: &Opts) {
    let l = rig.l;
    let mut e = 0u64;
    let until = Instant::now() + BUDGET * 2;
    l.runtime().block_on(async {
        for _ in 0..o.n(150) {
            if Instant::now() > until {
                break;
            }
            let (mut open, mut rtt) = (Vec::new(), Vec::new());
            echo(l, 1, 64, &mut open, &mut rtt, &mut e).await;
            rec.us_all(suite, &format!("{prefix}channel open"), &open);
            rec.us_all(suite, &format!("{prefix}echo round trip, 64 B"), &rtt);
        }
    });
    if let Ok(b) = rig.files(Priority::Interactive) {
        let until = Instant::now() + BUDGET;
        for _ in 0..o.n(150) {
            if Instant::now() > until {
                break;
            }
            let t = Instant::now();
            match b.stat("/hello.txt") {
                Ok(_) => rec.us(suite, &format!("{prefix}files stat"), t.elapsed()),
                Err(_) => e += 1,
            }
        }
        let size = b.stat("/big.bin").map(|x| x.size).unwrap_or(0);
        let mut buf = vec![0u8; 256 << 10];
        let until = Instant::now() + BUDGET;
        if size > 0 {
            for i in 0..o.n(40) as u64 {
                if Instant::now() > until {
                    break;
                }
                let t = Instant::now();
                match b.read_range("/big.bin", (i << 18) % size.saturating_sub(256 << 10).max(1), &mut buf) {
                    Ok(k) if k > 0 => {
                        rec.us(suite, &format!("{prefix}files read of 256 KB"), t.elapsed());
                        rec.rate(suite, &format!("{prefix}files read of 256 KB, speed"), "MB/s", k as f64 / t.elapsed().as_secs_f64() / 1e6);
                    }
                    _ => e += 1,
                }
            }
        }
    } else {
        e += 1;
    }
    let p = photos_windows::api::Photos::global();
    let ids = photo_ids(60);
    let until = Instant::now() + BUDGET;
    for i in 0..o.n(40).min(ids.len().max(1)) {
        if Instant::now() > until {
            break;
        }
        let Some((id, md, _)) = ids.get(i % ids.len().max(1)).cloned() else { break };
        let t = Instant::now();
        match photos_ios::rt().block_on(p.thumb(id, Some(md.unwrap_or(0) + salt()), 256, vec![])) {
            Ok(_) => rec.us(suite, &format!("{prefix}thumbnail, not cached"), t.elapsed()),
            Err(_) => e += 1,
        }
    }
    // a folder of its own each time: one a stopped sync still holds open would come back full
    match contacts_sync(rig, &rig.dir.join(format!("contacts-mini-{}", salt()))) {
        Some((_, task, d)) => {
            rec.us(suite, &format!("{prefix}contacts full sync"), d);
            task.abort();
        }
        None => e += 1,
    }
    clip_text(rig, rec, suite, prefix, o.n(40));
    rec.val(suite, &format!("{prefix}failed requests"), "count", e as f64);
}

pub fn shaped(rig: &Rig, rec: &Rec, o: &Opts) {
    use mock_phone::Shape;
    let shapes: Vec<(&str, Shape)> = vec![
        ("ideal", Shape::default()),
        ("usb2", Shape::profile("usb2").unwrap_or_default()),
        ("usb3", Shape::profile("usb3").unwrap_or_default()),
        ("slow", Shape::profile("slow").unwrap_or_default()),
        // jitter far above the delay: order is kept, so late chunks hold the rest back
        ("jitter", Shape { latency_us: 1000, jitter_us: 5000, up_mbps: 280.0, down_mbps: 280.0, ..Default::default() }),
        // what a lossy USB path looks like from above TCP: stalls, no cuts
        ("lossy", Shape { latency_us: 250, jitter_us: 100, up_mbps: 280.0, down_mbps: 280.0, stall_prob: 0.02, stall_ms: 100, ..Default::default() }),
        ("flaky", Shape::profile("flaky").unwrap_or_default()),
    ];
    for (name, sh) in shapes {
        rig.reset_shape();
        rig.settle();
        rig.m.shaper.set(sh);
        std::thread::sleep(Duration::from_millis(100));
        step(&format!("shaped: {name}"));
        mini(rig, rec, "shaped", &format!("{name}: "), o);
    }
    rig.reset_shape();
    rig.settle();
}

pub fn contention(rig: &Rig, rec: &Rec, o: &Opts) {
    let s = "contention";
    rig.settle();
    if crate::rig::owner_mode() {
        rec.note("contention: the PC's owner was working, so the cpu load was 8 idle-priority workers for 120 s at most, not every core at normal priority");
    }
    for kind in ["none", "cpu", "bulk", "streams", "thumbs", "sync", "services", "all"] {
        rig.quiet();
        step(&format!("contention: load {kind}"));
        let load = Load::start(kind, rig);
        mini(rig, rec, s, &format!("load {kind}: "), o);
        drop(load);
    }
    // many requesters at once: 16 files connections, each a run of stats
    let k = 16;
    let per = o.n(100);
    let t = Instant::now();
    let hs: Vec<_> = (0..k)
        .map(|_| {
            let b = rig.files(Priority::Interactive);
            std::thread::spawn(move || {
                let Ok(b) = b else { return Vec::new() };
                (0..per)
                    .filter_map(|_| {
                        let t = Instant::now();
                        b.stat("/hello.txt").ok().map(|_| us(t.elapsed()))
                    })
                    .collect::<Vec<u64>>()
            })
        })
        .collect();
    let all: Vec<u64> = hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect();
    rec.rate(s, "files stats, 16 connections at once", "ops/s", all.len() as f64 / t.elapsed().as_secs_f64());
    rec.us_all(s, "files stat among 16 connections at once", &all);
    // 64 echo channels at once
    let l = rig.l;
    let per = o.n(40);
    let t = Instant::now();
    let all: Vec<u64> = l.runtime().block_on(async {
        let mut js = tokio::task::JoinSet::new();
        for _ in 0..64 {
            js.spawn(async move {
                let (mut open, mut rtt, mut e) = (Vec::new(), Vec::new(), 0u64);
                echo(l, per, 64, &mut open, &mut rtt, &mut e).await;
                rtt
            });
        }
        let mut v = Vec::new();
        while let Some(Ok(x)) = js.join_next().await {
            v.extend(x);
        }
        v
    });
    rec.rate(s, "echo, 64 channels at once", "ops/s", all.len() as f64 / t.elapsed().as_secs_f64());
    rec.us_all(s, "echo round trip among 64 channels at once", &all);
    // every service at once with every core busy, and the realtime stream beside it
    let load = Load::start("all", rig);
    l.runtime().block_on(async {
        let Ok(mut side) = l.open_async("microphone", Priority::Interactive).await else { return };
        let mut h = [0u8; 40];
        if side.read_exact(&mut h).await.is_err() {
            return;
        }
        let Ok(mut audio) = l.open_async("microphone", Priority::Realtime).await else { return };
        let mut p = vec![0u8; 64 + 480];
        let until = Instant::now() + Duration::from_secs_f64(3.0 * o.scale.clamp(0.3, 5.0));
        let mut last = None;
        while Instant::now() < until {
            if !tokio::time::timeout(Duration::from_secs(2), audio.read_exact(&mut p)).await.is_ok_and(|r| r.is_ok()) {
                break;
            }
            let now = Instant::now();
            if let Some(prev) = last.replace(now) {
                rec.us(s, "load all: gap between microphone packets (5 ms nominal)", now - prev);
            }
        }
    });
    drop(load);
}
