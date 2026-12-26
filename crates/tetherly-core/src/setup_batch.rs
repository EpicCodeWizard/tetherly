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

use crate::ui::App;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tetherly_windows::{Ctx, Host as LogHost, Stream};

use crate::host::{self, Host, Row};

pub const VERB: &str = "setup-batch";
pub const RESULT_ARG: &str = "--result";
/// Not a feature: the link probe's firewall rules.
pub const LINKPROBE: &str = "linkprobe-firewall";
/// Not a feature: the phone back from libusb0 to Apple's driver (the screen mirror's restore).
pub const APPLE_DRIVER: &str = "apple-driver";
/// Not a feature, and optional: the PC radio's "allow the computer to turn off this device"
/// off. Never asks on its own: left out of what is missing, so a decline or a failure only
/// leaves the setting as it was until the next start.
pub const BT_POWER: &str = "bluetooth-power";
pub const EVENT: &str = "setup://batch";

/// The phone back on Apple's driver first, so the rest finds Apple's usbmux; the mirror's driver
/// switch (own driver only) last.
pub const ORDER: [&str; 11] = [
    APPLE_DRIVER,
    "device-status",
    "files-windows",
    "clipboard",
    "camera",
    "microphone",
    "phone-calls",
    BT_POWER,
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
    if id == BT_POWER {
        // whatever happens the setting is left as Windows has it: never a failed step
        #[cfg(windows)]
        bluetooth::power::apply(&|l: &str| ctx.out(l));
        ctx.out("RESULT ok");
        return 0;
    }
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
    // a device setting, not something the app installed
    if id == BT_POWER {
        return 0;
    }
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
            let registered = |r: &tetherly_windows::setup::SetupReport| {
                ["pre:mf-registered", "pre:ds64-registered", "pre:ds86-registered"].iter().all(|i| r.is_ok(i))
            };
            // registry and files first: the GPU's report makes a CUDA context (hundreds of ms,
            // and it queues behind the warm start's), so it runs only when the answer needs it
            let local = camera_windows::setup::check_local();
            if registered(&local) {
                return Need::No;
            }
            if let Some(i) = ["pre:windows", "pre:mf-dll", "pre:ds-dll"].iter().filter_map(|i| local.get(i)).find(|i| !i.ok) {
                return Need::Held(format!("{}: {}", i.title, i.detail));
            }
            let r = camera_windows::setup::check();
            if registered(&r) {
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
        "phone-calls" => match phone_windows::setup::startup_need() {
            Ok(b) => yes(b),
            Err(e) => Need::Held(e),
        },
        "airplay" => yes(airplay_windows::setup::needs_admin()),
        LINKPROBE => yes(linkprobe::setup::needs_admin()),
        #[cfg(windows)]
        BT_POWER => yes(bluetooth::power::needs_change()),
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
                || *id == BT_POWER
                || host.feature(id).is_some_and(|f| {
                    f.available()
                        && f.spec().rows().iter().any(|r| crate::compat::unavailable_reason(id, r.id).is_none())
                })
        })
        .collect();
    // each check on its own thread; results come back by channel rather than by join, since a
    // thread's exit waits on the process's loader lock, which a DLL load elsewhere can hold for
    // seconds at startup
    let (tx, rx) = std::sync::mpsc::channel::<(&'static str, Need)>();
    fn timed(id: &'static str) -> Need {
        let at = crate::boottrace::now_ms();
        let n = catch_unwind(|| need(id)).unwrap_or(Need::No);
        crate::boottrace::span(&format!("check {id}"), at);
        n
    }
    for id in ids.iter().copied() {
        let tx2 = tx.clone();
        let spawned = std::thread::Builder::new().name(format!("check-{id}")).spawn(move || {
            let _ = tx2.send((id, timed(id)));
        });
        if spawned.is_err() {
            let _ = tx.send((id, timed(id)));
        }
    }
    drop(tx);
    let mut needs: Vec<(&'static str, Need)> = rx.iter().collect();
    needs.sort_by_key(|(id, _)| ids.iter().position(|i| i == id));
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

struct ReleaseCards(Host, App);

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
    /// The startup prompt or its batch is still under way: the window keeps its loader.
    pub pending: bool,
    /// Only the session's one prompt (the elevated helper, nothing to set up) was not granted;
    /// Retry asks for it again.
    pub session: bool,
}

/// Pure: the ids the batch was asked for that are still missing after it. A run that did not
/// happen leaves them all; a run leaves those with no result or a failed one.
pub fn missing_after(ids: &[&str], run: &Result<Report, String>) -> Vec<String> {
    let ordered = ORDER.iter().filter(|o| ids.contains(o) && **o != BT_POWER);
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
    // only the optional step asked for, and the prompt refused or broken: still the modal, as
    // for the session's prompt
    let session = ids.contains(&BT_POWER) && missing.is_empty() && matches!(outcome, AdminOutcome::Declined | AdminOutcome::Failed);
    AdminState { blocked: blocked_features(&missing), ask: !missing.is_empty() || session, missing, outcome, detail, busy: false, pending: false, session }
}

/// Pure: while the startup prompt for `ids` and its batch run (early main window). Empty `ids`:
/// only the session's helper prompt. The cards that wait for it say so; the loader stays.
pub fn waiting_state(ids: &[&str]) -> AdminState {
    let mut s = if ids.is_empty() { AdminState::default() } else { admin_state(ids, &Err(host::DECLINED_MESSAGE.to_string())) };
    s.outcome = AdminOutcome::Ran;
    s.ask = false;
    s.busy = !ids.is_empty();
    s.pending = true;
    s
}

/// Pure: after the session's helper prompt (nothing to set up). Not granted: the modal asks
/// again; UAC off is no prompt to retry.
pub fn session_state(o: &crate::elevhelper::client::Outcome) -> AdminState {
    use crate::elevhelper::client::Outcome;
    let (outcome, detail) = match o {
        Outcome::Ran(_) | Outcome::Unavailable(_) => return AdminState::default(),
        Outcome::Declined => (AdminOutcome::Declined, String::new()),
        Outcome::Error(e) => (AdminOutcome::Failed, e.clone()),
    };
    AdminState { outcome, detail, ask: true, session: true, ..AdminState::default() }
}

static ADMIN: Mutex<AdminState> = Mutex::new(AdminState {
    missing: Vec::new(),
    blocked: Vec::new(),
    outcome: AdminOutcome::Ran,
    detail: String::new(),
    ask: false,
    busy: false,
    pending: false,
    session: false,
});

pub fn admin_status() -> AdminState {
    ADMIN.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_admin(app: &App, s: AdminState) {
    *ADMIN.lock().unwrap_or_else(|e| e.into_inner()) = s.clone();
    let _ = app.emit(ADMIN_EVENT, s);
}

/// Continue anyway: the modal closes; Retry admin stays while something is missing.
pub fn admin_dismiss(app: &App) -> AdminState {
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
pub fn admin_retry(app: &App, host: &Host) -> AdminState {
    let mut s = admin_status();
    if s.busy {
        return s;
    }
    s.busy = true;
    set_admin(app, s.clone());
    if s.session && s.missing.is_empty() {
        let next = session_state(&session_prompt());
        set_admin(app, next.clone());
        return next;
    }
    let still: Vec<&'static str> = ORDER
        .iter()
        .copied()
        .filter(|id| s.missing.iter().any(|m| m == id))
        .filter(|id| matches!(catch_unwind(|| need(id)).unwrap_or(Need::Yes), Need::Yes))
        .collect();
    let log = host::tool_log_path(VERB, "startup");
    // a running feature blocks its own setup (the microphone receiver holds the instance mutex
    // the install refuses to run under): stopped for the batch, started again after
    let paused: Vec<String> = host
        .rows()
        .into_iter()
        .filter(|r| still.contains(&r.feature.as_str()))
        .filter(|r| host.status(&r.id).is_ok_and(|s| matches!(s.state, host::State::Running | host::State::Starting)))
        .map(|r| r.id)
        .collect();
    host.stop_where(|id| still.contains(&id));
    let run = match (still.is_empty(), test_admin_stub()) {
        (true, _) => Ok(Report::default()),
        (false, Some(stub)) => stub_batch(&still, stub),
        (false, None) => run_batch(host, &still, &log),
    };
    for row in &paused {
        if let Err(e) = host.start(row) {
            eprintln!("{row}: {e}");
        }
    }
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
/// `TETHERLY_NO_ADMIN=1` (the mock phone's launcher sets it): no UAC prompt at startup, as if
/// declined. Unset: no effect.
pub fn no_admin() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("TETHERLY_NO_ADMIN").is_some_and(|v| !v.is_empty() && v != "0"))
}

/// The session's one prompt: starts the elevated helper.
fn session_prompt() -> crate::elevhelper::client::Outcome {
    crate::elevhelper::client::start_now()
}

/// What the test stub answers in place of the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StubResult {
    Granted,
    Declined,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stub {
    ms: u64,
    result: StubResult,
}

/// Test only, in a side-by-side test copy (`TETHERLY_INSTANCE`), which never elevates:
/// `TETHERLY_TEST_SLOW_ADMIN_MS=<ms>` and/or `TETHERLY_TEST_ADMIN_RESULT=declined|failed` stand in
/// for the startup prompt and batch (and Retry): the ids the checks found wait `ms` (default 0),
/// then report success, a decline or a failure. Unset or outside a test copy: no effect.
fn test_admin_stub() -> Option<Stub> {
    if !tetherly_windows::instance::active() {
        return None;
    }
    parse_stub(std::env::var("TETHERLY_TEST_SLOW_ADMIN_MS").ok().as_deref(), std::env::var("TETHERLY_TEST_ADMIN_RESULT").ok().as_deref())
}

/// Pure: the stub from its two variables; neither set (or unreadable): none.
fn parse_stub(ms: Option<&str>, result: Option<&str>) -> Option<Stub> {
    let ms = ms.and_then(|v| v.trim().parse::<u64>().ok());
    let result = match result.map(str::trim) {
        Some("declined") => Some(StubResult::Declined),
        Some("failed") => Some(StubResult::Failed),
        _ => None,
    };
    if ms.is_none() && result.is_none() {
        return None;
    }
    Some(Stub { ms: ms.unwrap_or(0), result: result.unwrap_or(StubResult::Granted) })
}

fn stub_batch(ids: &[&str], stub: Stub) -> Result<Report, String> {
    crate::boottrace::mark(&format!("admin stub begins ({} ms for {}, {:?})", stub.ms, ids.join(", "), stub.result));
    std::thread::sleep(std::time::Duration::from_millis(stub.ms));
    crate::boottrace::mark("admin stub ends");
    match stub.result {
        StubResult::Granted => Ok(Report {
            results: ids.iter().map(|id| ItemResult { id: id.to_string(), ok: true, code: 0, message: "stub".into() }).collect(),
        }),
        StubResult::Declined => Err(host::DECLINED_MESSAGE.to_string()),
        StubResult::Failed => Err("test stub: the prompt could not start".into()),
    }
}

pub fn spawn_startup(app: App, host: Host, start_rows: Vec<String>) {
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
        // an early main window paints first: the checks (GPU, Bluetooth, ports) and the prompt
        // start once its first frame is on screen
        let early = crate::app::early_main();
        crate::app::wait_first_frame(std::time::Duration::from_secs(5));
        let checks = std::time::Instant::now();
        crate::boottrace::mark("checks begin");
        let (mut ids, held) = startup_needs(&host);
        crate::boottrace::mark("checks done");
        eprintln!("setup-batch: checks took {} ms; admin for: {}", checks.elapsed().as_millis(), ids.join(", "));
        let stub = test_admin_stub();
        if no_admin() && stub.is_none() {
            eprintln!("setup-batch: TETHERLY_NO_ADMIN is set: no admin prompt this run");
            ids.clear();
        }
        // nothing to set up: still the session's one prompt, now, for the later admin steps
        let helper_prompt = ids.is_empty() && !no_admin() && stub.is_none();
        if early {
            // before ready: the loader stays through the prompt and the batch, and the cards
            // the batch sets up say they wait for it
            if !ids.is_empty() || helper_prompt {
                set_admin(&app, waiting_state(&ids));
            }
            crate::app::mark_ready(&app, "checks");
            // the driver loads and the decode device, now that the window is up and the checks'
            // threads are gone (both wait on the loader lock its loads hold)
            crate::tuning::spawn_warm_start();
        }
        if helper_prompt {
            let o = session_prompt();
            match &o {
                crate::elevhelper::client::Outcome::Ran(_) => eprintln!("setup-batch: elevated helper ready"),
                crate::elevhelper::client::Outcome::Declined => eprintln!("setup-batch: admin declined at start"),
                crate::elevhelper::client::Outcome::Unavailable(e) | crate::elevhelper::client::Outcome::Error(e) => {
                    eprintln!("setup-batch: elevated helper not started: {e}")
                }
            }
            if early {
                set_admin(&app, session_state(&o));
            }
        }
        if ids.is_empty() {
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
            let run = match stub {
                Some(stub) => stub_batch(&ids, stub),
                None => run_batch(&host, &ids, &log),
            };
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
    fn waiting_keeps_the_loader_and_holds_the_cards() {
        let w = waiting_state(&STARTUP);
        assert!(w.pending && w.busy && !w.ask && !w.session);
        assert_eq!(w.outcome, AdminOutcome::Ran);
        assert_eq!(w.blocked, ["microphone", "airplay"]);
        // only the helper's prompt: nothing held, still the loader
        let h = waiting_state(&[]);
        assert!(h.pending && !h.busy && h.missing.is_empty());
    }

    #[test]
    fn the_run_ends_pending_and_a_decline_asks() {
        assert!(!admin_state(&STARTUP, &Ok(Report::default())).pending);
        let d = admin_state(&STARTUP, &Err(host::DECLINED_MESSAGE.into()));
        assert!(!d.pending && d.ask && !d.session);
    }

    #[test]
    fn the_session_prompt_asks_again_only_when_not_granted() {
        use crate::elevhelper::client::Outcome;
        assert_eq!(session_state(&Outcome::Ran(0)), AdminState::default());
        assert_eq!(session_state(&Outcome::Unavailable("uac off".into())), AdminState::default());
        let d = session_state(&Outcome::Declined);
        assert!(d.ask && d.session && !d.pending && d.missing.is_empty());
        assert_eq!(d.outcome, AdminOutcome::Declined);
        let f = session_state(&Outcome::Error("pipe".into()));
        assert_eq!((f.outcome, f.detail.as_str(), f.session), (AdminOutcome::Failed, "pipe", true));
    }

    #[test]
    fn the_test_stub_reads_its_variables() {
        assert_eq!(parse_stub(None, None), None);
        assert_eq!(parse_stub(Some("x"), Some("nope")), None);
        assert_eq!(parse_stub(Some("1500"), None), Some(Stub { ms: 1500, result: StubResult::Granted }));
        assert_eq!(parse_stub(None, Some("declined")), Some(Stub { ms: 0, result: StubResult::Declined }));
        assert_eq!(parse_stub(Some("200"), Some("failed")), Some(Stub { ms: 200, result: StubResult::Failed }));
        assert_eq!(stub_batch(&STARTUP, Stub { ms: 0, result: StubResult::Declined }).unwrap_err(), host::DECLINED_MESSAGE);
    }

    #[test]
    fn the_radio_power_step_is_never_missing() {
        let run = Err(host::DECLINED_MESSAGE.to_string());
        assert_eq!(missing_after(&["microphone", BT_POWER], &run), ["microphone"]);
        let s = admin_state(&["microphone", BT_POWER], &run);
        assert!(s.ask && !s.session && s.blocked == ["microphone"]);
        // alone and declined: the session's modal (Try again asks once more)
        let s = admin_state(&[BT_POWER], &run);
        assert!(s.missing.is_empty() && s.ask && s.session);
        // alone and run: nothing to ask
        let s = admin_state(&[BT_POWER], &Ok(Report { results: vec![ok(BT_POWER, true)] }));
        assert!(!s.ask && !s.session);
        // UAC off is no prompt to retry
        assert!(!admin_state(&[BT_POWER], &Err(host::NO_ADMIN_MESSAGE.into())).ask);
    }

    #[test]
    fn nothing_needed_or_all_done_asks_nothing() {
        assert_eq!(admin_state(&[], &Ok(Report::default())), AdminState::default());
        let s = admin_state(&STARTUP, &Ok(Report { results: STARTUP.iter().map(|i| ok(i, true)).collect() }));
        assert!(!s.ask && s.missing.is_empty() && s.blocked.is_empty());
    }
}
