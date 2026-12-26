//! Onboarding: the main window offers the cable (Tetherly open on the phone) or a QR code (the
//! iPhone's Camera opens Tetherly with it); either starts the same run, each step skipped when
//! satisfied live. The user sees one Bluetooth pairing request: the PC advertises its pairing
//! service (`bluetooth::setup_gatt`), the iPhone app connects to it as the central with transport
//! bridging and ANCS required, writes this code's token, and the PC bonds with it (accepting its
//! side; the iPhone shows the request). Then: the classic record bridging made (see
//! `bluetooth::classic`), the data link over Bluetooth (the PC as central, same bond), the HID
//! remote control (same bond), ANCS/AMS (allowed with the pairing), PBAP (the contacts prompt),
//! calls setup (one UAC prompt) and HFP, then the app's own iOS permissions. Nothing cached is
//! used: the phone's addresses come live from the bond, Windows' records or the cable.
//!
//! Prompt order on the iPhone: the pairing request, notification sharing (iOS, from
//! `RequiresANCS`), contacts sharing (PBAP), then the app's permissions; on the PC only UAC.
//!
//! Commands: `pair_status` -> `{needed, progress}`, `pair_qr` -> `{svg, url}`, `pair_start` ->
//! `Progress`, `pair_cancel`. Event: `pair://progress` (`Progress`).
//!
//! Setup's messages (newline JSON) go both ways on two channels: the setup service's message
//! characteristic (`bluetooth::setup_gatt::MESSAGE_UUID`, before any data link exists) and `_pair`
//! on the data link (the cable, or the Bluetooth and Wi-Fi links that come up once the run has
//! its bond). Every line goes out on both; the phone answers on both.
//!
//! The moment the run has its bond, the data link may use Bluetooth and Wi-Fi and the Wi-Fi probe
//! runs in the background ([`start_early`]) while the remaining steps go on; the run's end gives
//! it back to setup's hold unless setup completed. Not in wired mode.
//!
//! PC to phone: `{"type":"setup","complete":bool,"lost"?:true}` (the sticky verdict, the answer to
//! every hello; `lost` when a finished setup was lost), `{"type":"progress", ...Progress}` (the
//! same `shown()` progress the desktop renders, on every change), `{"type":"permission","id"}`
//! (one app permission, sent again on every hello until answered), `{"type":"file_access"}` (the
//! drive picker, sent again on every hello until answered), `{"type":"grant",...}` and
//! `{"type":"hid","name"}`.
//!
//! Phone to PC: `{"type":"hello"}` (on every connect: asks for the setup state),
//! `{"type":"permission","id","outcome","status"}`, `{"type":"file_access","outcome":"done"|"skipped",
//! "count"}`, `{"type":"status","permissions":{id:status}}`
//! (the real authorization states, on every hello and return to the foreground: a permission
//! already decided completes its step at once), `{"type":"foreground"}`, `{"type":"skip","step"}`
//! and `{"type":"log","lines"}`.
//!
//! The sticky state is `setup.json`: `{"complete":true}` once finished, else `{"complete":false,
//! "token","steps":[[id,state]]}`, so a setup left part way resumes after a restart at its first
//! unfinished step with the same code, never asking to pair again while the bond exists.
//!
//! Each pairing path and what Windows showed go to `%LOCALAPPDATA%\Tetherly\logs\pairing.log`.

use crate::ui::App;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::host::{Event as HostEvent, Host, State as RowState};

pub const EVENT: &str = "pair://progress";
/// `{needed}`: setup completeness changed (a lost bond shows setup again).
pub const NEEDED_EVENT: &str = "pair://needed";
pub const SERVICE: &str = "_pair";
pub const URL_VERSION: &str = "3";

// URL, token and QR (pure)

/// What the QR code carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    pub token: String,
    pub pc_name: String,
    /// The PC's Bluetooth address, 12 hex digits.
    pub pc_addr: Option<String>,
}

/// 128 random bits as 32 lowercase hex digits.
pub fn new_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn valid_token(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn unpct(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `tetherly://pair?v=3&t=<token>&n=<pc name>&a=<pc address>`. `v=3` keeps it apart from the
/// clipboard's own `v=2` pairing link on the same scheme.
pub fn pair_url(p: &Payload) -> String {
    let mut s = format!("tetherly://pair?v={URL_VERSION}&t={}&n={}", p.token, pct(&p.pc_name));
    if let Some(a) = &p.pc_addr {
        s.push_str(&format!("&a={a}"));
    }
    s
}

pub fn parse_url(url: &str) -> Option<Payload> {
    let rest = url.strip_prefix("tetherly://pair?")?;
    let mut q = std::collections::HashMap::new();
    for kv in rest.split('&') {
        let (k, v) = kv.split_once('=')?;
        q.insert(k, unpct(v)?);
    }
    if q.get("v").map(String::as_str) != Some(URL_VERSION) {
        return None;
    }
    let token = q.remove("t").filter(|t| valid_token(t))?;
    Some(Payload { token, pc_name: q.remove("n").unwrap_or_default(), pc_addr: q.remove("a").filter(|a| a.len() == 12 && a.bytes().all(|c| c.is_ascii_hexdigit())) })
}

/// The QR code as SVG: dark on white whatever the theme (scanners want that), 4-module quiet zone.
pub fn qr_svg(text: &str) -> Result<String, String> {
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M).map_err(|e| e.to_string())?;
    let w = code.width();
    let colors = code.to_colors();
    let q = 4;
    let size = w + 2 * q;
    let mut d = String::new();
    for y in 0..w {
        let mut x = 0;
        while x < w {
            if colors[y * w + x] == qrcode::Color::Dark {
                let start = x;
                while x < w && colors[y * w + x] == qrcode::Color::Dark {
                    x += 1;
                }
                d.push_str(&format!("M{} {}h{}v1h-{}z", start + q, y + q, x - start, x - start));
            } else {
                x += 1;
            }
        }
    }
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" shape-rendering=\"crispEdges\"><rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/><path d=\"{d}\" fill=\"#000\"/></svg>"
    ))
}

// steps and the planner (pure)

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepId {
    /// The app's own Bluetooth permission: iOS asks the moment the app first uses Bluetooth,
    /// which is the scan for this PC.
    AppBluetooth,
    Pair,
    Notifications,
    Classic,
    Link,
    Remote,
    Contacts,
    Calls,
    PermPhotos,
    PermContacts,
    PermCamera,
    PermMicrophone,
    PermLocalNetwork,
    PermNotifications,
    /// The libraries the drive shows (Music, Calendars, Reminders): asked last, just before the
    /// drive picker, since only the drive uses them.
    PermMusic,
    PermCalendars,
    PermReminders,
    /// The drives the phone serves to this PC: the user picks them on the iPhone.
    FileAccess,
}

impl StepId {
    /// Run order, which is the order of the prompts the user sees, one step each: the app's
    /// Bluetooth permission, the one pairing request, notification sharing (iOS asks right after
    /// the pairing), contacts sharing, the PC's UAC prompt, then each of the app's permissions.
    /// The silent steps (calls link, data link, keyboard) sit where they run, as sub-steps.
    // No keyboard step: remote control reuses the one bond and needs the cable or Wi-Fi too,
    // so it sets itself up the first time it is used, never during setup.
    // Setup pairs once, keeps that link, and gathers permissions only (the app's
    // and the two Bluetooth grants). No feature is started or tested here: no calls; they run
    // after setup on the one bond. The data link and the Wi-Fi probe are no steps either: they
    // start in the background the moment the bond is made ([`start_early`]) and never hold up
    // a step.
    // local network comes first, before Bluetooth: the Wi-Fi probe needs it from the start, and
    // the phone asks for it as soon as the code is scanned. File access comes last: it is the
    // longest prompt, needs no other grant, and can be skipped
    pub const ALL: [StepId; 15] = [
        StepId::PermLocalNetwork,
        StepId::AppBluetooth,
        StepId::Pair,
        StepId::Notifications,
        StepId::Classic,
        StepId::Contacts,
        StepId::PermPhotos,
        StepId::PermContacts,
        StepId::PermCamera,
        StepId::PermMicrophone,
        StepId::PermNotifications,
        StepId::PermMusic,
        StepId::PermCalendars,
        StepId::PermReminders,
        StepId::FileAccess,
    ];

    pub fn title(self) -> &'static str {
        match self {
            StepId::AppBluetooth => i18n::t("setup.steps.appBluetooth"),
            StepId::Pair => i18n::t("setup.steps.pair"),
            StepId::Notifications => i18n::t("setup.steps.notifications"),
            StepId::Classic => i18n::t("setup.steps.classic"),
            StepId::Link => i18n::t("setup.steps.link"),
            StepId::Remote => i18n::t("setup.steps.remote"),
            StepId::Contacts => i18n::t("setup.steps.contacts"),
            StepId::Calls => i18n::t("setup.steps.calls"),
            StepId::PermPhotos => i18n::t("setup.steps.permPhotos"),
            StepId::PermContacts => i18n::t("setup.steps.permContacts"),
            StepId::PermCamera => i18n::t("setup.steps.permCamera"),
            StepId::PermMicrophone => i18n::t("setup.steps.permMicrophone"),
            StepId::PermLocalNetwork => i18n::t("setup.steps.permLocalNetwork"),
            StepId::PermNotifications => i18n::t("setup.steps.permNotifications"),
            StepId::PermMusic => i18n::t("setup.steps.permMusic"),
            StepId::PermCalendars => i18n::t("setup.steps.permCalendars"),
            StepId::PermReminders => i18n::t("setup.steps.permReminders"),
            StepId::FileAccess => i18n::t("setup.steps.fileAccess"),
        }
    }

    /// No prompt of its own: shown small, under the step it follows.
    pub fn sub(self) -> bool {
        matches!(self, StepId::Classic | StepId::Link | StepId::Remote)
    }

    /// The app permission a step asks for (`PermissionID` raw values on the iPhone).
    pub fn permission(self) -> Option<&'static str> {
        Some(match self {
            StepId::PermPhotos => "photos",
            StepId::PermContacts => "contacts",
            StepId::PermCamera => "camera",
            StepId::PermMicrophone => "microphone",
            StepId::PermLocalNetwork => "localNetwork",
            StepId::PermNotifications => "notifications",
            StepId::PermMusic => "music",
            StepId::PermCalendars => "calendars",
            StepId::PermReminders => "reminders",
            _ => return None,
        })
    }

    /// Steps that must be done first.
    pub fn deps(self) -> &'static [StepId] {
        match self {
            StepId::AppBluetooth | StepId::PermLocalNetwork => &[],
            StepId::Pair => &[StepId::AppBluetooth],
            StepId::Calls => &[StepId::Classic],
            StepId::Contacts => &[StepId::Classic],
            _ => &[StepId::Pair],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    Running,
    Done,
    /// The user does something (on the iPhone or this PC); `detail` says what.
    Needs,
    /// A grant iOS never answers (notifications, contacts sync) that the user chose to leave off
    /// for now: not blocking, and the background check flips it to done once it works.
    Skipped,
}

impl StepState {
    /// Lets the steps after it go, and counts for a finished setup.
    pub fn settled(self) -> bool {
        matches!(self, StepState::Done | StepState::Skipped)
    }
}

/// What is already in place when a run starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The cable is up: the phone on the other end is the one being set up.
    pub wired: bool,
    /// The data link's Bluetooth transport is up (the LE bond works now).
    pub bt_link_up: bool,
    /// Windows has an LE bond with an iPhone.
    pub le_bonded: bool,
    /// Windows has a classic pairing with the iPhone.
    pub classic_paired: bool,
    /// The Hands-Free channel is free and HFP is connected.
    pub calls_up: bool,
    /// Contacts were pulled over PBAP with the current classic pairing.
    pub contacts_synced: bool,
    pub ancs_subscribed: bool,
    pub hid_connected: bool,
}

/// Each step and whether it is satisfied already (skipped at once). Pair runs unless the cable is
/// up and the bond exists: over the air only the phone that scanned this code may finish the run
/// (with a bond its token write is all it takes, no prompt). Each app permission always asks
/// the phone (instant when its dialog was answered before).
pub fn plan(f: &Facts) -> Vec<(StepId, bool)> {
    StepId::ALL
        .iter()
        .map(|&s| {
            let done = match s {
                // the code is the only way in: the token write runs every time (no prompt with a bond)
                StepId::AppBluetooth | StepId::Pair => false,
                StepId::Link => f.bt_link_up,
                StepId::Classic => f.classic_paired,
                StepId::Calls => f.classic_paired && f.calls_up,
                // always runs (a quick pull when sync is allowed): a contacts cache or a classic
                // pairing left from before says nothing about this phone allowing it now
                StepId::Contacts => false,
                StepId::Notifications => f.ancs_subscribed,
                StepId::Remote => f.hid_connected,
                _ => false,
            };
            (s, done)
        })
        .collect()
}

/// A step that needs Bluetooth (the pairing, what rides the bond, and the grants iOS gives the
/// paired PC). Wired mode skips these; "Pair Bluetooth" runs only these.
pub fn bluetooth_step(s: StepId) -> bool {
    matches!(
        s,
        StepId::AppBluetooth | StepId::Pair | StepId::Notifications | StepId::Classic | StepId::Link | StepId::Remote | StepId::Contacts | StepId::Calls
    )
}

/// What a run does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// Every step: the Bluetooth pairing, then the permissions.
    Full,
    /// Wired mode: over the cable, the Bluetooth steps skipped.
    Wired,
    /// "Pair Bluetooth" after a wired setup: only the Bluetooth steps, over the link that is up.
    Bluetooth,
}

/// How a run starts a step: `Some(state)` when it is settled from the start, None when it runs.
pub fn preset(mode: RunMode, s: StepId) -> Option<StepState> {
    match mode {
        RunMode::Full => None,
        RunMode::Wired => bluetooth_step(s).then_some(StepState::Skipped),
        // the permissions were answered in the wired setup
        RunMode::Bluetooth => (!bluetooth_step(s)).then_some(StepState::Done),
    }
}

/// The detail of a Bluetooth step wired mode skipped.
pub fn wired_skip_text() -> &'static str {
    i18n::t("setup.backend.wiredSkip")
}
/// Wired mode while the cable is out. Says "this PC", so the row reads "Needs you".
pub fn plug_text() -> &'static str {
    i18n::t("setup.backend.plugCable")
}
/// "Pair Bluetooth" with no link to the phone.
pub fn no_link_text() -> &'static str {
    i18n::t("setup.backend.noLink")
}

/// The first dependency of `s` not done, given the states so far.
pub fn blocked_by(s: StepId, done: &dyn Fn(StepId) -> bool) -> Option<StepId> {
    s.deps().iter().copied().find(|d| !done(*d))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StepView {
    pub id: StepId,
    pub title: String,
    /// A silent step, shown small.
    pub sub: bool,
    /// A button the row shows: `grant_off` (a grant was refused; continue without it).
    pub action: Option<String>,
    pub state: StepState,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct Progress {
    pub running: bool,
    /// The last run ended (ok or not).
    pub finished: bool,
    /// Every step is done.
    pub ok: bool,
    pub steps: Vec<StepView>,
    /// A note over the checklist: the iPhone must forget this PC's old pairing first.
    #[serde(default)]
    pub notice: Option<String>,
    /// Wired mode: setup runs over the cable with no Bluetooth pairing (`setup.json` `wired`).
    #[serde(default)]
    pub wired: bool,
    /// The cable to the phone is up now.
    #[serde(default)]
    pub cable: bool,
    /// This run is "Pair Bluetooth" after a wired setup: only the Bluetooth steps run.
    #[serde(default)]
    pub upgrade: bool,
    /// Wired is the only way on this PC (no Bluetooth adapter, no LE peripheral role, or a radio
    /// that does not turn on): setup is in wired mode and the page offers no other way.
    #[serde(default)]
    pub wired_only: bool,
    /// The iPhone forgot this PC in its Bluetooth settings while Windows kept the bond: the
    /// Bluetooth part is lost, the rest of setup holds. "Pair Bluetooth" pairs it again.
    #[serde(default)]
    pub bt_forgot: bool,
    /// Repair Bluetooth waits for the user to forget this PC on the iPhone (Done there, or
    /// Continue here).
    #[serde(default)]
    pub repair_wait: bool,
    /// Repair Bluetooth's pairing has not started a while after the code went out: what to
    /// check, shown under the rows on both screens.
    #[serde(default)]
    pub repair_hint: Option<String>,
    /// Repair Bluetooth skipped the forget step (the iPhone showed it holds no pairing): one
    /// line on both screens saying so.
    #[serde(default)]
    pub repair_note: Option<String>,
    /// Which run this is (its start, Unix ms; 0 before any): the phone tells a new run from the
    /// one whose sheet the user closed.
    #[serde(default)]
    pub run_id: u64,
}

impl Progress {
    /// What both checklists show: one row per prompt. The app's Bluetooth permission and the
    /// pairing request read as one step ("Bluetooth pairing", carrying whichever still waits on
    /// the user), and the silent steps are not listed.
    pub fn shown(&self) -> Progress {
        let app_bt = self.steps.iter().find(|s| s.id == StepId::AppBluetooth).cloned();
        let steps = self
            .steps
            .iter()
            // a silent step shows while it needs the user: never a silent wait
            .filter(|s| (!s.sub || s.state == StepState::Needs) && s.id != StepId::AppBluetooth)
            .map(|s| match (&app_bt, s.id) {
                (Some(a), StepId::Pair) if a.state != StepState::Done => {
                    StepView { id: s.id, title: s.title.clone(), sub: false, action: a.action.clone(), state: a.state, detail: a.detail.clone() }
                }
                _ => s.clone(),
            })
            .collect();
        Progress { steps, ..self.clone() }
    }

    fn fresh() -> Progress {
        Progress { steps: StepId::ALL.iter().map(|&id| StepView { id, title: id.title().into(), sub: id.sub(), action: None, state: StepState::Waiting, detail: None }).collect(), ..Progress::default() }
    }
}

// runtime state

static PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static WAKE_M: Mutex<u64> = Mutex::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static TOKEN: Mutex<Option<String>> = Mutex::new(None);
static APP: OnceLock<App> = OnceLock::new();

/// The app, once setup has seen it (for modules with no handle of their own).
pub fn app_handle() -> Option<App> {
    APP.get().cloned()
}
/// The step whose detail the data link's pairing notes go to.
static CURRENT: Mutex<Option<StepId>> = Mutex::new(None);
/// The step the run is on, also while it waits between tries (`CURRENT` is only set during a
/// try): the background grant check leaves the contacts pull to the step while it is on it.
static RUN_AT: Mutex<Option<StepId>> = Mutex::new(None);

/// The pairing service while a run needs it.
#[cfg(windows)]
static SERVER: Mutex<Option<bluetooth::setup_gatt::SetupServer>> = Mutex::new(None);
/// The last token write on the pairing service: the phone's device id and whether it matched.
static BLE_TOKEN: Mutex<Option<(String, bool)>> = Mutex::new(None);
/// The devices subscribed to the setup service's messages now.
static LISTENERS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The phone this run bonded with.
static PHONE_LE: Mutex<Option<bluetooth::setup_gatt::LePhone>> = Mutex::new(None);
/// Paired classic addresses before the bond: the record bridging adds is a new one.
static CLASSIC_BEFORE: Mutex<Vec<u64>> = Mutex::new(Vec::new());

// observed from the host's events, always (cheap string checks)
static HFP_UP: AtomicBool = AtomicBool::new(false);
static ANCS_UP: AtomicBool = AtomicBool::new(false);
/// The phone answered an ANCS subscription with its "sharing off" refusal since the last
/// subscription: the only answer that says notifications are off. A request that got no answer
/// (a hang, a dropped link) says nothing.
static ANCS_REFUSED: AtomicBool = AtomicBool::new(false);
/// The line the notifications row prints when the phone refuses ANCS for sharing
/// (`bluetooth::ancs::driver::SHARING_OFF`).
const SHARING_OFF_LINE: &str = "notification sharing is off on the iPhone";
static HID_UP: AtomicBool = AtomicBool::new(false);
static HID_NAME: Mutex<Option<String>> = Mutex::new(None);
static TO_PHONE: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>> = Mutex::new(None);
/// The phone answered one permission request: its id and outcome.
static PERM: Mutex<Option<(String, String)>> = Mutex::new(None);
/// The permission the run waits on: asked again on every hello until answered.
static PENDING_PERM: Mutex<Option<String>> = Mutex::new(None);
/// The phone answered the file access step: `Some(n)` locations granted, `None` skipped.
static FILES: Mutex<Option<Option<u32>>> = Mutex::new(None);
/// The file access step waits on the phone: asked again on every hello until answered.
static PENDING_FILES: AtomicBool = AtomicBool::new(false);
/// How many locations the phone reported for the done row.
static FILES_GRANTED: AtomicU32 = AtomicU32::new(0);
/// The phone's last report of its permissions' real states (`PermissionStatus` raw values).
static PERM_STATUS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// The phone reached the pairing service (subscribed, wrote, or logged): its app has Bluetooth.
static PHONE_SEEN: AtomicBool = AtomicBool::new(false);
/// Live from the cable (general info's lockdown snapshot of this session): BR/EDR address, name.
static CABLE: Mutex<Option<(Option<u64>, Option<String>)>> = Mutex::new(None);

const NOTIF_ROWS: [&str; 3] = ["notifications-media", "notifications", "media-controls"];
const NOTIF_FEATURE: &str = "notifications";
/// The notifications row this run started for its grant check.
static NOTIF_BY_SETUP: AtomicBool = AtomicBool::new(false);

/// The notifications step is over: its probe ends, and the row it started stops unless setup is
/// complete and the cards want it (the cards decide; a card that is off stops it).
fn end_notifications_probe(host: &Host) {
    if !crate::featuregate::probing(NOTIF_FEATURE) && !NOTIF_BY_SETUP.load(Ordering::SeqCst) {
        return;
    }
    crate::featuregate::setup_probe(NOTIF_FEATURE, false);
    NOTIF_BY_SETUP.store(false, Ordering::SeqCst);
    if let Some(app) = APP.get() {
        crate::featuregate::republish_now(app);
    }
    crate::uiwin::spawn_apply(host);
}
const HID_ROW: &str = "remote-control";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wake() {
    *lock(&WAKE_M) += 1;
    WAKE.notify_all();
}

/// Waits until `ok()` or `limit` ran out (or cancel); re-checks on every wake and at least every
/// `tick`. Returns `ok()`.
fn wait_for(limit: Duration, tick: Duration, ok: impl Fn() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if ok() {
            return true;
        }
        if CANCEL.load(Ordering::SeqCst) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return ok();
        }
        let g = lock(&WAKE_M);
        let _ = WAKE.wait_timeout(g, left.min(tick));
    }
}

fn token() -> String {
    lock(&TOKEN).get_or_insert_with(new_token).clone()
}

/// The setup screen's QR code changed (a new code): it fetches `pair_qr` again.
pub const QR_EVENT: &str = "pair://qr";

/// A new setup code, everywhere at once: the code the pairing service checks and the QR code on
/// screen, so a code shown is always the code checked.
fn rotate_code() {
    let t = new_token();
    *lock(&TOKEN) = Some(t.clone());
    #[cfg(windows)]
    if let Some(s) = lock(&SERVER).as_ref() {
        s.set_token(t);
    }
    if let Some(app) = APP.get() {
        let _ = app.emit(QR_EVENT, ());
    }
}

fn snapshot() -> Progress {
    lock(&PROGRESS).get_or_insert_with(Progress::fresh).clone()
}

/// What both screens show: the checklist one row per prompt, with the notice.
fn view() -> Progress {
    let mut p = snapshot().shown();
    p.notice = notice();
    p.wired = wired_mode();
    p.cable = wired_up();
    p.upgrade = UPGRADE.load(Ordering::SeqCst);
    p.wired_only = WIRED_ONLY.load(Ordering::SeqCst);
    p.bt_forgot = FORGOT_SEEN.load(Ordering::SeqCst);
    p.repair_wait = REPAIR_WAIT.load(Ordering::SeqCst);
    p.repair_hint = (p.upgrade && REPAIR_HINT.load(Ordering::SeqCst)).then(|| repair_hint_text(&bt_name()));
    p.repair_note = (p.upgrade && REPAIR_SKIPPED.load(Ordering::SeqCst)).then(|| repair_skip_text(&bt_name()));
    p.run_id = RUN_ID.load(Ordering::SeqCst);
    p
}

/// The current or last run's id ([`Progress::run_id`]).
static RUN_ID: AtomicU64 = AtomicU64::new(0);

/// Wired mode: setup runs over the cable, with no Bluetooth pairing and no Bluetooth prompt.
static WIRED: AtomicBool = AtomicBool::new(false);
/// The run going is "Pair Bluetooth" after a wired setup.
static UPGRADE: AtomicBool = AtomicBool::new(false);

pub fn wired_mode() -> bool {
    WIRED.load(Ordering::SeqCst)
}

/// Wired is the only way on this PC, as decided when the run started (kept for that run, so
/// Bluetooth coming later changes nothing mid-run).
static WIRED_ONLY: AtomicBool = AtomicBool::new(false);
/// The last check of whether this PC can do the Bluetooth setup: 0 not checked, 1 it can, 2 it
/// cannot (wired only). Checked at launch while setup is not complete, and again before each run.
static BT_CHECK: AtomicU8 = AtomicU8::new(0);

/// Pure: a run that starts now is wired only. Never for "Pair Bluetooth" (it is the Bluetooth
/// steps) or once setup is complete (wired mode stays as it is, and Pair Bluetooth offers the rest).
pub fn starts_wired_only(complete: bool, upgrade: bool, bt_blocked: bool) -> bool {
    bt_blocked && !complete && !upgrade
}

/// Checks the Bluetooth setup now (blocking: the radio is turned on when it is off) and keeps
/// the answer for the next run.
#[cfg(windows)]
fn check_bt_setup() -> u8 {
    let why = bluetooth::adapter::setup_blocker_now();
    log(serde_json::json!({ "bluetooth_setup": why.unwrap_or("possible") }));
    let v = if why.is_some() { 2 } else { 1 };
    BT_CHECK.store(v, Ordering::SeqCst);
    v
}
#[cfg(not(windows))]
fn check_bt_setup() -> u8 {
    BT_CHECK.store(1, Ordering::SeqCst);
    1
}

/// Before a run starts: wired mode by itself when wired is the only way. `known`: the answer to
/// use (None: not checked yet, decided later in the run). No restart: the run has not started.
fn settle_wired_only(known: u8) {
    if known == 0 {
        return;
    }
    let only = starts_wired_only(complete(), UPGRADE.load(Ordering::SeqCst), known == 2);
    WIRED_ONLY.store(only, Ordering::SeqCst);
    if !only || WIRED.swap(true, Ordering::SeqCst) {
        return;
    }
    log(serde_json::json!({ "wired_mode": true, "why": "this PC cannot do the Bluetooth setup" }));
    gate_link();
    save_partial();
    if !QUICK.load(Ordering::SeqCst) {
        stop_server();
    }
}

/// `setup.json` with this PC's wired mode choice in it.
pub fn with_wired(mut v: serde_json::Value, wired: bool) -> serde_json::Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("wired".into(), wired.into());
    }
    v
}

/// The wired mode choice `setup.json` keeps.
pub fn stored_wired_in(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.get("wired")?.as_bool()).unwrap_or(false)
}

// the iPhone app (installed over the cable, or the user says it is there)

/// The Tetherly app is on the iPhone: installed from this PC, or the user chose "Already
/// installed". Until it is, setup opens on the install step, before the QR code. Kept in
/// `setup.json` (`ios_app`); "Pair a New iPhone" clears it.
static IOS_APP: AtomicBool = AtomicBool::new(false);

/// What `setup.json` keeps. A file from before the install step: a finished setup had the app.
pub fn stored_ios_app_in(v: Option<&serde_json::Value>) -> bool {
    let Some(v) = v else { return false };
    v.get("ios_app").and_then(|b| b.as_bool()).or_else(|| v.get("complete")?.as_bool()).unwrap_or(false)
}

/// Pure: the install step shows before the QR code.
pub fn app_step_needed(complete: bool, ios_app: bool) -> bool {
    !complete && !ios_app
}

#[derive(Serialize)]
pub struct AppStep {
    pub needed: bool,
}

pub fn pair_app_status() -> AppStep {
    AppStep { needed: app_step_needed(complete(), IOS_APP.load(Ordering::SeqCst)) }
}

/// The install step is done: `how` is `installed` (from this PC) or `skipped` ("Already
/// installed"). Kept in `setup.json`, so the step does not show again.
pub fn pair_app_done(how: String) -> Result<(), String> {
    if how != "installed" && how != "skipped" {
        return Err("how must be installed or skipped".into());
    }
    IOS_APP.store(true, Ordering::SeqCst);
    log(serde_json::json!({ "ios_app": how }));
    let v = read_setup().filter(|v| v.is_object()).unwrap_or_else(|| serde_json::json!({ "complete": complete() }));
    write_setup(v);
    Ok(())
}

// the iPhone forgot this PC (Windows kept the bond)

/// The iPhone no longer has this PC in its Bluetooth settings, while Windows still has the bond:
/// the Bluetooth part of setup is lost, the rest holds (Wi-Fi and cable features keep working).
/// Set only on definitive evidence ([`crate::btsession::forgot_confirmed`]); cleared by a
/// Bluetooth session that works or a Pair Bluetooth run that finishes. Kept in `setup.json`
/// (`bt_forgot`), so a restart neither forgets it nor reads the bond Pair Bluetooth removed as a
/// lost setup.
static BT_FORGOT: AtomicBool = AtomicBool::new(false);
/// The phone itself said so (not only a Pair Bluetooth run that removed the bond): the main
/// window's alert. Cleared with [`BT_FORGOT`].
static FORGOT_SEEN: AtomicBool = AtomicBool::new(false);

pub fn bt_forgot() -> bool {
    BT_FORGOT.load(Ordering::SeqCst)
}

/// What `setup.json` keeps.
pub fn stored_forgot_in(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.get("bt_forgot")?.as_bool()).unwrap_or(false)
}

/// Pure: the evidence may mark the Bluetooth part lost. Only after a complete Bluetooth setup,
/// never during a run or a removal, only for Tetherly's own phone, and only while Windows still
/// holds the bond (without it the bond-loss path decides).
pub fn forgot_applies(complete: bool, wired: bool, busy: bool, known_phone: bool, windows_bond: Option<bool>) -> bool {
    complete && !wired && !busy && known_phone && windows_bond == Some(true)
}

/// From [`crate::btsession`]: the phone answered that it has no bond with this PC. Logged every
/// time; marks the Bluetooth part lost once `confirmed` and [`forgot_applies`]. Blocking (reads
/// Windows' records); off the host's thread.
pub fn bt_forgot_evidence(detail: &str, hits: &[u64], confirmed: bool) {
    #[cfg(windows)]
    bluetooth::com::ensure_mta();
    let known = known_phone_le();
    #[cfg(windows)]
    let device = bluetooth::ancs::pairing::hint().map(|h| h.id);
    #[cfg(not(windows))]
    let device: Option<String> = None;
    let known_phone = device.as_deref().is_some_and(|d| known_le(&known, d));
    if confirmed {
        *lock(&NO_BOND_AT) = Some(Instant::now());
    }
    let windows_bond = if confirmed { le_bond_read() } else { None };
    let applies = forgot_applies(complete(), wired_mode(), busy(), known_phone, windows_bond);
    let mark = confirmed && applies;
    log(serde_json::json!({
        "bt_forgot_evidence": detail, "hits_ms": hits, "confirmed": confirmed, "device": device,
        "known_phone": known_phone, "windows_bond": windows_bond, "sessions": crate::btsession::rows_up(), "marked": mark,
    }));
    if !mark || FORGOT_SEEN.swap(true, Ordering::SeqCst) {
        return;
    }
    BT_FORGOT.store(true, Ordering::SeqCst);
    log(serde_json::json!({ "bt_forgot": true, "why": "the iPhone answered twice that it has no bond with this PC" }));
    store(true);
    publish();
    if let Some(app) = APP.get() {
        crate::featuregate::republish_now(app);
        // definite: the clean re-pair runs at once
        if !AUTO.load(Ordering::SeqCst) {
            clean_repair(app, "the iPhone answered twice that it has no bond with this PC (ATT)");
        }
    }
}

/// When ANCS last answered, definitively, that the phone holds no bond with this PC.
static NO_BOND_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// When a Bluetooth session with the phone last worked.
static WORKS_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Evidence older than this says nothing about the phone now.
const NO_PAIRING_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Pure: the iPhone holds no pairing with this PC, so Repair Bluetooth has nothing for the user
/// to forget. `forgot_seen`: the definitive no-bond verdict; `no_bond_age`: since ANCS last
/// answered without a bond; `request_age`: since the phone last asked to pair over classic (the
/// auth guard saw a numeric comparison: a phone pairing anew holds no pairing); `works_age`:
/// since a session last worked (evidence from before that is old news).
pub fn phone_has_no_pairing(forgot_seen: bool, no_bond_age: Option<Duration>, request_age: Option<Duration>, works_age: Option<Duration>) -> bool {
    let fresh = |a: Option<Duration>| a.is_some_and(|a| a < NO_PAIRING_WINDOW && works_age.is_none_or(|w| a < w));
    forgot_seen || fresh(no_bond_age) || fresh(request_age)
}

fn no_pairing_evidence() -> bool {
    let age = |m: &Mutex<Option<Instant>>| lock(m).map(|t| t.elapsed());
    #[cfg(windows)]
    let request = bluetooth::authguard::phone_request_age();
    #[cfg(not(windows))]
    let request = None;
    phone_has_no_pairing(FORGOT_SEEN.load(Ordering::SeqCst), age(&NO_BOND_AT), request, age(&WORKS_AT))
}

/// Repair Bluetooth's note when the forget step was skipped.
pub fn repair_skip_text(pc: &str) -> String {
    i18n::tf("repair.skipNote", &[("pc", &pc)])
}

/// Repair Bluetooth skipped the forget step on this run.
static REPAIR_SKIPPED: AtomicBool = AtomicBool::new(false);

/// A Bluetooth session with the phone works: the bond is fine on both sides.
pub fn bt_works(why: &str) {
    *lock(&WORKS_AT) = Some(Instant::now());
    FORGOT_SEEN.store(false, Ordering::SeqCst);
    if !BT_FORGOT.swap(false, Ordering::SeqCst) {
        return;
    }
    log(serde_json::json!({ "bt_forgot": false, "why": why }));
    if complete() {
        store(true);
    }
    publish();
}

// the clean re-pair: the iPhone forgot this PC, Windows kept the bond

/// An automatic clean re-pair runs: from the verdict until its pairing run ends.
static AUTO: AtomicBool = AtomicBool::new(false);
/// An unpair Windows has not finished is tried again this often, this many times in all.
const STRIP_RETRY: Duration = Duration::from_secs(2);
const STRIP_TRIES: u32 = 3;

/// Pure: a verdict of [`bluetooth::stale`] starts the clean re-pair. Only after a complete
/// Bluetooth setup (not wired mode, which has no bond to lose), never during a run, a removal or
/// another clean re-pair, and only while Windows still holds the LE bond (without it there are no
/// old keys, and the bond-loss path decides).
pub fn stale_applies(complete: bool, wired: bool, busy: bool, windows_bond: Option<bool>) -> bool {
    complete && !wired && !busy && windows_bond == Some(true)
}

/// Pure: the LE ids `phone-bluetooth.json` keeps after a strip: those Windows still has paired
/// (an unpair that did not finish), so a later strip finds them. Everything else goes.
pub fn still_known(known: &[String], left: &[String]) -> Vec<String> {
    known.iter().filter(|k| left.iter().any(|l| l.eq_ignore_ascii_case(k))).cloned().collect()
}

/// What [`strip_bluetooth`] cleared, for the log.
#[derive(Debug, Default, Serialize)]
pub struct Strip {
    /// LE records unpaired.
    pub le: Vec<String>,
    /// The classic record unpaired.
    pub classic: Option<String>,
    /// Records Windows still has paired after every try.
    pub left: Vec<String>,
    pub tries: u32,
    pub errors: Vec<String>,
    /// LE ids `phone-bluetooth.json` kept.
    pub known_kept: usize,
}

/// The phone's records Windows still has paired: its known LE records and its classic record.
#[cfg(windows)]
fn windows_left(known: &[String], phone: &bluetooth::bond::KnownPhone) -> Vec<String> {
    let mut left: Vec<String> = bluetooth::devices::find_le_by_pairing(true)
        .unwrap_or_default()
        .iter()
        .filter_map(|d| d.Id().ok().map(|i| i.to_string()))
        .filter(|id| known_le(known, id))
        .collect();
    left.extend(phone.classic.iter().filter(|a| bluetooth::classic::is_paired(**a)).map(|a| bluetooth::addr::format_bt_address(*a)));
    left
}

/// The phone's in-memory Bluetooth state in this flow: the setup bond and token, its classic
/// records, the sessions it saw (ANCS, HFP, HID), the old-pairing guesses, and the grants iOS
/// keeps per pairing (notification sharing and contacts sync are switches on the iPhone's entry
/// for this PC, so a new pairing asks for both again).
fn reset_bluetooth_state() {
    *lock(&BLE_TOKEN) = None;
    *lock(&PHONE_LE) = None;
    lock(&CLASSIC_BEFORE).clear();
    ANCS_UP.store(false, Ordering::SeqCst);
    HFP_UP.store(false, Ordering::SeqCst);
    HID_UP.store(false, Ordering::SeqCst);
    *lock(&HID_NAME) = None;
    *lock(&BONDED_AT) = None;
    *lock(&CONTACTS_PULLS) = PullPace::default();
    CONTACTS_UNREACHABLE.store(0, Ordering::SeqCst);
    ANCS_REFUSED.store(false, Ordering::SeqCst);
    NOTIF_BY_SETUP.store(false, Ordering::SeqCst);
    HID_BY_SETUP.store(false, Ordering::SeqCst);
    NO_PROMPT_FAILS.store(0, Ordering::SeqCst);
    STALE.store(false, Ordering::SeqCst);
    *lock(&NO_BOND_AT) = None;
    *lock(&WORKS_AT) = None;
    {
        let mut g = lock(&GRANTS);
        g.notifications = None;
        g.contacts = None;
    }
    lock(&SKIP).retain(|s| !matches!(s, StepId::Notifications | StepId::Contacts));
}

/// Clears everything this PC caches about the phone's Bluetooth, so a new pairing starts from
/// nothing (used by the clean re-pair and by "Pair a New iPhone"). Blocking (WinRT); off the UI
/// thread. In order:
///
/// 1. Windows: every LE record the phone was known by (setup's bond, the ANCS device, the link's
///    last address, each address recorded in `phone-bluetooth.json`), its classic record and that
///    one's CTKD LE record, through `DeviceInformationPairing.UnpairAsync`
///    ([`bluetooth::bond::forget_tetherly_phone`]); read back and tried again every
///    [`STRIP_RETRY`] while any is still paired. Unpairing also drops Windows' GATT cache for the
///    record (Windows keeps it for paired devices only; there is no other public API for it) and
///    the old classic device instance, with the in-box Hands-Free and A2DP drivers the calls setup
///    disabled on it; the new instance gets them enabled, and the run frees them again
///    (`CLASSIC_REPAIRED`). No registry access, no elevation.
/// 2. `%APPDATA%\Tetherly\phone-bluetooth.json`: only records still paired stay ([`still_known`]).
/// 3. `%LOCALAPPDATA%\Tetherly\ancs-phone.txt` and the ANCS hint in memory.
/// 4. The link service's open carriers and the phone's last LE address.
/// 5. The data link's Bluetooth facts (`datalink.json` `bluetooth_known`, `bluetooth_bonded`, the
///    Bluetooth speed, Bluetooth as the last link) and its Bluetooth session.
/// 6. `identity.json`'s Bluetooth name reads (the classic address stays, see
///    [`crate::uiwin::forget_bluetooth_identity`]).
/// 7. This flow's Bluetooth state and the grants tied to the pairing ([`reset_bluetooth_state`]).
///
/// `setup.json`'s `bt_forgot` is the caller's (the clean re-pair sets it until its run ends).
fn strip_bluetooth(why: &str) -> Strip {
    let mut out = Strip::default();
    log(serde_json::json!({ "strip": "start", "why": why }));
    #[cfg(windows)]
    {
        bluetooth::com::ensure_mta();
        let phone = crate::uiwin::known_phone();
        for attempt in 1..=STRIP_TRIES {
            out.tries = attempt;
            let gone = bluetooth::bond::forget_tetherly_phone(&known_phone_le(), true, &phone);
            for id in gone.le {
                if !out.le.iter().any(|x| x.eq_ignore_ascii_case(&id)) {
                    out.le.push(id);
                }
            }
            if let Some(c) = gone.classic {
                out.classic = Some(bluetooth::addr::format_bt_address(c));
                CLASSIC_REPAIRED.store(true, Ordering::SeqCst);
            }
            out.errors.extend(gone.errors);
            out.left = windows_left(&known_phone_le(), &phone);
            if out.left.is_empty() {
                break;
            }
            log(serde_json::json!({ "strip": "still paired, trying again", "left": out.left, "try": attempt }));
            if attempt < STRIP_TRIES {
                std::thread::sleep(STRIP_RETRY);
            }
        }
        bluetooth::ancs::pairing::forget_hint();
        bluetooth::link_gatt::forget();
    }
    let kept = still_known(&known_phone_le(), &out.left);
    out.known_kept = kept.len();
    if let Some(p) = phone_le_file() {
        let _ = if kept.is_empty() { std::fs::remove_file(&p) } else { std::fs::write(&p, serde_json::to_string(&kept).unwrap_or_default()) };
    }
    // the hint file too, whatever the platform reads
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        let _ = std::fs::remove_file(std::path::PathBuf::from(l).join("Tetherly").join("ancs-phone.txt"));
    }
    if let Some(l) = datalink::Link::get() {
        l.forget_bluetooth(why);
    }
    crate::uiwin::forget_bluetooth_identity();
    reset_bluetooth_state();
    log(serde_json::json!({
        "strip": "done", "le": out.le, "classic": out.classic, "left": out.left, "tries": out.tries, "errors": out.errors,
        "known_kept": out.known_kept,
        "cleared": ["windows pairings", "phone-bluetooth.json", "ancs-phone.txt", "link carriers", "datalink bluetooth", "identity bluetooth reads", "setup bluetooth state", "grants"],
    }));
    out
}

/// The stale hold ends (a pairing run made a new bond, or the phone was removed).
fn end_stale_hold(why: &str) {
    if bluetooth::gate::stale_hold() {
        log(serde_json::json!({ "stale_hold": false, "why": why }));
        bluetooth::gate::set_stale_hold(false);
        // the forgotten bond is replaced: Bluetooth counts as set up again (kept by the caller's
        // next `setup.json` write)
        FORGOT_SEEN.store(false, Ordering::SeqCst);
        if BT_FORGOT.swap(false, Ordering::SeqCst) {
            log(serde_json::json!({ "bt_forgot": false, "why": why }));
        }
        gate_link();
    }
    bluetooth::stale::reset();
}

/// [`bluetooth::stale`]'s verdict: acts (true) or logs why not (false).
fn on_stale_verdict(v: bluetooth::stale::Verdict) -> bool {
    #[cfg(windows)]
    bluetooth::com::ensure_mta();
    let Some(app) = APP.get().cloned() else { return false };
    let windows_bond = le_bond_read();
    let busy = busy() || AUTO.load(Ordering::SeqCst);
    let acts = stale_applies(complete(), wired_mode(), busy, windows_bond);
    log(serde_json::json!({
        "stale_bond": "detected", "signal": format!("{v:?}"), "why": v.as_str(), "complete": complete(), "wired": wired_mode(),
        "busy": busy, "windows_bond": windows_bond, "link_up": any_link_up(), "acting": acts,
    }));
    if acts {
        clean_repair(&app, v.as_str());
    }
    acts
}

/// The clean re-pair: the iPhone forgot this PC while Windows kept the bond. Every automatic
/// encrypted connect with the old keys stops (the stale hold: ANCS, HID, the Bluetooth data link,
/// the automatic Bluetooth request; the auth guard refuses classic requests), everything cached
/// about the phone's Bluetooth goes ([`strip_bluetooth`]), then setup's pairing runs directly, so
/// the iPhone shows one pairing prompt: setup shows again (`pair://needed`) for its QR code. The
/// code goes over the cable only in wired mode, by the user's own Pair Bluetooth (owner's rule),
/// and this never runs in wired mode ([`stale_applies`]). Wi-Fi and cable features keep working
/// throughout. Blocking; off the UI thread.
fn clean_repair(app: &App, why: &str) {
    if AUTO.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = APP.set(app.clone());
    log(serde_json::json!({ "clean_repair": "start", "why": why }));
    bluetooth::gate::set_stale_hold(true);
    FORGOT_SEEN.store(true, Ordering::SeqCst);
    if !BT_FORGOT.swap(true, Ordering::SeqCst) {
        log(serde_json::json!({ "bt_forgot": true, "why": why }));
    }
    store(true);
    // the automatic request asks the phone to reconnect with the old bond: it ends first
    if !crate::btpair::stop(Duration::from_secs(5)) {
        log(serde_json::json!({ "clean_repair": "the automatic Bluetooth request did not stop in 5 s" }));
    }
    gate_link();
    crate::featuregate::republish_now(app);
    if let Some(host) = app.host() {
        use crate::featuregate::Requirement as R;
        host.stop_where(|id| matches!(crate::featuregate::requirement(id), R::Bluetooth | R::BluetoothAndFast));
    }
    let strip = strip_bluetooth(why);
    publish();
    let _ = app.emit(GRANTS_EVENT, grants_view());
    // setup's QR code, as after "Pair a New iPhone" (the rest of setup is offered again with its
    // answers kept)
    AUTO.store(false, Ordering::SeqCst);
    log(serde_json::json!({ "clean_repair": "setup shows", "left": strip.left.len(), "link_up": any_link_up() }));
    set_sticky(false, "the iPhone forgot this PC: pairing again");
    refresh_complete(app);
}

/// The progress last sent to the page: one the same as it is not sent again (each emit is a
/// script run in every window that listens, on the main thread).
static LAST_SENT: Mutex<String> = Mutex::new(String::new());

fn publish() {
    let p = view();
    if let Some(app) = APP.get() {
        let json = serde_json::to_string(&p).unwrap_or_default();
        let mut last = lock(&LAST_SENT);
        if *last != json {
            *last = json;
            drop(last);
            let _ = app.emit(EVENT, &p);
        }
    }
    send_phone(progress_line(&p));
}

/// The progress the desktop renders, as the phone's line.
fn progress_line(p: &Progress) -> serde_json::Value {
    let mut v = serde_json::to_value(p).unwrap_or_default();
    v["type"] = "progress".into();
    v
}

fn set(id: StepId, state: StepState, detail: Option<String>) {
    {
        let mut g = lock(&PROGRESS);
        let p = g.get_or_insert_with(Progress::fresh);
        if let Some(s) = p.steps.iter_mut().find(|s| s.id == id) {
            if s.state == state && s.detail == detail {
                return;
            }
            s.state = state;
            s.detail = detail;
        }
    }
    publish();
}

fn set_action(id: StepId, action: Option<&str>) {
    {
        let mut g = lock(&PROGRESS);
        let p = g.get_or_insert_with(Progress::fresh);
        if let Some(s) = p.steps.iter_mut().find(|s| s.id == id) {
            if s.action.as_deref() == action {
                return;
            }
            s.action = action.map(str::to_string);
        }
    }
    publish();
}

fn state_of(id: StepId) -> StepState {
    snapshot().steps.iter().find(|s| s.id == id).map(|s| s.state).unwrap_or(StepState::Waiting)
}

/// One whole line of `pairing.log`: written with one call, under a lock, so lines from threads
/// that log at once never interleave.
pub fn log_line(secs: u64, v: &serde_json::Value) -> String {
    format!("{secs} {v}\n")
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log(v: serde_json::Value) {
    use std::io::Write;
    let Some(base) = std::env::var_os("LOCALAPPDATA") else { return };
    let dir = std::path::PathBuf::from(base).join("Tetherly").join("logs");
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = log_line(secs, &v);
    let _g = lock(&LOG_LOCK);
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("pairing.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

// observers

/// From the host's sink, every event: the rows' states and events this flow waits on.
pub fn observe(ev: &HostEvent) {
    match ev {
        HostEvent::Batch(v) => v.iter().for_each(observe),
        HostEvent::State { id, state } => {
            let up = matches!(state, RowState::Running | RowState::Starting);
            let mut changed = false;
            if !up && id == "device-status" {
                *lock(&CABLE) = None;
            }
            if !up {
                if id == crate::phonewin::ROW {
                    changed |= HFP_UP.swap(false, Ordering::SeqCst);
                } else if id == HID_ROW {
                    changed |= HID_UP.swap(false, Ordering::SeqCst);
                } else if NOTIF_ROWS.contains(&id.as_str()) {
                    changed |= ANCS_UP.swap(false, Ordering::SeqCst);
                }
            }
            if changed {
                wake();
            }
        }
        HostEvent::Log { id, line, .. } if NOTIF_ROWS.contains(&id.as_str()) => {
            if line.contains("subscribed to Notification Source") {
                ancs_up();
                wake();
            } else if line.contains(SHARING_OFF_LINE) {
                if !ANCS_REFUSED.swap(true, Ordering::SeqCst) {
                    log(serde_json::json!({ "notifications": "the iPhone refused: sharing is off" }));
                }
                wake();
            } else if line.contains("disconnected:") {
                ANCS_UP.store(false, Ordering::SeqCst);
            }
        }
        HostEvent::Feature { id, kind, json } => {
            if id == "device-status" && kind == "status" {
                let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
                if v.get("via").and_then(|x| x.as_str()) == Some("usb") {
                    let addr = v.pointer("/info/bluetoothAddress").and_then(|a| a.as_str()).and_then(parse_addr);
                    let name = v.get("name").and_then(|n| n.as_str()).map(str::to_string);
                    *lock(&CABLE) = Some((addr, name));
                } else if v.get("via").is_some() {
                    *lock(&CABLE) = None;
                }
            } else if id == crate::phonewin::ROW && kind == "call" {
                let up = serde_json::from_str::<serde_json::Value>(json).ok().and_then(|v| v.get("phase")?.as_str().map(|p| p != "disconnected")).unwrap_or(false);
                HFP_UP.store(up, Ordering::SeqCst);
                wake();
            } else if id == HID_ROW && kind == "hid" {
                let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
                match v.get("event").and_then(|e| e.as_str()) {
                    Some("connected") => HID_UP.store(true, Ordering::SeqCst),
                    Some("disconnected") => HID_UP.store(false, Ordering::SeqCst),
                    Some("advertising") => *lock(&HID_NAME) = v.get("name").and_then(|n| n.as_str()).map(str::to_string),
                    _ => {}
                }
                wake();
            } else if NOTIF_ROWS.contains(&id.as_str()) {
                if kind == "connection" && json.contains("subscribed") {
                    ancs_up();
                    wake();
                } else if kind == "notification" {
                    ancs_up();
                    wake();
                } else if kind == "pin" && RUNNING.load(Ordering::SeqCst) {
                    // the PC's side of an ANCS pairing during onboarding: accept, the user taps Pair on the iPhone
                    let row = id.clone();
                    if let Some(app) = APP.get() {
                        let host = app.host().expect("the host is set before the app starts");
                        let _ = std::thread::Builder::new().name("pair-pin".into()).spawn(move || {
                            let _ = host.send_command(&row, "accept", None);
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

/// From the data link's event loop: pairing notes go to the step running, ups wake the waits.
pub fn on_datalink(e: &datalink::Event) {
    match e {
        datalink::Event::Pairing { message } => {
            if !RUNNING.load(Ordering::SeqCst) {
                return;
            }
            if let Some(id) = *lock(&CURRENT) {
                // the data link pairs on its own only when the phone did not take the setup bond
                // as the same device: the second request this flow exists to avoid
                if let (StepId::Link, Some(m)) = (id, message) {
                    log(serde_json::json!({ "step": "link", "second_pairing": m }));
                }
                // the early data link (the run's bond, [`start_early`]) is not a setup step: its
                // notes never take over the row of the step that runs
                if early() && id != StepId::Link {
                    log(serde_json::json!({ "early_link": "pairing note", "message": message, "step": id }));
                    wake();
                    return;
                }
                match message {
                    Some(m) => set(id, StepState::Needs, Some(m.clone())),
                    None => set(id, StepState::Running, None),
                }
            }
            wake();
        }
        datalink::Event::Up { transport, .. } => {
            wake();
            cable_changed();
            if transport.kind == datalink::Kind::Bluetooth {
                // the run's early link: the probe goes over it now (a Wi-Fi run that found
                // nothing up to probe over ran before it)
                if early() && !complete() {
                    datalink::Link::global().kick(datalink::Workflow::Wifi, false);
                }
                spawn_end_wired("bluetooth link up");
                // the data pair runs on the encrypted link: the bond works
                bluetooth::stale::note(bluetooth::stale::Event::Session);
            }
            // every connect: the phone hears the setup state on `_pair` (it says hello too), and
            // starts its features only once this says complete
            if lock(&TO_PHONE).is_none() && APP.get().is_some() {
                let _ = std::thread::Builder::new().name("pair-state".into()).spawn(|| {
                    // one opener wins; the others find it open
                    if matches!(open_pair_channel(), Ok(true)) {
                        tell_state();
                    }
                });
            }
        }
        datalink::Event::Down { .. } => {
            wake();
            cable_changed();
            note_near();
        }
        datalink::Event::Reach { .. } => wake(),
        datalink::Event::PhoneNet { .. } => note_near(),
        _ => {}
    }
    if matches!(e, datalink::Event::Up { .. }) {
        note_near();
    }
}

/// Pure: the phone's own report says its Bluetooth is on (`ble`, or the older `bluetooth` flag).
pub fn phone_ble_on(ble: Option<&str>, bluetooth: bool) -> bool {
    match ble {
        Some(s) => s == "on",
        None => bluetooth,
    }
}

/// The phone is demonstrably near for the stale detector: a cable or Wi-Fi session is up and the
/// phone reports its Bluetooth on over it.
fn note_near() {
    // off the link's event thread: the status read takes the link's lock
    let _ = std::thread::Builder::new().name("bt-stale-near".into()).spawn(|| {
        let st = datalink::Link::global().status();
        let other = st.transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind != datalink::Kind::Bluetooth));
        let on = st.phone_net.as_ref().is_some_and(|n| phone_ble_on(n.ble.as_deref(), n.bluetooth));
        bluetooth::stale::note(bluetooth::stale::Event::Near(other && on));
    });
}

/// Wired mode shows whether the cable is in: both screens hear a change (off the link's thread).
fn cable_changed() {
    if wired_mode() && APP.get().is_some() {
        let _ = std::thread::Builder::new().name("pair-cable".into()).spawn(publish);
    }
}

// facts

/// `00:11:22:33:44:55` (lockdown's form) as a 48-bit address.
pub fn parse_addr(s: &str) -> Option<u64> {
    let hex: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    (hex.len() == 12).then(|| u64::from_str_radix(&hex, 16).ok()).flatten().filter(|a| *a != 0)
}

fn wired_up() -> bool {
    datalink::Link::global().status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == datalink::Kind::Wired))
}

fn bt_link_up() -> bool {
    datalink::Link::global().status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == datalink::Kind::Bluetooth))
}

fn any_link_up() -> bool {
    datalink::Link::global().status().active.is_some()
}

/// The data link transports that may come up. Until setup is complete none: a Bluetooth setup's
/// only channel is the setup service, and a cable that is plugged in is not used. In wired mode
/// the cable alone. Once complete, all of them.
pub fn link_kinds(complete: bool, wired: bool) -> &'static [datalink::Kind] {
    link_kinds_with(complete, wired, false)
}

/// [`link_kinds`] with the run's early allowance (`bonded`, [`EARLY`]): once a Bluetooth setup
/// run has its bond, Bluetooth and the Wi-Fi links the probe finds may come up for the rest of
/// that run. Never in wired mode (the cable alone, as before); the cable stays out of a
/// Bluetooth setup.
pub fn link_kinds_with(complete: bool, wired: bool, bonded: bool) -> &'static [datalink::Kind] {
    use datalink::Kind;
    if complete {
        &[Kind::Wired, Kind::Wifi, Kind::Bluetooth]
    } else if wired {
        &[Kind::Wired]
    } else if bonded {
        &[Kind::Wifi, Kind::Bluetooth]
    } else {
        &[]
    }
}

/// Pure: the Wi-Fi link probe is held. Released once setup is complete, or early: from the
/// moment a Bluetooth setup run has its bond (`bonded`) until that run ends. Wired mode keeps
/// it held until setup is complete.
pub fn probe_held(complete: bool, wired: bool, bonded: bool) -> bool {
    !(complete || (bonded && !wired))
}

/// The setup run has its Bluetooth bond: the data link may use Bluetooth and Wi-Fi, and the
/// probe runs in the background, while the run's remaining steps go on. Only a run sets it; its
/// end (whatever the outcome), a removal and wired mode end it.
static EARLY: AtomicBool = AtomicBool::new(false);

fn early() -> bool {
    EARLY.load(Ordering::SeqCst)
}

/// The probe hold follows setup and the run's early allowance.
fn sync_probe_hold() {
    datalink::setup::hold_probe(probe_held(complete(), wired_mode(), early()));
}

/// The run's pairing is made (a new bond or one the phone proved it holds): the PC's link service
/// is up for it (`gate::set_setup_run`), Bluetooth and Wi-Fi are let go, and the Wi-Fi workflow
/// runs so the probe starts over whatever comes up first. Nothing here waits: the steps go on.
fn start_early() {
    if wired_mode() || complete() || EARLY.swap(true, Ordering::SeqCst) {
        return;
    }
    log(serde_json::json!({ "run": "bonded: the data link and the Wi-Fi probe start in the background" }));
    gate_link();
    let l = datalink::Link::global();
    l.kick(datalink::Workflow::Bluetooth, false);
    // the release kicks the Wi-Fi workflow; a Bluetooth up kicks it again ([`on_datalink`])
    sync_probe_hold();
}

/// The early allowance ends (the run ended, was cancelled, the iPhone was removed, wired mode):
/// the link goes back to what setup lets up and the probe is held again until setup completes.
fn end_early(why: &str) {
    if !EARLY.swap(false, Ordering::SeqCst) {
        return;
    }
    log(serde_json::json!({ "run": "early data link ends", "why": why }));
    gate_link();
    sync_probe_hold();
}

/// What `setup.json` lets up at launch, before the link starts (the run's state follows).
pub fn stored_link_kinds() -> &'static [datalink::Kind] {
    let v = read_setup();
    link_kinds(v.as_ref().and_then(|v| v.get("complete")?.as_bool()).unwrap_or(false), stored_wired_in(v.as_ref()))
}

/// The link follows setup now: a kind let go comes up, a held one goes down.
fn gate_link() {
    let kinds = link_kinds_with(complete(), wired_mode(), early());
    // the iPhone forgot this PC: no Bluetooth data link on the old bond until the re-pair's run
    let held = bluetooth::gate::stale_hold() && !bluetooth::gate::open();
    let kinds: Vec<datalink::Kind> = kinds.iter().copied().filter(|k| !(held && *k == datalink::Kind::Bluetooth)).collect();
    datalink::Link::global().allow(&kinds);
    // the status shows the phone on USB only where the cable may be used
    crate::featuregate::cable_changed();
}

#[cfg(windows)]
fn classic_any() -> Option<u64> {
    bluetooth::classic::any_paired_iphone()
}
#[cfg(not(windows))]
fn classic_any() -> Option<u64> {
    None
}

fn hf_free() -> bool {
    !phone_windows::setup::needs_admin()
}

/// Setup is complete: sticky. A run that finished sets it (kept in `setup.json`), and only a
/// confirmed loss of the bond clears it ([`loss_confirmed`]), never a link drop or one odd read
/// of Windows' records. Until it is, the hold (`bluetooth::gate`) keeps every pairing-capable
/// connection to the setup run and the feature gate holds every feature.
pub fn complete() -> bool {
    STICKY.load(Ordering::SeqCst)
}

static STICKY: AtomicBool = AtomicBool::new(false);

static KNOWN: Mutex<Option<bool>> = Mutex::new(None);

fn setup_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(std::path::PathBuf::from(base).join("Tetherly").join("setup.json"))
}

fn read_setup() -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(setup_file()?).ok()?).ok()
}

/// What `setup.json` says; None when there is none (never set up with this build).
fn stored() -> Option<bool> {
    read_setup()?.get("complete")?.as_bool()
}

/// The code of a setup left part way (the phone kept it, so it reconnects without a scan).
fn stored_token() -> Option<String> {
    read_setup()?.get("token")?.as_str().filter(|t| valid_token(t)).map(str::to_string)
}


fn write_setup(v: serde_json::Value) {
    let mut v = with_wired(v, wired_mode());
    if let Some(o) = v.as_object_mut() {
        o.insert("bt_forgot".into(), bt_forgot().into());
        o.insert("ios_app".into(), IOS_APP.load(Ordering::SeqCst).into());
    }
    let Some(p) = setup_file() else { return };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// Complete, or not set up (a lost setup starts over: no steps kept).
fn store(on: bool) {
    if on {
        write_setup(serde_json::json!({ "complete": true }));
    } else {
        write_setup(serde_json::json!({ "complete": false, "token": token(), "steps": [], "replaced": REPLACED.load(Ordering::SeqCst) }));
    }
}

/// The LE records that wrote this PC's setup code: Tetherly's phone and only it (another phone
/// paired with this PC has no Tetherly app). Kept through a removal, so its pairings can be
/// removed later too; never any other device's.
fn phone_le_file() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("APPDATA")?).join("Tetherly").join("phone-bluetooth.json"))
}

fn known_phone_le() -> Vec<String> {
    phone_le_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        .unwrap_or_default()
}

fn remember_phone_le(id: &str) {
    let mut ids = known_phone_le();
    if ids.iter().any(|i| i.eq_ignore_ascii_case(id)) {
        return;
    }
    ids.push(id.to_string());
    if let Some(p) = phone_le_file() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, serde_json::to_string(&ids).unwrap_or_default());
    }
}

static FRESH: std::sync::Once = std::sync::Once::new();

/// Setup never resumes: the first run of each launch, before setup is complete, starts from
/// nothing. This phone's Windows Bluetooth pairings and every phone's cached data go (as Remove
/// iPhone does), so nothing an earlier, unfinished setup left shows as done. The Apple ID
/// sign-in and app settings stay. The setup screen says so ("Don't exit setup").
fn fresh_start(app: &App) {
    FRESH.call_once(|| {
        let gone = strip_bluetooth("a new setup starts from nothing");
        let roaming = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
        if let (Some(r), Some(l)) = (&roaming, &local) {
            delete_phone_paths(r, l);
        }
        // the thumbnails kept in memory are that phone's too
        photos_windows::cache::forget();
        match datalink::Link::get() {
            Some(l) => l.forget_cache(),
            None => datalink::store::clear(),
        }
        let profiles = linkprobe::profiles::forget_all();
        contacts_windows::api::forget();
        phone_windows::pbap::forget();
        crate::uiwin::forget_identity(app);
        crate::uiwin::close_feature_windows(app);
        reset_setup_state();
        // nothing of before counts until a new pairing works (no "bonded before")
        REPLACED.store(true, Ordering::SeqCst);
        save_partial();
        log(serde_json::json!({ "fresh_setup": "cleared", "le": gone.le, "classic": gone.classic, "left": gone.left, "errors": gone.errors, "profiles": format!("{profiles:?}") }));
    });
}

/// The user removed the phone and no new pairing has worked since: kept across restarts.
fn stored_replaced() -> bool {
    read_setup().and_then(|v| v.get("replaced")?.as_bool()).unwrap_or(false)
}

/// A run's settled steps so far and its code, for a resume after a restart. Never once setup is
/// complete; written from a run's start, so a setup left part way never reads as an old finished
/// one ("paired before this build").
fn save_partial() {
    if complete() {
        return;
    }
    // every launch starts over ([`fresh_start`])
    let steps: Vec<(StepId, StepState)> = Vec::new();
    write_setup(serde_json::json!({ "complete": false, "token": token(), "steps": steps, "replaced": REPLACED.load(Ordering::SeqCst) }));
}

fn set_sticky(on: bool, why: &str) {
    if STICKY.swap(on, Ordering::SeqCst) != on || stored() != Some(on) {
        store(on);
        log(serde_json::json!({ "setup_sticky": on, "why": why }));
    }
}

/// Reads of Windows' records, as (ms since the first, bond missing). The bond counts as lost only
/// when it is missing on every read, at least [`LOSS_READS`] of them over at least
/// [`LOSS_SPAN_MS`]: a device record that blinks during a reconnect, a name not read yet or one
/// failed enumeration never makes setup show again.
pub fn loss_confirmed(reads: &[(u64, bool)]) -> bool {
    reads.len() >= LOSS_READS
        && reads.iter().all(|(_, missing)| *missing)
        && reads.last().map(|r| r.0).unwrap_or(0).saturating_sub(reads[0].0) >= LOSS_SPAN_MS
}

const LOSS_READS: usize = 3;
const LOSS_SPAN_MS: u64 = 10_000;
static LOSS_CHECK: AtomicBool = AtomicBool::new(false);

/// A device event said the bond may be gone: read again after a pause, then on the 5 s background
/// retry, and clear setup only when every read agrees. One check at a time.
fn check_loss(app: &App) {
    if LOSS_CHECK.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    let spawned = std::thread::Builder::new().name("setup-loss-check".into()).spawn(move || {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        let t0 = Instant::now();
        let mut reads = Vec::new();
        std::thread::sleep(Duration::from_secs(5));
        let radio_on = || matches!(bluetooth::adapter::radio_state(), Ok(bluetooth::adapter::RadioState::On));
        let mut radio_off = false;
        while reads.len() < LOSS_READS {
            if RUNNING.load(Ordering::SeqCst) {
                break;
            }
            // with the radio off (airplane mode, Bluetooth switched off) Windows lists no paired
            // device at all: that is no loss, and the read does not count
            if !radio_on() {
                radio_off = true;
                break;
            }
            let missing = needed();
            reads.push((t0.elapsed().as_millis() as u64, missing));
            if !missing {
                break;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
        let lost = !radio_off && radio_on() && loss_confirmed(&reads) && !RUNNING.load(Ordering::SeqCst);
        // what Windows has now, so the log says which pairing is gone
        let (classic, le) = (classic_any().is_some(), le_bond_read());
        log(serde_json::json!({ "bond_check": reads.iter().map(|r| r.1).collect::<Vec<_>>(), "lost": lost, "radio_off": radio_off, "classic": classic, "le": le, "link": bt_link_up(), "known_le": known_phone_le().len() }));
        if lost {
            let why = match (classic, le) {
                (false, Some(false)) => "the iPhone's classic and LE pairings are gone from Windows",
                (false, _) => "the iPhone's classic pairing is gone from Windows",
                _ => "the iPhone's LE pairing is gone from Windows",
            };
            set_sticky(false, why);
        }
        LOSS_CHECK.store(false, Ordering::SeqCst);
        if lost {
            refresh_complete(&app);
        }
    });
    if spawned.is_err() {
        LOSS_CHECK.store(false, Ordering::SeqCst);
    }
}

/// The sticky verdict, with a loss check when the records look wrong. Only a finished run makes
/// setup complete: Windows' pairings alone never do (a run left part way has them too, so a
/// half-done setup would read as finished and start every feature).
fn verdict(app: &App) -> bool {
    if STICKY.load(Ordering::SeqCst) {
        if needed() {
            check_loss(app);
        }
        return true;
    }
    false
}

/// Tells the phone its setup with this PC is gone (it shows setup again), over `_pair` on any
/// link that is up. Nothing when no link is up: the phone sees its own side of a lost bond. True
/// when a line went out.
fn tell_phone_setup_lost() -> bool {
    if lock(&TO_PHONE).is_none() && (!any_link_up() || open_pair_channel().is_err()) {
        return false;
    }
    send_phone(serde_json::json!({ "type": "setup", "complete": false, "lost": true, "name": bt_name() }));
    // dropping the sender ends the writer after this line
    *lock(&TO_PHONE) = None;
    true
}

/// "Pair a New iPhone": tells the phone, on every channel up now, that this PC removed it. The
/// phone forgets this PC on its side and asks the user to forget `name` in Bluetooth settings
/// (iOS keeps its half of the bond; no app can remove it). True when a line went out.
fn tell_phone_removed() -> bool {
    let line = serde_json::json!({ "type": "setup", "complete": false, "lost": true, "removed": true, "name": bt_name() });
    if lock(&TO_PHONE).is_none() && any_link_up() {
        let _ = open_pair_channel();
    }
    let sent = phone_listening();
    send_phone(line);
    *lock(&TO_PHONE) = None;
    sent
}

// the phone still holds the old pairing

/// "Pair a New iPhone" ran: the removed phone still holds its half of the bond (iOS keeps it until
/// the user forgets this PC there), so setup says so up front, and a phone that is bonded in
/// Windows never skips the pairing ("bonded before"). Cleared by the next pairing that works.
static REPLACED: AtomicBool = AtomicBool::new(false);
/// The phone being set up still holds a pairing this PC no longer has: it reported it, or the
/// pairing failed in a way only that explains. Setup waits on the pairing step until a pairing
/// works, which is the only proof the phone forgot this PC.
static STALE: AtomicBool = AtomicBool::new(false);

/// What the iPhone does about it. Short: it shows on both screens.
fn stale_text() -> String {
    i18n::tf("setup.backend.staleBond", &[("name", &bt_name())])
}

fn replaced_text() -> String {
    i18n::tf("setup.backend.replaced", &[("name", &bt_name())])
}

fn notice() -> Option<String> {
    if STALE.load(Ordering::SeqCst) {
        Some(stale_text())
    } else if REPLACED.load(Ordering::SeqCst) {
        Some(replaced_text())
    } else {
        None
    }
}

/// The pairing failed with no ceremony at all (Windows never asked to confirm a code, so the
/// iPhone never showed its Pair prompt) after the phone wrote this PC's code. An iPhone that
/// still holds a bond with this PC does that (it encrypts with the old key and drops the link),
/// but so does a normal first try now and then: the next one shows the prompt and pairs. A
/// declined or ignored prompt had a ceremony; an app that left or a radio problem fail with
/// other statuses.
pub fn no_prompt_failure(ceremony: bool, status: Option<&str>) -> bool {
    !ceremony && matches!(status, Some("ConnectionRejected" | "AuthenticationFailure" | "AuthenticationNotAllowed" | "RejectedByHandler" | "Failed"))
}

/// No-prompt failures in a row, with no pairing that worked in between.
static NO_PROMPT_FAILS: AtomicU32 = AtomicU32::new(0);
/// How many no-prompt failures in a row read as an old pairing on the phone. iOS's own report
/// (`peerRemovedPairingInformation`, the phone's `stale_bond` line) counts at once.
pub const STALE_AFTER_FAILS: u32 = 3;

/// The pairing's tries for one token write (the first included).
pub const PAIR_TRIES: u32 = 3;
const PAIR_RETRY_GAP: Duration = Duration::from_secs(1);

/// Pure: try `attempt` failed and the pairing goes again at once: a failure with no prompt,
/// while tries are left. A shown prompt (declined or ignored) is never asked again by itself.
pub fn pair_retry_due(attempt: u32, ceremony: bool, status: Option<&str>) -> bool {
    attempt < PAIR_TRIES && no_prompt_failure(ceremony, status)
}

/// The PC's own guess at an old pairing: only a no-prompt failure that keeps coming back.
pub fn stale_bond_suspected(no_prompt_fails_in_a_row: u32) -> bool {
    no_prompt_fails_in_a_row >= STALE_AFTER_FAILS
}

fn mark_stale(why: &str) {
    if !STALE.swap(true, Ordering::SeqCst) {
        log(serde_json::json!({ "step": "pair", "stale_bond": why }));
    }
    if RUNNING.load(Ordering::SeqCst) && matches!(*lock(&CURRENT), Some(StepId::Pair) | Some(StepId::AppBluetooth) | None) && !state_of(StepId::Pair).settled() {
        set(StepId::Pair, StepState::Needs, Some(stale_text()));
    }
    publish();
    wake();
}

/// A pairing worked: whatever phone holds this bond has no old one.
fn clear_stale() {
    NO_PROMPT_FAILS.store(0, Ordering::SeqCst);
    let replaced = REPLACED.swap(false, Ordering::SeqCst);
    let was = STALE.swap(false, Ordering::SeqCst) | replaced;
    if replaced {
        save_partial();
    }
    if was {
        publish();
    }
}

/// Recomputes completeness (paired-device events, the run's end). On a change: sets the hold,
/// tells the main window, and lets the held features start (cards, the phone row, the data
/// link's Bluetooth workflow). Blocking (WinRT reads); off the UI thread.
pub fn refresh_complete(app: &App) {
    if RUNNING.load(Ordering::SeqCst) || REMOVING.load(Ordering::SeqCst) {
        // the run decides at its end; a removal shows setup once it is done
        return;
    }
    let now = verdict(app);
    // complete: the link comes up before the kicks below. Not complete: it goes down only after
    // the phone heard so over it
    if now {
        gate_link();
    }
    bluetooth::gate::set_complete(now);
    // outside a run the probe waits for setup to complete; a run releases it early once it has
    // its bond ([`start_early`])
    datalink::setup::hold_probe(probe_held(now, wired_mode(), early()));
    // the setup service listens whenever setup is incomplete, run or not: a phone that scans the
    // code later is logged and starts a run
    if now {
        // the Bluetooth request's window keeps it until that request closes it
        if !QUICK.load(Ordering::SeqCst) {
            stop_server();
        }
    } else if wired_mode() {
        // wired mode: nothing on the air, no Bluetooth prompt
        if !QUICK.load(Ordering::SeqCst) {
            stop_server();
        }
    } else if let Err(e) = ensure_server() {
        log(serde_json::json!({ "step": "pair", "service": e }));
    }
    let prev = lock(&KNOWN).replace(now);
    if prev == Some(now) {
        if !now {
            gate_link();
        }
        return;
    }
    log(serde_json::json!({ "setup_complete": now }));
    let _ = app.emit(NEEDED_EVENT, serde_json::json!({ "needed": !now }));
    if now {
        crate::phonewin::start(app);
        if !wired_mode() {
            datalink::Link::global().kick(datalink::Workflow::Bluetooth, false);
        }
        // the first probe follows setup, or the run's bond already started it (it runs only for
        // a network pair it does not know, once)
        datalink::Link::global().kick(datalink::Workflow::Wifi, false);
        if let Some(host) = app.host() {
            crate::wired::on_setup_complete(&host);
        }
    } else if prev == Some(true) && tell_phone_setup_lost() {
        // the line leaves before the link closes
        std::thread::sleep(Duration::from_millis(500));
    }
    if !now {
        gate_link();
    }
    crate::featuregate::republish_now(app);
    // held rows stop, allowed ones start, whether or not a gate's text changed
    if let Some(host) = app.host() {
        crate::uiwin::spawn_apply(&host);
    }
}

/// Onboarding is needed: Windows has no classic pairing with an iPhone, or no LE bond with it
/// (both read live from Windows' device records), and no Bluetooth link is up now.
fn needed() -> bool {
    // a wired setup has no bond to lose; a forgotten one is already lost, and Pair Bluetooth
    // removes Windows' half of it: setup holds through both
    !wired_mode() && !bt_forgot() && bt_needed()
}

/// Pure: this PC's Bluetooth bond with Tetherly's phone is in place. The one rule for both ending
/// wired mode ([`end_wired_if_bonded`]) and the loss check ([`check_loss`]): what ends wired mode
/// can never read as a lost bond a moment later. `classic`: Windows has the phone's classic
/// pairing; `le`: its LE bond ([`le_bond_read`]); `link`: the data link's Bluetooth transport is
/// up (only a bonded phone brings it up).
pub fn bond_held(classic: bool, le: bool, link: bool) -> bool {
    classic && (le || link)
}

/// Pure: whether Windows has the LE bond with Tetherly's phone. `known_paired`: one of the LE
/// records that wrote this PC's setup code is paired, by id (whatever name Windows shows for it:
/// an iPhone's LE record can carry a junk name like "4"); `ancs`: notifications are subscribed
/// on one of them; `named_paired`: a paired LE record named like an iPhone (setups from before the
/// records were kept). None when Windows' list could not be read: no answer, never a loss.
pub fn le_bond(listed: bool, known_paired: bool, ancs: bool, named_paired: bool) -> Option<bool> {
    if known_paired || ancs || named_paired {
        Some(true)
    } else if listed {
        Some(false)
    } else {
        None
    }
}

/// Windows' LE bond with Tetherly's phone now ([`le_bond`]). Blocking (an enumeration).
#[cfg(windows)]
fn le_bond_read() -> Option<bool> {
    let known = known_phone_le();
    bluetooth::com::ensure_mta();
    let list = bluetooth::devices::find_le_by_pairing(true);
    let known_paired = list.as_ref().is_ok_and(|l| l.iter().filter_map(|d| d.Id().ok()).any(|id| known_le(&known, &id.to_string())));
    let ancs = ancs_known(&known);
    let named = !known_paired && !ancs && list.is_ok() && bluetooth::coord::le_bonded_now("iphone");
    le_bond(list.is_ok(), known_paired, ancs, named)
}
#[cfg(not(windows))]
fn le_bond_read() -> Option<bool> {
    Some(false)
}

/// Windows holds an LE bond with Tetherly's phone: a paired LE record setup or Repair recorded
/// (same id or same address, never by name). None when Windows' list could not be read. For the
/// auth guard; blocking.
#[cfg(windows)]
pub fn phone_le_bond() -> Option<bool> {
    let known = known_phone_le();
    if known.is_empty() {
        return Some(false);
    }
    bluetooth::com::ensure_mta();
    let list = bluetooth::devices::find_le_by_pairing(true).ok()?;
    Some(phone_le_paired(&known, list.iter().filter_map(|d| d.Id().ok()).map(|id| id.to_string())))
}
#[cfg(not(windows))]
pub fn phone_le_bond() -> Option<bool> {
    Some(false)
}

/// Pure: one of the paired LE records `paired` is Tetherly's phone.
pub fn phone_le_paired(known: &[String], paired: impl IntoIterator<Item = String>) -> bool {
    paired.into_iter().any(|id| known_le(known, &id))
}

/// Windows has the LE bond with Tetherly's phone (an unreadable list reads as no bond: for the
/// run's facts and the Bluetooth request, where a needless pairing is harmless).
pub fn le_bonded() -> bool {
    le_bond_read().unwrap_or(false)
}

/// Windows lacks the iPhone's Bluetooth pairings (classic, or LE), and no Bluetooth link is up.
/// A list Windows could not read counts as present: only a definite answer is a loss.
fn bt_needed() -> bool {
    let classic = classic_any().is_some();
    let link = bt_link_up();
    // the LE list is read only when it decides
    let le = classic && !link && le_bond_read().unwrap_or(true);
    !bond_held(classic, le, link)
}

// steps

enum Out {
    Done,
    Needs(String),
    /// The user chose "Continue without it".
    Skipped,
    /// Stop the whole run (another iPhone, or cancelled).
    Abort(String),
}

fn step_link() -> Out {
    if bt_link_up() {
        return Out::Done;
    }
    #[cfg(windows)]
    if let Err(o) = wait_radio_on(StepId::Link) {
        return o;
    }
    // the PC connects as the central to the phone's link service with the bond just made (the
    // phone resolves the PC's public address to that bond, so it asks nothing)
    let end = Instant::now() + Duration::from_secs(90);
    let mut last = String::new();
    loop {
        if state_of(StepId::Link) != StepState::Needs {
            set(StepId::Link, StepState::Running, Some(i18n::t("setup.backend.keepAppOpen").into()));
        }
        if let Err(e) = crate::rt::block_on(datalink::setup::connect_bluetooth()) {
            last = e;
        }
        if bt_link_up() {
            return Out::Done;
        }
        if CANCEL.load(Ordering::SeqCst) {
            return Out::Abort(i18n::t("setup.backend.stopped").into());
        }
        if Instant::now() >= end {
            return Out::Needs(if last.is_empty() { i18n::t("setup.backend.openAppKeepOpen").into() } else { last });
        }
        // the 5 s background retry; an up or an advertisement wakes it sooner
        wait_for(Duration::from_secs(5), Duration::from_secs(5), bt_link_up);
    }
}

static PAIR_GEN: AtomicU64 = AtomicU64::new(0);
/// One opener at a time: the Wi-Fi ways come up together (seven ups in 25 ms), and each one
/// opening its own `_pair` made the phone say hello seven times.
static PAIR_OPEN: Mutex<()> = Mutex::new(());
/// Ends the newest `_pair`'s reader when another one opens.
static PAIR_STOP: Mutex<Option<tokio::sync::oneshot::Sender<()>>> = Mutex::new(None);

/// Opens `_pair` and pumps lines both ways on the link's runtime. Ok(true): opened now;
/// Ok(false): one is open already.
fn open_pair_channel() -> Result<bool, String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _one = lock(&PAIR_OPEN);
    if lock(&TO_PHONE).is_some() {
        return Ok(false);
    }
    let l = datalink::Link::global();
    let ch = l.open(SERVICE, datalink::Priority::Interactive).map_err(|e| format!("{e:?}"))?;
    let (r, mut w) = tokio::io::split(ch);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let generation = PAIR_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    *lock(&TO_PHONE) = Some(tx);
    // an older `_pair` whose sender went (a run ended) still reads: it closes now, or the phone
    // keeps both and every hello and log line arrives twice (two code resends per hello)
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    if let Some(old) = lock(&PAIR_STOP).replace(stop_tx) {
        let _ = old.send(());
    }
    l.runtime().spawn(async move {
        let mut lines = BufReader::new(r).lines();
        loop {
            let line = tokio::select! {
                l = lines.next_line() => l,
                _ = &mut stop_rx => break,
            };
            let Ok(Some(line)) = line else { break };
            // off the link's runtime: a hello's answer takes the setup service's lock
            let _ = std::thread::Builder::new().name("pair-line".into()).spawn(move || on_phone_line(&line, "link"));
        }
        // only this channel's sender: a newer `_pair` stays
        if PAIR_GEN.load(Ordering::SeqCst) == generation {
            *lock(&TO_PHONE) = None;
            // the way it rode went down while another stays up: no new up comes, so `_pair`
            // opens again on what is left and the phone hears where setup is
            let _ = std::thread::Builder::new().name("pair-reopen".into()).spawn(|| {
                std::thread::sleep(Duration::from_secs(1));
                if lock(&TO_PHONE).is_none() && any_link_up() && APP.get().is_some() && matches!(open_pair_channel(), Ok(true)) {
                    log(serde_json::json!({ "pair_channel": "opened again on the link that is still up" }));
                    tell_state();
                }
            });
        }
        wake();
    });
    l.runtime().spawn(async move {
        while let Some(mut s) = rx.recv().await {
            s.push('\n');
            if w.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = w.flush().await;
        }
    });
    Ok(true)
}

/// One line to the phone on every channel there is: `_pair` on the data link and the setup
/// service's message characteristic (each drops it when no phone listens there).
fn send_phone(v: serde_json::Value) {
    let line = v.to_string();
    if let Some(tx) = lock(&TO_PHONE).as_ref() {
        let _ = tx.send(line.clone());
    }
    #[cfg(windows)]
    if let Some(s) = lock(&SERVER).as_ref() {
        s.send(line);
    }
}

/// A phone hears this PC's setup lines now (the setup service or `_pair`).
fn phone_listening() -> bool {
    #[cfg(windows)]
    if lock(&SERVER).as_ref().is_some_and(|s| s.listeners() > 0) {
        return true;
    }
    lock(&TO_PHONE).is_some()
}

/// The answer to a hello (and what a new link hears first): the sticky verdict, then while setup
/// is incomplete the progress and the permission the run waits on.
fn tell_state() {
    tell_state_via(None);
}

/// [`tell_state`] as the answer to a hello that came on `hello_via` ("link" or "setup service").
fn tell_state_via(hello_via: Option<&str>) {
    let done = complete();
    send_phone(serde_json::json!({ "type": "setup", "complete": done }));
    if !done {
        send_phone(progress_line(&view()));
        if let Some(id) = lock(&PENDING_PERM).clone() {
            send_phone(serde_json::json!({ "type": "permission", "id": id }));
        }
        if PENDING_FILES.load(Ordering::SeqCst) {
            send_phone(serde_json::json!({ "type": "file_access" }));
        }
    }
    if UPGRADE.load(Ordering::SeqCst) && RUNNING.load(Ordering::SeqCst) && !REPAIR_STARTED.load(Ordering::SeqCst) {
        if REPAIR_WAIT.load(Ordering::SeqCst) {
            send_phone(repair_line());
        } else if hello_via != Some("setup service") {
            // the code once per `_pair` channel until the phone confirms it: every resend on a
            // hello restarted the phone's pairing, whose reconnect said hello again (a loop of
            // 50 token writes in 15 s). Never on the setup service: that hello comes from the
            // pairing connection itself
            offer_code();
        }
    }
}

/// The `_pair` channel (its [`PAIR_GEN`]) Repair Bluetooth's code last went out on; 0: none.
static CODE_GEN: AtomicU64 = AtomicU64::new(0);
/// The phone confirmed it has Repair Bluetooth's code (`pair_bluetooth_ack`).
static REPAIR_ACKED: AtomicBool = AtomicBool::new(false);

/// Pure: the code goes out on the `_pair` channel `channel` (None: none open). `sent_on` is the
/// channel it last went on, `acked` the phone confirmed it, `started` the phone wrote it.
pub fn code_due(channel: Option<u64>, sent_on: u64, acked: bool, started: bool) -> bool {
    !acked && !started && channel.is_some_and(|c| c != sent_on)
}

/// Repair Bluetooth's code on `_pair`, if this channel has not had it and the phone has not
/// confirmed it. True when it went.
fn offer_code() -> bool {
    let g = lock(&TO_PHONE);
    let channel = g.as_ref().map(|_| PAIR_GEN.load(Ordering::SeqCst));
    if !code_due(channel, CODE_GEN.load(Ordering::SeqCst), REPAIR_ACKED.load(Ordering::SeqCst), REPAIR_STARTED.load(Ordering::SeqCst)) {
        return false;
    }
    let sent = g.as_ref().is_some_and(|tx| tx.send(pair_bluetooth_line().to_string()).is_ok());
    if let (true, Some(c)) = (sent, channel) {
        CODE_GEN.store(c, Ordering::SeqCst);
        log(serde_json::json!({ "run": "pair bluetooth: code sent on a new channel", "channel": c }));
    }
    sent
}

/// "Pair Bluetooth": the code goes to the phone over the link that is up (no QR code), and the
/// phone runs setup's pairing with it.
fn pair_bluetooth_line() -> serde_json::Value {
    serde_json::json!({ "type": "pair_bluetooth", "token": token(), "name": bt_name() })
}

/// Repair Bluetooth's first step: the iPhone shows how to forget this PC in its Bluetooth
/// settings, with Done (`repair_go`).
fn repair_line() -> serde_json::Value {
    serde_json::json!({ "type": "repair_bluetooth", "name": bt_name() })
}

/// Repair Bluetooth's pairing row until the phone shows up on the pairing service.
pub fn repair_connect_text() -> &'static str {
    i18n::t("repair.waitingConnect")
}
/// Repair Bluetooth's pairing row once the phone wrote the code.
pub fn repair_pair_text() -> &'static str {
    i18n::t("repair.tapPairWhenAsked")
}
/// The pairing has not started this long after the code went to the phone: the hint shows.
const REPAIR_HINT_AFTER: Duration = Duration::from_secs(20);
/// While the phone has not started, the code goes again this often (the phone ignores a repeat).
const REPAIR_RESEND: Duration = Duration::from_secs(10);

/// Repair Bluetooth's hint when the pairing does not start.
pub fn repair_hint_text(pc: &str) -> String {
    i18n::tf("repair.hint", &[("pc", &pc)])
}

/// Pure: the hint shows. `since_sent`: time since the code first went out; `started`: the phone
/// wrote the code (the pairing started).
pub fn repair_hint_due(since_sent: Option<Duration>, started: bool) -> bool {
    !started && since_sent.is_some_and(|s| s >= REPAIR_HINT_AFTER)
}

/// When Repair Bluetooth's code first went to the phone, and when it last went.
static REPAIR_SENT: Mutex<Option<(Instant, Instant)>> = Mutex::new(None);
/// The phone wrote Repair Bluetooth's code: its pairing started.
static REPAIR_STARTED: AtomicBool = AtomicBool::new(false);
static REPAIR_HINT: AtomicBool = AtomicBool::new(false);

/// Repair Bluetooth's code to the phone on `_pair` (opened first when a link is up and none is
/// open). Only the first send uses the setup service, and only when no `_pair` is open: a phone
/// on the setup service is already pairing.
fn send_repair_code(first: bool) {
    if lock(&TO_PHONE).is_none() && any_link_up() {
        let _ = open_pair_channel();
    }
    let line = pair_bluetooth_line().to_string();
    let channel = {
        let g = lock(&TO_PHONE);
        g.as_ref().and_then(|tx| tx.send(line.clone()).ok()).map(|_| PAIR_GEN.load(Ordering::SeqCst))
    };
    match channel {
        Some(c) => CODE_GEN.store(c, Ordering::SeqCst),
        #[cfg(windows)]
        None if first => {
            if let Some(s) = lock(&SERVER).as_ref() {
                s.send(line);
            }
        }
        _ => {}
    }
    #[cfg(not(windows))]
    let _ = first;
    let now = Instant::now();
    let mut g = lock(&REPAIR_SENT);
    *g = Some((g.map_or(now, |(first, _)| first), now));
}

/// On every pass of the steps that wait for the phone during Repair Bluetooth: the code goes
/// again every [`REPAIR_RESEND`] until the phone starts, and the hint shows after
/// [`REPAIR_HINT_AFTER`]. Nothing outside a repair.
fn repair_tick() {
    if !UPGRADE.load(Ordering::SeqCst) || REPAIR_WAIT.load(Ordering::SeqCst) {
        return;
    }
    let sent = *lock(&REPAIR_SENT);
    let started = REPAIR_STARTED.load(Ordering::SeqCst);
    if !started && !REPAIR_ACKED.load(Ordering::SeqCst) && sent.is_some_and(|(_, last)| last.elapsed() >= REPAIR_RESEND) {
        send_repair_code(false);
        log(serde_json::json!({ "run": "pair bluetooth: code sent again (no ack yet)", "listening": phone_listening() }));
    }
    let due = repair_hint_due(sent.map(|(first, _)| first.elapsed()), started);
    if REPAIR_HINT.swap(due, Ordering::SeqCst) != due {
        if due {
            log(serde_json::json!({ "run": "pair bluetooth: not started after 20 s, hint shown", "listening": phone_listening(), "link_up": any_link_up() }));
        }
        publish();
    }
}

/// Repair Bluetooth's waiting state ends (the run starts, pairs or ends).
fn repair_reset() {
    *lock(&REPAIR_SENT) = None;
    REPAIR_STARTED.store(false, Ordering::SeqCst);
    REPAIR_HINT.store(false, Ordering::SeqCst);
    REPAIR_ACKED.store(false, Ordering::SeqCst);
    CODE_GEN.store(0, Ordering::SeqCst);
}

/// A step or state as the log and the phone spell it ("classic", "done").
fn wire_name(v: impl Serialize) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// When the run started and when the last timing line was written ([`timing`]).
static RUN_CLOCK: Mutex<Option<(Instant, Instant)>> = Mutex::new(None);

/// One phase of the run reached: the time since the run started and since the last phase, so
/// the log shows where a slow run spent its time.
fn timing(phase: &str) {
    let mut g = lock(&RUN_CLOCK);
    let Some((start, last)) = *g else { return };
    let now = Instant::now();
    *g = Some((start, now));
    drop(g);
    log(serde_json::json!({ "timing": phase, "ms": (now - start).as_millis() as u64, "since_last_ms": (now - last).as_millis() as u64 }));
}

/// The Repair Bluetooth run waits for the user to forget this PC on the iPhone.
static REPAIR_WAIT: AtomicBool = AtomicBool::new(false);
/// Done on the iPhone, or Continue in the PC's dialog.
static REPAIR_GO: AtomicBool = AtomicBool::new(false);

/// Continue in the PC's Repair Bluetooth dialog: the same as Done on the iPhone.
pub fn pair_repair_go() {
    log(serde_json::json!({ "repair": "go", "via": "pc" }));
    REPAIR_GO.store(true, Ordering::SeqCst);
    wake();
}

/// A permission state the user has decided (a step waiting on it is done).
pub fn decided(status: &str) -> bool {
    matches!(status, "granted" | "limited" | "denied" | "restricted")
}

fn perm_status(id: &str) -> Option<String> {
    lock(&PERM_STATUS).iter().find(|(k, _)| k == id).map(|(_, v)| v.clone())
}

/// One line from the phone, from either channel.
fn on_phone_line(line: &str, via: &str) {
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    match v.get("type").and_then(|t| t.as_str()) {
        // the phone's setup log (scan, connect, pairing, token write), for this log
        Some("log") => {
            for l in v.get("lines").and_then(|l| l.as_array()).into_iter().flatten().filter_map(|l| l.as_str()) {
                log(serde_json::json!({ "phone": l }));
            }
        }
        // the phone connected and asks where setup is
        Some("hello") => {
            log(serde_json::json!({ "phone": "hello", "via": via, "complete": complete() }));
            tell_state_via(Some(via));
        }
        // the phone has Repair Bluetooth's code: no more resends
        Some("pair_bluetooth_ack") => {
            if !REPAIR_ACKED.swap(true, Ordering::SeqCst) {
                log(serde_json::json!({ "run": "pair bluetooth: the iPhone has the code", "via": via }));
                timing("phone has the code");
            }
        }
        // the phone came back to the foreground (from Settings): try the waiting step now
        Some("foreground") => {
            // back from Settings, maybe with Sync Contacts or notification sharing just turned
            // on: pull and subscribe now
            lock(&CONTACTS_PULLS).retry_now();
            // the phone is awake and near: classic connects waiting out their backoff try now
            bluetooth::retry::kick(bluetooth::retry::Source::Watcher, "the iPhone app is in the foreground");
            #[cfg(windows)]
            if !ANCS_UP.load(Ordering::SeqCst) {
                bluetooth::ancs::driver::nudge("the iPhone app is in the foreground");
            }
            wake();
        }
        // iOS's own answer to "share notifications with this PC" (CoreBluetooth's ANCS
        // authorization), the moment the user gives it: subscribe now
        Some("ancs") => {
            let on = v.get("authorized").and_then(|a| a.as_bool());
            log(serde_json::json!({ "phone": "ancs authorization", "authorized": on, "via": via }));
            #[cfg(windows)]
            if on == Some(true) && !ANCS_UP.load(Ordering::SeqCst) {
                bluetooth::ancs::driver::nudge("the iPhone authorized notification sharing");
            }
            wake();
        }
        // Done on the iPhone's Repair Bluetooth sheet
        Some("repair_go") => {
            log(serde_json::json!({ "repair": "go", "via": via }));
            REPAIR_GO.store(true, Ordering::SeqCst);
            wake();
        }
        // the phone's "Use wired mode" (or "Use Bluetooth")
        Some("wired") => {
            if let (Some(on), Some(app)) = (v.get("on").and_then(|x| x.as_bool()), APP.get().cloned()) {
                log(serde_json::json!({ "phone": "wired mode", "on": on, "via": via }));
                set_wired(&app, on);
            }
        }
        // the phone's Bluetooth says it still holds a pairing this PC no longer has
        // (`peerRemovedPairingInformation` and the like): only forgetting it there clears it
        Some("stale_bond") => {
            log(serde_json::json!({ "phone": "stale bond", "via": via }));
            mark_stale("the phone reported it");
        }
        Some("status") => {
            if let Some(m) = v.get("permissions").and_then(|p| p.as_object()) {
                let mut g = lock(&PERM_STATUS);
                for (k, st) in m {
                    if let Some(st) = st.as_str() {
                        g.retain(|(id, _)| id != k);
                        g.push((k.clone(), st.to_string()));
                    }
                }
            }
            wake();
        }
        Some("skip") => {
            if let Some(step) = v.get("step").and_then(|x| serde_json::from_value::<StepId>(x.clone()).ok()) {
                pair_skip(step);
            }
        }
        Some("permission") => {
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let outcome = v.get("outcome").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            if let Some(st) = v.get("status").and_then(|x| x.as_str()) {
                let mut g = lock(&PERM_STATUS);
                g.retain(|(k, _)| *k != id);
                g.push((id.clone(), st.to_string()));
            }
            *lock(&PERM) = Some((id, outcome));
            wake();
        }
        Some("file_access") => {
            if let Some(a) = files_answer(&v) {
                log(serde_json::json!({ "phone": "file access", "count": a, "via": via }));
                *lock(&FILES) = Some(a);
                wake();
            }
        }
        _ => {}
    }
}

#[cfg(windows)]
fn pc_addr_u64() -> Option<u64> {
    bluetooth::adapter::adapter_info().ok().flatten().map(|a| a.address)
}

/// Starts the pairing service if it is not running (the radio may have come on).
#[cfg(windows)]
fn ensure_server() -> Result<(), String> {
    use bluetooth::setup_gatt::{info_value, SetupEvent, SetupServer};
    let mut g = lock(&SERVER);
    if let Some(s) = g.as_ref() {
        s.set_token(token());
        return Ok(());
    }
    let sink: bluetooth::setup_gatt::Sink = std::sync::Arc::new(|e: SetupEvent| {
        match e {
            SetupEvent::Token { device, ok } => {
                PHONE_SEEN.store(true, Ordering::SeqCst);
                log(serde_json::json!({ "step": "pair", "token_write": device, "ok": ok, "run": RUNNING.load(Ordering::SeqCst) }));
                if ok {
                    lock(&STRAYS).retain(|d| !d.eq_ignore_ascii_case(&device));
                    remember_phone_le(&device);
                } else {
                    // a phone that connected with the pairing options and wrote an old code: any
                    // bond it made goes again (its id is never remembered)
                    watch_stray(device.clone());
                }
                *lock(&BLE_TOKEN) = Some((device, ok));
                // a phone that arrives after a run ended starts the next one; an old code never does
                if ok {
                    start_run_if_idle();
                }
            }
            // the phone asked whether its kept code is this PC's, on a plain connection: nothing starts
            SetupEvent::TokenCheck { device, ok } => {
                log(serde_json::json!({ "step": "pair", "token_check": device, "ok": ok }));
            }
            SetupEvent::InfoRead { device } => log(serde_json::json!({ "step": "pair", "info_read": device })),
            SetupEvent::Subscribers { devices } => {
                if !devices.is_empty() {
                    PHONE_SEEN.store(true, Ordering::SeqCst);
                    start_run_if_idle();
                }
                log(serde_json::json!({ "step": "pair", "connected": devices, "run": RUNNING.load(Ordering::SeqCst) }));
            }
            SetupEvent::Advertising { status, error } => log(serde_json::json!({ "step": "pair", "advertising": status, "error": error })),
            SetupEvent::PhoneLog { device, line } => {
                PHONE_SEEN.store(true, Ordering::SeqCst);
                log(serde_json::json!({ "phone": line, "device": device }));
            }
            SetupEvent::Listening { devices } => {
                log(serde_json::json!({ "step": "pair", "listening": devices, "run": RUNNING.load(Ordering::SeqCst) }));
                *lock(&LISTENERS) = devices.clone();
                if !devices.is_empty() {
                    PHONE_SEEN.store(true, Ordering::SeqCst);
                    start_run_if_idle();
                }
            }
            // off the WinRT thread: a hello's answer takes the service's own lock
            SetupEvent::Message { line, .. } => {
                let _ = std::thread::Builder::new().name("pair-line".into()).spawn(move || on_phone_line(&line, "setup service"));
            }
        }
        wake();
    });
    let s = SetupServer::start(token(), info_value(pc_addr_u64(), &pc_name()), sink)?;
    log(serde_json::json!({ "step": "pair", "service": "advertising", "pc_addr": pc_addr() }));
    *g = Some(s);
    Ok(())
}


#[cfg(windows)]
fn stop_server() {
    let s = lock(&SERVER).take();
    drop(s);
}

/// Phones that wrote a code this PC does not show, watched for a bond to remove.
static STRAYS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// How long after a wrong code a bond from that phone is still removed.
const STRAY_WATCH: Duration = Duration::from_secs(60);

/// Whether a bond `device` made is a stray to remove: it wrote a wrong code, and it is none of
/// Tetherly's own phones (an id that wrote this PC's code, the bond setup made, or the phone this
/// run bonded with, by address).
pub fn stray_bond(device: &str, known: &[String], hint: Option<&str>, run_phone: Option<u64>, device_addr: Option<u64>) -> bool {
    let same = |id: &str| id.eq_ignore_ascii_case(device);
    !known.iter().any(|k| same(k)) && !hint.is_some_and(same) && !(run_phone.is_some() && run_phone == device_addr)
}

fn is_stray(device: &str) -> bool {
    lock(&STRAYS).iter().any(|d| d.eq_ignore_ascii_case(device))
}

/// A phone wrote a wrong code: if it bonds (now, or within [`STRAY_WATCH`]), this PC removes that
/// bond and the same phone's classic record, and nothing of any other phone. A right code from
/// the same phone meanwhile ends the watch.
#[cfg(windows)]
fn watch_stray(device: String) {
    {
        let mut g = lock(&STRAYS);
        if g.iter().any(|d| d.eq_ignore_ascii_case(&device)) {
            return;
        }
        g.push(device.clone());
    }
    let d = device.clone();
    let spawned = std::thread::Builder::new().name("pair-stray".into()).spawn(move || {
        bluetooth::com::ensure_mta();
        let end = Instant::now() + STRAY_WATCH;
        while is_stray(&d) && Instant::now() < end {
            if let Some(p) = bluetooth::setup_gatt::bonded(&d) {
                let known = known_phone_le();
                let hint = bluetooth::ancs::pairing::hint().map(|h| h.id);
                let run_phone = lock(&PHONE_LE).as_ref().map(|p| p.address);
                if !stray_bond(&d, &known, hint.as_deref(), run_phone, Some(p.address)) {
                    break;
                }
                let mut keep = known;
                keep.extend(hint);
                let gone = bluetooth::bond::forget_stray_phone(&d, &keep);
                log(serde_json::json!({
                    "step": "pair", "stray_unpaired": d, "le": gone.le,
                    "classic": gone.classic.map(bluetooth::addr::format_bt_address), "errors": gone.errors,
                }));
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        lock(&STRAYS).retain(|x| !x.eq_ignore_ascii_case(&d));
    });
    if spawned.is_err() {
        lock(&STRAYS).retain(|x| !x.eq_ignore_ascii_case(&device));
    }
}
#[cfg(not(windows))]
fn watch_stray(_: String) {}

/// From the setup service's events (a WinRT thread): a run for the phone that just arrived.
/// Not while a Bluetooth request holds the service: that request takes the token write itself.
fn start_run_if_idle() {
    if RUNNING.load(Ordering::SeqCst) || QUICK.load(Ordering::SeqCst) || complete() {
        return;
    }
    if let Some(app) = APP.get().cloned() {
        let _ = std::thread::Builder::new().name("pair-arrival".into()).spawn(move || {
            pair_start(app);
        });
    }
}

#[cfg(not(windows))]
fn ensure_server() -> Result<(), String> {
    Err("Windows only".into())
}
#[cfg(not(windows))]
fn stop_server() {}

// the automatic Bluetooth request (`btpair.rs`, outside setup)

/// A Bluetooth request holds the setup service: a token write goes to that request, not to a
/// new setup run.
static QUICK: AtomicBool = AtomicBool::new(false);

/// A setup run is going.
pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// The code the setup service checks (the one setup's QR code carries).
pub(crate) fn setup_token() -> String {
    token()
}

pub(crate) fn host_name() -> String {
    bt_name()
}

/// Puts setup's pairing service (0xFFF0) on the air for a Bluetooth request.
pub(crate) fn quick_open() -> Result<(), String> {
    QUICK.store(true, Ordering::SeqCst);
    *lock(&BLE_TOKEN) = None;
    ensure_server().inspect_err(|_| QUICK.store(false, Ordering::SeqCst))
}

/// The last token write on the service since the last call: the phone's device id and whether
/// the code matched.
pub(crate) fn quick_token() -> Option<(String, bool)> {
    lock(&BLE_TOKEN).take()
}

/// The run is over: the service stops advertising (unless a setup run took it over meanwhile).
pub(crate) fn quick_close() {
    if QUICK.swap(false, Ordering::SeqCst) && !RUNNING.load(Ordering::SeqCst) {
        stop_server();
    }
}

/// The count of wakes so far (the setup service's events, data link ups and downs, [`poke`]).
pub(crate) fn wakes() -> u64 {
    *lock(&WAKE_M)
}

/// Waits until a wake after `seen`, or `limit`.
pub(crate) fn wait_wake(seen: u64, limit: Duration) {
    let g = lock(&WAKE_M);
    let _ = WAKE.wait_timeout_while(g, limit, |n| *n == seen);
}

pub(crate) fn poke() {
    wake();
}

/// A pairing that did not finish: its text, and whether it looks like the phone holding an old
/// bond ([`stale_bond_suspected`]).
struct BondFail {
    text: String,
    stale: bool,
    status: Option<String>,
    ceremony: bool,
    /// no-prompt failures in a row so far, this one included
    no_prompt_fails: u32,
}

#[cfg(windows)]
fn bond(device: &str) -> Result<bluetooth::setup_gatt::LePhone, BondFail> {
    use bluetooth::bond::{Notes, PairNote};
    // what the ceremony showed: a code to confirm or enter means the iPhone took part
    let seen: std::sync::Arc<Mutex<(bool, Option<String>)>> = std::sync::Arc::new(Mutex::new((false, None)));
    let s = seen.clone();
    let notes: Notes = std::sync::Arc::new(move |n: PairNote| {
        match &n {
            PairNote::Confirm { .. } | PairNote::Enter { .. } => lock(&s).0 = true,
            PairNote::Done { status, .. } => lock(&s).1 = Some(status.clone()),
            PairNote::Asking => {}
        }
        match n.text() {
            Some(t) => set(StepId::Pair, StepState::Needs, Some(t)),
            None => set(StepId::Pair, StepState::Running, None),
        }
    });
    match bluetooth::setup_gatt::bond(device, &notes) {
        Ok(p) => Ok(p),
        // the phone's own encrypted read may have finished a pairing beside the PC's
        Err(e) => bluetooth::setup_gatt::bonded(device).ok_or_else(|| {
            let (ceremony, status) = lock(&seen).clone();
            // one no-prompt failure is often just a first try; only a run of them reads as an
            // old pairing. A prompt the iPhone showed proves it has none; other failures (the
            // app left, the radio) say nothing either way
            let fails = if no_prompt_failure(ceremony, status.as_deref()) {
                NO_PROMPT_FAILS.fetch_add(1, Ordering::SeqCst) + 1
            } else if ceremony {
                NO_PROMPT_FAILS.store(0, Ordering::SeqCst);
                0
            } else {
                NO_PROMPT_FAILS.load(Ordering::SeqCst)
            };
            BondFail { text: e, stale: stale_bond_suspected(fails), status, ceremony, no_prompt_fails: fails }
        }),
    }
}
#[cfg(not(windows))]
fn bond(_: &str) -> Result<bluetooth::setup_gatt::LePhone, BondFail> {
    Err(BondFail { text: "Windows only".into(), stale: false, status: None, ceremony: false, no_prompt_fails: 0 })
}

#[cfg(windows)]
fn classic_paired_now() -> Vec<u64> {
    bluetooth::classic::paired_list().into_iter().map(|s| s.addr).collect()
}
#[cfg(not(windows))]
fn classic_paired_now() -> Vec<u64> {
    Vec::new()
}

/// The one pairing: the iPhone app connects to the pairing service, writes the token, and the PC
/// bonds with that connection.
/// The PC's Bluetooth name as the iPhone lists it: the radio's local name, else the computer
/// name (which Windows gives the radio).
fn bt_name() -> String {
    #[cfg(windows)]
    if let Some(n) = bluetooth::adapter::local_name() {
        return n;
    }
    pc_name()
}

/// A pairing that failed may be the phone holding an old bond with this PC (forgotten here only):
/// the fix is on the iPhone.
fn forget_hint(e: &str) -> String {
    i18n::tf("setup.backend.forgetHint", &[("error", &e), ("name", &bt_name())])
}

/// The pairing step while no phone has written this PC's code.
fn waiting_text() -> &'static str {
    i18n::t("setup.backend.waitingForIphone")
}

fn step_pair() -> Out {
    if let Err(e) = ensure_server() {
        log(serde_json::json!({ "step": "pair", "service": e }));
        return Out::Needs(i18n::tf("setup.backend.cannotPair", &[("error", &e)]));
    }
    if STALE.load(Ordering::SeqCst) {
        set(StepId::Pair, StepState::Needs, Some(stale_text()));
    } else if state_of(StepId::Pair) != StepState::Needs {
        set(StepId::Pair, StepState::Running, Some(pair_row_text(UPGRADE.load(Ordering::SeqCst), false).into()));
    }
    // no time limit: a wrong code, a declined or failed pairing all wait for the next try
    loop {
        // a phone that already holds the bond and came back without the code (it asks where
        // setup is): the bond is the proof, so it is never asked to pair again. Not after "Pair a
        // New iPhone": then only a phone that scanned the new code and paired gets through
        #[cfg(windows)]
        if lock(&BLE_TOKEN).is_none() && !REPLACED.load(Ordering::SeqCst) {
            let listening = lock(&LISTENERS).clone();
            // a phone that just wrote a wrong code proves nothing with its bond
            if let Some((device, p)) = listening.iter().filter(|d| !is_stray(d)).find_map(|d| bluetooth::setup_gatt::bonded(d).map(|p| (d.clone(), p))) {
                log(serde_json::json!({ "step": "pair", "result": "bonded before", "device": device, "name": p.name }));
                *lock(&PHONE_LE) = Some(p);
                bluetooth::ancs::pairing::set_bonded_phone(&device);
                return Out::Done;
            }
        }
        wait_for(Duration::from_secs(2), Duration::from_secs(2), || lock(&BLE_TOKEN).is_some());
        if CANCEL.load(Ordering::SeqCst) {
            return Out::Abort(i18n::t("setup.backend.stopped").into());
        }
        repair_tick();
        let got = lock(&BLE_TOKEN).take();
        match got {
            Some((device, false)) => {
                log(serde_json::json!({ "step": "pair", "token": "wrong", "device": device }));
                // a code from before (kept by the phone, not scanned now) is no error to show:
                // the step keeps waiting for the code on screen
                if !STALE.load(Ordering::SeqCst) {
                    set(StepId::Pair, StepState::Running, Some(pair_row_text(UPGRADE.load(Ordering::SeqCst), false).into()));
                }
            }
            Some((device, true)) => {
                *lock(&CLASSIC_BEFORE) = classic_paired_now();
                let repair = UPGRADE.load(Ordering::SeqCst);
                if repair && !REPAIR_STARTED.swap(true, Ordering::SeqCst) {
                    log(serde_json::json!({ "run": "pair bluetooth: the iPhone wrote the code, pairing", "device": device }));
                    if REPAIR_HINT.swap(false, Ordering::SeqCst) {
                        publish();
                    }
                }
                timing("token write");
                set(StepId::Pair, StepState::Running, Some(pair_row_text(repair, true).into()));
                // a no-prompt failure right after the token write is usually the LE link still
                // settling: tried again here, in the same run, before waiting for a new write
                let mut attempt = 1u32;
                let result = loop {
                    timing(&format!("pair start (try {attempt})"));
                    let r = bond(&device);
                    timing(&format!("pair end (try {attempt}, {})", if r.is_ok() { "bonded" } else { "failed" }));
                    match r {
                        Err(f) if pair_retry_due(attempt, f.ceremony, f.status.as_deref()) && !CANCEL.load(Ordering::SeqCst) => {
                            log(serde_json::json!({ "step": "pair", "retry": attempt + 1, "after": f.text, "status": f.status, "device": device }));
                            // the tries of one write count as one toward an old bond
                            let _ = NO_PROMPT_FAILS.update(Ordering::SeqCst, Ordering::SeqCst, |n| n.saturating_sub(1));
                            std::thread::sleep(PAIR_RETRY_GAP);
                            attempt += 1;
                        }
                        r => break r,
                    }
                };
                match result {
                    Ok(p) => {
                        log(serde_json::json!({
                            "step": "pair", "result": "bonded", "device": device, "le_addr": bluetooth::addr::format_bt_address(p.address),
                            "le_addr_type": p.address_type, "name": p.name,
                        }));
                        *lock(&PHONE_LE) = Some(p);
                        // a pairing that works is the proof no old bond is in the way
                        clear_stale();
                        // the notifications row opens this device directly (no search), and a
                        // row already waiting for a phone moves to it at once
                        #[cfg(windows)]
                        bluetooth::ancs::pairing::set_bonded_phone(&device);
                        // the user-assigned name now, not once notifications are up (Windows' name
                        // for the bond is a generic "iPhone")
                        #[cfg(windows)]
                        read_gap_name(&device);
                        // stays on air until setup ends: the phone reconnects to it after the
                        // user visits Settings (contacts sync) and comes back
                        return Out::Done;
                    }
                    Err(f) => {
                        log(serde_json::json!({
                            "step": "pair", "result": f.text, "device": device, "status": f.status,
                            "ceremony": f.ceremony, "no_prompt_fails": f.no_prompt_fails, "stale_bond": f.stale,
                        }));
                        if f.stale {
                            mark_stale("the pairing failed with no prompt on the iPhone, several times in a row");
                        } else if STALE.load(Ordering::SeqCst) {
                            set(StepId::Pair, StepState::Needs, Some(stale_text()));
                        } else if !f.ceremony && f.no_prompt_fails > 0 {
                            // a first try that failed this way usually pairs on the next one:
                            // the phone reconnects and writes the code again by itself
                            set(StepId::Pair, StepState::Running, Some(i18n::t("setup.backend.tryingPairAgain").into()));
                        } else {
                            set(StepId::Pair, StepState::Needs, Some(forget_hint(&f.text)));
                        }
                    }
                }
            }
            None => {}
        }
    }
}

/// Reads the phone's GAP Device Name over the new bond on its own thread (a few tries: the link
/// is still settling right after the pairing) and hands it to the status bar's identity.
#[cfg(windows)]
fn read_gap_name(device: &str) {
    let id = windows::core::HSTRING::from(device);
    let _ = std::thread::Builder::new().name("pair-gap-name".into()).spawn(move || {
        bluetooth::com::ensure_mta();
        let Ok(dev) = bluetooth::ancs::pairing::open_device(&id) else { return };
        for attempt in 1..=3u32 {
            if let Some(n) = bluetooth::ancs::ams_gatt::read_live_name(&dev) {
                log(serde_json::json!({ "step": "pair", "gap_name": "read", "try": attempt }));
                bluetooth::ancs::ams_gatt::report_live_name(&n);
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        log(serde_json::json!({ "step": "pair", "gap_name": "not served" }));
    });
}

#[cfg(windows)]
fn step_classic(facts_paired: bool) -> Out {
    use bluetooth::bond::{Notes, PairNote};
    use bluetooth::classic::{self, Next, Source};
    let notes: Notes = std::sync::Arc::new(|n: PairNote| match n.text() {
        Some(t) => set(StepId::Classic, StepState::Needs, Some(t)),
        None => set(StepId::Classic, StepState::Running, None),
    });
    let phone = lock(&PHONE_LE).clone();
    let le = phone.as_ref().map(|p| (p.address, p.address_type)).or_else(|| bluetooth::coord::last_address().and_then(classic::le_identity));
    let cable = lock(&CABLE).clone();
    let fmt = |a: Option<u64>| a.map(bluetooth::addr::format_bt_address);
    let record = |path: &str, src: Option<Source>, addr: Option<u64>, result: &str| {
        // the phone's own classic record: its name (the user-assigned one) names the phone
        if let (Some(a), "ok") = (addr, result) {
            crate::uiwin::learn_classic_address(a);
        }
        log(serde_json::json!({
            "step": "classic", "path": path, "source": src.map(Source::name),
            "le_addr": fmt(le.map(|(a, _)| a)), "le_addr_type": le.map(|(_, t)| t),
            "addr": fmt(addr), "result": result,
        }));
    };
    if phone.is_none() && facts_paired {
        // no bond this run to check against: the paired iPhone Windows has counts
        record("any-paired-iphone", None, classic_any(), "ok");
        return Out::Done;
    }
    // bridging: iOS pages the PC's BR/EDR side right after the LE pairing
    set(StepId::Classic, StepState::Running, Some(i18n::t("setup.backend.connectingCalls").into()));
    let before = lock(&CLASSIC_BEFORE).clone();
    let hint = phone.as_ref().map(|p| p.name.clone()).filter(|n| !n.is_empty()).or_else(|| cable.as_ref().and_then(|c| c.1.clone())).unwrap_or_default();
    let (found, seen) = classic::wait_bridged(&before, &hint, Duration::from_secs(20));
    log(serde_json::json!({
        "step": "classic", "path": "bridging", "hint": hint, "found": found.as_ref().map(|s| fmt(Some(s.addr))),
        "seen": seen.iter().map(|s| serde_json::json!({ "addr": fmt(Some(s.addr)), "name": s.name, "paired": s.paired, "connected": s.connected })).collect::<Vec<_>>(),
        "paired_before": before.iter().map(|a| fmt(Some(*a))).collect::<Vec<_>>(),
        "le_paired": phone.is_some(),
    }));
    if CANCEL.load(Ordering::SeqCst) {
        return Out::Abort(i18n::t("setup.backend.stopped").into());
    }
    match classic::next(found.as_ref(), le, cable.as_ref().and_then(|c| c.0)) {
        Next::Done(a) => {
            record("bridging", Some(Source::Bridging), Some(a), "ok");
            return Out::Done;
        }
        Next::Pair(addr, src) => {
            if classic::is_paired(addr) {
                record("already-paired", Some(src), Some(addr), "ok");
                return Out::Done;
            }
            match classic::pair(addr, &notes) {
                Ok(()) => {
                    record("page", Some(src), Some(addr), "ok");
                    return Out::Done;
                }
                Err(e) => record("page", Some(src), Some(addr), &e),
            }
        }
        Next::Settings => record("no-address", None, None, "falling back to discovery"),
    }
    if CANCEL.load(Ordering::SeqCst) {
        return Out::Abort(i18n::t("setup.backend.stopped").into());
    }
    // last resort: the iPhone is discoverable only while its Bluetooth settings are open
    set(StepId::Classic, StepState::Needs, Some(i18n::t("setup.backend.openBluetoothSettings").into()));
    let hint = if hint.is_empty() { "iphone".to_string() } else { hint.to_ascii_lowercase() };
    let found = classic::discover(&hint, Duration::from_secs(90)).or_else(|| if hint != "iphone" { classic::discover("iphone", Duration::from_secs(20)) } else { None });
    let Some(addr) = found else {
        record("discovery", Some(Source::Discovery), None, "not found");
        return Out::Needs(i18n::t("setup.backend.iphoneNotFound").into());
    };
    match classic::pair(addr, &notes) {
        Ok(()) => {
            record("discovery", Some(Source::Discovery), Some(addr), "ok");
            Out::Done
        }
        Err(e) => {
            record("discovery", Some(Source::Discovery), Some(addr), &e);
            Out::Needs(e)
        }
    }
}

#[cfg(not(windows))]
fn step_classic(_: bool) -> Out {
    Out::Needs("Windows only".into())
}

/// Starts a row for a setup step. Not through the feature gate: its "needs the cable or Wi-Fi"
/// rule is for the features' video and data (remote control's mirror, the phone window), while
/// HID, HFP and ANCS here need only Bluetooth and the bond (the setup hold is open for this run).
/// That rule is what failed the keyboard and calls steps on a Bluetooth-only link.
fn start_row(host: &Host, row: &str) -> Result<bool, String> {
    if host.row_live(row) {
        return Ok(false);
    }
    bluetooth::gate::check()?;
    host.start(row).map(|_| true).map_err(|e| {
        log(serde_json::json!({ "row": row, "start_error": e }));
        e
    })
}

/// A new classic pairing brings back Windows' in-box Hands-Free device (BthHFEnum), which takes
/// the iPhone's one Hands-Free channel, so the phone row's RFCOMM connect is refused for good,
/// and an enabled A2DP sink (BthA2dp) that lets Windows take the phone's audio. Both are turned
/// off here (the elevated phone-calls setup; prompts are accepted) right after the pairing.
/// Not a step of its own: a failure is logged and the classic step stays done.
/// Repair removed the phone's classic record this run: Windows' audio profiles come back enabled
/// with the new one.
static CLASSIC_REPAIRED: AtomicBool = AtomicBool::new(false);

/// Off the run: its wait for the Hands-Free device (8 s when none comes) held contacts up.
fn spawn_free_hands_free(host: &Host) {
    let h = host.clone();
    let _ = std::thread::Builder::new().name("pair-hands-free".into()).spawn(move || {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        free_hands_free(&h);
    });
}

fn free_hands_free(host: &Host) {
    wait_for(Duration::from_secs(8), Duration::from_secs(1), || phone_windows::setup::hands_free_devices(true).is_ok_and(|v| !v.is_empty()));
    let (_, detail) = phone_windows::setup::check_protected();
    if !phone_windows::setup::needs_admin() {
        log(serde_json::json!({ "step": "classic", "hands_free": "free", "detail": detail }));
        return;
    }
    let r = crate::setup_batch::launch(host, "pair", &["phone-calls"]);
    let (after, detail_after) = phone_windows::setup::check_protected();
    log(serde_json::json!({
        "step": "classic", "hands_free": if after { "freed" } else { "still held" },
        "before": detail, "after": detail_after, "error": r.err(),
    }));
}

fn step_calls(host: &Host) -> Out {
    // the Hands-Free device shows up a moment after a fresh classic pairing
    wait_for(Duration::from_secs(8), Duration::from_secs(1), || phone_windows::setup::hands_free_devices(true).is_ok_and(|v| !v.is_empty()));
    if !hf_free() {
        set(StepId::Calls, StepState::Needs, Some(i18n::t("setup.backend.allowPromptPc").into()));
        match crate::setup_batch::launch(host, "pair", &["phone-calls"]) {
            Err(e) if e == crate::host::DECLINED_MESSAGE => return Out::Needs(i18n::t("setup.backend.setupNotAllowed").into()),
            Err(e) => return Out::Needs(e),
            Ok(_) if !hf_free() => return Out::Needs(i18n::t("setup.backend.callsSetupUnfinished").into()),
            Ok(_) => {}
        }
    }
    set(StepId::Calls, StepState::Running, Some(i18n::t("setup.backend.connecting").into()));
    if HFP_UP.load(Ordering::SeqCst) {
        return Out::Done;
    }
    // started once; a row that is running keeps its own reconnect (the retry only waits)
    if let Err(e) = start_row(host, crate::phonewin::ROW) {
        return Out::Needs(i18n::tf("setup.backend.callsCouldNotStart", &[("error", &e)]));
    }
    if wait_for(Duration::from_secs(30), Duration::from_secs(5), || HFP_UP.load(Ordering::SeqCst)) {
        Out::Done
    } else {
        let st = host.status(crate::phonewin::ROW).map(|s| format!("{:?}", s.state)).unwrap_or_else(|e| e);
        log(serde_json::json!({ "step": "calls", "hfp": "not up", "row": st }));
        Out::Needs(i18n::t("setup.backend.callsConnecting").into())
    }
}

/// What a failed contacts pull says about the grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContactsSeen {
    /// The phone refused the PBAP session: Sync Contacts is off, or iOS's question is still up.
    Refused,
    /// This PC could not open the RFCOMM channel (any socket error or a connect timeout). The
    /// phone never saw a PBAP request, so iOS never asked anything: not a grant answer, and
    /// "tap Allow" would be wrong.
    Unreachable,
    /// The channel opened but the session failed, or something else: no answer yet.
    NoAnswer,
}

fn contacts_seen(k: &phone_windows::pbap::Failure) -> ContactsSeen {
    use phone_windows::pbap::Failure;
    match k {
        Failure::Refused => ContactsSeen::Refused,
        // another connect to the phone (Hands-Free) held the turn: this PC's own wait, not the phone
        Failure::Unreachable(phone_windows::pbap::ConnectError::Busy) => ContactsSeen::NoAnswer,
        Failure::Unreachable(_) => ContactsSeen::Unreachable,
        Failure::Busy | Failure::Session | Failure::NoPhone | Failure::Other => ContactsSeen::NoAnswer,
    }
}

/// Unreachable pulls in a row, from the step and the background check. Reset by any other result.
static CONTACTS_UNREACHABLE: AtomicU32 = AtomicU32::new(0);

/// After this many unreachable pulls in a row the row offers "Continue without it" and says to
/// turn Bluetooth off and on (the pull itself already tried dropping the classic link once).
const UNREACHABLE_SKIP_AFTER: u32 = 3;

/// Counts one pull's result toward the unreachable streak; returns the streak.
fn count_unreachable(seen: Option<ContactsSeen>) -> u32 {
    if seen == Some(ContactsSeen::Unreachable) {
        CONTACTS_UNREACHABLE.fetch_add(1, Ordering::SeqCst).saturating_add(1)
    } else {
        CONTACTS_UNREACHABLE.store(0, Ordering::SeqCst);
        0
    }
}

/// The row's text for an unreachable streak, and whether it offers "Continue without it".
fn contacts_unreachable_view(streak: u32) -> (String, bool) {
    if streak >= UNREACHABLE_SKIP_AFTER {
        (i18n::tf("setup.backend.contactsPcCannotReachReset", &[("name", &bt_name())]), true)
    } else {
        (i18n::t("setup.backend.contactsPcCannotReach").into(), false)
    }
}

fn notifications_off_text() -> String {
    i18n::tf("setup.backend.notificationsOff", &[("name", &bt_name())])
}

fn contacts_off_text() -> String {
    i18n::tf("setup.backend.contactsOff", &[("name", &bt_name())])
}

/// One pull per try: the run loop tries again on the phone's return to the foreground (it
/// sends `foreground`) and on the 5 s background retry.
fn step_contacts(app: &App) -> Out {
    // paced with the background check: the run loop wakes far more often than the phone takes
    if !lock(&CONTACTS_PULLS).due(Instant::now()) {
        let shown = snapshot().steps.iter().find(|s| s.id == StepId::Contacts).and_then(|s| s.detail.clone());
        return Out::Needs(shown.unwrap_or_else(contacts_checking_text));
    }
    // setup's own probe of the grant, not the contacts feature
    let r = crate::phonewin::probe_pull(app, phone_windows::pbap::Which::Both);
    let seen = r.as_ref().err().map(|e| contacts_seen(&e.kind));
    lock(&CONTACTS_PULLS).pulled(r.is_ok(), seen == Some(ContactsSeen::Refused), Instant::now());
    let streak = count_unreachable(seen);
    match r {
        Ok(()) => {
            grant_set(Grant::Contacts, true);
            Out::Done
        }
        Err(_) if seen == Some(ContactsSeen::Refused) => {
            // OBEX Unauthorized: Sync Contacts is off. The iPhone holds its sheet while an iOS
            // alert is up and a few seconds after, so it never covers that alert
            grant_set(Grant::Contacts, false);
            grant_ask(StepId::Contacts);
            Out::Needs(contacts_off_text())
        }
        // the PC never reached the phone's contacts service: the phone was not asked anything
        Err(e) if seen == Some(ContactsSeen::Unreachable) => {
            log(serde_json::json!({ "step": "contacts", "unreachable": e.text, "streak": streak }));
            let (text, skip) = contacts_unreachable_view(streak);
            if skip {
                set_action(StepId::Contacts, Some("grant_off"));
            }
            Out::Needs(text)
        }
        // reached, but no answer about the grant yet (iOS may hold the session while it asks)
        Err(e) => {
            log(serde_json::json!({ "step": "contacts", "check": e.text }));
            Out::Needs(contacts_checking_text())
        }
    }
}

/// The pace of the grant's contacts pulls (setup's step and the background check share it). Each
/// pull is a new RFCOMM and OBEX session; after a re-pair the phone refused 16 of them in 45 s,
/// two at a time, and then answered every RFCOMM connect with WSA 10055 for as long as the pulls
/// kept coming every 6 s (pairing.log 1797806348..1797807169). Failures that never reached the
/// phone space the pulls out; a clean refusal (OBEX Unauthorized: Sync Contacts off) keeps a
/// short pace, one pull at a time, since iOS says nothing when the user turns it on and the slow
/// pace made that wait up to 60 s (25 Dec: 22 s). The refused pace is bounded by the classic
/// connect budget (`bluetooth::hfp::builtin::btsock::BURST_MAX`). A success or the phone coming
/// back to the foreground resets it.
#[derive(Debug, Default)]
struct PullPace {
    fails: u32,
    refusals: u32,
    next: Option<Instant>,
}

impl PullPace {
    /// Up to 30 s, the pace of every classic connect loop (`bluetooth::retry::Backoff`).
    const STEPS: [u64; 4] = [5, 10, 20, 30];
    const REFUSED_STEPS: [u64; 3] = [2, 3, 5];

    fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|t| now >= t)
    }

    /// How long until the next pull is due; zero when due now.
    fn until_due(&self, now: Instant) -> Duration {
        self.next.map_or(Duration::ZERO, |t| t.saturating_duration_since(now))
    }

    fn pulled(&mut self, ok: bool, refused: bool, now: Instant) {
        if ok {
            *self = PullPace::default();
            return;
        }
        let wait = if refused && self.fails == 0 {
            let w = Self::REFUSED_STEPS[(self.refusals as usize).min(Self::REFUSED_STEPS.len() - 1)];
            self.refusals = self.refusals.saturating_add(1);
            w
        } else {
            let w = Self::STEPS[(self.fails as usize).min(Self::STEPS.len() - 1)];
            self.fails = self.fails.saturating_add(1);
            w
        };
        self.next = Some(now + Duration::from_secs(wait));
    }

    fn retry_now(&mut self) {
        self.next = None;
    }
}

static CONTACTS_PULLS: Mutex<PullPace> = Mutex::new(PullPace { fails: 0, refusals: 0, next: None });

/// The run loop's and the background check's wait: the next contacts pull when it is sooner
/// than the 5 s background retry (a pull due already but held by something else waits 5 s).
fn contacts_tick() -> Duration {
    let d = lock(&CONTACTS_PULLS).until_due(Instant::now());
    if d.is_zero() { Duration::from_secs(5) } else { d.min(Duration::from_secs(5)) }
}

/// How long after the pairing iOS's own notifications question may still be up.
const GRANT_PROMPT_WINDOW: Duration = Duration::from_secs(45);

fn contacts_checking_text() -> String {
    i18n::tf("setup.backend.contactsChecking", &[("name", &bt_name())])
}

/// How long after the pairing iOS's own "Allow <PC> to receive your notifications" prompt may
/// still be up. The PC cannot see that prompt, and an ANCS that is not subscribed yet reads the
/// same as one the user turned off, so "off" waits this long. The answer has come ~30 s after
/// the pairing, hence the margin.
const NOTIF_PROMPT_WINDOW: Duration = GRANT_PROMPT_WINDOW;

/// Past the prompt window with no answer at all (no subscription, no refusal): the row offers
/// "Continue without it" and says where to look, without calling it off.
const NOTIF_UNSURE_AFTER: Duration = Duration::from_secs(120);

/// When this run's pairing finished: the start of the notifications prompt window.
static BONDED_AT: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotifPhase {
    Granted,
    /// No answer yet, or iOS's prompt may still be up: a neutral "checking", nothing recorded.
    Pending,
    /// The phone refused the subscription for sharing, after the prompt window: a real off.
    Off,
    /// Long past the window with no answer either way: "not working yet", skip offered, nothing
    /// recorded.
    Unsure,
}

/// The end of the prompt window: from the pairing, or from the step's first try when this run
/// did not pair (kept, so the step's retries do not push it out).
fn notif_deadline(bonded_at: &mut Option<Instant>, now: Instant) -> Instant {
    *bonded_at.get_or_insert(now) + NOTIF_PROMPT_WINDOW
}

fn notif_phase(ancs_up: bool, refused: bool, now: Instant, deadline: Instant) -> NotifPhase {
    if ancs_up {
        NotifPhase::Granted
    } else if now < deadline {
        NotifPhase::Pending
    } else if refused {
        NotifPhase::Off
    } else if now < deadline + (NOTIF_UNSURE_AFTER - NOTIF_PROMPT_WINDOW) {
        NotifPhase::Pending
    } else {
        NotifPhase::Unsure
    }
}

/// No answer about notifications sharing yet: the run need not wait on it.
fn notif_pending() -> bool {
    let Some(bonded) = *lock(&BONDED_AT) else { return !ANCS_UP.load(Ordering::SeqCst) };
    notif_phase(ANCS_UP.load(Ordering::SeqCst), ANCS_REFUSED.load(Ordering::SeqCst), Instant::now(), bonded + NOTIF_PROMPT_WINDOW) == NotifPhase::Pending
}

fn notifications_unsure_text() -> String {
    i18n::tf("setup.backend.notificationsNotYet", &[("name", &bt_name())])
}

fn notifications_pending_text() -> String {
    i18n::tf("setup.backend.notificationsPending", &[("name", &bt_name())])
}

fn step_notifications(host: &Host) -> Out {
    if ANCS_UP.load(Ordering::SeqCst) {
        grant_set(Grant::Notifications, true);
        return Out::Done;
    }
    let step_start = Instant::now();
    let live = host.live();
    if !NOTIF_ROWS.iter().any(|r| live.iter().any(|l| l == r)) {
        let row = crate::uiwin::notifications_row(&crate::uiwin::cards()).unwrap_or("notifications-media");
        // only as setup's own check of the grant: the feature itself starts once setup is complete
        crate::featuregate::setup_probe(NOTIF_FEATURE, true);
        match start_row(host, row) {
            Ok(started) => {
                if started {
                    NOTIF_BY_SETUP.store(true, Ordering::SeqCst);
                }
            }
            Err(e) => return Out::Needs(i18n::tf("setup.backend.notificationsCouldNotStart", &[("error", &e)])),
        }
    }
    let deadline = notif_deadline(&mut lock(&BONDED_AT), step_start);
    // no wait here: the run moves on to contacts while this is pending, and the subscription or
    // the refusal wakes it (`ancs_up` marks the grant the moment it comes)
    let phase = notif_phase(ANCS_UP.load(Ordering::SeqCst), ANCS_REFUSED.load(Ordering::SeqCst), Instant::now(), deadline);
    match phase {
        NotifPhase::Granted => {
            grant_set(Grant::Notifications, true);
            return Out::Done;
        }
        // no answer yet: none is recorded, and the run tries the step again at once on any event
        NotifPhase::Pending => return Out::Needs(notifications_pending_text()),
        NotifPhase::Unsure => {
            set_action(StepId::Notifications, Some("grant_off"));
            return Out::Needs(notifications_unsure_text());
        }
        NotifPhase::Off => {}
    }
    grant_set(Grant::Notifications, false);
    grant_ask(StepId::Notifications);
    Out::Needs(notifications_off_text())
}

// grants iOS never answers: notifications sharing and contacts sync

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    Notifications,
    Contacts,
}

/// `None` not asked yet, `Some(false)` asked and off, `Some(true)` working.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub notifications: Option<bool>,
    pub contacts: Option<bool>,
}

pub const GRANTS_EVENT: &str = "pair://grants";
static GRANTS: Mutex<Grants> = Mutex::new(Grants { notifications: None, contacts: None });
static SKIP: Mutex<Vec<StepId>> = Mutex::new(Vec::new());

fn skip_asked(id: StepId) -> bool {
    lock(&SKIP).contains(&id)
}

fn grant_step(g: Grant) -> StepId {
    match g {
        Grant::Notifications => StepId::Notifications,
        Grant::Contacts => StepId::Contacts,
    }
}

/// Records a grant; on a change tells the main window, and a skipped step that now works turns done.
fn grant_set(g: Grant, on: bool) {
    let changed = {
        let mut gr = lock(&GRANTS);
        let slot = match g {
            Grant::Notifications => &mut gr.notifications,
            Grant::Contacts => &mut gr.contacts,
        };
        let c = *slot != Some(on);
        *slot = Some(on);
        c
    };
    if g == Grant::Contacts {
        if on {
            CONTACTS_PULLED.store(true, Ordering::SeqCst);
        }
        remember_contacts_on(on);
    }
    if !changed {
        return;
    }
    log(serde_json::json!({ "grant": format!("{g:?}"), "on": on }));
    let id = grant_step(g);
    if on {
        // the question is answered whatever state the step is in (it may have finished on its own)
        set_action(id, None);
        if state_of(id) == StepState::Skipped || state_of(id) == StepState::Needs {
            set(id, StepState::Done, None);
        }
        send_phone(serde_json::json!({ "type": "grant", "step": id, "off": false }));
    }
    if let Some(app) = APP.get() {
        let _ = app.emit(GRANTS_EVENT, grants_view());
    }
    wake();
}

/// The two-button question on both screens: the PC row's "Continue without it", the phone's sheet.
fn grant_ask(id: StepId) {
    set_action(id, Some("grant_off"));
    send_phone(serde_json::json!({ "type": "grant", "step": id, "off": true, "name": bt_name() }));
}

#[derive(Clone, Serialize)]
pub struct GrantsView {
    pub notifications: Option<bool>,
    pub contacts: Option<bool>,
    pub pc_name: String,
}

fn grants_view() -> GrantsView {
    let g = *lock(&GRANTS);
    GrantsView { notifications: g.notifications, contacts: g.contacts, pc_name: bt_name() }
}

/// The background check, for the life of the app: notifications turn on with the ANCS
/// subscription (an event), contacts by trying the pull on every wake (the phone back in the
/// foreground, a Bluetooth or link event) and the 5 s background retry, only while it is off.
fn grant_watch(app: App) {
    // the last launch saw contacts sync on: the Phone card shows at once, before this launch's
    // first pull answers (a pull that fails for another reason does not hide it)
    if complete() && contacts_on_file().is_some_and(|f| f.exists()) {
        let mut g = lock(&GRANTS);
        if g.contacts.is_none() {
            g.contacts = Some(true);
        }
    }
    let _ = app.emit(GRANTS_EVENT, grants_view());
    let _ = std::thread::Builder::new().name("grant-watch".into()).spawn(move || {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        loop {
            let seen = *lock(&WAKE_M);
            let tick = contacts_tick();
            wait_for(tick, tick, || *lock(&WAKE_M) != seen);
            let g = *lock(&GRANTS);
            if g.notifications == Some(false) && ANCS_UP.load(Ordering::SeqCst) {
                grant_set(Grant::Notifications, true);
            }
            // the run's own step pulls while it is on it
            // (between the step's tries too: two pulls back to back are what the phone answered
            // with WSA 10055 after a re-pair)
            let busy = RUNNING.load(Ordering::SeqCst) && *lock(&RUN_AT) == Some(StepId::Contacts);
            // off, or not yet pulled this launch (a first pull that failed for another reason,
            // say the phone closing the channel, is tried again here rather than never)
            let unpulled = complete() && !CONTACTS_PULLED.load(Ordering::SeqCst) && g.contacts != Some(false);
            let due = lock(&CONTACTS_PULLS).due(Instant::now());
            if (g.contacts == Some(false) || unpulled) && !busy && due && bluetooth::gate::open() && classic_any().is_some() {
                let r = crate::phonewin::probe_pull(&app, phone_windows::pbap::Which::Both);
                let seen = r.as_ref().err().map(|e| contacts_seen(&e.kind));
                lock(&CONTACTS_PULLS).pulled(r.is_ok(), seen == Some(ContactsSeen::Refused), Instant::now());
                count_unreachable(seen);
                match r {
                    Ok(()) => grant_set(Grant::Contacts, true),
                    Err(_) if seen == Some(ContactsSeen::Refused) => {}
                    Err(e) => log(serde_json::json!({ "grant": "Contacts", "check": e.text, "kind": format!("{:?}", e.kind) })),
                }
            }
        }
    });
}

/// A contacts pull worked this launch (the background check stops pulling for the grant).
static CONTACTS_PULLED: AtomicBool = AtomicBool::new(false);

/// Marks that contacts sync was on, so the next launch shows the Phone card at once. In the
/// per-phone `phone` folder: removing the iPhone deletes it.
fn contacts_on_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(base).join("Tetherly").join("phone").join("contacts-on"))
}

fn remember_contacts_on(on: bool) {
    let Some(f) = contacts_on_file() else { return };
    if on {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&f, b"1");
    } else {
        let _ = std::fs::remove_file(&f);
    }
}

/// A contacts pull worked: contacts sync is on, and the Phone card can show.
pub fn contacts_synced() {
    grant_set(Grant::Contacts, true);
}

pub fn pair_grants() -> GrantsView {
    grants_view()
}

/// "Continue without it" for a grant step (the PC row or the phone's sheet).
pub fn pair_skip(step: StepId) {
    if matches!(step, StepId::Notifications | StepId::Contacts | StepId::FileAccess) {
        let mut s = lock(&SKIP);
        if !s.contains(&step) {
            s.push(step);
        }
        drop(s);
        log(serde_json::json!({ "step": step, "skip": true }));
        wake();
    }
}

/// The HID row this run started: stopped once the phone took the keyboard (the mirror window
/// starts it when it is wanted), left running while the step still waits.
static HID_BY_SETUP: AtomicBool = AtomicBool::new(false);

fn step_remote(host: &Host) -> Out {
    let stop_ours = |host: &Host| {
        if HID_BY_SETUP.swap(false, Ordering::SeqCst) {
            let h = host.clone();
            let _ = std::thread::Builder::new().name("pair-hid-stop".into()).spawn(move || {
                let _ = h.stop(HID_ROW);
            });
        }
    };
    if HID_UP.load(Ordering::SeqCst) {
        stop_ours(host);
        return Out::Done;
    }
    match start_row(host, HID_ROW) {
        Ok(true) => HID_BY_SETUP.store(true, Ordering::SeqCst),
        Ok(false) => {}
        Err(e) => return Out::Needs(i18n::tf("setup.backend.remoteCouldNotStart", &[("error", &e)])),
    }
    // the HID server advertises under this name; the phone app connects to it (a bonded phone
    // often connects on its own too)
    wait_for(Duration::from_secs(5), Duration::from_secs(1), || lock(&HID_NAME).is_some() || HID_UP.load(Ordering::SeqCst));
    send_phone(serde_json::json!({ "type": "hid", "name": lock(&HID_NAME).clone() }));
    if wait_for(Duration::from_secs(15), Duration::from_secs(5), || HID_UP.load(Ordering::SeqCst)) {
        stop_ours(host);
        return Out::Done;
    }
    let name = lock(&HID_NAME).clone().unwrap_or_else(bt_name);
    Out::Needs(i18n::tf("setup.backend.tapPcInBluetooth", &[("name", &name)]))
}

/// One app permission: the phone shows its dialog (nothing when it was answered before). Asked
/// over the setup service (the phone's setup connection, before any data link) or `_pair`; a
/// state the phone already reported as decided completes the step without asking. Asked again
/// on every hello from the phone until answered.
fn step_permission(step: StepId, perm: &str) -> Out {
    let settled = |via: &str| {
        *lock(&PENDING_PERM) = None;
        log(serde_json::json!({ "step": step, "permission": perm, "outcome": via }));
        Out::Done
    };
    if let Some(st) = perm_status(perm).filter(|s| decided(s)) {
        return settled(&st);
    }
    *lock(&PENDING_PERM) = Some(perm.to_string());
    if !phone_listening() && !(any_link_up() && open_pair_channel().is_ok()) {
        return Out::Needs(i18n::t("setup.backend.openApp").into());
    }
    *lock(&PERM) = None;
    send_phone(serde_json::json!({ "type": "permission", "id": perm }));
    set(step, StepState::Needs, Some(i18n::t("setup.backend.tapAllow").into()));
    let answered = || lock(&PERM).as_ref().is_some_and(|(id, _)| id == perm) || perm_status(perm).is_some_and(|s| decided(&s)) || !phone_listening();
    wait_for(Duration::from_secs(120), Duration::from_secs(5), answered);
    let answer = lock(&PERM).take().filter(|(id, _)| id == perm);
    match (answer, perm_status(perm).filter(|s| decided(s))) {
        // a denied dialog is the user's choice; only Settings on the iPhone changes it now
        (Some((_, outcome)), _) => settled(&outcome),
        (None, Some(st)) => settled(&st),
        _ if !phone_listening() => Out::Needs(i18n::t("setup.backend.openApp").into()),
        _ => Out::Needs(i18n::t("setup.backend.tapAllow").into()),
    }
}

/// Pure: the phone's file access answer. `Some(Some(n))` done with `n` locations, `Some(None)`
/// skipped, `None` not an answer.
pub fn files_answer(v: &serde_json::Value) -> Option<Option<u32>> {
    match v.get("outcome")?.as_str()? {
        "done" => Some(Some(v.get("count").and_then(|c| c.as_u64()).unwrap_or(0).min(u32::MAX as u64) as u32)),
        "skipped" => Some(None),
        _ => None,
    }
}

/// The file access row once done: how many locations the phone shares.
pub fn files_done_text(n: u32) -> String {
    match n {
        0 => i18n::t("setup.backend.filesNone").into(),
        1 => i18n::t("setup.backend.filesOne").into(),
        n => i18n::tf("setup.backend.filesMany", &[("count", &n)]),
    }
}

/// File access: the phone shows its drive picker step and answers with the count or a skip. Asked
/// again on every hello until answered; "Continue without it" on either screen skips it.
fn step_file_access() -> Out {
    set_action(StepId::FileAccess, Some("grant_off"));
    let settle = |a: Option<u32>| {
        PENDING_FILES.store(false, Ordering::SeqCst);
        log(serde_json::json!({ "step": StepId::FileAccess, "locations": a }));
        match a {
            Some(n) => {
                FILES_GRANTED.store(n, Ordering::SeqCst);
                Out::Done
            }
            None => Out::Skipped,
        }
    };
    if let Some(a) = lock(&FILES).take() {
        return settle(a);
    }
    PENDING_FILES.store(true, Ordering::SeqCst);
    if !phone_listening() && !(any_link_up() && open_pair_channel().is_ok()) {
        return Out::Needs(i18n::t("setup.backend.openApp").into());
    }
    send_phone(serde_json::json!({ "type": "file_access" }));
    log(serde_json::json!({ "step": StepId::FileAccess, "asked": true }));
    set(StepId::FileAccess, StepState::Needs, Some(i18n::t("setup.backend.chooseDrives").into()));
    let answered = || lock(&FILES).is_some() || !phone_listening() || skip_asked(StepId::FileAccess);
    // again every 5 s until answered: one lost notification left the phone without the picker
    // for the whole step (seen 2026-12-23). The phone keeps a picker that is already up
    let end = Instant::now() + Duration::from_secs(120);
    while !wait_for(end.saturating_duration_since(Instant::now()).min(Duration::from_secs(5)), Duration::from_secs(5), answered)
        && Instant::now() < end
        && !CANCEL.load(Ordering::SeqCst)
    {
        send_phone(serde_json::json!({ "type": "file_access" }));
    }
    match lock(&FILES).take() {
        Some(a) => settle(a),
        None if !phone_listening() => Out::Needs(i18n::t("setup.backend.openApp").into()),
        None => Out::Needs(i18n::t("setup.backend.chooseDrives").into()),
    }
}

/// Local network, the first step: the phone asks for it right after the code is scanned, before
/// its Bluetooth, and reports the answer with its first hello. The setup service goes on the air
/// here so the phone can reach this PC; once it listens, the usual permission request follows.
fn step_local_network_first() -> Out {
    let perm = StepId::PermLocalNetwork.permission().unwrap_or_default();
    #[cfg(windows)]
    if let Err(o) = wait_radio_on(StepId::PermLocalNetwork) {
        return o;
    }
    if let Err(e) = ensure_server() {
        log(serde_json::json!({ "step": "pair", "service": e }));
        return Out::Needs(i18n::tf("setup.backend.cannotPair", &[("error", &e)]));
    }
    set(StepId::PermLocalNetwork, StepState::Needs, Some(i18n::t("setup.backend.localNetworkFirst").into()));
    loop {
        if perm_status(perm).is_some_and(|s| decided(&s)) || phone_listening() {
            return step_permission(StepId::PermLocalNetwork, perm);
        }
        wait_for(Duration::from_secs(2), Duration::from_secs(2), || perm_status(perm).is_some_and(|s| decided(&s)) || phone_listening());
        repair_tick();
        if CANCEL.load(Ordering::SeqCst) {
            return Out::Abort(i18n::t("setup.backend.stopped").into());
        }
    }
}

/// Switches this PC's Bluetooth radio on when it is off (rate limited, logged), then waits,
/// without polling, for it to be on. No button: the row only says what happens.
#[cfg(windows)]
fn wait_radio_on(step: StepId) -> Result<(), Out> {
    use bluetooth::adapter::{turn_on_if_off, RadioState, TurnOn};
    let on = || matches!(bluetooth::adapter::radio_state(), Ok(RadioState::On));
    if on() {
        return Ok(());
    }
    let (state, detail) = match turn_on_if_off("setup") {
        TurnOn::AlreadyOn | TurnOn::TurnedOn => return Ok(()),
        TurnOn::Absent => return Err(Out::Needs(i18n::t("setup.backend.noBluetooth").into())),
        TurnOn::Later(_) => (StepState::Running, i18n::t("setup.backend.turningOnBluetooth")),
        // a plain status: it goes on once Bluetooth is on
        TurnOn::Disabled => (StepState::Needs, i18n::t("setup.backend.bluetoothDisabled")),
        TurnOn::Failed(_) => (StepState::Needs, i18n::t("setup.backend.bluetoothTurnOnFailed")),
    };
    set(step, state, Some(detail.into()));
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let _sub = bluetooth::adapter::subscribe_radio_state(move |up| {
        let _ = tx.send(up);
    })
    .ok()
    .flatten();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // only to notice a cancel; the radio itself arrives as an event
                if CANCEL.load(Ordering::SeqCst) {
                    return Err(Out::Abort(i18n::t("setup.backend.stopped").into()));
                }
                if on() {
                    return Ok(());
                }
            }
            Err(_) => return Err(Out::Needs(i18n::t("setup.backend.bluetoothOff").into())),
        }
    }
}

/// The first pairing row's state and words: setup's scan, or Repair Bluetooth's wait for the
/// phone (its code came over the link, nothing to scan).
pub fn app_bluetooth_row(repair: bool) -> (StepState, &'static str) {
    if repair {
        (StepState::Running, repair_connect_text())
    } else {
        (StepState::Needs, i18n::t("setup.backend.scanCode"))
    }
}

/// The pairing row's words while it waits for the phone, and once the phone wrote the code.
pub fn pair_row_text(repair: bool, started: bool) -> &'static str {
    match (repair, started) {
        (true, false) => repair_connect_text(),
        (true, true) => repair_pair_text(),
        (false, false) => waiting_text(),
        (false, true) => i18n::t("setup.backend.tapPair"),
    }
}

/// The app's own Bluetooth permission: iOS asks when the app starts its scan for this PC, so the
/// first sign of the phone on the pairing service answers it.
fn step_app_bluetooth() -> Out {
    #[cfg(windows)]
    if let Err(o) = wait_radio_on(StepId::AppBluetooth) {
        return o;
    }
    if let Err(e) = ensure_server() {
        log(serde_json::json!({ "step": "pair", "service": e }));
        return Out::Needs(i18n::tf("setup.backend.cannotPair", &[("error", &e)]));
    }
    // Repair Bluetooth: no code to scan, the code went over the link
    let (state, detail) = app_bluetooth_row(UPGRADE.load(Ordering::SeqCst));
    set(StepId::AppBluetooth, state, Some(detail.into()));
    // no time limit: the code stays on screen and the PC advertises until the phone comes or
    // the user cancels
    loop {
        if wait_for(Duration::from_secs(2), Duration::from_secs(2), || PHONE_SEEN.load(Ordering::SeqCst) || lock(&BLE_TOKEN).is_some()) {
            return Out::Done;
        }
        repair_tick();
        if CANCEL.load(Ordering::SeqCst) {
            return Out::Abort(i18n::t("setup.backend.stopped").into());
        }
    }
}

fn run(app: App) {
    let host = app.host().expect("the host is set before the app starts");
    // setup, Repair or Pair: the user's own run may page the phone over classic Bluetooth
    bluetooth::retry::user_flow(true, "setup, repair or pair started");
    if !complete() && !UPGRADE.load(Ordering::SeqCst) {
        fresh_start(&app);
    }
    // a removed phone stays removed across restarts: no Windows pairing with any iPhone is kept
    // and nothing of an earlier run counts, until a new pairing works
    if !complete() && stored_replaced() {
        REPLACED.store(true, Ordering::SeqCst);
    }
    #[cfg(windows)]
    if REPLACED.load(Ordering::SeqCst) {
        let gone = bluetooth::bond::forget_tetherly_phone(&known_phone_le(), false, &bluetooth::bond::KnownPhone::default());
        log(serde_json::json!({ "run": "cleared old pairings", "le": gone.le, "errors": gone.errors }));
        phone_windows::pbap::forget();
        contacts_windows::api::forget();
    }
    let le_bonded = le_bonded();
    *lock(&PHONE_LE) = None;
    // wired only on this PC: the run goes in wired mode by itself (checked now, the radio turned
    // on when it is off; only a run that is not wired yet needs the answer)
    if !UPGRADE.load(Ordering::SeqCst) && !complete() && (!wired_mode() || WIRED_ONLY.load(Ordering::SeqCst)) {
        settle_wired_only(check_bt_setup());
    }
    let mode = if UPGRADE.load(Ordering::SeqCst) {
        RunMode::Bluetooth
    } else if wired_mode() {
        RunMode::Wired
    } else {
        RunMode::Full
    };
    // a token write or connection that came between runs is this run's start: kept
    let facts = Facts {
        wired: wired_up(),
        bt_link_up: bt_link_up(),
        le_bonded,
        classic_paired: classic_any().is_some(),
        calls_up: hf_free() && HFP_UP.load(Ordering::SeqCst),
        contacts_synced: phone_windows::pbap::book().history_at.is_some(),
        ancs_subscribed: ANCS_UP.load(Ordering::SeqCst),
        hid_connected: HID_UP.load(Ordering::SeqCst),
    };
    lock(&SKIP).clear();
    *lock(&FILES) = None;
    PENDING_FILES.store(false, Ordering::SeqCst);
    *lock(&BONDED_AT) = None;
    log(serde_json::json!({ "run": "start", "mode": format!("{mode:?}"), "facts": format!("{facts:?}") }));
    {
        let now = Instant::now();
        *lock(&RUN_CLOCK) = Some((now, now));
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        RUN_ID.store(ms.max(RUN_ID.load(Ordering::SeqCst) + 1), Ordering::SeqCst);
    }
    {
        let mut p = Progress::fresh();
        p.running = true;
        for (id, done) in plan(&facts) {
            if done {
                if let Some(s) = p.steps.iter_mut().find(|s| s.id == id) {
                    s.state = StepState::Done;
                }
            }
        }
        for s in p.steps.iter_mut() {
            if let Some(st) = preset(mode, s.id) {
                s.state = st;
                s.detail = (st == StepState::Skipped).then(|| wired_skip_text().to_string());
            }
        }
        *lock(&PROGRESS) = Some(p);
    }
    save_partial();
    // the phone hears the run on the setup service from the start (a resumed run may never
    // reach the pairing step that starts it). Never in wired mode: nothing on the air
    if mode == RunMode::Wired {
        if !QUICK.load(Ordering::SeqCst) {
            stop_server();
        }
    } else if !complete() || mode == RunMode::Bluetooth {
        match ensure_server() {
            Ok(()) => {
                #[cfg(windows)]
                if let Some(s) = lock(&SERVER).as_ref() {
                    s.loud();
                }
            }
            Err(e) => log(serde_json::json!({ "step": "pair", "service": e })),
        }
    }
    // the phone shows the checklist from the start when a link is up already (the cable)
    if any_link_up() && lock(&TO_PHONE).is_none() {
        let _ = open_pair_channel();
    }
    publish();
    if mode == RunMode::Bluetooth {
        // Repair Bluetooth: the iPhone shows how to forget this PC in its Bluetooth settings; its
        // Done (or Continue in the PC's dialog) goes on. Nothing is removed before that. Skipped
        // when the iPhone showed it holds no pairing: there is nothing to forget
        REPAIR_GO.store(false, Ordering::SeqCst);
        let skip = no_pairing_evidence();
        REPAIR_SKIPPED.store(skip, Ordering::SeqCst);
        if skip {
            log(serde_json::json!({ "run": "repair bluetooth: the iPhone holds no pairing, forget step skipped" }));
        } else {
            REPAIR_WAIT.store(true, Ordering::SeqCst);
            send_phone(repair_line());
            publish();
            log(serde_json::json!({ "run": "repair bluetooth: waiting for Done", "listening": phone_listening() }));
            wait_for(Duration::from_secs(24 * 3600), Duration::from_secs(1), || REPAIR_GO.load(Ordering::SeqCst));
            timing("done tapped");
        }
        REPAIR_WAIT.store(false, Ordering::SeqCst);
        publish();
        if !CANCEL.load(Ordering::SeqCst) {
            // Windows' half of the old bond goes first, or the pairing step takes it as "bonded
            // before" and nothing pairs. This phone's records only: the known LE ids, the bond
            // setup made and the classic record they match. Marked first and kept in setup.json,
            // so a cancelled run never reads as a lost setup (Wi-Fi and cable stay)
            #[cfg(windows)]
            if removes_old_bond(true, wired_mode(), bt_forgot()) {
                if !BT_FORGOT.swap(true, Ordering::SeqCst) {
                    store(true);
                }
                let gone = bluetooth::bond::forget_tetherly_phone(&known_phone_le(), true, &crate::uiwin::known_phone());
                // the classic record comes back with the new bond (CTKD), and with it Windows'
                // in-box Hands-Free and A2DP sink, enabled: the Classic step was settled from the
                // facts before this, so it never frees them (seen: "held by iPhone Hands-Free
                // HF", then the phone dropping the calls link mid-call)
                if gone.classic.is_some() {
                    CLASSIC_REPAIRED.store(true, Ordering::SeqCst);
                }
                log(serde_json::json!({ "run": "repair bluetooth: removed the old bond", "le": gone.le, "classic": gone.classic.map(bluetooth::addr::format_bt_address), "errors": gone.errors }));
                timing("old bond removed");
            }
            // the phone starts its side of the pairing on this, over the cable or Wi-Fi; again
            // on a new `_pair` channel and every 10 s until the phone confirms it or writes it
            repair_reset();
            send_repair_code(true);
            log(serde_json::json!({ "run": "pair bluetooth: code sent over the link", "listening": phone_listening() }));
            timing("code sent");
        }
    }
    let mut classic_now = false;
    let mut aborted = None;
    let mut queue: std::collections::VecDeque<StepId> = StepId::ALL.into_iter().collect();
    // the notifications grant is watched in the background (its row and the subscription
    // event): while iOS's answer is pending it waits after contacts instead of holding them up
    let mut notif_deferred = false;
    while let Some(id) = queue.pop_front() {
        // every later step reuses the one bond: the hold opens for this run only
        if id != StepId::Pair && state_of(StepId::Pair) == StepState::Done {
            bluetooth::gate::set_setup_run(true);
            // the clean re-pair: the Bluetooth link was held off the old bond, the new one may
            // come up now
            if bluetooth::gate::stale_hold() {
                gate_link();
            }
            // the bond is made: the data link over it and the Wi-Fi probe start in the
            // background while the steps below go on (once per run)
            start_early();
        }
        if mode != RunMode::Full && preset(mode, id).is_some() {
            continue;
        }
        if state_of(id) == StepState::Done {
            // a fresh classic pairing makes the old contacts pull stale; a deferred notifications
            // step the subscription finished still ends its probe below
            if !(id == StepId::Contacts && classic_now) && !(id == StepId::Notifications && notif_deferred) {
                continue;
            }
        }
        if let Some(d) = blocked_by(id, &|d| state_of(d).settled()) {
            set(id, StepState::Waiting, Some(i18n::tf("setup.backend.waitsFor", &[("step", &d.title().to_lowercase())])));
            continue;
        }
        // sequential: the run stays on a step that needs the user and tries it again on every
        // wake (the phone back in the foreground, a link or row event) or the 5 s background
        // retry, never moving past it and never starting over (a pending notifications answer
        // alone moves once, behind contacts)
        let mut tries = 0u32;
        let mut deferred = false;
        *lock(&RUN_AT) = Some(id);
        let out = loop {
        *lock(&CURRENT) = Some(id);
        if state_of(id) != StepState::Needs {
            set(id, StepState::Running, None);
        }
        let out = match id {
            StepId::Pair => step_pair(),
            StepId::Link => step_link(),
            StepId::Classic => {
                let o = step_classic(facts.classic_paired);
                classic_now = matches!(o, Out::Done) && !facts.classic_paired;
                if matches!(o, Out::Done) {
                    spawn_free_hands_free(&host);
                }
                o
            }
            StepId::Calls => step_calls(&host),
            StepId::Contacts => {
                // the classic record is back by now (contacts ride it): free the channel once
                if CLASSIC_REPAIRED.swap(false, Ordering::SeqCst) {
                    spawn_free_hands_free(&host);
                }
                step_contacts(&app)
            }
            StepId::Notifications => step_notifications(&host),
            StepId::Remote => step_remote(&host),
            StepId::AppBluetooth => step_app_bluetooth(),
            StepId::PermLocalNetwork if mode != RunMode::Wired && state_of(StepId::AppBluetooth) != StepState::Done => step_local_network_first(),
            // wired mode: the permissions go over the cable only
            _ if mode == RunMode::Wired && !wired_up() => Out::Needs(plug_text().into()),
            StepId::FileAccess => step_file_access(),
            s => step_permission(s, s.permission().unwrap_or_default()),
        };
        *lock(&CURRENT) = None;
        match out {
            Out::Needs(m) => {
                tries += 1;
                // every reason once per change, so the log says exactly why a step waits
                let changed = snapshot().steps.iter().find(|s| s.id == id).and_then(|s| s.detail.clone()).as_deref() != Some(m.as_str()) || tries == 1;
                set(id, StepState::Needs, Some(m.clone()));
                if changed {
                    log(serde_json::json!({ "step": id, "state": "needs", "detail": m, "try": tries }));
                }
                if id == StepId::Notifications && !notif_deferred && notif_pending() {
                    notif_deferred = true;
                    deferred = true;
                    break Out::Needs(m);
                }
                let seen = *lock(&WAKE_M);
                let tick = if id == StepId::Contacts { contacts_tick() } else { Duration::from_secs(5) };
                wait_for(tick, tick, || *lock(&WAKE_M) != seen || skip_asked(id));
                if CANCEL.load(Ordering::SeqCst) {
                    break Out::Abort(i18n::t("setup.backend.stopped").into());
                }
                if skip_asked(id) {
                    break Out::Skipped;
                }
            }
            o => break o,
        }
        };
        *lock(&RUN_AT) = None;
        if deferred {
            let at = queue.iter().position(|s| *s == StepId::Contacts).map_or(0, |i| i + 1);
            queue.insert(at, id);
            log(serde_json::json!({ "step": id, "deferred": "after contacts" }));
            continue;
        }
        match out {
            Out::Done => {
                if id == StepId::Pair {
                    // iOS asks to share notifications right after this
                    *lock(&BONDED_AT) = Some(Instant::now());
                    ANCS_REFUSED.store(false, Ordering::SeqCst);
                }
                let detail = (id == StepId::FileAccess).then(|| files_done_text(FILES_GRANTED.load(Ordering::SeqCst)));
                set_action(id, None);
                set(id, StepState::Done, detail)
            }
            Out::Skipped => {
                let detail = if id == StepId::FileAccess { i18n::t("setup.backend.filesSkipped") } else { i18n::t("setup.backend.offEnableLater") };
                set(id, StepState::Skipped, Some(detail.into()));
                set_action(id, None);
                if id == StepId::FileAccess {
                    PENDING_FILES.store(false, Ordering::SeqCst);
                }
            }
            Out::Needs(_) => {}
            Out::Abort(m) => {
                set(id, StepState::Needs, Some(m.clone()));
                aborted = Some(m);
                break;
            }
        }
        log(serde_json::json!({ "step": id, "state": state_of(id) }));
        timing(&format!("{} {}", wire_name(id), wire_name(state_of(id))));
        save_partial();
        if id == StepId::Notifications {
            end_notifications_probe(&host);
        }
    }
    let ok = aborted.is_none() && snapshot().steps.iter().all(|s| s.state.settled());
    // setup's own probes end with the run in any case
    end_notifications_probe(&host);
    *lock(&PENDING_PERM) = None;
    PENDING_FILES.store(false, Ordering::SeqCst);
    if ok && mode == RunMode::Bluetooth {
        // Bluetooth is paired now: wired mode ends, here and on the phone (the progress says so)
        WIRED.store(false, Ordering::SeqCst);
        FORGOT_SEEN.store(false, Ordering::SeqCst);
        if BT_FORGOT.swap(false, Ordering::SeqCst) {
            log(serde_json::json!({ "bt_forgot": false, "why": "pair bluetooth: done" }));
        }
        store(true);
        log(serde_json::json!({ "run": "pair bluetooth: done, wired mode off" }));
        datalink::Link::global().kick(datalink::Workflow::Bluetooth, false);
    }
    UPGRADE.store(false, Ordering::SeqCst);
    if AUTO.swap(false, Ordering::SeqCst) {
        log(serde_json::json!({ "clean_repair": "run ended", "ok": ok, "stale_hold": bluetooth::gate::stale_hold() }));
    }
    repair_reset();
    REPAIR_SKIPPED.store(false, Ordering::SeqCst);
    timing(if ok { "run end (ok)" } else { "run end (not finished)" });
    *lock(&RUN_CLOCK) = None;
    if ok {
        // a new bond: nothing of the forgotten one is left to hold
        end_stale_hold("a pairing run finished");
        set_sticky(true, "a setup run finished");
        // the next code is a new one; the service ends with setup (`refresh_complete` below,
        // after the last lines reached the phone)
        *lock(&TOKEN) = None;
        *lock(&BLE_TOKEN) = None;
        PHONE_SEEN.store(false, Ordering::SeqCst);
    }
    {
        let mut g = lock(&PROGRESS);
        let p = g.get_or_insert_with(Progress::fresh);
        p.running = false;
        p.finished = true;
        p.ok = ok;
    }
    publish();
    // the phone's features start on this, never before
    send_phone(serde_json::json!({ "type": "setup", "complete": complete() }));
    log(serde_json::json!({ "run": "end", "ok": ok }));
    // the last progress reaches the phone before `_pair` closes (dropping the sender ends the writer
    // after the queued lines)
    *lock(&TO_PHONE) = None;
    RUNNING.store(false, Ordering::SeqCst);
    bluetooth::gate::set_setup_run(false);
    // the run's early link ends with it: complete lets everything up below, anything else goes
    // back to setup's hold
    EARLY.store(false, Ordering::SeqCst);
    *lock(&KNOWN) = None;
    refresh_complete(&app);
    // every service tries again at once (the end of the flow kicks)
    bluetooth::retry::user_flow(false, "setup, repair or pair finished");
    datalink::Link::global().kick(datalink::Workflow::Bluetooth, false);
}

// commands

#[derive(Serialize)]
pub struct PairStatus {
    pub needed: bool,
    pub progress: Progress,
}

#[derive(Serialize)]
pub struct PairQr {
    pub svg: String,
    pub url: String,
}

fn pc_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}

#[cfg(windows)]
fn pc_addr() -> Option<String> {
    bluetooth::adapter::adapter_info().ok().flatten().map(|a| format!("{:012x}", a.address))
}
#[cfg(not(windows))]
fn pc_addr() -> Option<String> {
    None
}

pub async fn pair_status() -> Result<PairStatus, String> {
    // the sticky verdict: a live read of the records may blink
    crate::rt::spawn_blocking(|| PairStatus { needed: !complete(), progress: view() }).await.map_err(|e| e.to_string())
}

pub async fn pair_qr() -> Result<PairQr, String> {
    crate::rt::spawn_blocking(|| {
        let url = pair_url(&Payload { token: token(), pc_name: bt_name(), pc_addr: pc_addr() });
        Ok(PairQr { svg: qr_svg(&url)?, url })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Starts a run (or returns the one running).
pub fn pair_start(app: App) -> Progress {
    let _ = APP.set(app.clone());
    // no run during a removal: it would start with the removed phone's state and code
    if REMOVING.load(Ordering::SeqCst) {
        return view();
    }
    if !RUNNING.swap(true, Ordering::SeqCst) {
        CANCEL.store(false, Ordering::SeqCst);
        // the launch's check, so the page opens on the right way; the run checks again
        settle_wired_only(BT_CHECK.load(Ordering::SeqCst));
        {
            let mut p = Progress::fresh();
            p.running = true;
            *lock(&PROGRESS) = Some(p);
        }
        if std::thread::Builder::new().name("pairing".into()).spawn(move || run(app)).is_err() {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
    view()
}

/// Turns wired mode on or off (the PC's button, or the phone's line). Kept in `setup.json`; a run
/// going starts again in the new mode.
pub fn set_wired(app: &App, on: bool) {
    let _ = APP.set(app.clone());
    // wired is the only way here: Bluetooth cannot be asked for (the progress says wired again)
    if !on && WIRED_ONLY.load(Ordering::SeqCst) && !complete() {
        log(serde_json::json!({ "wired_mode": "kept on: this PC cannot do the Bluetooth setup" }));
        publish();
        return;
    }
    if WIRED.swap(on, Ordering::SeqCst) == on {
        publish();
        return;
    }
    log(serde_json::json!({ "wired_mode": on }));
    // wired mode has no early link: the run's allowance ends
    if on {
        end_early("wired mode");
    }
    // on: the cable comes up now; off before setup completes: it goes down
    gate_link();
    if complete() {
        store(true);
    } else {
        save_partial();
    }
    if on && !QUICK.load(Ordering::SeqCst) {
        stop_server();
    }
    publish();
    let app = app.clone();
    let _ = std::thread::Builder::new().name("pair-mode".into()).spawn(move || {
        if RUNNING.load(Ordering::SeqCst) {
            pair_cancel();
            if !wait_until(Duration::from_secs(15), || !RUNNING.load(Ordering::SeqCst)) {
                return;
            }
        }
        if !complete() {
            pair_start(app);
        } else {
            refresh_complete(&app);
        }
    });
}

/// "Use wired mode" / "Use Bluetooth" on the setup page.
pub fn pair_wired(app: App, on: bool) -> Progress {
    set_wired(&app, on);
    view()
}

/// Pure: Bluetooth is missing after a complete setup, so "Pair Bluetooth" is offered: wired mode,
/// the iPhone forgot this PC, or no authenticated session with the phone ([`crate::btsession`]).
pub fn bt_missing(wired: bool, forgot: bool, connected: bool) -> bool {
    wired || forgot || !connected
}

/// The authenticated Bluetooth session with the phone is up now (a row's, or the data link's).
fn bt_connected() -> bool {
    crate::btsession::any_row() || bt_link_up()
}

/// Pure: a Pair Bluetooth run removes Windows' half of this phone's old bond before it pairs.
/// Only a run the user started with the button; a wired setup that never paired has none to remove
/// unless the phone forgot it.
pub fn removes_old_bond(upgrade: bool, wired: bool, forgot: bool) -> bool {
    upgrade && (forgot || !wired)
}

/// Whether "Pair Bluetooth" may start: Err with what to do first. `bt_missing`: [`bt_missing`].
pub fn pair_bluetooth_ready(complete: bool, bt_missing: bool, running: bool, link_up: bool) -> Result<(), &'static str> {
    if !complete || !bt_missing {
        return Err(i18n::t("setup.backend.bluetoothAlreadyConnected"));
    }
    if running {
        return Err(i18n::t("setup.backend.alreadyRunning"));
    }
    if !link_up {
        return Err(no_link_text());
    }
    Ok(())
}

/// "Pair Bluetooth" (after a wired setup, or with Bluetooth not working): the Bluetooth steps
/// only, the code sent over the link. The user's click; the run removes the old bond first.
pub fn pair_bluetooth_now(app: App) -> Result<Progress, String> {
    let _ = APP.set(app.clone());
    pair_bluetooth_ready(complete(), bt_missing(wired_mode(), bt_forgot(), bt_connected()), RUNNING.load(Ordering::SeqCst), any_link_up()).map_err(str::to_string)?;
    UPGRADE.store(true, Ordering::SeqCst);
    let p = pair_start(app);
    if !RUNNING.load(Ordering::SeqCst) {
        UPGRADE.store(false, Ordering::SeqCst);
        return Err(i18n::t("setup.backend.couldNotStart").into());
    }
    Ok(p)
}

// wired mode ends by itself once Bluetooth works

/// Pure: wired mode ends by itself. Only after a complete setup, never while a run or a removal
/// is going (the run decides at its end).
pub fn wired_ends(complete: bool, wired: bool, busy: bool, bt_works: bool) -> bool {
    complete && wired && !busy && bt_works
}

/// Pure: `id` is one of Tetherly's phone's LE records (same id, or the same phone address).
pub fn known_le(known: &[String], id: &str) -> bool {
    let addr = bluetooth::bond::le_id_address(id);
    known.iter().any(|k| k.eq_ignore_ascii_case(id) || (addr.is_some() && bluetooth::bond::le_id_address(k) == addr))
}

/// Notifications are subscribed, on Tetherly's phone's record.
fn ancs_known(known: &[String]) -> bool {
    if !ANCS_UP.load(Ordering::SeqCst) {
        return false;
    }
    #[cfg(windows)]
    return bluetooth::ancs::pairing::hint().is_some_and(|h| known_le(known, &h.id));
    #[cfg(not(windows))]
    {
        let _ = known;
        false
    }
}

static KEPT_LOGGED: AtomicBool = AtomicBool::new(false);

fn busy() -> bool {
    RUNNING.load(Ordering::SeqCst) || REMOVING.load(Ordering::SeqCst)
}

/// A setup finished in wired mode and the phone has paired over Bluetooth since: wired mode ends,
/// is kept in `setup.json`, and both screens and the phone hear it. Blocking.
pub fn end_wired_if_bonded(why: &str) {
    if !wired_ends(complete(), wired_mode(), busy(), true) {
        return;
    }
    // the same rule as the loss check ([`bond_held`]): ending wired mode never reads as a lost
    // bond a moment later. Without the classic pairing too, Pair Bluetooth adds it
    let link = bt_link_up();
    let works = !bt_needed();
    if !wired_ends(complete(), wired_mode(), busy(), works) {
        if !KEPT_LOGGED.swap(true, Ordering::SeqCst) {
            log(serde_json::json!({ "wired_mode": "kept on: the Bluetooth pairing is not complete", "why": why }));
        }
        return;
    }
    if !WIRED.swap(false, Ordering::SeqCst) {
        return;
    }
    log(serde_json::json!({ "wired_mode": false, "why": format!("bluetooth works: {why}"), "link": link, "ancs": ANCS_UP.load(Ordering::SeqCst) }));
    gate_link();
    store(true);
    publish();
    datalink::Link::global().kick(datalink::Workflow::Bluetooth, false);
    if let Some(app) = APP.get() {
        crate::featuregate::republish_now(app);
    }
}

fn spawn_end_wired(why: &'static str) {
    if !wired_ends(complete(), wired_mode(), busy(), true) {
        return;
    }
    let _ = std::thread::Builder::new().name("pair-wired-end".into()).spawn(move || end_wired_if_bonded(why));
}

/// Notifications subscribed: a first one may show Bluetooth works.
fn ancs_up() {
    ANCS_REFUSED.store(false, Ordering::SeqCst);
    if !ANCS_UP.swap(true, Ordering::SeqCst) {
        timing("ancs subscribed");
        spawn_end_wired("notifications subscribed");
        // sharing is on: both screens hear it now, not when the run or the background check
        // next looks (off the host's event thread: it takes the progress lock and emits)
        let _ = std::thread::Builder::new().name("pair-notif-grant".into()).spawn(|| {
            if ANCS_UP.load(Ordering::SeqCst) {
                grant_set(Grant::Notifications, true);
            }
        });
    }
}

pub fn pair_cancel() {
    CANCEL.store(true, Ordering::SeqCst);
    wake();
}

/// Call once from setup, so events reach the window before the first command.
pub fn start(app: &App) {
    let _ = APP.set(app.clone());
    WIRED.store(stored_wired_in(read_setup().as_ref()), Ordering::SeqCst);
    BT_FORGOT.store(stored_forgot_in(read_setup().as_ref()), Ordering::SeqCst);
    IOS_APP.store(stored_ios_app_in(read_setup().as_ref()), Ordering::SeqCst);
    // the iPhone forgot this PC while Windows kept the bond: the clean re-pair
    bluetooth::stale::set_on_verdict(on_stale_verdict);
    // a setup that finished before holds from the first moment: nothing waits for the records
    if stored() == Some(true) {
        STICKY.store(true, Ordering::SeqCst);
        bluetooth::gate::set_complete(true);
    } else if let Some(t) = stored_token() {
        // a setup left part way keeps its code: the phone holds it and reconnects with it
        lock(&TOKEN).get_or_insert(t);
    }
    gate_link();
    grant_watch(app.clone());
    let h = app.clone();
    let _ = std::thread::Builder::new().name("setup-complete".into()).spawn(move || {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        refresh_complete(&h);
        // the setup page asks at once: whether Bluetooth can do the setup here is known by then
        if !complete() {
            check_bt_setup();
        }
        // a wired setup whose phone paired over Bluetooth since
        end_wired_if_bonded("launch");
    });
}

// removing the iPhone ("Pair a New iPhone", then "Clear and pair new")

/// Files and folders that hold only the set-up phone's state, under `roaming` (`%APPDATA%`) and
/// `local` (`%LOCALAPPDATA%`): its name and model, the link from before profiles, the bonded LE
/// device, the cameras' and microphones' last Hello, the photo thumbnails. The rest is cleared by
/// its owner in [`remove_iphone`] (it is also held in memory): `setup.json` (written false),
/// `datalink.json` (this PC's id stays), `profiles.json` (the transport setting stays), the
/// contacts cache and the favorites and call history (`phone\pbap.json`). App settings stay.
pub fn phone_paths(roaming: &std::path::Path, local: &std::path::Path) -> Vec<std::path::PathBuf> {
    let (r, l) = (roaming.join("Tetherly"), local.join("Tetherly"));
    vec![
        r.join("identity.json"),
        r.join("link.json"),
        r.join("link.json.migrated"),
        l.join("ancs-phone.txt"),
        l.join("camera-last.txt"),
        l.join("microphone-last.txt"),
        l.join("photos"),
        l.join("phone"),
    ]
}

/// Deletes [`phone_paths`]; what is not there is fine.
pub fn delete_phone_paths(roaming: &std::path::Path, local: &std::path::Path) {
    for p in phone_paths(roaming, local) {
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}


static REMOVING: AtomicBool = AtomicBool::new(false);

/// Removes the set-up iPhone from this PC and shows setup again, as on a fresh install: tells
/// the phone (it forgets this PC and asks the user to forget it in Bluetooth settings), stops
/// every feature that uses the phone (all but the helpers), ends every data link session (cable,
/// Wi-Fi, Bluetooth) without reconnecting them, removes its Windows Bluetooth pairings (LE bond
/// and classic record, that phone only, so it leaves Windows' Bluetooth settings), forgets the
/// per-phone state, then emits `pair://needed` `{needed: true}`, `pair://progress` (a fresh checklist),
/// `pair://grants`, `ui://identity` (no phone), `contacts://changed` `{reset}` and
/// `phone://changed` (empty lists). The QR code carries a new token. No elevation anywhere.
fn remove_iphone(app: &App) -> Result<(), String> {
    if REMOVING.swap(true, Ordering::SeqCst) {
        return Err(i18n::t("setup.backend.alreadyRemoving").into());
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            REMOVING.store(false, Ordering::SeqCst);
        }
    }
    let _done = Done;
    let _ = APP.set(app.clone());
    let step = RemoveSteps::new(app);
    step.at(1, "stopping");
    // the automatic Bluetooth request ends first (its pairing window is setup's service)
    if !crate::btpair::stop(Duration::from_secs(5)) {
        return Err(i18n::t("setup.backend.bluetoothRequestStopping").into());
    }
    if RUNNING.load(Ordering::SeqCst) {
        pair_cancel();
        if !wait_until(Duration::from_secs(15), || !RUNNING.load(Ordering::SeqCst)) {
            return Err(i18n::t("setup.backend.setupStopping").into());
        }
    }
    log(serde_json::json!({ "remove_iphone": "start" }));
    step.at(2, "telling");
    // the new code first: a QR code shown from here on is the one the pairing service checks
    rotate_code();
    // the phone app hears it while a link is still up: it forgets this PC and shows setup again,
    // with how to forget this PC's Bluetooth pairing there
    if tell_phone_removed() {
        // the line leaves before the links close
        std::thread::sleep(Duration::from_millis(500));
    }

    // hold everything first, so nothing that stops is started again
    set_sticky(false, "the user removed the iPhone");
    bluetooth::gate::set_complete(false);
    // the cancelled run ended its early link already; this holds whatever is left
    EARLY.store(false, Ordering::SeqCst);
    datalink::setup::hold_probe(true);
    // no link to the next phone until its setup completes (the cable only in wired mode)
    gate_link();
    crate::featuregate::setup_probe(NOTIF_FEATURE, false);
    NOTIF_BY_SETUP.store(false, Ordering::SeqCst);
    HID_BY_SETUP.store(false, Ordering::SeqCst);
    crate::featuregate::republish_now(app);
    step.at(3, "features");
    let host = app.host().expect("the host is set before the app starts");
    host.stop_where(|id| crate::featuregate::requirement(id) != crate::featuregate::Requirement::Any);

    // every link to the phone ends and none is repaired: Bluetooth is held from here (the gate
    // above), and the Wi-Fi targets go with the profiles below. A phone on the cable comes back
    // as the next setup's link
    step.at(4, "links");
    if let Some(l) = datalink::Link::get() {
        l.drop_sessions("the iPhone was removed from this PC");
    }
    // Windows' Bluetooth pairings with the phone go too (they read the notifications device and
    // the link's last address, so before the files below): a pairing kept here let the old phone
    // pass setup on its own before the user did anything
    // every piece of Bluetooth state too: the same strip as the clean re-pair
    let mut errors = Vec::new();
    step.at(5, "bluetooth");
    let gone = strip_bluetooth("the user removed the iPhone");
    log(serde_json::json!({ "remove_iphone": "unpaired", "le": gone.le, "classic": gone.classic, "left": gone.left, "errors": gone.errors }));
    errors.extend(gone.errors);
    if !gone.left.is_empty() {
        errors.push(format!("still paired: {}", gone.left.join(", ")));
    }
    // setup's own hold covers everything from here; a clean re-pair under way is over
    AUTO.store(false, Ordering::SeqCst);
    end_stale_hold("the user removed the iPhone");
    REPLACED.store(true, Ordering::SeqCst);
    STALE.store(false, Ordering::SeqCst);

    // every phone's cached data goes
    step.at(6, "files");
    let roaming = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    if let (Some(r), Some(l)) = (&roaming, &local) {
        delete_phone_paths(r, l);
    }
    // the thumbnails kept in memory are that phone's too
    photos_windows::cache::forget();
    step.at(7, "connections");
    match datalink::Link::get() {
        Some(l) => l.forget_cache(),
        None => datalink::store::clear(),
    }
    let profiles = linkprobe::profiles::forget_all();
    step.at(8, "contacts");
    contacts_windows::api::forget();
    phone_windows::pbap::forget();
    crate::uiwin::forget_identity(app);
    crate::uiwin::close_feature_windows(app);
    reset_setup_state();
    save_partial();
    step.at(REMOVE_STEPS, "setup");
    log(serde_json::json!({ "remove_iphone": "done", "profiles": format!("{profiles:?}") }));

    // setup again: the main window switches on `pair://needed`, the setup service advertises
    REMOVING.store(false, Ordering::SeqCst);
    *lock(&KNOWN) = None;
    publish();
    let _ = app.emit(GRANTS_EVENT, grants_view());
    let _ = app.emit("phone://changed", serde_json::json!({ "favorites": [], "recents": [] }));
    refresh_complete(app);
    crate::featuregate::republish_now(app);

    if let Err(e) = profiles {
        errors.push(format!("saved connections: {e}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(i18n::tf("setup.backend.resetPartial", &[("errors", &errors.join("; "))]))
    }
}

/// How many steps [`remove_iphone`] reports on `pair://remove-progress`.
const REMOVE_STEPS: u32 = 9;

/// [`remove_iphone`]'s progress: each step goes to the dialog's bar and to the log with how long
/// the step before it took.
struct RemoveSteps {
    app: App,
    t: std::cell::Cell<Instant>,
    last: std::cell::Cell<&'static str>,
}

impl RemoveSteps {
    fn new(app: &App) -> Self {
        Self { app: app.clone(), t: std::cell::Cell::new(Instant::now()), last: std::cell::Cell::new("") }
    }

    fn at(&self, n: u32, key: &'static str) {
        let prev = self.last.replace(key);
        if !prev.is_empty() {
            log(serde_json::json!({ "remove_step": prev, "ms": self.t.get().elapsed().as_millis() as u64 }));
        }
        self.t.set(Instant::now());
        let _ = self.app.emit("pair://remove-progress", serde_json::json!({ "step": n, "of": REMOVE_STEPS, "key": key }));
    }
}

/// Waits (at most `limit`) until `ok()`; re-checks on every wake and every 100 ms.
fn wait_until(limit: Duration, ok: impl Fn() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !ok() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let g = lock(&WAKE_M);
        let _ = WAKE.wait_timeout(g, left.min(Duration::from_millis(100)));
    }
    true
}

/// The run's memory of the removed phone: a fresh checklist, no grants or skips. The new code
/// comes first ([`rotate_code`]), before setup can show.
fn reset_setup_state() {
    *lock(&PROGRESS) = Some(Progress::fresh());
    // the Bluetooth part ([`strip_bluetooth`] ran it already; again for what came since)
    reset_bluetooth_state();
    *lock(&GRANTS) = Grants::default();
    CONTACTS_PULLED.store(false, Ordering::SeqCst);
    lock(&SKIP).clear();
    *lock(&PERM) = None;
    *lock(&PENDING_PERM) = None;
    lock(&PERM_STATUS).clear();
    *lock(&CURRENT) = None;
    PHONE_SEEN.store(false, Ordering::SeqCst);
    // the removed phone's live states: its rows were stopped, and nothing it did counts now
    *lock(&CABLE) = None;
    BT_FORGOT.store(false, Ordering::SeqCst);
    FORGOT_SEEN.store(false, Ordering::SeqCst);
    // the next iPhone may not have the app: setup opens on the install step again
    IOS_APP.store(false, Ordering::SeqCst);
}

/// The confirm dialog's "Remove and pair new": no arguments, `null` on success, else a short
/// sentence.
pub async fn pair_remove_iphone(app: App) -> Result<(), String> {
    crate::rt::spawn_blocking(move || {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        remove_iphone(&app)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_clears_only_the_phone_s_files() {
        let d = std::env::temp_dir().join(format!("tetherly-remove-{}-{}", std::process::id(), new_token()));
        let (roaming, local) = (d.join("Roaming"), d.join("Local"));
        let (r, l) = (roaming.join("Tetherly"), local.join("Tetherly"));
        let phone = ["identity.json", "link.json", "link.json.migrated"].map(|f| r.join(f));
        let phone_local = ["ancs-phone.txt", "camera-last.txt", "microphone-last.txt"].map(|f| l.join(f));
        // app settings, and files whose owners clear them in memory and on disk
        let kept = [
            "cards.json", "airplay.json", "host.json", "camera.json", "microphone.json", "photos.json",
            "phone-audio.json", "screen-mirror.json", "sideload.json", "bluetooth-speaker.json",
            "setup.json", "datalink.json", "profiles.json",
        ]
        .map(|f| r.join(f));
        let kept_local = [l.join("background.txt"), l.join("logs").join("pairing.log")];
        for f in phone.iter().chain(&phone_local).chain(&kept).chain(&kept_local) {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"x").unwrap();
        }
        let thumb = l.join("photos").join("thumbs").join("160").join("a.jpg");
        std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        std::fs::write(&thumb, b"x").unwrap();

        let paths = phone_paths(&roaming, &local);
        assert!(paths.iter().all(|p| p.starts_with(&r) || p.starts_with(&l)));
        for k in kept.iter().chain(&kept_local) {
            assert!(!paths.iter().any(|p| k.starts_with(p)), "{} is an app setting", k.display());
        }
        delete_phone_paths(&roaming, &local);
        for f in phone.iter().chain(&phone_local) {
            assert!(!f.exists(), "{} stayed", f.display());
        }
        assert!(!l.join("photos").exists());
        for k in kept.iter().chain(&kept_local) {
            assert!(k.exists(), "{} went", k.display());
        }
        // nothing there is fine
        delete_phone_paths(&roaming, &local);
        let _ = std::fs::remove_dir_all(d);
    }


    #[test]
    fn a_pairing_refused_without_a_prompt_counts_toward_an_old_bond() {
        // the iPhone encrypted with its old key and dropped the link: no code was ever shown
        assert!(no_prompt_failure(false, Some("AuthenticationFailure")));
        assert!(no_prompt_failure(false, Some("ConnectionRejected")));
        assert!(no_prompt_failure(false, Some("Failed")));
        // a prompt was shown: the user declined or let it time out
        assert!(!no_prompt_failure(true, Some("AuthenticationFailure")));
        assert!(!no_prompt_failure(true, Some("AuthenticationTimeout")));
        // the app left, the radio failed, or another pairing ran: says nothing about a bond
        for s in ["NotReadyToPair", "HardwareFailure", "OperationAlreadyInProgress", "PairingCanceled", "Paired"] {
            assert!(!no_prompt_failure(false, Some(s)), "{s}");
        }
        assert!(!no_prompt_failure(false, None));
    }

    #[test]
    fn one_failed_first_try_is_not_an_old_bond() {
        // seen: the first try failed with Failed and no prompt, the next one paired
        assert!(!stale_bond_suspected(0));
        assert!(!stale_bond_suspected(1));
        assert!(!stale_bond_suspected(2));
        // the same failure again and again, nothing paired in between
        assert!(stale_bond_suspected(STALE_AFTER_FAILS));
        assert!(STALE_AFTER_FAILS >= 3);
        // a pairing that works starts the count over
        NO_PROMPT_FAILS.store(5, Ordering::SeqCst);
        clear_stale();
        assert_eq!(NO_PROMPT_FAILS.load(Ordering::SeqCst), 0);
        assert!(!STALE.load(Ordering::SeqCst));
    }

    #[test]
    fn the_forget_notes_name_the_pc_and_read_plainly() {
        for t in [stale_text(), replaced_text()] {
            assert!(t.contains(&bt_name()), "{t}");
            assert!(t.contains("Settings > Bluetooth"), "{t}");
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
    }

    #[test]
    fn a_stale_checklist_from_before_is_never_shown() {
        // the progress a fresh run or a removal starts from has nothing done, contacts included
        let p = Progress::fresh().shown();
        assert!(p.steps.iter().all(|s| s.state == StepState::Waiting && s.detail.is_none()));
        assert!(p.steps.iter().any(|s| s.id == StepId::Contacts));
        // the notice rides along to both screens
        let mut v = serde_json::to_value(&p).unwrap();
        assert!(v.get("notice").is_some());
        v.as_object_mut().unwrap().remove("notice");
        assert_eq!(serde_json::from_value::<Progress>(v).unwrap().notice, None);
    }

    #[test]
    fn removal_resets_the_checklist_and_the_code() {
        let before = token();
        *lock(&GRANTS) = Grants { notifications: Some(true), contacts: Some(false) };
        lock(&SKIP).push(StepId::Contacts);
        rotate_code();
        reset_setup_state();
        assert_ne!(token(), before, "the old QR code no longer pairs");
        assert!(valid_token(&token()));
        assert_eq!(*lock(&GRANTS), Grants::default());
        assert!(lock(&SKIP).is_empty());
        let p = snapshot();
        assert!(!p.running && !p.finished && !p.ok);
        assert!(p.steps.iter().all(|s| s.state == StepState::Waiting));
    }

    #[test]
    fn url_round_trips_and_rejects_others() {
        let t = new_token();
        assert!(valid_token(&t));
        assert_ne!(t, new_token());
        let p = Payload { token: t.clone(), pc_name: "Sam's PC & co".into(), pc_addr: Some("a4c3f0112233".into()) };
        let u = pair_url(&p);
        assert!(u.starts_with("tetherly://pair?v=3&t="));
        assert!(!u.contains(' ') && !u.contains('\''));
        assert_eq!(parse_url(&u), Some(p.clone()));
        // the clipboard's own v=2 link, a bad token, no token
        assert_eq!(parse_url("tetherly://pair?v=2&name=x&host=h&port=1&token=y"), None);
        assert_eq!(parse_url(&u.replace(&t, "zz")), None);
        assert_eq!(parse_url("tetherly://pair?v=3&n=x"), None);
        // address optional, a malformed one dropped
        let no_addr = Payload { pc_addr: None, ..p.clone() };
        assert_eq!(parse_url(&pair_url(&no_addr)), Some(no_addr));
        assert_eq!(parse_url(&format!("tetherly://pair?v=3&t={t}&n=PC&a=xyz")).unwrap().pc_addr, None);
    }

    #[test]
    fn qr_is_a_dark_on_white_svg() {
        let u = pair_url(&Payload { token: new_token(), pc_name: "DESKTOP-ABC123".into(), pc_addr: Some("001122334455".into()) });
        let s = qr_svg(&u).unwrap();
        assert!(s.starts_with("<svg") && s.ends_with("</svg>"));
        assert!(s.contains("fill=\"#fff\"") && s.contains("fill=\"#000\""));
        // the payload fits a small code (version <= 6 at level M: 41 modules plus the quiet zone)
        let w = qrcode::QrCode::with_error_correction_level(u.as_bytes(), qrcode::EcLevel::M).unwrap().width();
        assert!(w <= 41, "{w}");
        assert!(s.contains(&format!("viewBox=\"0 0 {} {}\"", w + 8, w + 8)));
    }

    fn perms() -> Vec<StepId> {
        StepId::ALL.iter().copied().filter(|s| s.permission().is_some()).collect()
    }

    #[test]
    fn planner_skips_what_is_in_place() {
        let none = plan(&Facts::default());
        assert!(none.iter().all(|(_, d)| !d));
        assert_eq!(none.iter().map(|(s, _)| *s).collect::<Vec<_>>(), StepId::ALL.to_vec());
        let all = Facts { wired: false, bt_link_up: true, le_bonded: true, classic_paired: true, calls_up: true, contacts_synced: true, ancs_subscribed: true, hid_connected: true };
        let todo = |f: &Facts| plan(f).into_iter().filter(|(_, d)| !d).map(|(s, _)| s).collect::<Vec<_>>();
        // on a set-up phone: the token write (with its app's Bluetooth), the contacts pull (it
        // always runs), the permission answers and the drive picker
        // in run order: local network comes before the app's Bluetooth
        let in_order = |set: Vec<StepId>| StepId::ALL.iter().copied().filter(|s| set.contains(s)).collect::<Vec<_>>();
        let mut want = vec![StepId::AppBluetooth, StepId::Pair, StepId::Contacts];
        want.extend(perms());
        want.push(StepId::FileAccess);
        assert_eq!(todo(&all), in_order(want));
        // the code is the only way in: the cable never skips the token write
        assert_eq!(todo(&Facts { wired: true, ..all }), todo(&all));
        // the phone forgot the PC and Windows lost the classic pairing
        let mut want = vec![StepId::AppBluetooth, StepId::Pair, StepId::Classic, StepId::Contacts];
        want.extend(perms());
        want.push(StepId::FileAccess);
        assert_eq!(todo(&Facts { classic_paired: false, ..all }), in_order(want));
    }

    #[test]
    fn notifications_wait_for_the_ios_prompt_before_reading_off() {
        let bond = Instant::now();
        let deadline = notif_deadline(&mut Some(bond), bond + Duration::from_secs(1));
        assert_eq!(deadline, bond + NOTIF_PROMPT_WINDOW);
        // a real log: no subscription 9 s after the pairing, then Allow at ~30 s
        assert_eq!(notif_phase(false, false, bond + Duration::from_secs(9), deadline), NotifPhase::Pending);
        assert_eq!(notif_phase(false, false, bond + Duration::from_secs(29), deadline), NotifPhase::Pending);
        assert_eq!(notif_phase(true, false, bond + Duration::from_secs(30), deadline), NotifPhase::Granted);
        // the phone's refusal inside the window: its question may still be up
        assert_eq!(notif_phase(false, true, bond + Duration::from_secs(10), deadline), NotifPhase::Pending);
        // the refusal past the prompt: off
        assert_eq!(notif_phase(false, true, deadline, deadline), NotifPhase::Off);
        assert_eq!(notif_phase(true, true, deadline + Duration::from_secs(60), deadline), NotifPhase::Granted);
    }

    #[test]
    fn notifications_never_read_off_without_the_phones_refusal() {
        // pairing.log 1797806246..338: the ANCS request hung 91 s after the bond, sharing was on;
        // "off" showed at 45 s. With no answer either way it stays "checking"
        let bond = Instant::now();
        let deadline = notif_deadline(&mut Some(bond), bond);
        for s in [45, 60, 91, 119] {
            assert_eq!(notif_phase(false, false, bond + Duration::from_secs(s), deadline), NotifPhase::Pending, "{s} s");
        }
        // long after, still no answer: "not working yet" with the skip, never "off"
        assert_eq!(notif_phase(false, false, bond + NOTIF_UNSURE_AFTER, deadline), NotifPhase::Unsure);
        // the subscription, whenever it comes, wins
        assert_eq!(notif_phase(true, false, bond + Duration::from_secs(92), deadline), NotifPhase::Granted);
    }

    #[test]
    fn contacts_pulls_space_out_after_failures() {
        let t = Instant::now();
        let mut p = PullPace::default();
        assert!(p.due(t));
        let mut at = t;
        for want in [5, 10, 20, 30, 30, 30] {
            p.pulled(false, false, at);
            assert!(!p.due(at + Duration::from_secs(want) - Duration::from_millis(1)));
            at += Duration::from_secs(want);
            assert!(p.due(at), "{want} s");
        }
        // the phone back in the foreground: at once, the spacing kept for the next failure
        p.pulled(false, false, at);
        p.retry_now();
        assert!(p.due(at));
        p.pulled(true, false, at);
        assert_eq!(p.fails, 0);
        assert!(p.due(at));
    }

    #[test]
    fn refused_pulls_keep_a_short_pace() {
        let t = Instant::now();
        let mut p = PullPace::default();
        let mut at = t;
        for want in [2, 3, 5, 5, 5, 5] {
            p.pulled(false, true, at);
            assert_eq!(p.until_due(at), Duration::from_secs(want));
            at += Duration::from_secs(want);
            assert!(p.due(at));
        }
        // a pull that never reached the phone brings back the slow pace (WSA 10055 after a burst)
        p.pulled(false, false, at);
        assert_eq!(p.until_due(at), Duration::from_secs(5));
        at += Duration::from_secs(5);
        p.pulled(false, true, at);
        assert_eq!(p.until_due(at), Duration::from_secs(10), "slow until a pull works");
        p.pulled(true, false, at);
        assert_eq!((p.fails, p.refusals), (0, 0));
    }

    /// The 25 Dec setup (phone.log 1798264264..314): Sync Contacts refused at +0, +7 and +22 s,
    /// then the next pull came 22 s later. Replays when each pace pulls after the user turns it
    /// on at +25 s: before 15 s after (and up to 60 s later on), now at most 5 s.
    #[test]
    fn contacts_turned_on_is_seen_within_seconds() {
        fn first_pull_after(steps_refused: bool, on_at: u64) -> u64 {
            let t = Instant::now();
            let mut p = PullPace::default();
            let mut at = 0u64;
            loop {
                if at >= on_at {
                    return at - on_at;
                }
                // each refused pull takes ~2 s
                at += 2;
                p.pulled(false, steps_refused, t + Duration::from_secs(at));
                at += p.until_due(t + Duration::from_secs(at)).as_secs();
            }
        }
        assert!(first_pull_after(false, 25) >= 10, "the old pace");
        for on_at in [5, 25, 60, 300] {
            assert!(first_pull_after(true, on_at) <= 5, "{on_at}");
        }
    }

    #[test]
    fn contacts_tick_waits_for_the_next_pull_only() {
        *lock(&CONTACTS_PULLS) = PullPace::default();
        assert_eq!(contacts_tick(), Duration::from_secs(5), "nothing due: the background retry");
        lock(&CONTACTS_PULLS).pulled(false, true, Instant::now());
        let t = contacts_tick();
        assert!(t <= Duration::from_secs(2) && t > Duration::from_millis(1500), "{t:?}");
        *lock(&CONTACTS_PULLS) = PullPace::default();
    }

    #[test]
    fn the_notifications_prompt_has_time() {
        assert!(NOTIF_PROMPT_WINDOW >= Duration::from_secs(30));
    }

    #[test]
    fn a_resumed_run_starts_the_window_once() {
        let first = Instant::now();
        let mut at = None;
        let d1 = notif_deadline(&mut at, first);
        // a retry later keeps the first deadline, so the step cannot stay pending forever
        let d2 = notif_deadline(&mut at, first + Duration::from_secs(20));
        assert_eq!(d1, d2);
        assert_eq!(d1, first + NOTIF_PROMPT_WINDOW);
    }

    #[test]
    fn a_skipped_grant_settles_without_blocking() {
        assert!(StepState::Skipped.settled() && StepState::Done.settled());
        assert!(!StepState::Needs.settled() && !StepState::Waiting.settled());
        assert_eq!(serde_json::to_string(&StepState::Skipped).unwrap(), "\"skipped\"");
        // the steps after a skipped contacts sync go on
        assert_eq!(blocked_by(StepId::PermPhotos, &|d| d == StepId::Pair || d == StepId::Contacts), None);
        assert!(notifications_off_text().contains("Share System Notifications"));
    }

    #[test]
    fn a_refused_pull_means_sync_contacts_is_off() {
        use phone_windows::pbap::{ConnectError, Failure};
        // what phone.log showed on every pull before 1797806394: OBEX Forbidden
        assert_eq!(contacts_seen(&Failure::Refused), ContactsSeen::Refused);
        // the socket never opened: the phone was not asked, so neither "off" nor "tap Allow"
        assert_eq!(contacts_seen(&Failure::Unreachable(ConnectError::Wsa(10055))), ContactsSeen::Unreachable);
        assert_eq!(contacts_seen(&Failure::Unreachable(ConnectError::Wsa(10060))), ContactsSeen::Unreachable);
        assert_eq!(contacts_seen(&Failure::Unreachable(ConnectError::TimedOut(20))), ContactsSeen::Unreachable);
        assert_eq!(contacts_seen(&Failure::Unreachable(ConnectError::Busy)), ContactsSeen::NoAnswer);
        // reached, then no answer: iOS may be holding the session while it asks
        assert_eq!(contacts_seen(&Failure::Session), ContactsSeen::NoAnswer);
        assert_eq!(contacts_seen(&Failure::Busy), ContactsSeen::NoAnswer);
        assert_eq!(contacts_seen(&Failure::NoPhone), ContactsSeen::NoAnswer);
        let t = contacts_off_text();
        assert!(t.starts_with("The iPhone does not share contacts yet.") && t.contains("Sync Contacts") && !t.contains('\u{2014}'));
    }

    #[test]
    fn unreachable_contacts_offer_the_skip_after_a_few_tries() {
        CONTACTS_UNREACHABLE.store(0, Ordering::SeqCst);
        let u = Some(ContactsSeen::Unreachable);
        assert_eq!(count_unreachable(u), 1);
        let (t, skip) = contacts_unreachable_view(1);
        assert!(!skip && t.contains("contacts service") && !t.contains("Allow"));
        assert_eq!(count_unreachable(u), 2);
        assert_eq!(count_unreachable(u), UNREACHABLE_SKIP_AFTER);
        let (t, skip) = contacts_unreachable_view(UNREACHABLE_SKIP_AFTER);
        assert!(skip && t.contains("Bluetooth off and on"));
        for t in [contacts_unreachable_view(1).0, contacts_unreachable_view(9).0] {
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
        // any other answer ends the streak
        assert_eq!(count_unreachable(Some(ContactsSeen::Refused)), 0);
        assert_eq!(count_unreachable(u), 1);
        assert_eq!(count_unreachable(None), 0);
    }

    #[test]
    fn one_step_per_prompt_in_prompt_order() {
        // the prompts: local network (the Wi-Fi probe needs it first), app Bluetooth, the
        // pairing, notifications, contacts sync, then each app permission; the silent steps are
        // sub-steps
        let prompts: Vec<StepId> = StepId::ALL.iter().copied().filter(|s| !s.sub()).collect();
        assert_eq!(
            prompts,
            vec![
                StepId::PermLocalNetwork,
                StepId::AppBluetooth,
                StepId::Pair,
                StepId::Notifications,
                StepId::Contacts,
                StepId::PermPhotos,
                StepId::PermContacts,
                StepId::PermCamera,
                StepId::PermMicrophone,
                StepId::PermNotifications,
                StepId::PermMusic,
                StepId::PermCalendars,
                StepId::PermReminders,
                StepId::FileAccess,
            ]
        );
        assert_eq!(StepId::ALL.iter().filter(|s| s.sub()).count(), 1);
        let ids: Vec<_> = perms().iter().filter_map(|s| s.permission()).collect();
        assert_eq!(ids, vec!["localNetwork", "photos", "contacts", "camera", "microphone", "notifications", "music", "calendars", "reminders"]);
        assert!(Progress::fresh().steps.iter().all(|v| v.sub == v.id.sub()));
        // shown: no sub-steps, the app's Bluetooth folded into the pairing step
        let mut p = Progress::fresh();
        for v in p.steps.iter_mut().filter(|v| v.id == StepId::AppBluetooth) {
            v.state = StepState::Needs;
        }
        let shown = p.shown();
        assert!(shown.steps.iter().all(|v| !v.sub && v.id != StepId::AppBluetooth));
        assert_eq!(shown.steps[0].id, StepId::PermLocalNetwork);
        assert_eq!(shown.steps[1].id, StepId::Pair);
        assert_eq!(shown.steps[1].state, StepState::Needs);
    }

    #[test]
    fn the_one_pairing_comes_first() {
        // a failed run: brand-new state, QR path, no cable
        let fresh = plan(&Facts::default());
        assert_eq!(fresh[2].0, StepId::Pair);
        assert_eq!(blocked_by(StepId::Pair, &|_| false), Some(StepId::AppBluetooth));
        // every Bluetooth use waits for the bond, so none of them asks for a pairing of its own
        for s in [StepId::Classic, StepId::Notifications] {
            assert_eq!(blocked_by(s, &|_| false), Some(StepId::Pair), "{s:?}");
            assert_eq!(blocked_by(s, &|d| d == StepId::Pair), None, "{s:?}");
        }
        let pos = |id: StepId| StepId::ALL.iter().position(|s| *s == id).unwrap();
        // setup only gathers permissions: no calls, data link or keyboard steps
        assert!(!StepId::ALL.iter().any(|s| matches!(s, StepId::Calls | StepId::Link | StepId::Remote)));
        assert!(pos(StepId::Classic) < pos(StepId::Contacts));
        assert!(pos(StepId::Notifications) < pos(StepId::Contacts));
    }

    #[test]
    fn steps_wait_for_their_dependencies() {
        let done = |s: StepId| matches!(s, StepId::Pair);
        assert_eq!(blocked_by(StepId::Classic, &done), None);
        assert_eq!(blocked_by(StepId::Contacts, &done), Some(StepId::Classic));
        assert_eq!(blocked_by(StepId::Calls, &done), Some(StepId::Classic));
        assert_eq!(blocked_by(StepId::PermPhotos, &|_| false), Some(StepId::Pair));
        assert_eq!(blocked_by(StepId::AppBluetooth, &|_| false), None);
        assert_eq!(blocked_by(StepId::PermLocalNetwork, &|_| false), None);
        assert_eq!(serde_json::to_string(&StepId::Pair).unwrap(), "\"pair\"");
        assert_eq!(serde_json::to_string(&StepId::PermLocalNetwork).unwrap(), "\"perm_local_network\"");
        assert_eq!(parse_addr("a4:c3:f0:11:22:33"), Some(0xA4C3F0112233));
        assert_eq!(parse_addr("00:00:00:00:00:00"), None);
        assert_eq!(parse_addr("nope"), None);
        for s in StepId::ALL {
            let t = s.title();
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'));
            assert!(t.chars().next().unwrap().is_uppercase());
        }
    }

    #[test]
    fn file_access_reads_the_phone_answer() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(files_answer(&j(r#"{"type":"file_access","outcome":"done","count":3}"#)), Some(Some(3)));
        assert_eq!(files_answer(&j(r#"{"type":"file_access","outcome":"done"}"#)), Some(Some(0)));
        assert_eq!(files_answer(&j(r#"{"type":"file_access","outcome":"skipped"}"#)), Some(None));
        assert_eq!(files_answer(&j(r#"{"type":"file_access"}"#)), None);
        assert_eq!(files_done_text(1), "1 location");
        assert_eq!(files_done_text(3), "3 locations");
        assert_eq!(serde_json::to_string(&StepId::FileAccess).unwrap(), "\"file_access\"");
        // not a Bluetooth step: wired mode runs it, Pair Bluetooth counts it done
        assert_eq!(preset(RunMode::Wired, StepId::FileAccess), None);
        assert_eq!(preset(RunMode::Bluetooth, StepId::FileAccess), Some(StepState::Done));
        assert_eq!(StepId::ALL.last(), Some(&StepId::FileAccess));
    }

    #[test]
    fn a_decided_permission_completes_its_step() {
        for s in ["granted", "limited", "denied", "restricted"] {
            assert!(decided(s), "{s}");
        }
        for s in ["notDetermined", "unknown", "", "missingFromPlist"] {
            assert!(!decided(s), "{s}");
        }
        // the progress line is the desktop's progress plus its type
        let v = progress_line(&Progress::fresh().shown());
        assert_eq!(v["type"], "progress");
        assert_eq!(v["steps"][0]["id"], "perm_local_network");
        assert_eq!(v["steps"][1]["id"], "pair");
    }

    #[test]
    fn setup_stays_complete_until_every_read_over_ten_seconds_says_the_bond_is_gone() {
        // one odd read, or a bond back in between, keeps setup complete
        assert!(!loss_confirmed(&[]));
        assert!(!loss_confirmed(&[(5_000, true)]));
        assert!(!loss_confirmed(&[(5_000, true), (10_000, false)]));
        assert!(!loss_confirmed(&[(5_000, true), (10_000, false), (15_000, true)]));
        // three reads that agree but too close together
        assert!(!loss_confirmed(&[(0, true), (1_000, true), (2_000, true)]));
        assert!(loss_confirmed(&[(5_000, true), (10_000, true), (15_000, true)]));
    }

    #[test]
    fn each_log_line_is_one_whole_write() {
        let l = log_line(5, &serde_json::json!({ "phone": "hello" }));
        assert_eq!(l, "5 {\"phone\":\"hello\"}\n");
        assert_eq!(l.matches('\n').count(), 1, "one line, ending the write");
        // many threads at once: every line comes out whole
        let out = std::sync::Arc::new(Mutex::new(String::new()));
        let gate = std::sync::Arc::new(Mutex::new(()));
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let (out, gate) = (out.clone(), gate.clone());
                std::thread::spawn(move || {
                    for j in 0..50 {
                        let l = log_line(i, &serde_json::json!({ "n": j }));
                        let _g = lock(&gate);
                        lock(&out).push_str(&l);
                    }
                })
            })
            .collect();
        hs.into_iter().for_each(|h| h.join().unwrap());
        let text = lock(&out).clone();
        assert_eq!(text.lines().count(), 400);
        assert!(text.lines().all(|l| l.split_once(' ').is_some_and(|(_, j)| serde_json::from_str::<serde_json::Value>(j).is_ok())));
    }

    #[test]
    fn a_wrong_code_bond_is_removed_only_when_it_is_no_tetherly_phone() {
        let d = "BluetoothLE#BluetoothLE84:00:00:00:00:03-60:00:00:00:00:04";
        let addr = Some(0x600000000004);
        assert!(stray_bond(d, &[], None, None, addr), "a new bond that wrote an old code");
        assert!(!stray_bond(d, &[d.to_uppercase()], None, None, addr), "an id that wrote this PC's code before");
        assert!(!stray_bond(d, &[], Some(d), None, addr), "the bond setup made");
        assert!(!stray_bond(d, &[], None, addr, addr), "the phone this run bonded with");
        assert!(stray_bond(d, &["BluetoothLE#x-11:22:33:44:55:66".into()], None, Some(1), addr), "another phone's records say nothing");
    }

    #[test]
    fn the_le_bond_is_read_by_record_id_whatever_name_windows_shows() {
        // the phone's LE record is paired but Windows names it "4". Ending wired
        // mode saw it by id; the loss check looked for a name with "iphone" and wiped setup
        assert_eq!(le_bond(true, true, false, false), Some(true), "a known record, any name");
        assert_eq!(le_bond(true, false, true, false), Some(true), "notifications subscribed on it");
        assert_eq!(le_bond(true, false, false, true), Some(true), "an older setup: by name");
        assert_eq!(le_bond(true, false, false, false), Some(false));
        assert_eq!(le_bond(false, false, false, false), None, "a list Windows could not read is no answer");
    }

    #[test]
    fn wired_mode_ends_once_tetherly_phone_has_bluetooth() {
        // the classic pairing and the LE bond (or the Bluetooth link up)
        assert!(bond_held(true, true, false));
        assert!(bond_held(true, false, true));
        assert!(!bond_held(false, true, true), "no classic pairing: Pair Bluetooth adds it");
        assert!(!bond_held(true, false, false));
        // only a complete wired setup, with nothing running
        assert!(wired_ends(true, true, false, true));
        assert!(!wired_ends(false, true, false, true), "setup not complete");
        assert!(!wired_ends(true, false, false, true), "not in wired mode");
        assert!(!wired_ends(true, true, true, true), "a run or a removal is going");
        assert!(!wired_ends(true, true, false, false), "no bond");
        // only Tetherly's phone's records count
        let known = vec!["BluetoothLE#BluetoothLE84:00:00:00:00:03-72:00:00:00:00:06".to_string()];
        assert!(known_le(&known, "BluetoothLE#BluetoothLE84:00:00:00:00:03-72:00:00:00:00:06"));
        assert!(known_le(&known, "BluetoothLE#BluetoothLE00:11:22:33:44:55-72:00:00:00:00:06"), "same phone address");
        assert!(!known_le(&known, "BluetoothLE#BluetoothLE84:00:00:00:00:03-11:22:33:44:55:66"), "another phone");
        assert!(!known_le(&[], "BluetoothLE#BluetoothLE84:00:00:00:00:03-72:00:00:00:00:06"), "no known phone");
    }

    #[test]
    fn the_auth_guard_sees_only_the_phones_le_bond() {
        // the Repair's new record, recorded with the older ones
        let known: Vec<String> = ["4a:00:00:00:00:07", "48:00:00:00:00:08"].iter().map(|a| format!("BluetoothLE#BluetoothLE84:00:00:00:00:03-{a}")).collect();
        let paired = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(phone_le_paired(&known, paired(&["BluetoothLE#BluetoothLE84:00:00:00:00:03-48:00:00:00:00:08"])));
        assert!(!phone_le_paired(&known, paired(&["BluetoothLE#BluetoothLE84:00:00:00:00:03-11:22:33:44:55:66"])), "another device");
        assert!(!phone_le_paired(&known, paired(&[])), "no LE bond on this PC");
        assert!(!phone_le_paired(&[], paired(&["BluetoothLE#BluetoothLE84:00:00:00:00:03-48:00:00:00:00:08"])), "no phone recorded");
    }

    #[test]
    fn wired_mode_skips_bluetooth_and_pair_bluetooth_runs_only_it() {
        for id in StepId::ALL {
            match preset(RunMode::Wired, id) {
                Some(StepState::Skipped) => assert!(bluetooth_step(id), "{id:?}"),
                None => assert!(id.permission().is_some() || id == StepId::FileAccess, "{id:?} runs over the cable"),
                o => panic!("{id:?}: {o:?}"),
            }
            assert_eq!(preset(RunMode::Bluetooth, id).is_none(), bluetooth_step(id), "{id:?}");
            assert_eq!(preset(RunMode::Full, id), None);
        }
        // the three Bluetooth rows the checklist shows
        let shown: Vec<StepId> = Progress::fresh().shown().steps.iter().map(|s| s.id).filter(|id| bluetooth_step(*id)).collect();
        assert_eq!(shown, vec![StepId::Pair, StepId::Notifications, StepId::Contacts]);
        // skipped rows let the permissions go
        assert!(StepState::Skipped.settled());
        assert!(plug_text().contains("this PC"), "the row reads Needs you");
    }

    #[test]
    fn a_pc_without_bluetooth_setup_starts_in_wired_mode() {
        // no adapter, no peripheral role or a radio that stays off: the run is wired by itself
        assert!(starts_wired_only(false, false, true));
        // Bluetooth works here: the user picks the way
        assert!(!starts_wired_only(false, false, false));
        // Pair Bluetooth after a wired setup is the Bluetooth steps, never wired only
        assert!(!starts_wired_only(false, true, true));
        // a complete setup keeps its mode
        assert!(!starts_wired_only(true, false, true));
        // the page reads it from the progress
        let p = Progress { wired: true, wired_only: true, ..Progress::fresh() };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!((v["wired"].as_bool(), v["wired_only"].as_bool()), (Some(true), Some(true)));
    }

    #[test]
    fn wired_mode_is_kept_in_setup_json() {
        let v = with_wired(serde_json::json!({ "complete": true }), true);
        assert_eq!(v, serde_json::json!({ "complete": true, "wired": true }));
        assert!(stored_wired_in(Some(&v)));
        assert!(!stored_wired_in(Some(&with_wired(v.clone(), false))));
        assert!(!stored_wired_in(Some(&serde_json::json!({ "complete": false }))), "a file from before reads Bluetooth");
        assert!(!stored_wired_in(None));
        // a progress line from before has no wired fields
        let p: Progress = serde_json::from_value(serde_json::json!({ "running": false, "finished": false, "ok": false, "steps": [] })).unwrap();
        assert!(!p.wired && !p.cable && !p.upgrade);
    }

    #[test]
    fn pair_bluetooth_is_offered_whenever_bluetooth_does_not_work() {
        // a Bluetooth setup whose session is down: offered, like wired mode and a forgotten bond
        assert!(bt_missing(false, false, false));
        assert!(bt_missing(true, false, true) && bt_missing(false, true, true));
        // a working session: not offered
        assert!(!bt_missing(false, false, true));
        assert_eq!(pair_bluetooth_ready(true, bt_missing(false, false, false), false, true), Ok(()));
        assert!(pair_bluetooth_ready(true, bt_missing(false, false, true), false, true).is_err());
    }

    #[test]
    fn only_the_users_pair_bluetooth_run_removes_the_old_bond() {
        // never without the click (a setup run, a wired setup run)
        assert!(!removes_old_bond(false, false, false));
        assert!(!removes_old_bond(false, false, true));
        assert!(removes_old_bond(true, false, false));
        assert!(removes_old_bond(true, true, true));
        // after a wired setup with nothing forgotten: there is no old bond to remove
        assert!(!removes_old_bond(true, true, false));
    }

    #[test]
    fn the_clean_re_pair_runs_only_on_a_complete_bluetooth_setup_with_windows_holding_the_bond() {
        assert!(stale_applies(true, false, false, Some(true)));
        assert!(!stale_applies(false, false, false, Some(true)), "setup not complete");
        assert!(!stale_applies(true, true, false, Some(true)), "wired mode has no bond to lose");
        assert!(!stale_applies(true, false, true, Some(true)), "a run, a removal or a re-pair going");
        assert!(!stale_applies(true, false, false, Some(false)), "no old keys: the bond-loss path decides");
        assert!(!stale_applies(true, false, false, None), "an unreadable list is no evidence");
    }

    #[test]
    fn the_strip_keeps_only_records_windows_still_has() {
        let known = vec!["BluetoothLE#BluetoothLE84:00:00:00:00:03-60:00:00:00:00:09".to_string(), "BluetoothLE#BluetoothLE84:00:00:00:00:03-4a:00:00:00:00:07".to_string()];
        assert!(still_known(&known, &[]).is_empty());
        let left = vec!["BLUETOOTHLE#BLUETOOTHLE84:00:00:00:00:03-60:00:00:00:00:09".to_string(), "F8:00:00:00:00:01".to_string()];
        assert_eq!(still_known(&known, &left), vec![known[0].clone()]);
    }

    #[test]
    fn the_phone_reports_its_bluetooth() {
        assert!(phone_ble_on(Some("on"), false));
        assert!(!phone_ble_on(Some("off"), true), "the manager state wins");
        assert!(!phone_ble_on(Some("unauthorized"), true));
        assert!(phone_ble_on(None, true), "a phone build from before");
        assert!(!phone_ble_on(None, false));
    }

    #[test]
    fn forgot_marks_only_a_complete_bluetooth_setup_of_the_known_phone() {
        assert!(forgot_applies(true, false, false, true, Some(true)));
        // before setup completes, in wired mode, during a run or a removal: never
        assert!(!forgot_applies(false, false, false, true, Some(true)));
        assert!(!forgot_applies(true, true, false, true, Some(true)));
        assert!(!forgot_applies(true, false, true, true, Some(true)));
        // another device's answer says nothing about Tetherly's phone
        assert!(!forgot_applies(true, false, false, false, Some(true)));
        // Windows has no bond (the bond-loss path decides) or its list could not be read
        assert!(!forgot_applies(true, false, false, true, Some(false)));
        assert!(!forgot_applies(true, false, false, true, None));
    }

    #[test]
    fn the_install_step_shows_until_the_app_is_there_and_is_kept_in_setup_json() {
        // a new PC: no file, the step shows
        assert!(!stored_ios_app_in(None));
        assert!(app_step_needed(false, stored_ios_app_in(None)));
        // installed or "Already installed": kept, the step does not show again
        let v = serde_json::json!({ "complete": false, "ios_app": true });
        assert!(stored_ios_app_in(Some(&v)));
        assert!(!app_step_needed(false, true));
        // a file from before the step: a finished setup had the app, a fresh one may not
        assert!(stored_ios_app_in(Some(&serde_json::json!({ "complete": true }))));
        assert!(!stored_ios_app_in(Some(&serde_json::json!({ "complete": false, "steps": [] }))));
        // "Pair a New iPhone" writes it false: the step shows again, even over a stale complete
        assert!(!stored_ios_app_in(Some(&serde_json::json!({ "complete": true, "ios_app": false }))));
        // a complete setup never shows it
        assert!(!app_step_needed(true, false));
    }

    #[test]
    fn forgot_is_kept_in_setup_json_and_lets_pair_bluetooth_run() {
        assert!(stored_forgot_in(Some(&serde_json::json!({ "complete": true, "bt_forgot": true }))));
        assert!(!stored_forgot_in(Some(&serde_json::json!({ "complete": true }))), "a file from before");
        assert!(!stored_forgot_in(None));
        // the button's check, with the forgotten bond standing in for wired mode
        let (wired, forgot) = (false, true);
        assert_eq!(pair_bluetooth_ready(true, wired || forgot, false, true), Ok(()));
        assert!(pair_bluetooth_ready(true, false, false, true).is_err());
        let p: Progress = serde_json::from_value(serde_json::json!({ "running": false, "finished": false, "ok": false, "steps": [] })).unwrap();
        assert!(!p.bt_forgot);
    }

    #[test]
    fn repair_rows_never_say_scan() {
        let (st, text) = app_bluetooth_row(true);
        assert_eq!((st, text), (StepState::Running, "Waiting for the iPhone to connect"));
        assert_eq!(pair_row_text(true, false), "Waiting for the iPhone to connect");
        assert_eq!(pair_row_text(true, true), "Tap Pair on the iPhone when it asks");
        let hint = repair_hint_text("DESKTOP");
        for t in [text, pair_row_text(true, false), pair_row_text(true, true), hint.as_str()] {
            assert!(!t.to_lowercase().contains("scan"), "{t}");
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
        // setup's first run still scans
        assert!(app_bluetooth_row(false).1.contains("Scan the code"));
        assert_eq!(hint, "Make sure Bluetooth is on and DESKTOP is forgotten in the iPhone's Bluetooth settings.");
    }

    #[test]
    fn the_code_goes_once_per_channel_until_the_phone_has_it() {
        assert!(code_due(Some(1), 0, false, false), "a new channel gets the code");
        assert!(!code_due(Some(1), 1, false, false), "a hello on the same channel never resends it");
        assert!(code_due(Some(2), 1, false, false), "a channel opened again gets it");
        assert!(!code_due(Some(2), 1, true, false), "the phone confirmed it");
        assert!(!code_due(Some(2), 1, false, true), "the phone wrote it");
        assert!(!code_due(None, 0, false, false), "no `_pair` open");
    }

    #[test]
    fn a_no_prompt_failure_is_tried_again_in_the_run() {
        assert!(pair_retry_due(1, false, Some("Failed")));
        assert!(pair_retry_due(2, false, Some("AuthenticationFailure")));
        assert!(!pair_retry_due(PAIR_TRIES, false, Some("Failed")), "three tries per write");
        assert!(!pair_retry_due(1, true, Some("Failed")), "a prompt the user saw is never asked again by itself");
        assert!(!pair_retry_due(1, false, Some("AlreadyPaired")));
    }

    #[test]
    fn the_forget_step_is_skipped_only_on_fresh_evidence() {
        let s = Duration::from_secs;
        assert!(!phone_has_no_pairing(false, None, None, None), "no evidence: keep the step");
        assert!(phone_has_no_pairing(true, None, None, None), "the definitive verdict");
        assert!(phone_has_no_pairing(false, Some(s(30)), None, None), "ANCS said no bond");
        assert!(phone_has_no_pairing(false, None, Some(s(30)), None), "the phone asked to pair anew");
        assert!(!phone_has_no_pairing(false, None, Some(s(3600)), None), "old news");
        assert!(!phone_has_no_pairing(false, Some(s(60)), Some(s(60)), Some(s(10))), "a session worked since");
        assert!(phone_has_no_pairing(false, None, Some(s(5)), Some(s(10))), "asked after the session");
        let t = repair_skip_text("DESKTOP");
        assert!(t.contains("DESKTOP") && !t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
    }

    #[test]
    fn repair_hint_after_20_s_without_the_pairing() {
        assert!(!repair_hint_due(None, false), "no code sent yet");
        assert!(!repair_hint_due(Some(Duration::from_secs(19)), false));
        assert!(repair_hint_due(Some(Duration::from_secs(20)), false));
        assert!(!repair_hint_due(Some(Duration::from_secs(90)), true), "the pairing started");
    }

    #[test]
    fn repair_hint_reaches_both_screens_in_the_progress() {
        let p = Progress { upgrade: true, repair_hint: Some(repair_hint_text("DESKTOP")), ..Progress::fresh() };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["repair_hint"], "Make sure Bluetooth is on and DESKTOP is forgotten in the iPhone's Bluetooth settings.");
        // an older progress without it still reads
        let mut old = v.clone();
        old.as_object_mut().unwrap().remove("repair_hint");
        assert_eq!(serde_json::from_value::<Progress>(old).unwrap().repair_hint, None);
    }

    #[test]
    fn pair_bluetooth_needs_a_wired_setup_and_a_link() {
        assert_eq!(pair_bluetooth_ready(true, true, false, true), Ok(()));
        assert_eq!(pair_bluetooth_ready(true, true, false, false), Err(no_link_text()));
        assert!(pair_bluetooth_ready(true, false, false, true).is_err(), "Bluetooth connected already");
        assert!(pair_bluetooth_ready(false, true, false, true).is_err(), "setup not finished");
        assert!(pair_bluetooth_ready(true, true, true, true).is_err(), "a run is going");
    }

    #[test]
    fn no_link_comes_up_before_setup_completes_but_the_cable_in_wired_mode() {
        use datalink::Kind;
        // "Pair new iPhone" or a Bluetooth setup: a plugged in cable is not used
        assert!(link_kinds(false, false).is_empty());
        assert_eq!(link_kinds(false, true), &[Kind::Wired]);
        for wired in [false, true] {
            // complete: everything, so "Pair Bluetooth" runs over the cable or Wi-Fi
            let all = link_kinds(true, wired);
            assert!([Kind::Wired, Kind::Wifi, Kind::Bluetooth].iter().all(|k| all.contains(k)), "{wired}");
        }
    }

    #[test]
    fn the_link_holds_what_setup_holds() {
        use datalink::{Kind, Link};
        let l = Link::global();
        l.allow(link_kinds(false, false));
        assert!(![Kind::Wired, Kind::Wifi, Kind::Bluetooth].iter().any(|k| l.allowed(*k)));
        l.allow(link_kinds(false, true));
        assert!(l.allowed(Kind::Wired) && !l.allowed(Kind::Wifi) && !l.allowed(Kind::Bluetooth));
        l.allow(link_kinds(true, false));
        assert!([Kind::Wired, Kind::Wifi, Kind::Bluetooth].iter().all(|k| l.allowed(*k)));
        l.allow(link_kinds_with(false, false, true));
        assert!(!l.allowed(Kind::Wired) && l.allowed(Kind::Wifi) && l.allowed(Kind::Bluetooth));
    }

    #[test]
    fn the_run_bond_lets_bluetooth_and_wifi_up_early_but_never_in_wired_mode() {
        use datalink::Kind;
        // a Bluetooth setup run with its bond: Bluetooth and Wi-Fi, never the cable
        let early = link_kinds_with(false, false, true);
        assert!(early.contains(&Kind::Bluetooth) && early.contains(&Kind::Wifi) && !early.contains(&Kind::Wired));
        // no bond yet, or the run ended: setup's own (nothing)
        assert!(link_kinds_with(false, false, false).is_empty());
        // wired mode: the cable alone, bond or not
        assert_eq!(link_kinds_with(false, true, true), &[Kind::Wired]);
        assert_eq!(link_kinds_with(false, true, false), &[Kind::Wired]);
        // complete: everything, whatever the run
        for (wired, bonded) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(link_kinds_with(true, wired, bonded), link_kinds(true, wired));
        }
        // the two-argument form is the no-bond case
        for (c, w) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(link_kinds(c, w), link_kinds_with(c, w, false));
        }
    }

    #[test]
    fn the_probe_hold_is_released_by_setup_or_by_the_run_bond() {
        // held while setup is incomplete and the run has no bond
        assert!(probe_held(false, false, false));
        // the run's bond releases it in a Bluetooth setup
        assert!(!probe_held(false, false, true));
        // wired mode is unchanged: held until setup is complete
        assert!(probe_held(false, true, true));
        assert!(probe_held(false, true, false));
        // complete: never held
        for (w, b) in [(false, false), (false, true), (true, false), (true, true)] {
            assert!(!probe_held(true, w, b));
        }
    }
}
