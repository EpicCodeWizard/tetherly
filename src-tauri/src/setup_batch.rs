//! One administrator prompt for every one-time setup step.
//!
//! `tetherly.exe --tool-log <log> --tool setup-batch --result <json> <ids..>` runs, in one elevated
//! process, each id's `setup` in [`ORDER`]; a failed id does not stop the rest. The per-id results
//! go to `<json>` after every id, so a crash still leaves the earlier ones.
//!
//! At startup [`spawn_startup`] asks every feature with a setup (screen mirror and csmuxd
//! excepted: the mirror switches the driver on Start) and the link probe firewall step whether it
//! needs admin, and launches the batch once with exactly those ids. The Set up buttons call
//! [`launch`] with one id, so both take the same path.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tetherly_windows::{Ctx, Host as LogHost, Stream};

use crate::host::{self, Host, Row};

pub const VERB: &str = "setup-batch";
pub const RESULT_ARG: &str = "--result";
/// Not a feature: the link probe's firewall rules.
pub const LINKPROBE: &str = "linkprobe-firewall";
pub const EVENT: &str = "setup://batch";

/// Apple's service first (the others check it); the mirror's driver switch last, after Apple's
/// trust. Only a Set up button sends `screen-mirror`.
pub const ORDER: [&str; 9] = [
    "device-status",
    "files-windows",
    "clipboard",
    "camera",
    "microphone",
    "phone-calls",
    "airplay",
    LINKPROBE,
    "screen-mirror",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemResult {
    pub id: String,
    pub ok: bool,
    pub code: i32,
    /// The step's `RESULT` line without the prefix, else its last line.
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub results: Vec<ItemResult>,
}

/// Needs admin but cannot succeed yet; prompting for it at every start would be a loop.
#[derive(Debug, Clone, Serialize)]
pub struct Held {
    pub id: String,
    pub reason: String,
}

// ---- elevated side ----

/// Forwards to the tool log and keeps the `RESULT` line for the report.
struct Tee {
    inner: Arc<dyn LogHost>,
    result: Mutex<Option<String>>,
    last: Mutex<String>,
}

impl LogHost for Tee {
    fn log(&self, stream: Stream, line: &str) {
        if let Some(r) = line.strip_prefix("RESULT ") {
            *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.to_string());
        }
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = line.to_string();
        self.inner.log(stream, line);
    }

    fn ready(&self, _detail: &str) {}
}

fn run_one(id: &str, ctx: Ctx) -> i32 {
    if id == LINKPROBE {
        let sink = Box::new(move |l: &str| ctx.out(l));
        return tetherly_windows::setup::run_tool("linkprobe", "setup", &[], Some(sink), linkprobe::setup::install);
    }
    match crate::features::registry().into_iter().find(|f| f.spec().id == id) {
        Some(f) => f.tool(&["setup".to_string()], ctx).unwrap_or(2),
        None => 2,
    }
}

fn write_report(path: &Path, r: &Report) {
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(path, serde_json::to_vec(r).unwrap_or_default());
}

/// `--tool setup-batch [--result <json>] <ids..>`. Exit 0 all ok, 1 any failed, 2 bad arguments.
pub fn run_tool(args: &[String], log: Arc<dyn LogHost>) -> i32 {
    let mut result: Option<PathBuf> = None;
    let mut ids: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == RESULT_ARG {
            let Some(p) = it.next() else { return 2 };
            result = Some(PathBuf::from(p));
        } else {
            ids.push(a);
        }
    }
    if ids.is_empty() {
        log.log(Stream::Err, "setup-batch: no ids");
        return 2;
    }
    log.log(Stream::Out, &format!("tetherly setup-batch {}", ids.join(" ")));
    let mut report = Report::default();
    for id in ids.iter().filter(|i| !ORDER.contains(i)) {
        log.log(Stream::Err, &format!("setup-batch: no setup called {id}"));
        report.results.push(ItemResult { id: id.to_string(), ok: false, code: 2, message: "no such setup".into() });
    }
    for id in ORDER.iter().filter(|o| ids.contains(o)) {
        log.log(Stream::Out, &format!("=== {id}"));
        let tee = Arc::new(Tee { inner: log.clone(), result: Mutex::new(None), last: Mutex::new(String::new()) });
        let (ctx, _ctl) = Ctx::new(tee.clone());
        // one feature's panic must not cost the others their setup
        let code = catch_unwind(AssertUnwindSafe(|| run_one(id, ctx))).unwrap_or_else(|_| {
            log.log(Stream::Err, &format!("{id}: setup crashed"));
            1
        });
        let message = tee.result.lock().unwrap_or_else(|e| e.into_inner()).take().map(|r| {
            r.strip_prefix("failed: ").unwrap_or(&r).to_string()
        });
        let message = message.unwrap_or_else(|| tee.last.lock().unwrap_or_else(|e| e.into_inner()).clone());
        report.results.push(ItemResult { id: id.to_string(), ok: code == 0, code, message });
        if let Some(p) = &result {
            write_report(p, &report);
        }
    }
    if let Some(p) = &result {
        write_report(p, &report);
    }
    if report.results.iter().all(|r| r.ok) { 0 } else { 1 }
}

// ---- unelevated side ----

pub struct Launch {
    pub code: i32,
    /// The tail of the batch's log, for the row.
    pub text: String,
    pub report: Report,
}

/// One elevated batch at a time, so a Set up click during the startup batch waits for it
/// instead of stacking a second prompt.
static LAUNCH: Mutex<()> = Mutex::new(());

/// Runs the batch elevated (one prompt) and waits. `tag` names its log and result files:
/// `%LOCALAPPDATA%\Tetherly\logs\tool-setup-batch-<tag>.log` and `.json`.
pub fn launch(host: &Host, tag: &str, ids: &[&str]) -> Result<Launch, String> {
    let _one = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    let log = host::tool_log_path(VERB, tag);
    let result = log.with_extension("json");
    let _ = std::fs::remove_file(&result);
    let result_arg = result.display().to_string();
    let mut rest = vec![VERB, RESULT_ARG, &result_arg];
    rest.extend_from_slice(ids);
    let (code, text) = host.run_elevated_logged(&log, &rest)?;
    let report = std::fs::read(&result)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    Ok(Launch { code, text, report })
}

enum Need {
    No,
    Yes,
    Held(String),
}

/// The crate's own `needs_admin`, plus what its install needs first so a step that must fail is
/// not prompted for at every start.
fn need(id: &str) -> Need {
    let yes = |b: bool| if b { Need::Yes } else { Need::No };
    match id {
        "device-status" => yes(tetherly_ios::setup::needs_admin()),
        "files-windows" => {
            use files_windows::setup as s;
            if !s::needs_admin() {
                return Need::No;
            }
            match s::msi_path() {
                None => Need::Held(format!("the WinFsp installer {} is not next to the exe", s::MSI_NAME)),
                Some(p) => match s::verify_msi(&p) {
                    why if why.is_empty() => Need::Yes,
                    why => Need::Held(format!("not installing WinFsp: the installer {why}")),
                },
            }
        }
        // the wireless firewall rule is left out: clipboard runs on the data link
        "clipboard" => yes(clipboard_windows::setup::needs_admin(&Default::default())),
        "camera" => {
            let r = camera_windows::setup::check();
            let registered = ["pre:mf-registered", "pre:ds64-registered", "pre:ds86-registered"]
                .iter()
                .all(|i| r.is_ok(i));
            if registered {
                return Need::No;
            }
            match ["pre:windows", "pre:gpu", "pre:mf-dll", "pre:ds-dll"]
                .iter()
                .filter_map(|i| r.get(i))
                .find(|i| !i.ok)
            {
                Some(i) => Need::Held(format!("{}: {}", i.title, i.detail)),
                None => Need::Yes,
            }
        }
        "microphone" => {
            use microphone_windows::setup as s;
            if !s::needs_admin() {
                return Need::No;
            }
            // usbip-win2 is the user's to install; its check says where to get it
            if s::usbip_supported() && !s::check_usbip().0 {
                let o = s::require_usbip(&Default::default(), &tetherly_windows::setup::Log::new());
                return Need::Held(o.message().to_string());
            }
            if s::filter_sources().0.is_none() {
                return Need::Held("the DirectShow filter is not next to the exe".into());
            }
            Need::Yes
        }
        "phone-calls" => match phone_windows::setup::hands_free_devices(true) {
            Ok(v) => yes(v.iter().any(|d| !d.disabled)),
            Err(e) => Need::Held(e),
        },
        "airplay" => yes(airplay_windows::setup::needs_admin()),
        LINKPROBE => yes(linkprobe::setup::needs_admin()),
        _ => Need::No,
    }
}

/// Runs every startup check in parallel: some wait on a port or a GPU query.
pub fn startup_needs(host: &Host) -> (Vec<&'static str>, Vec<Held>) {
    let ids: Vec<&'static str> = ORDER
        .iter()
        .copied()
        .filter(|id| *id != "screen-mirror")
        .filter(|id| {
            *id == LINKPROBE
                || host.feature(id).is_some_and(|f| {
                    f.available()
                        && f.spec().rows().iter().any(|r| crate::compat::unavailable_reason(id, r.id).is_none())
                })
        })
        .collect();
    let needs: Vec<(&'static str, Need)> = std::thread::scope(|s| {
        let hs: Vec<_> = ids
            .iter()
            .map(|id| (*id, s.spawn(move || catch_unwind(|| need(id)).unwrap_or(Need::No))))
            .collect();
        hs.into_iter().map(|(id, h)| (id, h.join().unwrap_or(Need::No))).collect()
    });
    let mut yes = Vec::new();
    let mut held = Vec::new();
    for (id, n) in needs {
        match n {
            Need::Yes => yes.push(id),
            Need::Held(reason) => held.push(Held { id: id.to_string(), reason }),
            Need::No => {}
        }
    }
    (yes, held)
}

#[derive(Clone, Serialize)]
struct Payload {
    /// The batch ran (the prompt was accepted).
    launched: bool,
    declined: bool,
    error: Option<String>,
    results: Vec<ItemResult>,
    held: Vec<Held>,
    /// Fresh rows, so the window can refresh without asking.
    rows: Vec<Row>,
}

fn note(log: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{line}");
    }
    eprintln!("setup-batch: {line}");
}

/// In the background: checks, at most one prompt, then `setup://batch`. Saved rows whose feature
/// is in the batch start after it, the rest right away.
pub fn spawn_startup(app: AppHandle, host: Host, start_rows: Vec<String>) {
    let start = |host: &Host, rows: Vec<String>| {
        for row in rows {
            let host = host.clone();
            let _ = std::thread::Builder::new().name(format!("start-{row}")).spawn(move || {
                if let Err(e) = host.start(&row) {
                    eprintln!("{row}: {e}");
                }
            });
        }
    };
    let _ = std::thread::Builder::new().name("setup-batch".into()).spawn(move || {
        let (ids, held) = startup_needs(&host);
        let log = host::tool_log_path(VERB, "startup");
        for h in &held {
            eprintln!("setup-batch: {} not set up yet: {}", h.id, h.reason);
        }
        let (later, now): (Vec<String>, Vec<String>) = start_rows.into_iter().partition(|r| {
            host.status(r).is_ok_and(|s| ids.contains(&s.feature.as_str()))
        });
        start(&host, now);
        let mut payload = Payload { launched: false, declined: false, error: None, results: Vec::new(), held, rows: Vec::new() };
        if !ids.is_empty() {
            // a decline is retried at the next app start, never here
            match launch(&host, "startup", &ids) {
                Ok(l) => {
                    payload.launched = true;
                    payload.results = l.report.results;
                }
                Err(e) if e == host::DECLINED_MESSAGE => {
                    payload.declined = true;
                    note(&log, &format!("declined for {}; asking again at the next app start", ids.join(", ")));
                }
                Err(e) => {
                    note(&log, &format!("not run: {e}"));
                    payload.error = Some(e);
                }
            }
        }
        start(&host, later);
        payload.rows = host.rows();
        let _ = app.emit(EVENT, payload);
    });
}
