//! The device-status phone test: a guided check of every hardware path with the real iPhone.
//! Preflight is read-only; numbered steps verify themselves where they can and ask y/n only
//! where a person has to act or look. Never prints the pairing record. Output goes to a line
//! sink and answers come from a channel ([`run_with`]); [`run`] uses the console.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;
use tokio::time::timeout;

use datalink::{Link, OpenError, Priority};
use tetherly_ios::status::{PhoneStatus, SERVICE, Via};
use tetherly_ios::usbmux;
use tetherly_ios::{Config, Monitor, Snapshot, State};

/// Where the phone test's lines go (one call per line, no trailing newline).
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

pub const FEATURE: &str = "device-status";
pub const AMDS_SERVICE: &str = "Apple Mobile Device Service";
pub const LAST_STEP: u32 = 6;

/// The `phone-test` flags (the CLI's global `--usbmux` is separate).
#[derive(clap::Args, Clone, Debug, Default)]
pub struct Args {
    /// Run only this step.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=6), conflicts_with = "from")]
    pub step: Option<u32>,
    /// Start at this step.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=6))]
    pub from: Option<u32>,
    /// Run only the steps that verify themselves; skip the ones that need you.
    #[arg(long)]
    pub non_interactive: bool,
    /// Machine readable progress, one JSON object per line.
    #[arg(long)]
    pub json: bool,
    /// Only run the read-only preflight checks.
    #[arg(long)]
    pub preflight_only: bool,
    /// Only the install checks that Check setup reports (no phone access).
    #[arg(long)]
    pub install_only: bool,
}

/// `phone-test` with the connection flags, for `api::phone_test_main`.
#[derive(clap::Parser, Debug)]
#[command(
    name = "device-status phone-test",
    about = "Guided test with the real iPhone: preflight checks, then numbered steps"
)]
pub struct Cli {
    /// usbmux endpoint for lockdown (the app's lines ride the data link).
    #[arg(long, value_name = "HOST:PORT", value_parser = usbmux::check_addr)]
    pub usbmux: Option<String>,
    #[command(flatten)]
    pub args: Args,
}

impl Options {
    pub fn new(cfg: Config, custom_mux: bool, a: &Args) -> Options {
        Options {
            lockdown_mux: cfg.lockdown_mux,
            custom_mux,
            step: a.step,
            from: a.from,
            non_interactive: a.non_interactive,
            json: a.json,
            preflight_only: a.preflight_only,
            install_only: a.install_only,
        }
    }
}

pub struct Options {
    pub lockdown_mux: String,
    /// `--usbmux` was given: the AMDS service check does not apply, and the data link is the
    /// caller's (a loopback fake), never brought up on the real cable here.
    pub custom_mux: bool,
    pub step: Option<u32>,
    pub from: Option<u32>,
    pub non_interactive: bool,
    pub json: bool,
    pub preflight_only: bool,
    /// Only the install checks (what Check setup reports); never touches the phone.
    pub install_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Fail,
    Skip,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub check: &'static str,
    /// `install`: what Set up sets up. `phone`: needs the phone and the app.
    pub kind: &'static str,
    pub result: Outcome,
    pub detail: String,
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StepResult {
    pub step: u32,
    pub name: &'static str,
    pub result: Outcome,
    pub hint: Option<String>,
    pub measured: Map<String, Value>,
}

#[derive(Default)]
struct Ctx {
    usb: Option<(i64, String)>,
    wifi_sync: bool,
}

struct Ui {
    json: bool,
    input: Option<mpsc::UnboundedReceiver<String>>,
    out: Sink,
}

impl Ui {
    fn line(&self, text: &str) {
        (self.out)(text);
    }

    fn emit(&self, v: Value) {
        self.line(&v.to_string());
    }

    fn say(&self, text: &str) {
        if self.json {
            self.emit(json!({"event": "info", "text": text}));
        } else {
            self.line(text);
        }
    }

    /// `None` when the input (stdin by default) is closed.
    async fn ask(&mut self, q: &str) -> Option<bool> {
        let json_mode = self.json;
        let out = self.out.clone();
        let rx = self.input.get_or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            std::thread::spawn(move || {
                for l in std::io::stdin().lines() {
                    let Ok(l) = l else { return };
                    if tx.send(l).is_err() {
                        return;
                    }
                }
            });
            rx
        });
        loop {
            if json_mode {
                out(&json!({"event": "prompt", "text": q, "answers": "y/n"}).to_string());
            } else {
                out(&format!("{q} [y/n] "));
            }
            let line = rx.recv().await?;
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Some(true),
                "n" | "no" => return Some(false),
                _ => {}
            }
        }
    }
}

/// The console sink of [`run`]: each line on stdout, flushed; a prompt (ending in a space) stays
/// on its line as before.
pub fn stdout_sink() -> Sink {
    Arc::new(|l: &str| {
        let mut out = std::io::stdout().lock();
        if l.ends_with(' ') {
            let _ = write!(out, "{l}");
        } else {
            let _ = writeln!(out, "{l}");
        }
        let _ = out.flush();
    })
}

/// The running sources plus their state, for steps that watch the status.
struct Live {
    m: Monitor,
    st: State,
}

impl Live {
    fn start(o: &Options) -> Live {
        let cfg = Config {
            lockdown_mux: o.lockdown_mux.clone(),
        };
        Live {
            m: Monitor::start(cfg, tetherly_ios::log::app_data().quiet()),
            st: State::default(),
        }
    }

    /// The link first: the monitor's app source opens its channel through it.
    async fn up(o: &Options) -> Result<Live, String> {
        link_up(o).await.map_err(|e| format!("the data link did not come up on the cable: {e}"))?;
        Ok(Live::start(o))
    }

    async fn wait(&mut self, limit: Duration, pred: impl Fn(&Snapshot) -> bool) -> Option<(Snapshot, Duration)> {
        self.wait_state(limit, |_, s| pred(s)).await
    }

    async fn wait_state(&mut self, limit: Duration, pred: impl Fn(&State, &Snapshot) -> bool) -> Option<(Snapshot, Duration)> {
        let t0 = Instant::now();
        loop {
            let snap = self.st.snapshot(Instant::now(), SystemTime::now());
            if pred(&self.st, &snap) {
                return Some((snap, t0.elapsed()));
            }
            if t0.elapsed() >= limit {
                return None;
            }
            tokio::select! {
                e = self.m.rx.recv() => match e {
                    Some(e) => self.st.apply(e, Instant::now()),
                    None => return None,
                },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    async fn stop(self) {
        self.m.shutdown().await;
    }
}

fn ms(d: Duration) -> Value {
    json!(d.as_millis() as u64)
}

/// On the console: lines on stdout, answers from stdin.
pub async fn run(o: Options) -> u8 {
    run_with(o, stdout_sink(), None).await
}

/// Lines go to `out`; y/n answers come from `input` (stdin when `None`). Returns 0 or 1 (a failure).
pub async fn run_with(o: Options, out: Sink, input: Option<mpsc::UnboundedReceiver<String>>) -> u8 {
    let mut ui = Ui {
        json: o.json,
        input,
        out,
    };
    let mut ctx = Ctx::default();
    if !o.json {
        ui.line("Status Mirror phone test. Preflight checks (read-only):");
    }
    let checks = preflight(&o, &mut ctx).await;
    for c in &checks {
        if o.json {
            let mut v = serde_json::to_value(c).unwrap_or_default();
            v["event"] = json!("preflight");
            ui.emit(v);
        } else {
            let hint = c.hint.as_deref().map(|h| format!(" ({h})")).unwrap_or_default();
            ui.line(&format!("  {:<4}  {}: {}{hint}", c.result.label(), c.check, c.detail));
        }
    }
    let preflight_failed = checks.iter().any(|c| c.result == Outcome::Fail);
    if o.preflight_only || o.install_only {
        return u8::from(preflight_failed);
    }

    let first = o.step.or(o.from).unwrap_or(1);
    let last = if o.step.is_some() { first } else { LAST_STEP };
    let mut results = Vec::new();
    for n in first..=last.min(LAST_STEP) {
        let (name, about) = step_info(n);
        if o.json {
            ui.emit(json!({"event": "step-start", "step": n, "name": name, "text": about}));
        } else {
            ui.line(&format!("\nStep {n}: {name}\n  {about}"));
        }
        let r = run_step(n, &o, &ctx, &mut ui).await;
        let r = StepResult {
            step: n,
            name,
            result: r.0,
            hint: r.1,
            measured: r.2,
        };
        if o.json {
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            v["event"] = json!("step");
            ui.emit(v);
        } else {
            let hint = r.hint.as_deref().map(|h| format!(": {h}")).unwrap_or_default();
            ui.line(&format!("  {}{hint}", r.result.label()));
        }
        results.push(r);
    }

    let failed = preflight_failed || results.iter().any(|r| r.result == Outcome::Fail);
    let report = write_report(&checks, &results, !failed);
    if o.json {
        ui.emit(json!({"event": "summary", "passed": !failed, "report": report.as_ref().ok()}));
    } else {
        ui.line("\nSummary");
        ui.line(&format!("  {:<5} {:<6} {:<44} Hint", "Step", "Result", "Name"));
        for r in &results {
            ui.line(&format!(
                "  {:<5} {:<6} {:<44} {}",
                r.step,
                r.result.label(),
                r.name,
                r.hint.as_deref().unwrap_or("")
            ));
        }
        match &report {
            Ok(p) => ui.line(&format!("Report: {p}")),
            Err(e) => ui.line(&format!("Report not written: {e}")),
        }
    }
    u8::from(failed)
}

fn write_report(checks: &[Check], steps: &[StepResult], passed: bool) -> Result<String, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
    let dir = PathBuf::from(base).join("Tetherly").join("phone-test");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {} ({e})", dir.display()))?;
    let now = chrono::Local::now();
    let path = dir.join(format!("{FEATURE}-{}.json", now.format("%Y%m%d-%H%M%S")));
    let body = json!({
        "feature": FEATURE,
        "version": env!("CARGO_PKG_VERSION"),
        "finished": now.to_rfc3339(),
        "passed": passed,
        "preflight": checks,
        "steps": steps,
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap_or_default())
        .map_err(|e| format!("cannot write {} ({e})", path.display()))?;
    Ok(path.display().to_string())
}

fn check(
    check: &'static str,
    kind: &'static str,
    result: Outcome,
    detail: impl Into<String>,
    hint: Option<&str>,
) -> Check {
    Check {
        check,
        kind,
        result,
        detail: detail.into(),
        hint: hint.map(str::to_owned),
    }
}

/// AMDS service state from `sc.exe query` (read-only).
pub fn amds_service_state() -> Result<&'static str, String> {
    let out = std::process::Command::new("sc.exe")
        .args(["query", AMDS_SERVICE])
        .output()
        .map_err(|e| format!("cannot run sc.exe ({e})"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if text.contains("1060") {
        return Ok("missing");
    }
    for state in ["RUNNING", "STOPPED", "START_PENDING", "STOP_PENDING", "PAUSED"] {
        if text.contains(state) {
            return Ok(state);
        }
    }
    Err(text.trim().lines().last().unwrap_or("no output").to_owned())
}

pub const AMDS_CHECK: &str = "Apple Mobile Device Support";
const AMDS_PROCESS: &str = "AppleMobileDeviceProcess.exe";

fn process_running(image: &str) -> bool {
    std::process::Command::new("tasklist.exe")
        .args(["/FI", &format!("IMAGENAME eq {image}"), "/FO", "CSV", "/NH"])
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .to_ascii_lowercase()
                .contains(&image.to_ascii_lowercase())
        })
}

/// usbmux comes either from the iTunes-era Windows service or from the Apple Devices app, whose
/// AppleMobileDeviceProcess is not a service. Either is fine if 127.0.0.1:27015 answers. Only a
/// TCP connect is made; nothing is sent, so the phone is not touched.
fn amds_check() -> Check {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 27015));
    let listening = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok();
    let svc = amds_service_state();
    let process = process_running(AMDS_PROCESS);
    let c = |r, d: String, h| check(AMDS_CHECK, "install", r, d, h);
    match (listening, svc.as_deref(), process) {
        (true, Ok("RUNNING"), _) => c(Outcome::Pass, format!("{AMDS_SERVICE} is running"), None),
        (true, _, true) => c(
            Outcome::Pass,
            "Apple Devices (AppleMobileDeviceProcess) is running".into(),
            None,
        ),
        (true, _, false) => c(Outcome::Pass, "usbmux answers on 127.0.0.1:27015".into(), None),
        (false, Ok("missing"), false) | (false, Err(_), false) => c(
            Outcome::Fail,
            "not found".into(),
            Some("install Apple Devices from the Microsoft Store (or iTunes); if it is installed, open it once"),
        ),
        (false, Ok("RUNNING") | Ok("missing") | Err(_), true) | (false, Ok("RUNNING"), false) => c(
            Outcome::Fail,
            "running but not answering on 127.0.0.1:27015".into(),
            Some("quit and reopen Apple Devices, or restart Windows"),
        ),
        (false, Ok(s), _) => c(
            Outcome::Fail,
            format!("{AMDS_SERVICE} installed but {}", s.to_lowercase()),
            Some("run Set up to start it"),
        ),
    }
}

/// The preflight checks alone (what `--preflight-only` / `--install-only` report).
pub async fn preflight_checks(o: &Options) -> Vec<Check> {
    preflight(o, &mut Ctx::default()).await
}

async fn preflight(o: &Options, ctx: &mut Ctx) -> Vec<Check> {
    let mut out = Vec::new();
    out.push(if o.custom_mux {
        check(
            AMDS_CHECK,
            "install",
            Outcome::Skip,
            "a custom usbmux endpoint is in use",
            None,
        )
    } else {
        amds_check()
    });
    let log_dir = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("StatusMirror"));
    out.push(match log_dir {
        Some(d) if d.is_dir() => check("Log folder", "install", Outcome::Pass, d.display().to_string(), None),
        Some(d) => check(
            "Log folder",
            "install",
            Outcome::Fail,
            format!("{} is missing", d.display()),
            Some("run Set up"),
        ),
        None => check(
            "Log folder",
            "install",
            Outcome::Fail,
            "LOCALAPPDATA is not set",
            Some("run from a normal user session"),
        ),
    });

    if o.install_only {
        return out;
    }
    let mux = &o.lockdown_mux;
    let reply = match timeout(Duration::from_secs(5), usbmux::list_devices(mux, &usbmux::LOCKDOWN)).await {
        Ok(Ok(r)) => {
            out.push(check(
                "usbmux",
                "phone",
                Outcome::Pass,
                format!("answering at {mux}"),
                None,
            ));
            Some(r)
        }
        Ok(Err(e)) => {
            out.push(check(
                "usbmux",
                "phone",
                Outcome::Fail,
                e.to_string(),
                Some("start Apple Mobile Device Service (run Set up)"),
            ));
            None
        }
        Err(_) => {
            out.push(check(
                "usbmux",
                "phone",
                Outcome::Fail,
                format!("no answer from {mux} within 5 s"),
                Some("restart Apple Mobile Device Service"),
            ));
            None
        }
    };
    let devices = reply.as_ref().map(usbmux::devices).unwrap_or_default();
    ctx.usb = devices.iter().find(|d| d.1 == "USB").map(|d| (d.0, d.2.clone()));
    if let Some((_, serial)) = &ctx.usb {
        ctx.wifi_sync = devices.iter().any(|d| d.1 != "USB" && &d.2 == serial);
    }

    match &ctx.usb {
        Some((id, _)) => out.push(check(
            "iPhone on Windows",
            "phone",
            Outcome::Pass,
            format!("device {id} over USB"),
            None,
        )),
        None => out.push(check(
            "iPhone on Windows",
            "phone",
            Outcome::Fail,
            "no iPhone listed over USB",
            Some("connect the iPhone with the cable, unlock it and tap Trust"),
        )),
    }

    let Some((_, serial)) = ctx.usb.clone() else {
        out.push(check(
            "Pairing record",
            "phone",
            Outcome::Skip,
            "no iPhone on Windows",
            None,
        ));
        out.push(check(
            "Status Mirror app",
            "phone",
            Outcome::Skip,
            "no iPhone on Windows",
            None,
        ));
        return out;
    };
    out.push(
        match timeout(
            Duration::from_secs(5),
            tetherly_ios::lockdown::pair_record_present(&o.lockdown_mux, &serial),
        )
        .await
        {
            Ok(Ok(true)) => check(
                "Pairing record",
                "phone",
                Outcome::Pass,
                "available from usbmux (not shown)",
                None,
            ),
            Ok(Ok(false)) => check(
                "Pairing record",
                "phone",
                Outcome::Fail,
                "usbmux has no pairing record for this phone",
                Some("unlock the iPhone and tap Trust when it asks, then run this again"),
            ),
            Ok(Err(e)) => check(
                "Pairing record",
                "phone",
                Outcome::Fail,
                e.to_string(),
                Some("restart Apple Mobile Device Service"),
            ),
            Err(_) => check(
                "Pairing record",
                "phone",
                Outcome::Fail,
                "no answer within 5 s",
                Some("restart Apple Mobile Device Service"),
            ),
        },
    );
    out.push(match app_lines(o, 1, Duration::from_secs(6)).await {
        Ok(lines) if !lines.is_empty() => check(
            "Status Mirror app",
            "phone",
            Outcome::Pass,
            format!("answering on the data link (service {SERVICE})"),
            None,
        ),
        Ok(_) => check(
            "Status Mirror app",
            "phone",
            Outcome::Fail,
            format!("the {SERVICE} channel opens but sends nothing"),
            Some("bring Status Mirror to the foreground on the iPhone once"),
        ),
        Err(AppErr::Refused) => check(
            "Status Mirror app",
            "phone",
            Outcome::Fail,
            format!("the phone app does not offer {SERVICE}"),
            Some("open Status Mirror on the iPhone"),
        ),
        Err(AppErr::Other(e)) => check(
            "Status Mirror app",
            "phone",
            Outcome::Fail,
            e,
            Some("open Status Mirror on the iPhone"),
        ),
    });
    out
}

enum AppErr {
    Refused,
    Other(String),
}

/// The app's lines ride the data link; this process has its own, so bring the cable transport
/// up as the app's onboarding does. Not with `--usbmux`: then the link is the caller's fake.
async fn link_up(o: &Options) -> Result<(), String> {
    if Link::global().active().is_some() || o.custom_mux {
        return Ok(());
    }
    datalink::setup::connect_wired().await.map(|_| ())
}

/// Up to `want` parsed app lines with their arrival times, or fewer if `limit` passes.
async fn app_lines(o: &Options, want: usize, limit: Duration) -> Result<Vec<(Instant, PhoneStatus)>, AppErr> {
    link_up(o).await.map_err(|e| AppErr::Other(format!("the data link did not come up on the cable: {e}")))?;
    let ch = match timeout(Duration::from_secs(12), Link::global().open_async(SERVICE, Priority::Interactive)).await {
        Err(_) => return Err(AppErr::Other("the phone did not answer the channel open within 12 s".into())),
        Ok(Err(OpenError::UnknownService(_))) => return Err(AppErr::Refused),
        Ok(Err(OpenError::NoTransport)) => return Err(AppErr::Other("the phone is not connected to the data link".into())),
        Ok(Err(e)) => return Err(AppErr::Other(e.to_string())),
        Ok(Ok(ch)) => ch,
    };
    let via = Via::of(&ch.transport);
    let mut lines = tokio::io::BufReader::new(ch).lines();
    let mut got = Vec::new();
    let deadline = Instant::now() + limit;
    while got.len() < want {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(Some(l))) = timeout(left, lines.next_line()).await else {
            break;
        };
        if let Ok(s) = PhoneStatus::parse(&l, via) {
            got.push((Instant::now(), s));
        }
    }
    Ok(got)
}

fn step_info(n: u32) -> (&'static str, &'static str) {
    match n {
        1 => (
            "usbmux lists the iPhone",
            "Asks Apple Mobile Device Service for the attached phones.",
        ),
        2 => (
            "Status Mirror answers on the data link",
            "Reads the app's status lines for a few seconds and checks the 1 s cadence.",
        ),
        3 => (
            "Snapshot on the cable",
            "Runs the same path as `once`; on the cable every field comes from lockdown.",
        ),
        4 => (
            "Charging state",
            "Checks the snapshot's on-power flag is lockdown's ExternalConnected.",
        ),
        5 => (
            "Low Power Mode toggle (Wi-Fi)",
            "You switch Low Power Mode on and off; only the app reports it, and only on Wi-Fi.",
        ),
        6 => (
            "Reconnect after closing the app (Wi-Fi)",
            "You close Status Mirror and open it again; watch must notice both.",
        ),
        _ => ("Unknown step", ""),
    }
}

type StepOut = (Outcome, Option<String>, Map<String, Value>);

fn done(r: Outcome, hint: Option<&str>, m: Map<String, Value>) -> StepOut {
    (r, hint.map(str::to_owned), m)
}

fn need_windows_phone(ctx: &Ctx) -> Option<StepOut> {
    if ctx.usb.is_some() {
        return None;
    }
    Some(done(
        Outcome::Fail,
        Some("no iPhone on Windows: connect it with the cable and unlock it"),
        Map::new(),
    ))
}

async fn run_step(n: u32, o: &Options, ctx: &Ctx, ui: &mut Ui) -> StepOut {
    let mut m = Map::new();
    match n {
        1 => {
            if let Some(r) = need_windows_phone(ctx) {
                return r;
            }
            let t0 = Instant::now();
            let found = match timeout(Duration::from_secs(5), usbmux::list_devices(&o.lockdown_mux, &usbmux::LOCKDOWN)).await {
                Ok(Ok(r)) => usbmux::first_usb_device(&r),
                _ => None,
            };
            m.insert("listDevicesMs".into(), ms(t0.elapsed()));
            m.insert("wifiSync".into(), json!(ctx.wifi_sync));
            match found {
                Some(d) => {
                    m.insert("deviceId".into(), json!(d.id));
                    done(Outcome::Pass, None, m)
                }
                None => done(
                    Outcome::Fail,
                    Some("the phone disappeared from usbmux; check the cable"),
                    m,
                ),
            }
        }
        2 => {
            if let Some(r) = need_windows_phone(ctx) {
                return r;
            }
            let lines = match app_lines(o, 4, Duration::from_secs(8)).await {
                Ok(l) => l,
                Err(AppErr::Refused) => return done(Outcome::Fail, Some("open Status Mirror on the iPhone"), m),
                Err(AppErr::Other(e)) => return done(Outcome::Fail, Some(&e), m),
            };
            let mut gaps: Vec<u128> = lines.windows(2).map(|w| (w[1].0 - w[0].0).as_millis()).collect();
            gaps.sort_unstable();
            m.insert("lines".into(), json!(lines.len()));
            let v2 = lines.iter().all(|(_, s)| s.raw.get("v") == Some(&json!(2)));
            m.insert("allVersion2".into(), json!(v2));
            if let (Some(&med), Some(&max)) = (gaps.get(gaps.len() / 2), gaps.last()) {
                m.insert("medianGapMs".into(), json!(med));
                m.insert("maxGapMs".into(), json!(max));
            }
            // The app sends every second; the link gives up after 6 s of silence.
            let med = m.get("medianGapMs").and_then(Value::as_u64).unwrap_or(u64::MAX);
            let max = m.get("maxGapMs").and_then(Value::as_u64).unwrap_or(u64::MAX);
            if lines.len() < 4 {
                done(
                    Outcome::Fail,
                    Some("fewer than 4 lines in 8 s; keep Status Mirror open"),
                    m,
                )
            } else if !v2 {
                done(
                    Outcome::Fail,
                    Some("the app sent a line that is not version 2; reinstall Status Mirror"),
                    m,
                )
            } else if med > 1500 || max >= 6000 {
                done(
                    Outcome::Fail,
                    Some("updates are slower than the 1 s cadence; check that the app is in the foreground"),
                    m,
                )
            } else {
                done(Outcome::Pass, None, m)
            }
        }
        3 => {
            if let Some(r) = need_windows_phone(ctx) {
                return r;
            }
            let mut live = match Live::up(o).await {
                Ok(l) => l,
                Err(e) => return done(Outcome::Fail, Some(&e), m),
            };
            // a live lockdown session means the cable, whatever the link's active transport
            let got = live
                .wait(Duration::from_secs(15), |s| {
                    s.connected && s.via == Some("usb") && s.percent_source == Some("lockdown") && s.clock.is_some()
                })
                .await;
            live.stop().await;
            let Some((snap, took)) = got else {
                return done(
                    Outcome::Fail,
                    Some("no lockdown battery and clock within 15 s; see %LOCALAPPDATA%\\StatusMirror\\log.txt"),
                    m,
                );
            };
            let pct = snap.percent.unwrap_or(-1);
            m.insert("percent".into(), json!(pct));
            m.insert("msToSnapshot".into(), ms(took));
            m.insert("via".into(), json!(snap.via));
            m.insert("clock".into(), json!(snap.clock));
            m.insert("name".into(), json!(snap.name));
            m.insert("sources".into(), json!(snap.sources));
            if let Some((f, from)) = snap.sources.iter().find(|(_, v)| **v != "lockdown") {
                return done(
                    Outcome::Fail,
                    Some(&format!("on the cable {f} came from {from}, not lockdown")),
                    m,
                );
            }
            if o.non_interactive {
                m.insert("confirmedByEye".into(), Value::Null);
                return done(Outcome::Pass, None, m);
            }
            match ui.ask(&format!("Does the iPhone's status bar show {pct}%?")).await {
                Some(true) => {
                    m.insert("confirmedByEye".into(), json!(true));
                    done(Outcome::Pass, None, m)
                }
                Some(false) => {
                    m.insert("confirmedByEye".into(), json!(false));
                    done(
                        Outcome::Fail,
                        Some("lockdown and the status bar disagree; note both numbers"),
                        m,
                    )
                }
                None => done(Outcome::Pass, Some("not confirmed by eye (no answer)"), m),
            }
        }
        4 => {
            if let Some(r) = need_windows_phone(ctx) {
                return r;
            }
            let mut live = match Live::up(o).await {
                Ok(l) => l,
                Err(e) => return done(Outcome::Fail, Some(&e), m),
            };
            let got = live
                .wait(Duration::from_secs(15), |s| {
                    s.connected && s.via == Some("usb") && s.lockdown.is_some() && s.plugged_in.is_some()
                })
                .await;
            live.stop().await;
            let Some((snap, l)) = got.and_then(|(s, _)| s.lockdown.map(|l| (s, l))) else {
                return done(Outcome::Fail, Some("no lockdown battery within 15 s"), m);
            };
            m.insert("pluggedIn".into(), json!(snap.plugged_in));
            m.insert("charging".into(), json!(snap.charging));
            m.insert("externalConnected".into(), json!(l.external_connected));
            m.insert("batteryIsCharging".into(), json!(l.charging));
            m.insert("pluggedInSource".into(), json!(snap.sources.get("pluggedIn")));
            m.insert("wifiSync".into(), json!(ctx.wifi_sync));
            // Unplugging is not tested: on the cable, which powers the phone, it is always on power.
            let note = "unplug test not run: the cable that carries the status also powers the phone";
            if snap.plugged_in == Some(l.external_connected) && snap.sources.get("pluggedIn") == Some(&"lockdown") {
                done(Outcome::Pass, Some(note), m)
            } else {
                done(
                    Outcome::Fail,
                    Some("the snapshot's on-power flag is not lockdown's ExternalConnected"),
                    m,
                )
            }
        }
        5 => {
            if o.non_interactive {
                return done(
                    Outcome::Skip,
                    Some("needs you to switch Low Power Mode (interactive only)"),
                    m,
                );
            }
            let mut live = match Live::up(o).await {
                Ok(l) => l,
                Err(e) => return done(Outcome::Fail, Some(&e), m),
            };
            let r = low_power(&mut live, ui, &mut m).await;
            live.stop().await;
            r
        }
        6 => {
            if o.non_interactive {
                return done(
                    Outcome::Skip,
                    Some("needs you to close and reopen the app (interactive only)"),
                    m,
                );
            }
            let mut live = match Live::up(o).await {
                Ok(l) => l,
                Err(e) => return done(Outcome::Fail, Some(&e), m),
            };
            let r = reconnect(&mut live, ui, &mut m).await;
            live.stop().await;
            r
        }
        _ => done(Outcome::Skip, Some("no such step"), m),
    }
}

/// Only the app reports Low Power Mode and the app is the source only on Wi-Fi: Skip with a hint
/// while the phone is on the cable (lockdown) or Bluetooth.
const NEEDS_WIFI: &str = "needs Wi-Fi as the phone's link: unplug the cable (on the cable the status comes from lockdown, not the app)";

async fn on_wifi(live: &mut Live, m: &mut Map<String, Value>) -> Result<Snapshot, StepOut> {
    // lockdown must have given up too: on the cable the app's first line can beat lockdown's
    // first reading, and the snapshot then shows Wi-Fi for a moment
    match live
        .wait_state(Duration::from_secs(15), |st, s| s.connected && s.via == Some("wifi") && st.lockdown_failed)
        .await
    {
        Some((snap, _)) => Ok(snap),
        None => {
            let now = live.st.snapshot(Instant::now(), SystemTime::now());
            m.insert("via".into(), json!(now.via));
            Err(match now.via {
                Some(v) if v != "wifi" => done(Outcome::Skip, Some(NEEDS_WIFI), m.clone()),
                _ => done(
                    Outcome::Fail,
                    Some("Status Mirror is not answering on Wi-Fi; open it on the iPhone"),
                    m.clone(),
                ),
            })
        }
    }
}

async fn low_power(live: &mut Live, ui: &mut Ui, m: &mut Map<String, Value>) -> StepOut {
    let snap = match on_wifi(live, m).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let start = snap.low_power.unwrap_or(false);
    if ui
        .ask("This step needs you to switch Low Power Mode on the iPhone. Go ahead?")
        .await
        != Some(true)
    {
        return done(Outcome::Skip, Some("skipped by you"), m.clone());
    }
    for (i, target) in [!start, start].into_iter().enumerate() {
        let word = if target { "on" } else { "off" };
        ui.say(&format!(
            "Turn Low Power Mode {word} now (Control Center or Settings > Battery). Waiting up to 60 s."
        ));
        let Some((_, took)) = live
            .wait(Duration::from_secs(60), |s| {
                s.connected && s.low_power == Some(target) && s.sources.get("lowPower") == Some(&"app")
            })
            .await
        else {
            return done(
                Outcome::Fail,
                Some("the change did not show up within 60 s; check that Status Mirror is still open"),
                m.clone(),
            );
        };
        m.insert(
            if i == 0 { "msToFirstChange" } else { "msToChangeBack" }.into(),
            ms(took),
        );
        ui.say(&format!("Seen: Low Power Mode {word}."));
    }
    done(Outcome::Pass, None, m.clone())
}

async fn reconnect(live: &mut Live, ui: &mut Ui, m: &mut Map<String, Value>) -> StepOut {
    if let Err(r) = on_wifi(live, m).await {
        return r;
    }
    if ui
        .ask("This step needs you to close Status Mirror and open it again. Go ahead?")
        .await
        != Some(true)
    {
        return done(Outcome::Skip, Some("skipped by you"), m.clone());
    }
    ui.say("Close Status Mirror now (swipe it away in the app switcher). Waiting up to 30 s.");
    let Some((_, t)) = live.wait(Duration::from_secs(30), |s| !s.connected).await else {
        return done(
            Outcome::Fail,
            Some("the link still looks connected; make sure the app was swiped away"),
            m.clone(),
        );
    };
    m.insert("msToNoticeClose".into(), ms(t));
    ui.say("Seen: disconnected. Open Status Mirror again now. Waiting up to 60 s.");
    let Some((_, t)) = live.wait(Duration::from_secs(60), |s| s.connected && s.via == Some("wifi")).await else {
        return done(
            Outcome::Fail,
            Some("no reconnect within 60 s; see %LOCALAPPDATA%\\StatusMirror\\log.txt"),
            m.clone(),
        );
    };
    m.insert("msToReconnect".into(), ms(t));
    ui.say("Seen: connected again.");
    done(Outcome::Pass, None, m.clone())
}
