//! AssistiveTouch for remote control. iOS draws a pointer for a Bluetooth mouse only while
//! AssistiveTouch is on, so the phone asks for it when this PC's keyboard and mouse connect.
//!
//! The `assistive` service on the data link carries newline JSON both ways:
//! - PC to phone: `{"type":"remote","on":bool}` (the HID is connected with the mouse on; the
//!   phone shows its "Turn on AssistiveTouch" modal while AssistiveTouch is off) and
//!   `{"type":"show"}` (show the modal again after "Not now").
//! - Phone to PC: `{"type":"assistive","on":bool}` on every connect and every change.
//!
//! The desktop hears `assistive://state` (`View`) and asks with `assistive_state` and
//! `assistive_prompt`. A phone without the service (an older build) leaves `phone` unknown.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::host::{Event as HostEvent, State as RowState};

pub const SERVICE: &str = "assistive";
pub const EVENT: &str = "assistive://state";
const HID_ROW: &str = "remote-control";

static APP: OnceLock<AppHandle> = OnceLock::new();
static TO_PHONE: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);
static OPENING: AtomicBool = AtomicBool::new(false);
/// The PC's keyboard and mouse are connected to the phone (remote control's `hid` events).
static HID_UP: AtomicBool = AtomicBool::new(false);
/// AssistiveTouch on the phone as it last said; None before it says (or without the service).
static PHONE_ON: Mutex<Option<bool>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct View {
    /// AssistiveTouch on the phone; None when unknown.
    pub phone: Option<bool>,
    /// Remote control's mouse is on (`mouse` in its config).
    pub mouse: bool,
    /// The PC's keyboard and mouse are connected to the phone.
    pub connected: bool,
    /// The note shows: connected, mouse on, AssistiveTouch off.
    pub needed: bool,
}

pub fn needed(phone: Option<bool>, mouse: bool, connected: bool) -> bool {
    connected && mouse && phone == Some(false)
}

fn mouse_on() -> bool {
    remote_control_windows::config::Config::load().mouse
}

fn view() -> View {
    let phone = *lock(&PHONE_ON);
    let mouse = mouse_on();
    let connected = HID_UP.load(Ordering::SeqCst);
    View { phone, mouse, connected, needed: needed(phone, mouse, connected) }
}

pub fn start(app: &AppHandle) {
    let _ = APP.set(app.clone());
}

fn publish() {
    let v = view();
    if let Some(app) = APP.get() {
        let _ = app.emit(EVENT, v);
    }
}

fn trace(body: serde_json::Value) {
    crate::connectivity::log_line(serde_json::json!({ "assistive": body }));
}

/// False when there is no channel to the phone (the message is dropped; `ensure_open` sends
/// the current state once one opens).
fn send_phone(v: serde_json::Value) -> bool {
    match lock(&TO_PHONE).as_ref() {
        Some(tx) => tx.send(v.to_string()).is_ok(),
        None => false,
    }
}

/// Tells the phone whether to show its modal; with no channel, opens one first.
fn tell_remote() {
    let on = HID_UP.load(Ordering::SeqCst) && mouse_on();
    if send_phone(serde_json::json!({ "type": "remote", "on": on })) {
        trace(serde_json::json!({ "sent": "remote", "on": on }));
    } else {
        trace(serde_json::json!({ "unsent": "remote", "on": on, "why": "no channel" }));
        ensure_open();
    }
}

/// Opens the channel if it is not open (one attempt at a time), then tells the phone the state.
fn ensure_open() {
    if APP.get().is_none() || lock(&TO_PHONE).is_some() || OPENING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("assistive-open".into()).spawn(|| {
        let opened = lock(&TO_PHONE).is_none() && open_channel().is_ok();
        OPENING.store(false, Ordering::SeqCst);
        if opened {
            tell_remote();
        }
    });
}

/// The remote control state changed: the phone and the desktop hear it, and the mirror window
/// says what to do when the pointer cannot show.
fn remote_changed() {
    let _ = std::thread::Builder::new().name("assistive-remote".into()).spawn(|| {
        // the phone shows its own AssistiveTouch modal; the PC shows nothing
        tell_remote();
        publish();
    });
}

/// From the host's sink: remote control's connects and drops.
pub fn observe(ev: &HostEvent) {
    match ev {
        HostEvent::Batch(v) => v.iter().for_each(observe),
        HostEvent::State { id, state } if id == HID_ROW => {
            if !matches!(state, RowState::Running | RowState::Starting) && HID_UP.swap(false, Ordering::SeqCst) {
                remote_changed();
            }
        }
        HostEvent::Feature { id, kind, json } if id == HID_ROW && kind == "hid" => {
            let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
            let up = match v.get("event").and_then(|e| e.as_str()) {
                Some("connected") => true,
                Some("disconnected") => false,
                _ => return,
            };
            if HID_UP.swap(up, Ordering::SeqCst) != up {
                remote_changed();
            }
        }
        _ => {}
    }
}

/// From the data link's event loop: a link coming up, or the active link moving to another
/// transport (which ends the channel with Moved), opens the service again.
pub fn on_datalink(e: &datalink::Event) {
    if matches!(e, datalink::Event::Up { .. } | datalink::Event::Active { transport: Some(_) }) {
        ensure_open();
    }
}

fn on_phone_line(line: &str) {
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    if v.get("type").and_then(|t| t.as_str()) != Some("assistive") {
        return;
    }
    let Some(on) = v.get("on").and_then(|o| o.as_bool()) else { return };
    let was = lock(&PHONE_ON).replace(on);
    if was != Some(on) {
        trace(serde_json::json!({ "phone": "assistive", "on": on }));
    }
    if was != Some(on) {
        publish();
    }
}

/// Opens `assistive` and pumps lines both ways on the link's runtime.
fn open_channel() -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let l = datalink::Link::global();
    let ch = l.open(SERVICE, datalink::Priority::Interactive).map_err(|e| {
        trace(serde_json::json!({ "open": "failed", "error": format!("{e:?}") }));
        format!("{e:?}")
    })?;
    trace(serde_json::json!({ "open": "ok" }));
    let (r, mut w) = tokio::io::split(ch);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let generation = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    *lock(&TO_PHONE) = Some(tx);
    l.runtime().spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // off the link's runtime: it reads remote control's config and emits
            let _ = std::thread::Builder::new().name("assistive-line".into()).spawn(move || on_phone_line(&line));
        }
        if GEN.load(Ordering::SeqCst) == generation {
            *lock(&TO_PHONE) = None;
            // the phone's word is old once its channel is gone
            *lock(&PHONE_ON) = None;
            let _ = std::thread::Builder::new().name("assistive-closed".into()).spawn(|| {
                trace(serde_json::json!({ "channel": "closed" }));
                publish();
                // a moved channel (the link switched transport) opens again on the new one; with
                // nothing up the open fails and the next up retries
                std::thread::sleep(std::time::Duration::from_millis(250));
                ensure_open();
            });
        }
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
    Ok(())
}

#[tauri::command]
pub fn assistive_state() -> View {
    view()
}

/// The desktop's "Show on iPhone": the phone shows its modal again.
#[tauri::command]
pub fn assistive_prompt() -> Result<(), String> {
    if lock(&TO_PHONE).is_none() {
        return Err(i18n::t("screen.assistiveNotConnected").into());
    }
    tell_remote();
    let _ = send_phone(serde_json::json!({ "type": "show" }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::needed;

    #[test]
    fn the_note_needs_a_connected_mouse_and_assistivetouch_off() {
        assert!(needed(Some(false), true, true));
        assert!(!needed(Some(true), true, true));
        assert!(!needed(None, true, true));
        assert!(!needed(Some(false), false, true));
        assert!(!needed(Some(false), true, false));
    }
}
