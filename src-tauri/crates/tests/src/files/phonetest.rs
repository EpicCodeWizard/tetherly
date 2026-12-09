//! The guided test of the drive with the real iPhone (was `files-windows phone-test`).
//! Lines go to `Options::lines` and questions to `Options::answers` when set, else to the
//! process console.
//! Preflight, then numbered steps that verify themselves; steps that mount or use
//! Wi-Fi ask first.

use windows_mic as windows;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use files_windows::backend::FsBackend;
use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
use files_windows::error::FsError;
use files_windows::folders;
use files_windows::path_util::{join_backend, windows_join};
use files_windows::transport::Transport;
use files_windows::transport::channel::{LinkTransport, Priority as LinkPriority};
use files_windows::transport::socket::LoopbackTcpTransport;

/// usbmuxd, for the preflight only: the drive itself talks through the data link.
mod usbmux {
    use std::time::Duration;
    use usb::plist::Layout;
    use usb::usbmux::{AMDS_PORT, Client, Ident, KeyOrder, Port};

    const CLIENT: Client = Client {
        port: Port::Fixed(AMDS_PORT),
        ident: Ident {
            prog_name: "tetherly-tests",
            client_version: "tetherly-tests-1.0",
            order: KeyOrder::TypeFirst,
            lib_version: Some(3),
            layout: Layout::Compact,
        },
        app: "Tetherly",
        conn_refused_hint: "ConnRefused",
        daemon: "usbmuxd",
        not_listening: |port| format!("nothing is listening on 127.0.0.1:{port}"),
        io_timeout: Some(Duration::from_millis(10000)),
        max_frame: 16 << 20,
    };

    pub fn usbmuxd_reachable() -> bool {
        CLIENT.probe()
    }

    /// None if usbmuxd is unreachable.
    pub fn usb_device_count() -> Option<usize> {
        CLIENT.list_devices().ok().map(|d| d.iter().filter(|x| x.is_usb()).count())
    }
}

/// This test process has its own data link: bring the cable transport up, as the app's
/// onboarding does.
fn link_up() -> Result<(), String> {
    let link = datalink::Link::global();
    link.runtime().block_on(datalink::setup::connect_wired()).map(|_| ())
}

pub const FEATURE: &str = "files-windows";
/// About 80 % of the low end of the recorded cable numbers (26 to 33 MB/s reads,
/// 18 to 19 MB/s writes).
pub const BENCH_READ_MIN_MBS: f64 = 20.0;
pub const BENCH_WRITE_MIN_MBS: f64 = 14.0;
/// Recorded Wi-Fi reads were 39 to 56 MB/s.
pub const WIFI_READ_MIN_MBS: f64 = 10.0;
const BENCH_MB: u64 = 32;
const COPY_MB: usize = 64;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub step: Option<u32>,
    pub from: Option<u32>,
    pub non_interactive: bool,
    pub json: bool,
    pub preflight_only: bool,
    /// Only the install checks; no usbmux, no phone.
    pub install_only: bool,
    /// Accept the steps that ask first.
    pub yes: bool,
    pub udid: String,
    pub letter: char,
    pub name: String,
    pub scratch: Option<String>,
    pub loopback_port: Option<u16>,
    pub report_dir: Option<String>,
    /// Where tetherfs_volume.dll and resources\icons are expected (default: exe dir).
    pub exe_dir: Option<PathBuf>,
    /// Gets every output line instead of stdout.
    pub lines: Option<LineSink>,
    /// Answers a question (the prompt text) instead of stdin; "y" accepts.
    pub answers: Option<AnswerFn>,
}

/// Where the tester's lines go.
#[derive(Clone)]
pub struct LineSink(pub Arc<dyn Fn(&str) + Send + Sync>);

/// The reply to a prompt, as a line typed at the console would be.
#[derive(Clone)]
pub struct AnswerFn(pub Arc<dyn Fn(&str) -> String + Send + Sync>);

impl std::fmt::Debug for LineSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LineSink")
    }
}

impl std::fmt::Debug for AnswerFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnswerFn")
    }
}

/// One output line (several if `s` has line breaks).
fn line(o: &Options, s: &str) {
    match &o.lines {
        Some(l) => {
            for part in s.split('\n') {
                (l.0)(part);
            }
        }
        None => println!("{s}"),
    }
}

fn read_answer(o: &Options, prompt: &str) -> String {
    match &o.answers {
        Some(a) => (a.0)(prompt),
        None => {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            line
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Result_ {
    Pass,
    Fail,
    Skip,
}

impl Result_ {
    fn as_str(&self) -> &'static str {
        match self {
            Result_::Pass => "PASS",
            Result_::Fail => "FAIL",
            Result_::Skip => "SKIP",
        }
    }
}

pub struct Outcome {
    pub result: Result_,
    pub detail: String,
    pub hint: String,
}

fn pass(d: impl Into<String>) -> Outcome {
    Outcome { result: Result_::Pass, detail: d.into(), hint: String::new() }
}
fn fail(d: impl Into<String>, hint: impl Into<String>) -> Outcome {
    Outcome { result: Result_::Fail, detail: d.into(), hint: hint.into() }
}
fn skip(why: impl Into<String>) -> Outcome {
    Outcome { result: Result_::Skip, detail: why.into(), hint: String::new() }
}

pub struct Record {
    pub step: u32,
    pub name: String,
    pub outcome: Outcome,
    pub numbers: Vec<(String, f64)>,
}

pub struct Check {
    pub name: &'static str,
    /// "install" checks are what Check setup reports.
    pub kind: &'static str,
    pub ok: bool,
    pub detail: String,
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn sha256(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn mbs(bytes: u64, d: Duration) -> f64 {
    let s = d.as_secs_f64();
    if s > 0.0 { bytes as f64 / s / 1048576.0 } else { 0.0 }
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let _ = getrandom::fill(&mut v);
    v
}

/// Shared with Check setup through `phone-test --preflight-only --json`.
pub fn preflight(o: &Options) -> Vec<Check> {
    let dir = o.exe_dir.clone().unwrap_or_else(files_windows::volume::exe_dir);
    let mut out = Vec::new();
    let dll_path = dir.join(files_windows::volume::DLL_NAME);
    let dll = files_windows::volume::VolumeDll::load_from(&dll_path);
    out.push(Check {
        name: "volume dll",
        kind: "install",
        ok: dll.is_ok(),
        detail: match &dll {
            Ok(_) => format!("{} loads", dll_path.display()),
            Err(e) => format!("{e}; rebuild or run Set up"),
        },
    });
    let winfsp = dll.as_ref().map(|d| d.winfsp_load()).unwrap_or(false);
    out.push(Check {
        name: "winfsp runtime",
        kind: "install",
        ok: winfsp,
        detail: if winfsp { "WinFsp is installed".into() } else { "WinFsp is missing; run Set up".into() },
    });
    let icons = std::fs::read_dir(dir.join("resources\\icons"))
        .map(|r| r.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "ico")).count())
        .unwrap_or(0);
    out.push(Check {
        name: "folder icons",
        kind: "install",
        ok: icons > 0,
        detail: if icons > 0 {
            format!("{icons} icons in resources\\icons")
        } else {
            "resources\\icons missing next to the exe; run Set up".into()
        },
    });
    if o.install_only {
        return out;
    }
    if o.loopback_port.is_some() {
        out.push(Check { name: "usbmux", kind: "phone", ok: true, detail: "loopback mode, not checked".into() });
    } else {
        let mux = usbmux::usbmuxd_reachable();
        out.push(Check {
            name: "usbmux",
            kind: "phone",
            ok: mux,
            detail: if mux {
                "Apple Mobile Device Service answers on 127.0.0.1:27015".into()
            } else {
                "Apple Mobile Device Service is not reachable; install Apple Devices (or iTunes) and start it".into()
            },
        });
        let n = usbmux::usb_device_count().unwrap_or(0);
        out.push(Check {
            name: "phone listed",
            kind: "phone",
            ok: n > 0,
            detail: match n {
                0 => "no phone over USB; plug it in, unlock it and tap Trust".into(),
                1 => "one phone over USB".into(),
                n => format!("{n} phones over USB; pass --udid to pick one"),
            },
        });
        let wsl = attached_to_wsl();
        out.push(Check {
            name: "not attached to WSL",
            kind: "phone",
            ok: wsl.is_none(),
            detail: match wsl {
                None => "the phone is on Windows".into(),
                Some(busid) => format!(
                    "the phone is attached to WSL (busid {busid}); hand it back to Windows (usbipd detach, unbind, replug)"
                ),
            },
        });
    }
    let linked = if o.loopback_port.is_some() { Ok(()) } else { link_up() };
    let app = app_backend(o);
    let up = linked.is_ok() && app.connect().is_ok();
    out.push(Check {
        name: "tether files app",
        kind: "phone",
        ok: up,
        detail: match (&linked, up) {
            (_, true) => "answers on the data link".into(),
            (Err(e), _) => format!("the data link did not come up ({e})"),
            _ => format!("{}; open Tether Files on the phone and keep it in front", app.failure()),
        },
    });
    out
}

/// Busid of an Apple device usbipd shows as attached to WSL.
fn attached_to_wsl() -> Option<String> {
    let out = Command::new("usbipd").arg("list").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.to_ascii_lowercase().contains("05ac:") && l.contains("Attached"))
        .and_then(|l| l.split_whitespace().next().map(str::to_string))
}

fn app_backend(o: &Options) -> UsbmuxFsBackend {
    let t: Box<dyn Transport> = match o.loopback_port {
        Some(p) => Box::new(LoopbackTcpTransport::new(p)),
        None => Box::new(LinkTransport::new(LinkPriority::Interactive)),
    };
    UsbmuxFsBackend::new(t, o.name.clone())
}

struct MountState {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    root: String,
    log_start: u64,
}

struct Ctx<'a> {
    o: &'a Options,
    app: Option<Arc<UsbmuxFsBackend>>,
    expected_name: Option<String>,
    expected_total: u64,
    known_file: Option<(String, u64)>,
    scratch: Option<String>,
    mount: Option<MountState>,
    numbers: Vec<(String, f64)>,
}

impl Drop for Ctx<'_> {
    fn drop(&mut self) {
        if let Some(m) = self.mount.take() {
            let _ = stop_mount(m, self.o);
        }
    }
}

impl Ctx<'_> {
    fn ask(&self, q: &str) -> bool {
        if self.o.yes {
            return true;
        }
        if self.o.non_interactive {
            return false;
        }
        let prompt = format!("{q} [y/N] ");
        say(self.o, &prompt);
        let line = read_answer(self.o, &prompt);
        matches!(line.trim(), "y" | "Y" | "yes")
    }

    fn app(&mut self) -> Result<Arc<UsbmuxFsBackend>, Outcome> {
        if let Some(a) = &self.app {
            return Ok(a.clone());
        }
        let a = app_backend(self.o);
        if a.connect().is_err() {
            return Err(fail("Tether Files did not answer", "open Tether Files on the phone and keep it in front"));
        }
        let a = Arc::new(a);
        self.app = Some(a.clone());
        Ok(a)
    }

    fn num(&mut self, k: &str, v: f64) {
        self.numbers.push((k.to_string(), (v * 100.0).round() / 100.0));
    }
}

fn say(o: &Options, s: &str) {
    if o.json {
        line(o, &format!("{{\"event\":\"message\",\"text\":{}}}", json_str(s)));
    } else if o.lines.is_some() {
        line(o, s);
    } else {
        print!("{s}");
        if !s.ends_with(' ') {
            println!();
        }
        let _ = std::io::stdout().flush();
    }
}

type StepFn = fn(&mut Ctx) -> Outcome;

pub const STEPS: &[(u32, &str, &str)] = &[
    (1, "Phone visible over usbmux", "checks that Apple Mobile Device Service lists the phone"),
    (2, "Tether Files answers on the data link", "connects to the app and asks for its device info"),
    (3, "Device name and storage", "the name and capacity the drive will show (the app's)"),
    (4, "List the root folder", "lists / straight from the phone"),
    (5, "Read a file twice", "reads the same file twice and compares the SHA256"),
    (6, "Write, read back, rename, delete", "makes a temp folder on the phone, checks every write op, removes it"),
    (7, "Link speed", "a short bench in the drive's own shape: 32 MB read as 1 MB x 6 connections, 32 MB written as 256 KB x 6"),
    (8, "Mount the drive", "mounts the phone as a drive letter and checks its label and size"),
    (9, "Copy 64 MB each way", "copies a file onto the drive and back, compares hashes, checks the io log lines"),
    (10, "Unmount cleanly", "stops the mount and checks the drive letter is gone"),
    (11, "Wi-Fi link", "is the data link's now (datalink crate); kept so step numbers stay"),
    (12, "Cable to Wi-Fi failover", "is the data link's now (datalink crate); kept so step numbers stay"),
];

fn step_fn(n: u32) -> StepFn {
    match n {
        1 => s1_usbmux,
        2 => s2_app,
        3 => s3_devinfo,
        4 => s4_list,
        5 => s5_read,
        6 => s6_write,
        7 => s7_bench,
        8 => s8_mount,
        9 => s9_copy,
        10 => s10_unmount,
        11 => s11_wifi,
        _ => s12_failover,
    }
}

fn s1_usbmux(c: &mut Ctx) -> Outcome {
    if c.o.loopback_port.is_some() {
        return skip("loopback mode");
    }
    if !usbmux::usbmuxd_reachable() {
        return fail("usbmuxd not reachable on 127.0.0.1:27015", "install Apple Devices (or iTunes) and start Apple Mobile Device Service");
    }
    match usbmux::usb_device_count() {
        Some(0) | None => fail("no phone listed", "plug in the phone, unlock it and tap Trust; check it is not attached to WSL"),
        Some(n) => {
            c.num("usb_devices", n as f64);
            pass(format!("{n} phone(s) over USB"))
        }
    }
}

fn s2_app(c: &mut Ctx) -> Outcome {
    let t = Instant::now();
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    match app.device_info() {
        Some(d) => {
            c.num("device_info_ms", t.elapsed().as_secs_f64() * 1000.0);
            if c.expected_name.is_none() {
                c.expected_name = Some(d.name.clone());
                c.expected_total = d.total_capacity;
            }
            pass(format!("the app answered as \"{}\"", d.name))
        }
        None => fail("no device info reply", "bring Tether Files to the front on the phone"),
    }
}

fn s3_devinfo(c: &mut Ctx) -> Outcome {
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    let Some(d) = app.device_info() else {
        return fail("the app sent no device info", "bring Tether Files to the front on the phone");
    };
    c.expected_name = Some(d.name.clone());
    c.expected_total = d.total_capacity;
    if d.total_capacity == 0 {
        return fail(format!("\"{}\" but no capacity from the app", d.name), "update Tether Files on the phone");
    }
    c.num("total_gb", d.total_capacity as f64 / 1e9);
    c.num("free_gb", d.free_capacity as f64 / 1e9);
    pass(format!(
        "\"{}\", {:.2} GB total, {:.2} GB free",
        d.name,
        d.total_capacity as f64 / 1e9,
        d.free_capacity as f64 / 1e9
    ))
}

fn s4_list(c: &mut Ctx) -> Outcome {
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    let t = Instant::now();
    match app.enumerate("/") {
        Ok(e) if !e.is_empty() => {
            c.num("root_entries", e.len() as f64);
            c.num("list_ms", t.elapsed().as_secs_f64() * 1000.0);
            pass(format!("{} entries in /", e.len()))
        }
        Ok(_) => fail("the root is empty", "update Tether Files on the phone"),
        Err(e) => fail(format!("listing failed: {e}"), "keep Tether Files open on the phone"),
    }
}

/// Read-only zeros from memory, up to 8 MB per request; never listed, stat fails.
const BENCH_ZERO: &str = "/.tether-bench/zero";
const BENCH_ZERO_SIZE: u64 = 8 << 20;

fn readable(app: &dyn FsBackend, path: &str) -> bool {
    let mut b = vec![0u8; 4096];
    matches!(app.read_range(path, 0, &mut b), Ok(n) if n > 0)
}

/// The bench file (probed with a read), else the first non-empty file within two
/// levels that actually reads.
fn find_known_file(app: &UsbmuxFsBackend) -> Option<(String, u64)> {
    let mut b = vec![0u8; 4096];
    if matches!(app.read_range(BENCH_ZERO, 0, &mut b), Ok(4096)) {
        return Some((BENCH_ZERO.into(), BENCH_ZERO_SIZE));
    }
    let root = app.enumerate("/").ok()?;
    let mut dirs = Vec::new();
    for e in &root {
        let p = join_backend("/", &e.name);
        if !e.is_dir && !e.is_symlink && e.size > 0 && readable(app, &p) {
            return Some((p, e.size));
        }
        if e.is_dir && !e.is_symlink {
            dirs.push(p);
        }
    }
    for d in dirs.iter().take(20) {
        if let Ok(list) = app.enumerate(d) {
            for e in list.iter().filter(|e| !e.is_dir && !e.is_symlink && e.size > 0).take(5) {
                let p = join_backend(d, &e.name);
                if readable(app, &p) {
                    return Some((p, e.size));
                }
            }
        }
    }
    None
}

fn read_whole(app: &dyn FsBackend, path: &str, len: u64) -> Result<Vec<u8>, FsError> {
    let mut out = vec![0u8; len as usize];
    let mut at = 0usize;
    while at < out.len() {
        let end = (at + (1 << 20)).min(out.len());
        let n = app.read_range(path, at as u64, &mut out[at..end])?;
        if n == 0 {
            break;
        }
        at += n;
    }
    out.truncate(at);
    Ok(out)
}

fn s5_read(c: &mut Ctx) -> Outcome {
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    let Some((path, size)) = find_known_file(&app) else {
        return fail("no readable file found", "update Tether Files (it serves /.tether-bench/zero)");
    };
    let len = size.min(8 << 20);
    let t = Instant::now();
    let (a, b) = match (read_whole(&*app, &path, len), read_whole(&*app, &path, len)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return fail(format!("read of {path} failed: {e}"), "keep Tether Files open on the phone"),
    };
    c.num("read_mbs", mbs(a.len() as u64 * 2, t.elapsed()));
    c.known_file = Some((path.clone(), size));
    if a.len() as u64 != len {
        return fail(format!("{path}: got {} of {len} bytes", a.len()), "the phone returned a short file");
    }
    if sha256(&a) != sha256(&b) {
        return fail(format!("{path}: the two reads differ"), "the link corrupted data; try another cable");
    }
    pass(format!("{path}: {} bytes, sha256 {} both times", a.len(), &sha256(&a)[..16]))
}

/// Newer apps answer a stat of this with a link to a writable folder of their own.
const BENCH_SCRATCH: &str = "/.tether-bench/scratch";

/// Proven by creating a folder there. The read-only flag is not trusted: the app
/// reports POSIX writability, which the iOS sandbox overrides both ways.
fn find_scratch(c: &mut Ctx, app: &UsbmuxFsBackend, leaf: &str) -> Option<String> {
    if let Some(s) = &c.scratch {
        return Some(s.clone());
    }
    let mut cands: Vec<String> = c.o.scratch.iter().cloned().collect();
    if let Ok(e) = app.stat(BENCH_SCRATCH) {
        if !e.symlink_target.is_empty() {
            cands.push(e.symlink_target.clone());
        }
    }
    if let Ok(locs) = app.enumerate("/Tether-Locations") {
        cands.extend(locs.iter().filter(|e| e.is_symlink && !e.symlink_target.is_empty()).map(|e| e.symlink_target.clone()));
    }
    if let Ok(root) = app.enumerate("/") {
        cands.extend(root.iter().filter(|e| e.is_dir && !e.is_symlink).take(10).map(|e| join_backend("/", &e.name)));
    }
    for d in cands {
        let probe = join_backend(&d, leaf);
        if app.create_node(&probe, true).is_ok() {
            c.scratch = Some(d.clone());
            let _ = app.remove_node(&probe);
            return Some(d);
        }
    }
    None
}

fn s6_write(c: &mut Ctx) -> Outcome {
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    let leaf = format!("tetherly-phone-test-{}", timestamp());
    let Some(scratch) = find_scratch(c, &app, &leaf) else {
        // no writable folder at all is not a failed write
        return skip("the phone offers no writable folder (update Tether Files, or pass --scratch <phone folder>)");
    };
    let dir = join_backend(&scratch, &leaf);
    let a = join_backend(&dir, "a.bin");
    let b = join_backend(&dir, "b.bin");
    let data = random_bytes(1 << 20);
    let run = || -> Result<(), String> {
        app.create_node(&dir, true).map_err(|e| format!("create folder: {e}"))?;
        app.create_node(&a, false).map_err(|e| format!("create file: {e}"))?;
        for (i, chunk) in data.chunks(256 << 10).enumerate() {
            app.write_range(&a, (i * (256 << 10)) as u64, chunk).map_err(|e| format!("write: {e}"))?;
        }
        let back = read_whole(&*app, &a, data.len() as u64).map_err(|e| format!("read back: {e}"))?;
        if back != data {
            return Err("read back differs from what was written".into());
        }
        app.rename_node(&a, &b).map_err(|e| format!("rename: {e}"))?;
        if app.stat(&a) != Err(FsError::NotFound) || app.stat(&b).map(|e| e.size) != Ok(data.len() as u64) {
            return Err("rename not visible".into());
        }
        app.remove_node(&b).map_err(|e| format!("delete: {e}"))?;
        if app.stat(&b) != Err(FsError::NotFound) {
            return Err("delete not visible".into());
        }
        Ok(())
    };
    let r = run();
    let _ = app.remove_node(&a);
    let _ = app.remove_node(&b);
    let _ = app.remove_node(&dir);
    match r {
        Ok(()) => pass(format!("1 MB written, read back, renamed and deleted under {scratch}")),
        Err(e) => fail(e, "the phone refused a write; pick another folder with --scratch"),
    }
}

fn s7_bench(c: &mut Ctx) -> Outcome {
    let app = match c.app() {
        Ok(a) => a,
        Err(o) => return o,
    };
    let (read_path, read_size) = match c.known_file.clone().or_else(|| find_known_file(&app)) {
        Some(k) => k,
        None => return fail("no readable file on the phone", "update Tether Files (it serves /.tether-bench/zero)"),
    };
    // the app drops sink writes; in loopback mode a temp file stands in
    let leaf = format!("tetherly-bench-{}.bin", timestamp());
    let sink = if c.o.loopback_port.is_some() {
        match find_scratch(c, &app, &leaf) {
            Some(d) => join_backend(&d, &leaf),
            None => return fail("no writable folder for the sink", "pass --scratch"),
        }
    } else {
        "/.tether-bench/sink".to_string()
    };
    let lanes: Vec<Arc<UsbmuxFsBackend>> = (0..6)
        .filter_map(|_| {
            let b = app_backend(c.o);
            b.connect().is_ok().then(|| Arc::new(b))
        })
        .collect();
    if lanes.is_empty() {
        return fail("could not open bench connections", "keep Tether Files open");
    }
    let run = |write: bool| -> (f64, u64) {
        let total = BENCH_MB << 20;
        let req: u64 = if write { 256 << 10 } else { 1 << 20 };
        let next = Arc::new(AtomicU64::new(0));
        let moved = Arc::new(AtomicU64::new(0));
        let errors = Arc::new(AtomicU64::new(0));
        let t = Instant::now();
        let hs: Vec<_> = lanes
            .iter()
            .map(|b| {
                let (b, next, moved, errors, rp, sink) =
                    (b.clone(), next.clone(), moved.clone(), errors.clone(), read_path.clone(), sink.clone());
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; req as usize];
                    loop {
                        let at = next.fetch_add(req, Ordering::SeqCst);
                        if at >= total {
                            break;
                        }
                        let r = if write {
                            b.write_range(&sink, at, &buf).map(|v| v as usize)
                        } else {
                            let off = if read_size > req { at % (read_size - req + 1) } else { 0 };
                            b.read_range(&rp, off, &mut buf)
                        };
                        match r {
                            Ok(n) if n > 0 => {
                                moved.fetch_add(n as u64, Ordering::SeqCst);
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
        hs.into_iter().for_each(|h| {
            let _ = h.join();
        });
        (mbs(moved.load(Ordering::SeqCst), t.elapsed()), errors.load(Ordering::SeqCst))
    };
    let (r, re) = run(false);
    let (w, we) = run(true);
    if c.o.loopback_port.is_some() {
        let _ = app.remove_node(&sink);
    }
    c.num("bench_read_mbs", r);
    c.num("bench_write_mbs", w);
    let detail = format!("read {r:.1} MB/s, write {w:.1} MB/s (need {BENCH_READ_MIN_MBS} and {BENCH_WRITE_MIN_MBS})");
    if re + we > 0 {
        fail(format!("{detail}, {} request(s) failed", re + we), "keep the phone unlocked with Tether Files in front")
    } else if r < BENCH_READ_MIN_MBS || w < BENCH_WRITE_MIN_MBS {
        fail(detail, "try a USB port on the PC itself and a known good cable")
    } else {
        pass(detail)
    }
}

fn letter_in_use(l: char) -> bool {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    mask & (1 << (l.to_ascii_uppercase() as u32 - 'A' as u32)) != 0
}

fn volume_label_and_size(root: &str) -> Option<(String, u64)> {
    use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};
    use windows::core::HSTRING;
    let h = HSTRING::from(root);
    let mut label = [0u16; 261];
    unsafe { GetVolumeInformationW(&h, Some(&mut label), None, None, None, None) }.ok()?;
    let mut total = 0u64;
    unsafe { GetDiskFreeSpaceExW(&h, None, Some(&mut total), None) }.ok()?;
    let n = label.iter().position(|&c| c == 0).unwrap_or(0);
    Some((String::from_utf16_lossy(&label[..n]), total))
}

/// Never this process: touching a volume from the process that hosts it deadlocks.
/// The mount is a second tetherly.exe with the internal `--tool files-windows mount ..`
/// (`files_windows::child::mount_main`); outside tetherly.exe there is none.
fn mount_exe() -> Option<(PathBuf, Vec<String>)> {
    let me = std::env::current_exe().ok()?;
    if me.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("tetherly")) {
        return Some((me, vec!["--tool".into(), "files-windows".into()]));
    }
    None
}

fn log_path() -> String {
    windows_join(&folders::log_dir(), "tetherfs.log")
}

fn s8_mount(c: &mut Ctx) -> Outcome {
    if c.o.loopback_port.is_some() {
        return skip("loopback mode");
    }
    if c.mount.is_some() {
        return pass("already mounted");
    }
    let l = c.o.letter;
    if letter_in_use(l) {
        return fail(format!("{l}: is already in use"), "unmount it or pass --letter <free letter>");
    }
    let Some((exe, prefix)) = mount_exe() else {
        return skip("needs tetherly.exe (the test mount runs in its own process)");
    };
    if !c.ask(&format!("Mount the phone as {l}: now? It is unmounted again at the end.")) {
        return skip("not confirmed (this creates a drive)");
    }
    // a child process: hosting the volume in the process that touches it deadlocks
    c.app = None; // frees a lane for the mount
    let log_start = std::fs::metadata(log_path()).map(|m| m.len()).unwrap_or(0);
    let mut args = prefix;
    args.extend(["mount".to_string(), "--usb".into(), "--letter".into(), l.to_string(), "--name".into(), c.o.name.clone()]);
    let mut child = match Command::new(exe).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
        Ok(ch) => ch,
        Err(e) => return fail(format!("could not start the mount: {e}"), "rebuild files-windows"),
    };
    let stdin = child.stdin.take();
    let (tx, rx) = mpsc::channel::<String>();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let ready = format!("ready {l}:");
    let t = Instant::now();
    let mut last = String::new();
    let mut up = false;
    while t.elapsed() < Duration::from_secs(90) {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(line) if line.trim() == ready => {
                up = true;
                break;
            }
            Ok(line) => last = line,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => {}
        }
    }
    let root = format!("{l}:\\");
    c.mount = Some(MountState { child, stdin, root: root.clone(), log_start });
    if !up {
        return fail(format!("the mount did not come up: {last}"), "check tetherfs.log in %LOCALAPPDATA%\\Tether\\cache\\logs");
    }
    c.num("mount_s", t.elapsed().as_secs_f64());
    // label and sizes follow within a second or two (DeviceInfo, lockdownd, WinFsp's
    // 1 s volume info cache)
    const SETTLE: Duration = Duration::from_secs(5);
    let want = c.expected_name.clone().unwrap_or_default();
    let mut seen = (String::new(), 0u64);
    let t2 = Instant::now();
    loop {
        if let Some(v) = volume_label_and_size(&root) {
            seen = v;
            let size_ok = c.expected_total == 0 || seen.1.abs_diff(c.expected_total) * 100 <= c.expected_total;
            if (want.is_empty() || want.starts_with(&seen.0) || seen.0.starts_with(&want)) && !seen.0.is_empty() && size_ok {
                c.num("drive_total_gb", seen.1 as f64 / 1e9);
                c.num("label_after_s", t2.elapsed().as_secs_f64());
                return pass(format!(
                    "{l}: \"{}\", {:.2} GB, {:.1} s after the mount",
                    seen.0,
                    seen.1 as f64 / 1e9,
                    t2.elapsed().as_secs_f64()
                ));
            }
        }
        if t2.elapsed() >= SETTLE {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    fail(
        format!(
            "{l}: shows \"{}\" {:.2} GB {} s after the mount, expected \"{want}\" {:.2} GB",
            seen.0,
            seen.1 as f64 / 1e9,
            SETTLE.as_secs(),
            c.expected_total as f64 / 1e9
        ),
        "the size comes from the app and the name from lockdownd over the cable; look for \"device:\" lines in tetherfs.log",
    )
}

fn s9_copy(c: &mut Ctx) -> Outcome {
    let Some(root) = c.mount.as_ref().map(|m| m.root.clone()) else {
        return skip("the drive is not mounted (step 8)");
    };
    let Some(scratch) = c.o.scratch.clone().or_else(|| c.scratch.clone()) else {
        return skip("no writable phone folder known; run step 6 or pass --scratch");
    };
    let rel = files_windows::path_util::backend_to_windows_relative(&scratch);
    let name = format!("tetherly-copy-{}.bin", timestamp());
    let on_drive = PathBuf::from(windows_join(&windows_join(&root, &rel), &name));
    let tmp = std::env::temp_dir();
    let src = tmp.join(&name);
    let back = tmp.join(format!("{name}.back"));
    let data = random_bytes(COPY_MB << 20);
    if std::fs::write(&src, &data).is_err() {
        return fail("could not write the local test file", "check free space on C:");
    }
    let t = Instant::now();
    let up = std::fs::copy(&src, &on_drive);
    let up_s = t.elapsed();
    let t = Instant::now();
    let down = up.as_ref().ok().and_then(|_| std::fs::copy(&on_drive, &back).ok());
    let down_s = t.elapsed();
    let got = std::fs::read(&back).unwrap_or_default();
    let _ = std::fs::remove_file(&on_drive);
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&back);
    if let Err(e) = up {
        return fail(format!("copy onto the drive failed: {e}"), "pick a writable folder with --scratch");
    }
    if down.is_none() {
        return fail("copy back from the drive failed", "check tetherfs.log");
    }
    let (w, r) = (mbs((COPY_MB << 20) as u64, up_s), mbs((COPY_MB << 20) as u64, down_s));
    c.num("copy_write_mbs", w);
    c.num("copy_read_mbs", r);
    if sha256(&got) != sha256(&data) {
        return fail("the copy came back different", "data was corrupted; report it with tetherfs.log");
    }
    std::thread::sleep(Duration::from_millis(1500));
    let start = c.mount.as_ref().map(|m| m.log_start).unwrap_or(0);
    let mut log = String::new();
    if let Ok(mut f) = std::fs::File::open(log_path()) {
        use std::io::Seek;
        let _ = f.seek(std::io::SeekFrom::Start(start));
        let _ = f.read_to_string(&mut log);
    }
    let io_lines = log.lines().filter(|l| l.contains(" io ") && l.contains(&name)).count();
    c.num("io_lines", io_lines as f64);
    let detail = format!("64 MB onto the drive {w:.1} MB/s, back {r:.1} MB/s, hashes match, {io_lines} io line(s)");
    if io_lines == 0 { fail(detail, "no io lines in tetherfs.log for the test file") } else { pass(detail) }
}

/// Closing stdin is the stop signal; the unmount command and a kill are fallbacks.
fn stop_mount(mut m: MountState, o: &Options) -> Result<i32, String> {
    drop(m.stdin.take());
    let t = Instant::now();
    loop {
        if let Ok(Some(st)) = m.child.try_wait() {
            return Ok(st.code().unwrap_or(-1));
        }
        if t.elapsed() > Duration::from_secs(20) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // no I/O on the drive from this process
    let _ = files_windows::app::unmount(o.letter.to_ascii_uppercase());
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if let Ok(Some(st)) = m.child.try_wait() {
            return Err(format!("needed the unmount command (exit {})", st.code().unwrap_or(-1)));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = m.child.kill();
    let _ = m.child.wait();
    Err("the mount did not stop and was ended".into())
}

fn s10_unmount(c: &mut Ctx) -> Outcome {
    let Some(m) = c.mount.take() else {
        return skip("the drive is not mounted (step 8)");
    };
    let t = Instant::now();
    let r = stop_mount(m, c.o);
    c.num("unmount_s", t.elapsed().as_secs_f64());
    let gone = !letter_in_use(c.o.letter);
    match r {
        Ok(0) if gone => pass(format!("unmounted in {:.1} s, {}: is gone", t.elapsed().as_secs_f64(), c.o.letter)),
        Ok(code) => fail(format!("exit {code}, drive gone: {gone}"), "check tetherfs.log for the unmount"),
        Err(e) => fail(e, "a WinFsp volume may be wedged; reboot if the letter stays"),
    }
}

fn s11_wifi(c: &mut Ctx) -> Outcome {
    if c.o.loopback_port.is_some() {
        return skip("loopback mode");
    }
    skip("Wi-Fi is a data link transport now; the drive follows the link's choice")
}

fn s12_failover(c: &mut Ctx) -> Outcome {
    if c.o.loopback_port.is_some() {
        return skip("loopback mode");
    }
    skip("failover is the data link's now; the drive reopens its channels when the link moves")
}

fn write_report(o: &Options, records: &[Record], checks: &[Check]) -> Option<PathBuf> {
    let dir = o.report_dir.clone().map(PathBuf::from).unwrap_or_else(default_report_dir);
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{FEATURE}-{}.json", timestamp()));
    let mut s = format!("{{\n  \"feature\": {},\n  \"time\": {},\n  \"preflight\": [\n", json_str(FEATURE), json_str(&timestamp()));
    let cs: Vec<String> = checks
        .iter()
        .map(|c| format!("    {{\"check\": {}, \"kind\": {}, \"ok\": {}, \"detail\": {}}}", json_str(c.name), json_str(c.kind), c.ok, json_str(&c.detail)))
        .collect();
    s += &cs.join(",\n");
    s += "\n  ],\n  \"steps\": [\n";
    let rs: Vec<String> = records
        .iter()
        .map(|r| {
            let nums: Vec<String> = r.numbers.iter().map(|(k, v)| format!("{}: {v}", json_str(k))).collect();
            format!(
                "    {{\"step\": {}, \"name\": {}, \"result\": {}, \"detail\": {}, \"hint\": {}, \"numbers\": {{{}}}}}",
                r.step,
                json_str(&r.name),
                json_str(r.outcome.result.as_str()),
                json_str(&r.outcome.detail),
                json_str(&r.outcome.hint),
                nums.join(", ")
            )
        })
        .collect();
    s += &rs.join(",\n");
    s += "\n  ]\n}\n";
    std::fs::write(&path, s).ok()?;
    Some(path)
}

pub fn check_json(c: &Check) -> String {
    format!(
        "{{\"event\":\"check\",\"check\":{},\"kind\":{},\"ok\":{},\"detail\":{}}}",
        json_str(c.name),
        json_str(c.kind),
        c.ok,
        json_str(&c.detail)
    )
}

pub fn print_checks(o: &Options, checks: &[Check]) {
    for c in checks {
        if o.json {
            line(o, &check_json(c));
        } else {
            line(o, &format!("  {:<22} {:<7} {}", c.name, if c.ok { "ok" } else { "missing" }, c.detail));
        }
    }
}

/// Returns 0 only if nothing failed.
pub fn run(o: &Options) -> i32 {
    if !o.json {
        line(o, "TetherFS phone test. Keep the phone unlocked with Tether Files open.");
        line(o, "Preflight:");
    }
    let checks = preflight(o);
    print_checks(o, &checks);
    if o.preflight_only {
        return if checks.iter().all(|c| c.ok) { 0 } else { 1 };
    }
    let mut c = Ctx {
        o,
        app: None,
        expected_name: None,
        expected_total: 0,
        known_file: None,
        scratch: None,
        mount: None,
        numbers: Vec::new(),
    };
    let mut records = Vec::new();
    for &(n, name, what) in STEPS {
        if o.step.is_some_and(|s| s != n) || o.from.is_some_and(|f| n < f) {
            continue;
        }
        if !o.json {
            line(o, &format!("\nStep {n}: {name}. This {what}."));
        } else {
            line(o, &format!("{{\"event\":\"step\",\"step\":{n},\"name\":{}}}", json_str(name)));
        }
        c.numbers.clear();
        let outcome = step_fn(n)(&mut c);
        let rec = Record { step: n, name: name.to_string(), outcome, numbers: std::mem::take(&mut c.numbers) };
        if o.json {
            line(o, &format!(
                "{{\"event\":\"result\",\"step\":{n},\"result\":{},\"detail\":{},\"hint\":{}}}",
                json_str(rec.outcome.result.as_str()),
                json_str(&rec.outcome.detail),
                json_str(&rec.outcome.hint)
            ));
        } else {
            let hint = if rec.outcome.hint.is_empty() { String::new() } else { format!(" Hint: {}", rec.outcome.hint) };
            line(o, &format!("  {}: {}{hint}", rec.outcome.result.as_str(), rec.outcome.detail));
        }
        records.push(rec);
    }
    drop(c); // unmounts if a step left the drive mounted
    let failed = records.iter().filter(|r| r.outcome.result == Result_::Fail).count();
    let report = write_report(o, &records, &checks);
    if o.json {
        line(o, &format!(
            "{{\"event\":\"done\",\"failed\":{failed},\"report\":{}}}",
            json_str(&report.as_ref().map(|p| p.display().to_string()).unwrap_or_default())
        ));
    } else {
        line(o, "\nSummary:");
        for r in &records {
            line(o, &format!("  {:>2}  {:<34} {}", r.step, r.name, r.outcome.result.as_str()));
        }
        if let Some(p) = &report {
            line(o, &format!("Report: {}", p.display()));
        }
    }
    if failed == 0 { 0 } else { 1 }
}

pub fn default_report_dir() -> PathBuf {
    PathBuf::from(windows_join(&windows_join(&folders::local_app_data(), "Tetherly"), "phone-test"))
}
