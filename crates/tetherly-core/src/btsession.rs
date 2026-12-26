//! Whether the iPhone counts as connected over Bluetooth: a working, authenticated Tetherly
//! session with it. Windows' own "Connected" is not enough: an ACL link that a failed HFP or
//! PBAP attempt opened, or the phone paging, reads Connected even when the iPhone has forgotten
//! this PC. What counts ([`connected`]):
//!
//! - notifications (ANCS) subscribed,
//! - remote control (BLE HID) connected with an input report subscribed,
//! - the Hands-Free (HFP) session up (idle, ringing or in a call),
//! - the data link's Bluetooth transport up.
//!
//! Each of those needs encryption with the bond on both sides. The first three follow the rows'
//! events from the host's sink, the last the data link; no polling. PBAP is a pull, not a
//! session: it does not count.
//!
//! Also collects the evidence that the iPhone forgot this PC while Windows kept the bond (ANCS
//! answering Insufficient Authentication or Encryption, [`bluetooth::nobond`]) and hands it to
//! [`crate::pairflow::bt_forgot_evidence`] once it is definitive ([`forgot_confirmed`]).

use std::sync::Mutex;
use std::time::Instant;

use crate::host::{Event as HostEvent, State as RowState};

const NOTIF_ROWS: [&str; 3] = ["notifications-media", "notifications", "media-controls"];
const HID_ROW: &str = "remote-control";

/// Rows with an authenticated session up now.
static UP: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// When ANCS said the phone has no bond, since the last session that worked.
static NO_BOND: Mutex<Vec<Instant>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The sessions that count, one flag each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sessions {
    pub ancs: bool,
    pub hid: bool,
    pub hfp: bool,
    /// The data link's Bluetooth transport is up.
    pub link: bool,
}

/// The rule: Bluetooth is connected only with an authenticated session to the phone.
pub fn connected(s: Sessions) -> bool {
    s.ancs || s.hid || s.hfp || s.link
}

/// A row's session from one of its events: Some(up) when the event says, None when it says
/// nothing about it.
pub fn session_event(row: &str, kind: &str, json: &str) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    if NOTIF_ROWS.contains(&row) {
        return match kind {
            "connection" => match field("event").as_deref() {
                Some("subscribed") => Some(true),
                Some("disconnected" | "reconnecting" | "waiting" | "shutting_down") => Some(false),
                _ => None,
            },
            // a notification arrived: it rode the subscription
            "notification" => Some(true),
            "pairing" if field("event").as_deref() == Some("security_error") => Some(false),
            _ => None,
        };
    }
    if row == HID_ROW && kind == "hid" {
        return match field("event").as_deref() {
            Some("connected") => Some(true),
            Some("disconnected") => Some(false),
            _ => None,
        };
    }
    if row == crate::phonewin::ROW && kind == "call" {
        // "connecting" is the RFCOMM attempt, not a session
        return field("phase").map(|p| matches!(p.as_str(), "idle" | "ringing" | "in-call"));
    }
    None
}

/// The ANCS row's security error says the phone has no bond with this PC: its detail.
pub fn no_bond_event(row: &str, kind: &str, json: &str) -> Option<String> {
    if !NOTIF_ROWS.contains(&row) || kind != "pairing" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v.get("event")?.as_str()? != "security_error" {
        return None;
    }
    let detail = v.get("detail").and_then(|d| d.as_str()).unwrap_or_default().to_string();
    bluetooth::nobond::in_detail(&detail).then_some(detail)
}

/// How many no-bond answers, and over how long, make it definitive. One could be a link that
/// encrypted late; the row retries after each, so two apart in time with no session between are
/// the phone answering the same way again.
pub const FORGOT_HITS: usize = 2;
pub const FORGOT_SPAN_MS: u64 = 10_000;
const FORGOT_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

/// Pure: `hits` (ms since the first, oldest first) are definitive.
pub fn forgot_confirmed(hits: &[u64]) -> bool {
    hits.len() >= FORGOT_HITS && hits.last().copied().unwrap_or(0).saturating_sub(hits[0]) >= FORGOT_SPAN_MS
}

/// Any of the rows' sessions is up now.
pub fn any_row() -> bool {
    !lock(&UP).is_empty()
}

/// The rows with a session up, for the logs.
pub fn rows_up() -> Vec<String> {
    lock(&UP).clone()
}

fn set_row(row: &str, up: bool) -> bool {
    let mut g = lock(&UP);
    let had = g.iter().any(|r| r == row);
    if up && !had {
        g.push(row.to_string());
    } else if !up && had {
        g.retain(|r| r != row);
    }
    had != up
}

/// From the host's sink, every event. Never blocks: work goes to a thread.
pub fn observe(ev: &HostEvent) {
    match ev {
        HostEvent::Batch(v) => v.iter().for_each(observe),
        HostEvent::State { id, state } => {
            let live = matches!(state, RowState::Running | RowState::Starting);
            if !live && set_row(id, false) {
                changed(false, id);
            }
        }
        HostEvent::Feature { id, kind, json } => {
            if let Some(detail) = no_bond_event(id, kind, json) {
                no_bond(detail);
            }
            if let Some(up) = session_event(id, kind, json) {
                if set_row(id, up) {
                    changed(up, id);
                }
            }
        }
        _ => {}
    }
}

/// A session came or went: the gates follow, and one that came is proof the bond works.
fn changed(up: bool, row: &str) {
    let row = row.to_string();
    if up {
        lock(&NO_BOND).clear();
        bluetooth::stale::note(bluetooth::stale::Event::Session);
    }
    let _ = std::thread::Builder::new().name("bt-session".into()).spawn(move || {
        crate::featuregate::bt_changed();
        if up {
            crate::pairflow::bt_works(&format!("{row} session up"));
        }
    });
}

fn no_bond(detail: String) {
    let hits: Vec<u64> = {
        let mut g = lock(&NO_BOND);
        // only answers close together count
        g.retain(|t| t.elapsed() < FORGOT_WINDOW);
        g.push(Instant::now());
        let first = g[0];
        g.iter().map(|t| t.duration_since(first).as_millis() as u64).collect()
    };
    let confirmed = forgot_confirmed(&hits) && !any_row();
    let _ = std::thread::Builder::new().name("bt-no-bond".into()).spawn(move || {
        crate::pairflow::bt_forgot_evidence(&detail, &hits, confirmed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_authenticated_session_is_connected() {
        let none = Sessions::default();
        assert!(!connected(none), "Windows' Connected alone is no session");
        for s in [Sessions { ancs: true, ..none }, Sessions { hid: true, ..none }, Sessions { hfp: true, ..none }, Sessions { link: true, ..none }] {
            assert!(connected(s), "{s:?}");
        }
    }

    #[test]
    fn notification_events() {
        let ev = |kind: &str, json: &str| session_event("notifications-media", kind, json);
        assert_eq!(ev("connection", r#"{"type":"connection","event":"subscribed","detail":null}"#), Some(true));
        // the LE link up is not yet a subscription
        assert_eq!(ev("connection", r#"{"type":"connection","event":"connected","detail":{"name":"4","address":"x"}}"#), None);
        assert_eq!(ev("connection", r#"{"type":"connection","event":"discovered","detail":{"mtu":185}}"#), None);
        for e in ["disconnected", "reconnecting", "waiting", "shutting_down"] {
            assert_eq!(ev("connection", &format!(r#"{{"event":"{e}"}}"#)), Some(false), "{e}");
        }
        assert_eq!(ev("notification", r#"{"type":"notification"}"#), Some(true));
        assert_eq!(ev("pairing", r#"{"event":"security_error","detail":"x"}"#), Some(false));
        assert_eq!(session_event("clipboard", "connection", r#"{"event":"subscribed"}"#), None);
    }

    #[test]
    fn remote_control_and_call_events() {
        assert_eq!(session_event("remote-control", "hid", r#"{"event":"connected","subscribers":1}"#), Some(true));
        assert_eq!(session_event("remote-control", "hid", r#"{"event":"disconnected"}"#), Some(false));
        assert_eq!(session_event("remote-control", "hid", r#"{"event":"advertising","name":"DESKTOP"}"#), None);
        let call = |p: &str| session_event(crate::phonewin::ROW, "call", &format!(r#"{{"phase":"{p}"}}"#));
        assert_eq!(call("idle"), Some(true));
        assert_eq!(call("ringing"), Some(true));
        assert_eq!(call("in-call"), Some(true));
        // a failing RFCOMM connect is not a session
        assert_eq!(call("connecting"), Some(false));
        assert_eq!(call("disconnected"), Some(false));
    }

    #[test]
    fn no_bond_only_from_authentication_or_encryption() {
        let ev = |d: &str| no_bond_event("notifications-media", "pairing", &serde_json::json!({ "event": "security_error", "detail": d }).to_string());
        assert!(ev("security error: insufficient encryption enabling notifications, ATT 0x0F (no bond on the phone)").is_some());
        assert!(ev("security error: x (0x80650005)").is_some());
        // sharing declined: the bond is fine
        assert!(ev("ATT access denied enabling notifications (security error)").is_none());
        assert!(ev("security error: x (0x80650008)").is_none());
        assert!(no_bond_event("remote-control", "pairing", r#"{"event":"security_error","detail":"0x80650005"}"#).is_none());
        assert!(no_bond_event("notifications-media", "pairing", r#"{"event":"failed","detail":"0x80650005"}"#).is_none());
    }

    #[test]
    fn forgot_needs_two_answers_apart_in_time() {
        assert!(!forgot_confirmed(&[]));
        assert!(!forgot_confirmed(&[0]));
        assert!(!forgot_confirmed(&[0, 3_000]), "two at once may be one bad link");
        assert!(forgot_confirmed(&[0, 10_000]));
        assert!(forgot_confirmed(&[0, 4_000, 12_000]));
    }
}
