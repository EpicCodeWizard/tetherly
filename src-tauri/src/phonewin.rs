//! The Phone window's backend: live call state from the `phone` row (HFP), favorites and recents
//! from PBAP (`phone_windows::pbap`, cached in `%LOCALAPPDATA%\Tetherly\phone`), names and photos
//! from the Tetherly app's contacts (`contacts_windows`), joined by normalized number.
//!
//! A call coming up (ringing, dialing or in call) opens the window, main window or not.
//!
//! PBAP pulls (favorites and recents) run only when the main or Phone window opens or closes and
//! when the Phone window's contacts page opens or closes: never on a timer, a
//! focus, a reconnect or a call's end. Each runs in the background; a trigger while one runs
//! joins it, and one during a call waits for the call to end (a PBAP connect mid-call is one more
//! RFCOMM channel on the phone's link). A failed pull is tried again only on the next trigger.
//!
//! Commands: `phone_start` (starts the `phone` row, and `contacts` when its gate allows) ->
//! `{phone, contacts}` row states; `phone_call_state` -> the last `call` event JSON or null;
//! `phone_favorites` -> `Favorite[]`; `phone_recents` -> `Recent[]`; `phone_refresh {which?:
//! "favorites"|"recents"|"all"}` -> pulls over PBAP, then emits `phone://changed`;
//! `phone_lookup {number}` -> `Who | null`.
//! Events: `phone://changed` (`{favorites, recents}` updated, or `{error}`), `phone://sync`
//! (`{syncing: bool}`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use phone_windows::pbap::{self, Which, index::{self, Favorite, Index, Recent, Who}};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::host::Host;

pub const ROW: &str = "phone";
const FEATURE: &str = "phone-calls";
const CONTACTS_ROW: &str = "contacts";

static LAST_CALL: Mutex<Option<String>> = Mutex::new(None);

fn phase_of(json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(json).ok()?.get("phase")?.as_str().map(str::to_string)
}

fn active(phase: Option<&str>) -> bool {
    matches!(phase, Some("ringing" | "in-call"))
}

/// From the host's event sink: every `call` event of the phone row.
pub(crate) fn on_batch(app: &AppHandle, items: &[crate::BatchItem]) {
    for it in items.iter().filter(|i| i.kind == "call" && i.id == ROW) {
        let before = LAST_CALL.lock().unwrap_or_else(|e| e.into_inner()).replace(it.json.clone());
        let was = before.as_deref().and_then(phase_of);
        let now = phase_of(&it.json);
        // a call takes away the PC's speaker role (A2DP) for its whole length
        crate::speakerpolicy::set_in_call(app, active(now.as_deref()));
        if active(now.as_deref()) && !active(was.as_deref()) {
            // a leaked A2DP sink (a killed speaker row, a declined Set up) would offer this PC
            // as the call's audio device: off before the call needs audio
            let _ = std::thread::Builder::new().name("phone-sink-off".into()).spawn(|| {
                match phone_windows::sink::off_if_unheld() {
                    Ok(true) => bluetooth::btlog::log(serde_json::json!({ "hfp": "a2dp sink was on with no speaker: turned off for the call" })),
                    Ok(false) => {}
                    Err(e) => bluetooth::btlog::log(serde_json::json!({ "hfp": "a2dp sink on during a call, could not turn it off", "why": e })),
                }
            });
            let h = app.clone();
            // never block the sink on the main thread
            let _ = std::thread::Builder::new().name("phone-window".into()).spawn(move || {
                if let Err(e) = crate::uiwin::open(&h, crate::uiwin::PHONE) {
                    eprintln!("phone window: {e}");
                }
            });
        }
        if now.as_deref() == Some("idle") {
            guard_hands_free(app);
        }
        // Recents show the call that just ended: its history entry, read as soon as the phone
        // has written it (about a second after the end), and once more to catch a late write;
        // a pull a window asked for during the call joins the first
        if active(was.as_deref()) && now.as_deref() == Some("idle") {
            let deferred = PULL_DEFERRED.swap(false, Ordering::SeqCst);
            let h = app.clone();
            let _ = std::thread::Builder::new().name("phone-pbap-after-call".into()).spawn(move || {
                for (i, wait) in AFTER_CALL_PULLS.iter().enumerate() {
                    std::thread::sleep(*wait);
                    if call_up_now() {
                        return;
                    }
                    let which = if i == 0 && deferred { Which::Both } else { Which::History };
                    let _ = pull_and_emit(&h, which);
                }
            });
        }
    }
}

/// When Recents are read after a call ends: soon after, then once more.
const AFTER_CALL_PULLS: [Duration; 2] = [Duration::from_millis(1500), Duration::from_secs(3)];

/// Windows' in-box Hands-Free (BthHFEnum) enabled for the phone is a second Hands-Free client on
/// the phone's one HFP channel: it fights Tetherly's RFCOMM session for it and can offer this PC
/// as the call's audio, and the phone answers by closing the calls link (seen: every "up" said
/// "held by iPhone Hands-Free HF", then "the phone closed the Hands-Free channel" mid-call). A new
/// classic pairing (Repair, Windows Settings) brings it back enabled. Checked when the link is
/// idle (never mid-call: turning a device off moves the phone's link), freed once per run with
/// the elevated phone-calls setup.
fn guard_hands_free(app: &AppHandle) {
    static TRIED: AtomicBool = AtomicBool::new(false);
    // setup, Repair and Pair free it themselves
    if TRIED.load(Ordering::SeqCst) || bluetooth::retry::user_flow_active() {
        return;
    }
    let Some(host) = app.try_state::<Host>().map(|h| h.inner().clone()) else { return };
    let _ = std::thread::Builder::new().name("phone-hf-guard".into()).spawn(move || {
        // an unreadable device list is no reason for an administrator prompt
        let held = matches!(phone_windows::setup::hands_free_devices(true), Ok(v) if v.iter().any(|d| !d.disabled));
        if !held || TRIED.swap(true, Ordering::SeqCst) {
            return;
        }
        let (_, detail) = phone_windows::setup::check_channel_free();
        let r = crate::setup_batch::launch(&host, "pair", &["phone-calls"]);
        let (after, detail_after) = phone_windows::setup::check_protected();
        bluetooth::btlog::log(serde_json::json!({
            "hfp": "in-box hands-free freed", "before": detail, "ok": after, "after": detail_after, "error": r.err(),
        }));
    });
}

fn primary(number: &str) -> Option<Who> {
    let (id, name, has_photo, label) = contacts_windows::api::contact_for_number(number)?;
    Some(Who { name, contact_id: Some(id), has_photo, label: (!label.is_empty()).then_some(label) })
}

fn lists() -> (Vec<Favorite>, Vec<Recent>) {
    let b = pbap::book();
    let idx = Index::build(b.favorites.iter().chain(b.history.iter()));
    (index::favorites(&b.favorites, &idx, &primary), index::recents(&b.history, &idx, &primary))
}

#[derive(Serialize, Clone, Default)]
struct Changed {
    #[serde(skip_serializing_if = "Option::is_none")]
    favorites: Option<Vec<Favorite>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recents: Option<Vec<Recent>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

static SYNCING: AtomicBool = AtomicBool::new(false);
/// A trigger came during a call: one pull when it ends.
static PULL_DEFERRED: AtomicBool = AtomicBool::new(false);
/// A window or page pull is queued or running.
static QUEUED: AtomicBool = AtomicBool::new(false);
/// One PBAP connection to the phone at a time, whoever pulls.
static PULL_LOCK: Mutex<()> = Mutex::new(());

/// What a pull trigger does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Pull,
    /// A pull runs: this trigger joins it.
    Join,
    /// A call is up: one pull after it ends.
    Defer,
}

/// Pure: a window or page trigger with a pull running (`syncing`) or a call up (`in_call`).
pub fn trigger(syncing: bool, in_call: bool) -> Trigger {
    if syncing {
        Trigger::Join
    } else if in_call {
        Trigger::Defer
    } else {
        Trigger::Pull
    }
}

fn call_up_now() -> bool {
    active(LAST_CALL.lock().unwrap_or_else(|e| e.into_inner()).as_deref().and_then(phase_of).as_deref())
}

/// One line per pull in `%LOCALAPPDATA%\Tetherly\logs\phone.log`, so a failing sync can be read later.
fn log_pull<T>(which: Which, r: &Result<T, String>, took: Duration) {
    use std::io::Write;
    let Some(base) = std::env::var_os("LOCALAPPDATA") else { return };
    let dir = std::path::PathBuf::from(base).join("Tetherly").join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let b = pbap::book();
    let line = match r {
        Ok(_) => format!("pull {which:?}: ok in {} ms ({} favorites, {} recents)", took.as_millis(), b.favorites.len(), b.history.len()),
        Err(e) => format!("pull {which:?}: failed in {} ms: {e}", took.as_millis()),
    };
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("phone.log")) {
        let _ = writeln!(f, "{secs} {line}");
    }
}

/// Blocking: pulls, then tells every window. Refused before setup is complete.
pub(crate) fn pull_and_emit(app: &AppHandle, which: Which) -> Result<(), String> {
    if !bluetooth::gate::complete() {
        return Err(bluetooth::gate::held_text().into());
    }
    probe_pull(app, which).map_err(String::from)
}

/// The same pull as setup's own check of the contacts grant, whatever the setup state.
pub(crate) fn probe_pull(app: &AppHandle, which: Which) -> Result<(), pbap::PullError> {
    let _one = PULL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    SYNCING.store(true, Ordering::SeqCst);
    let _ = app.emit("phone://sync", serde_json::json!({ "syncing": true }));
    let t0 = std::time::Instant::now();
    bluetooth::btlog::log(serde_json::json!({ "svc": "pbap", "up": true, "pull": format!("{which:?}") }));
    // dropping the classic link to recover a stuck channel would drop a call's Hands-Free link too
    let r = pbap::pull(which, !call_up_now());
    bluetooth::btlog::log(serde_json::json!({
        "svc": "pbap", "up": false, "pull": format!("{which:?}"), "ok": r.is_ok(), "ms": t0.elapsed().as_millis() as u64,
        "error": r.as_ref().err().map(|e| e.text.clone()), "kind": r.as_ref().err().map(|e| format!("{:?}", e.kind)),
    }));
    SYNCING.store(false, Ordering::SeqCst);
    log_pull(which, &r.as_ref().map(|_| ()).map_err(|e| e.text.clone()), t0.elapsed());
    if r.is_ok() {
        crate::pairflow::contacts_synced();
    }
    let _ = app.emit("phone://sync", serde_json::json!({ "syncing": false }));
    let (favorites, recents) = lists();
    let _ = app.emit(
        "phone://changed",
        Changed { favorites: Some(favorites), recents: Some(recents), error: r.as_ref().err().map(|e| e.text.clone()) },
    );
    r.map(|_| ())
}

/// A window or page trigger: pulls favorites and recents in the background (see the module
/// note). Never blocks the caller.
pub fn refresh_all(app: &AppHandle) {
    if !bluetooth::gate::complete() {
        return;
    }
    match trigger(SYNCING.load(Ordering::SeqCst) || QUEUED.load(Ordering::SeqCst), call_up_now()) {
        Trigger::Join => {}
        Trigger::Defer => PULL_DEFERRED.store(true, Ordering::SeqCst),
        Trigger::Pull => {
            // two triggers at once (a window closing as another opens) make one pull
            if QUEUED.swap(true, Ordering::SeqCst) {
                return;
            }
            let h = app.clone();
            let spawned = std::thread::Builder::new().name("phone-pbap".into()).spawn(move || {
                let _ = pull_and_emit(&h, Which::Both);
                QUEUED.store(false, Ordering::SeqCst);
            });
            if spawned.is_err() {
                QUEUED.store(false, Ordering::SeqCst);
            }
        }
    }
}

pub(crate) fn start_row(host: &Host, row: &str) -> Result<(), String> {
    let st = host.status(row)?;
    // `live` lists features: any running variant of the feature serves the window
    if host.live().iter().any(|l| *l == st.feature) {
        return Ok(());
    }
    let gate = crate::featuregate::check(&st.feature);
    if !gate.allowed {
        return Err(gate.reason.unwrap_or_else(|| i18n::t("phone.backend.notAvailableNow").into()));
    }
    host.start(row).map(|_| ())
}

/// At app start and when setup completes: the phone row runs so a call can bring the window up.
/// Skipped while it still needs its one-time setup (that would prompt for admin here), and held
/// by the feature gate until setup is complete.
pub fn start(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>().map(|h| h.inner().clone()) else {
        return;
    };
    if !bluetooth::gate::complete() {
        return;
    }
    // the contacts sync runs from setup's end too, not only from the Phone window's opening:
    // the Phone card waits for the list, and the window may be built (and hidden) already
    let _ = std::thread::Builder::new().name("phone-autostart".into()).spawn(move || {
        if let Err(e) = start_row(&host, CONTACTS_ROW) {
            eprintln!("contacts row: {e}");
        }
        if host.feature(FEATURE).is_some_and(|f| f.before_start(ROW).is_some()) {
            return;
        }
        if let Err(e) = start_row(&host, ROW) {
            eprintln!("phone row: {e}");
        }
    });
}

/// The Phone window opened: the phone and contacts rows run again. A row stopped while the window
/// sat hidden (the iPhone removed and set up again, say) would otherwise stay stopped, since the
/// page calls `phone_start` only once, when it is built.
pub fn start_rows(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>().map(|h| h.inner().clone()) else {
        return;
    };
    if !bluetooth::gate::complete() {
        return;
    }
    let _ = std::thread::Builder::new().name("phone-rows".into()).spawn(move || {
        if let Err(e) = start_row(&host, CONTACTS_ROW) {
            eprintln!("contacts row: {e}");
        }
        if host.feature(FEATURE).is_some_and(|f| f.before_start(ROW).is_some()) {
            return;
        }
        if let Err(e) = start_row(&host, ROW) {
            eprintln!("phone row: {e}");
        }
    });
}

#[derive(Serialize)]
pub struct Rows {
    phone: Option<String>,
    contacts: Option<String>,
}

#[tauri::command]
pub async fn phone_start(host: State<'_, Host>) -> Result<Rows, String> {
    let host = host.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let phone = start_row(&host, ROW).err();
        let contacts = start_row(&host, CONTACTS_ROW).err();
        Rows { phone, contacts }
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn phone_call_state() -> Option<serde_json::Value> {
    let j = LAST_CALL.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    serde_json::from_str(&j).ok()
}

#[tauri::command]
pub async fn phone_favorites() -> Vec<Favorite> {
    tauri::async_runtime::spawn_blocking(|| lists().0).await.unwrap_or_default()
}

#[tauri::command]
pub async fn phone_recents() -> Vec<Recent> {
    tauri::async_runtime::spawn_blocking(|| lists().1).await.unwrap_or_default()
}

/// The contacts page opened or closed: a pull in the background (`which` is ignored: both lists
/// come in one pull). Returns at once; `phone://changed` brings the result.
#[tauri::command]
pub fn phone_refresh(app: AppHandle, which: Option<String>) {
    let _ = which;
    refresh_all(&app);
}

#[tauri::command]
pub async fn phone_lookup(number: String) -> Option<Who> {
    tauri::async_runtime::spawn_blocking(move || {
        let b = pbap::book();
        Index::build(b.favorites.iter().chain(b.history.iter())).resolve(&number, &primary)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_phases() {
        assert_eq!(phase_of(r#"{"phase":"ringing","number":"1"}"#).as_deref(), Some("ringing"));
        assert!(active(Some("in-call")));
        assert!(!active(Some("idle")));
        assert!(phase_of("x").is_none());
    }

    #[test]
    fn pull_triggers_join_or_wait_for_the_call() {
        assert_eq!(trigger(false, false), Trigger::Pull);
        assert_eq!(trigger(true, false), Trigger::Join, "a pull runs: no second PBAP connection");
        assert_eq!(trigger(true, true), Trigger::Join);
        assert_eq!(trigger(false, true), Trigger::Defer, "no PBAP connect during a call");
    }
}
