//! One administrator prompt for every one-time setup step.
//!
//! `tetherly.exe --tool-log <log> --tool setup-batch --result <json> <ids..>` runs, in one elevated
//! process, each id's `setup` in [`ORDER`]; a failed id does not stop the rest. The per-id results
//! go to `<json>` after every id, so a crash still leaves the earlier ones.
//!
//! At startup [`spawn_startup`] asks every feature with a setup and the link probe firewall step
//! whether it needs admin, and launches the batch once with exactly those ids. Screen mirror's
//! setup (the libusb0 driver) joins only when this PC uses Tetherly's own driver and the phone is
//! not on it yet; [`APPLE_DRIVER`] joins when the phone was left on libusb0 (a crash during wired
//! screen mirroring) without that choice (see `crate::wired`). The Set up buttons call
//! [`launch`] with one id, so both take the same path. The batch's prompt is the one that starts
//! the session's elevated helper (`crate::elevhelper`); later admin steps reuse it.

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
/// Not a feature: the phone back from libusb0 to Apple's driver (the screen mirror's restore).
pub const APPLE_DRIVER: &str = "apple-driver";
pub const EVENT: &str = "setup://batch";

/// The phone back on Apple's driver first, so the rest finds Apple's usbmux; the mirror's driver
/// switch (own driver only) last.
pub const ORDER: [&str; 10] = [
    APPLE_DRIVER,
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

// elevated side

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
    if id == APPLE_DRIVER {
        return match crate::features::registry().into_iter().find(|f| f.spec().id == "screen-mirror") {
            Some(f) => f.tool(&[crate::elevhelper::proto::DRIVER_UNINSTALL.to_string()], ctx).unwrap_or(2),
            None => 2,
        };
    }
    match crate::features::registry().into_iter().find(|f| f.spec().id == id) {
        Some(f) => f.tool(&["setup".to_string()], ctx).unwrap_or(2),
        None => 2,
    }
}

/// The installers' uninstall step (`windows/hooks.nsh`, `windows/fragment.wxs`), elevated.
pub const UNINSTALL_VERB: &str = "uninstall-all";

fn uninstall_one(id: &str, ctx: Ctx) -> i32 {
    if id == LINKPROBE {
        let sink = Box::new(move |l: &str| ctx.out(l));
        return tetherly_windows::setup::run_tool("linkprobe", "uninstall", &[], Some(sink), linkprobe::setup::uninstall);
    }
    // the phone back on Apple's driver is the same step in both directions
    if id == APPLE_DRIVER {
        return run_one(id, ctx);
    }
    match crate::features::registry().into_iter().find(|f| f.spec().id == id) {
        Some(f) => f.tool(&["uninstall".to_string()], ctx).unwrap_or(2),
        None => 2,
    }
}

/// `--tool uninstall-all`: every feature's uninstall in the reverse of [`ORDER`], so drivers,
/// virtual devices and firewall rules leave with the app. Each step runs even when one before it
/// failed. Exit 0 all ok, 1 any failed.
pub fn run_uninstall(log: Arc<dyn LogHost>) -> i32 {
    log.log(Stream::Out, "tetherly uninstall-all");
    let mut ok = true;
    for id in ORDER.iter().rev() {
        log.log(Stream::Out, &format!("=== {id}"));
        let (ctx, _ctl) = Ctx::new(log.clone());
        let code = catch_unwind(AssertUnwindSafe(|| uninstall_one(id, ctx))).unwrap_or_else(|_| {
            log.log(Stream::Err, &format!("{id}: uninstall crashed"));
            1
        });
        if code != 0 {
            log.log(Stream::Err, &format!("{id}: uninstall exited {code}"));
            ok = false;
        }
    }
    if ok { 0 } else { 1 }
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

// unelevated side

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
            // a missing usbip-win2 (the hardware microphone's driver) is installed by the batch
            if s::filter_sources().0.is_none() {
                return Need::Held("the DirectShow filter is not next to the exe".into());
            }
            Need::Yes
        }
        // Hands-Free and the A2DP sink off for the iPhone; a killed audio-only run may have left
        // the sink on, and this turns it off at the next start
        "phone-calls" => match phone_windows::setup::hands_free_devices(true) {
            Ok(_) => yes(phone_windows::setup::needs_admin()),
            Err(e) => Need::Held(e),
        },
        "airplay" => yes(airplay_windows::setup::needs_admin()),
        LINKPROBE => yes(linkprobe::setup::needs_admin()),
        // a phone left on libusb0 without the own-driver choice (a crash while mirroring)
        APPLE_DRIVER => yes(crate::wired::startup_restore_need()),
        // own driver chosen for this PC: a phone not on libusb0 is switched for csmuxd
        "screen-mirror" => yes(crate::wired::startup_need()),
        _ => Need::No,
    }
}

/// Runs every startup check in parallel: some wait on a port or a GPU query.
pub fn startup_needs(host: &Host) -> (Vec<&'static str>, Vec<Held>) {
    let ids: Vec<&'static str> = ORDER
        .iter()
        .copied()
        .filter(|id| {
            *id == LINKPROBE
                || *id == APPLE_DRIVER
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

struct ReleaseCards(Host, AppHandle);

impl Drop for ReleaseCards {
    fn drop(&mut self) {
        crate::uiwin::release_setup(&self.0);
        crate::uiwin::release_main(&self.1);
    }
}

// what the admin step left undone

pub const ADMIN_EVENT: &str = "admin://status";

/// Why the admin step did not run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminOutcome {
    /// Ran (some steps may still have failed), or nothing needed it.
    #[default]
    Ran,
    /// The UAC prompt was declined.
    Declined,
    /// UAC is off and Tetherly is not elevated.
    Unavailable,
    /// The prompt or the batch failed to start.
    Failed,
}

/// For the window: the setup steps that need admin and are not in place, which the modal lists,
/// Retry admin reruns and the cards show as unavailable.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AdminState {
    /// Setup ids ([`ORDER`]) still missing.
    pub missing: Vec<String>,
    /// The missing ids that are features: their cards show unavailable.
    pub blocked: Vec<String>,
    pub outcome: AdminOutcome,
    /// The error or the failed steps' messages, for the modal's note.
    pub detail: String,
    /// The modal shows (until Continue anyway).
    pub ask: bool,
    /// A retry is running.
    pub busy: bool,
}

/// Pure: the ids the batch was asked for that are still missing after it. A run that did not
/// happen leaves them all; a run leaves those with no result or a failed one.
pub fn missing_after(ids: &[&str], run: &Result<Report, String>) -> Vec<String> {
    let ordered = ORDER.iter().filter(|o| ids.contains(o));
    match run {
        Err(_) => ordered.map(|s| s.to_string()).collect(),
        Ok(r) => ordered
            .filter(|id| !r.results.iter().any(|x| x.id == **id && x.ok))
            .map(|s| s.to_string())
            .collect(),
    }
}

/// Pure: the missing ids that are features (not the link probe's firewall or the driver restore).
pub fn blocked_features(missing: &[String]) -> Vec<String> {
    missing.iter().filter(|id| *id != LINKPROBE && *id != APPLE_DRIVER).cloned().collect()
}

/// Pure: the state after a run of `ids` (empty: nothing needed admin). `ask`: the modal shows
/// when something is still missing.
pub fn admin_state(ids: &[&str], run: &Result<Report, String>) -> AdminState {
    let missing = if ids.is_empty() { Vec::new() } else { missing_after(ids, run) };
    let outcome = match run {
        Ok(_) => AdminOutcome::Ran,
        Err(e) if e == host::DECLINED_MESSAGE => AdminOutcome::Declined,
        Err(e) if e == host::NO_ADMIN_MESSAGE => AdminOutcome::Unavailable,
        Err(_) => AdminOutcome::Failed,
    };
    let detail = match run {
        Err(e) if outcome == AdminOutcome::Failed => e.clone(),
        Err(_) => String::new(),
        Ok(r) => r
            .results
            .iter()
            .filter(|x| !x.ok && missing.contains(&x.id))
            .map(|x| format!("{}: {}", x.id, x.message))
            .collect::<Vec<_>>()
            .join("; "),
    };
    AdminState { blocked: blocked_features(&missing), ask: !missing.is_empty(), missing, outcome, detail, busy: false }
}

static ADMIN: Mutex<AdminState> = Mutex::new(AdminState {
    missing: Vec::new(),
    blocked: Vec::new(),
    outcome: AdminOutcome::Ran,
    detail: String::new(),
    ask: false,
    busy: false,
});

pub fn admin_status() -> AdminState {
    ADMIN.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_admin(app: &AppHandle, s: AdminState) {
    *ADMIN.lock().unwrap_or_else(|e| e.into_inner()) = s.clone();
    let _ = app.emit(ADMIN_EVENT, s);
}

/// Continue anyway: the modal closes; Retry admin stays while something is missing.
pub fn admin_dismiss(app: &AppHandle) -> AdminState {
    let mut s = admin_status();
    s.ask = false;
    set_admin(app, s.clone());
    s
}

/// The batch for `ids` as a `Result` for [`admin_state`]: a decline, no admin or a failure to
/// start is the error.
fn run_batch(host: &Host, ids: &[&str], log: &Path) -> Result<Report, String> {
    match launch(host, "startup", ids) {
        Ok(l) => Ok(l.report),
        Err(e) => {
            if e == host::DECLINED_MESSAGE {
                note(log, &format!("declined for {}", ids.join(", ")));
            } else {
                note(log, &format!("not run: {e}"));
            }
            Err(e)
        }
    }
}

/// Retry (the modal's and the status bar's): the batch again for what is still missing, after
/// the read-only checks drop anything set up since. Success makes the features available
/// without a restart.
pub fn admin_retry(app: &AppHandle, host: &Host) -> AdminState {
    let mut s = admin_status();
    if s.busy {
        return s;
    }
    s.busy = true;
    set_admin(app, s.clone());
    let still: Vec<&'static str> = ORDER
        .iter()
        .copied()
        .filter(|id| s.missing.iter().any(|m| m == id))
        .filter(|id| matches!(catch_unwind(|| need(id)).unwrap_or(Need::Yes), Need::Yes))
        .collect();
    let log = host::tool_log_path(VERB, "startup");
    let run = if still.is_empty() { Ok(Report::default()) } else { run_batch(host, &still, &log) };
    let next = admin_state(&still, &run);
    if next.missing.len() < s.missing.len() {
        // features set up now: the cards that are on start, and the window gets fresh rows
        crate::uiwin::spawn_apply(host);
        let _ = app.emit(EVENT, Payload {
            launched: run.is_ok(),
            declined: next.outcome == AdminOutcome::Declined,
            error: run.as_ref().err().cloned(),
            results: run.as_ref().map(|r| r.results.clone()).unwrap_or_default(),
            held: Vec::new(),
            rows: host.rows(),
        });
    }
    set_admin(app, next.clone());
    next
}

/// In the background: checks, at most one prompt, then `setup://batch`. Saved rows whose feature
/// is in the batch start after it, the rest right away. The main window shows once the checks
/// found nothing to prompt for, or once the prompt and the batch are over.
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
    // card features wait for the checks, then only those the batch sets up wait for it
    crate::uiwin::hold_setup(&ORDER);
    let _ = std::thread::Builder::new().name("setup-batch".into()).spawn(move || {
        // also if this thread panics
        let release = ReleaseCards(host.clone(), app.clone());
        let checks = std::time::Instant::now();
        let (ids, held) = startup_needs(&host);
        eprintln!("setup-batch: checks took {} ms; admin for: {}", checks.elapsed().as_millis(), ids.join(", "));
        if ids.is_empty() {
            // nothing to set up: still the session's one prompt, now, for the later admin steps
            match crate::elevhelper::client::start_now() {
                crate::elevhelper::client::Outcome::Ran(_) => eprintln!("setup-batch: elevated helper ready"),
                crate::elevhelper::client::Outcome::Declined => eprintln!("setup-batch: admin declined at start"),
                crate::elevhelper::client::Outcome::Unavailable(e) | crate::elevhelper::client::Outcome::Error(e) => {
                    eprintln!("setup-batch: elevated helper not started: {e}")
                }
            }
            crate::uiwin::release_main(&app);
        }
        crate::uiwin::hold_setup(&ids);
        crate::uiwin::spawn_apply(&host);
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
            // a decline asks again from the modal, Retry admin or the next app start
            crate::uiwin::extend_main_hold(&app);
            let run = run_batch(&host, &ids, &log);
            set_admin(&app, admin_state(&ids, &run));
            match run {
                Ok(r) => {
                    payload.launched = true;
                    payload.results = r.results;
                }
                Err(e) if e == host::DECLINED_MESSAGE => payload.declined = true,
                Err(e) => payload.error = Some(e),
            }
            // the prompt and the batch are over: the window shows, with the modal if needed
            crate::uiwin::release_main(&app);
        }
        start(&host, later);
        crate::wired::startup_done(&host);
        drop(release);
        payload.rows = host.rows();
        let _ = app.emit(EVENT, payload);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(id: &str, ok: bool) -> ItemResult {
        ItemResult { id: id.into(), ok, code: if ok { 0 } else { 1 }, message: if ok { "ok".into() } else { "no driver".into() } }
    }

    const STARTUP: [&str; 3] = ["microphone", "airplay", LINKPROBE];

    #[test]
    fn a_run_that_did_not_happen_leaves_everything_missing_in_order() {
        let run = Err(host::DECLINED_MESSAGE.to_string());
        assert_eq!(missing_after(&[LINKPROBE, "airplay", "microphone"], &run), ["microphone", "airplay", LINKPROBE]);
    }

    #[test]
    fn a_run_leaves_the_failed_and_unreported_steps() {
        // linkprobe has no result: the batch stopped before it
        let run = Ok(Report { results: vec![ok("microphone", false), ok("airplay", true)] });
        assert_eq!(missing_after(&STARTUP, &run), ["microphone", LINKPROBE]);
        let run = Ok(Report { results: STARTUP.iter().map(|i| ok(i, true)).collect() });
        assert!(missing_after(&STARTUP, &run).is_empty());
    }

    #[test]
    fn only_features_block_cards() {
        let m: Vec<String> = ["microphone", "airplay", LINKPROBE, APPLE_DRIVER].iter().map(|s| s.to_string()).collect();
        assert_eq!(blocked_features(&m), ["microphone", "airplay"]);
    }

    #[test]
    fn the_outcome_names_why() {
        let s = admin_state(&STARTUP, &Err(host::DECLINED_MESSAGE.into()));
        assert_eq!(s.outcome, AdminOutcome::Declined);
        assert!(s.ask && s.detail.is_empty());
        assert_eq!(s.missing.len(), 3);
        assert_eq!(s.blocked, ["microphone", "airplay"]);
        assert_eq!(admin_state(&STARTUP, &Err(host::NO_ADMIN_MESSAGE.into())).outcome, AdminOutcome::Unavailable);
        let f = admin_state(&STARTUP, &Err("cannot start".into()));
        assert_eq!((f.outcome, f.detail.as_str()), (AdminOutcome::Failed, "cannot start"));
    }

    #[test]
    fn a_partial_run_asks_with_the_failed_steps() {
        let s = admin_state(&STARTUP, &Ok(Report { results: vec![ok("microphone", false), ok("airplay", true), ok(LINKPROBE, true)] }));
        assert_eq!(s.outcome, AdminOutcome::Ran);
        assert_eq!(s.missing, ["microphone"]);
        assert_eq!(s.detail, "microphone: no driver");
        assert!(s.ask);
    }

    #[test]
    fn nothing_needed_or_all_done_asks_nothing() {
        assert_eq!(admin_state(&[], &Ok(Report::default())), AdminState::default());
        let s = admin_state(&STARTUP, &Ok(Report { results: STARTUP.iter().map(|i| ok(i, true)).collect() }));
        assert!(!s.ask && s.missing.is_empty() && s.blocked.is_empty());
    }
}
