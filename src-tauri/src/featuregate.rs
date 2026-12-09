//! The one place that decides whether a feature may start, from the data link (`datalink` crate,
//! `app\docs\datalink.md`): which transports are up, which is active, and the `availability` set.
//! Features never look at the cable, Bluetooth or bandwidth themselves; the host asks [`check`]
//! at Start (before any `before_start` step) and every row carries the result.
//!
//! Gates are per feature, so a feature's rows share one: Screen audio is a row of screen-mirror
//! (the same QuickTime capture, audio only) and AirPlay audio a row of airplay.
//!
//! Requirements: screen mirror and screen audio need the cable transport up (whatever is active:
//! picture and sound are Apple's USB capture, not the link); AirPlay (both rows) is native, the
//! phone's own Wi-Fi protocol, so the link never holds it back; camera is refused while Bluetooth is the only link; the
//! rest start with anything, nothing up included (a link feature then reports `no_transport` on
//! its row). A running row is never stopped from here: its channel ends `moved` and the feature
//! reopens through the link.
//!
//! Tauri: event `features://gate` (payload: `Vec<Gate>`, one per feature) whenever any gate
//! changes, and command `feature_gates` for the current list.

use std::sync::RwLock;

use datalink::{Class, Event, Kind, Link, OpenError, TransportId};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::sync::broadcast::error::RecvError;

/// Feature id to the data link service it opens. Features not listed talk to iOS's own services
/// (ANCS/AMS, HFP, HID over GATT, A2DP over Bluetooth; AirPlay over Wi-Fi), not to the Tetherly
/// app, so they are `native`.
const SERVICES: &[(&str, &str)] = &[
    ("camera", "camera"),
    ("screen-mirror", "screen"),
    ("microphone", "microphone"),
    ("clipboard", "clipboard"),
    ("files-windows", "files"),
    ("device-status", "status"),
    ("contacts", "contacts"),
    ("photos", "photos"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    Any,
    /// Refused while Bluetooth is the only link up.
    NotBluetoothOnly,
    /// The cable transport must be up, whatever transport is active.
    WiredUp,
}

/// Features that use their link service on Wi-Fi only. General info reads lockdown (AMDS) on the
/// cable and the phone's own GATT services on Bluetooth, so it is native unless Wi-Fi is active.
const WIFI_ONLY: &[&str] = &["device-status"];

const REQUIREMENTS: &[(&str, Requirement)] = &[
    ("camera", Requirement::NotBluetoothOnly),
    ("screen-mirror", Requirement::WiredUp),
];

pub fn service(feature: &str) -> Option<&'static str> {
    SERVICES.iter().find(|(f, _)| *f == feature).map(|(_, s)| *s)
}

pub fn requirement(feature: &str) -> Requirement {
    REQUIREMENTS.iter().find(|(f, _)| *f == feature).map_or(Requirement::Any, |(_, r)| *r)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    /// Native Bluetooth or Wi-Fi to iOS itself; the link does not matter.
    Native,
    /// What the feature needs is up.
    Ready,
    /// Nothing is up; the feature may start and reports it itself.
    NoTransport,
    /// Only Bluetooth is up and the feature needs the cable or Wi-Fi.
    Bandwidth,
    /// The feature needs the cable transport up.
    NeedsCable,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Gate {
    pub feature: String,
    /// The data link service; None for native features.
    pub service: Option<&'static str>,
    pub requires: Requirement,
    pub link: LinkState,
    /// The link's active transport (`{kind, name?}`), None when nothing is up.
    pub transport: Option<TransportId>,
    /// Start is allowed.
    pub allowed: bool,
    /// Why Start is refused.
    pub reason: Option<String>,
}

#[derive(Clone, Default, PartialEq)]
struct View {
    active: Option<TransportId>,
    up: Vec<TransportId>,
    refused: Vec<String>,
}

static VIEW: RwLock<View> = RwLock::new(View { active: None, up: Vec::new(), refused: Vec::new() });

fn view() -> View {
    VIEW.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn evaluate(feature: &str, v: &View) -> Gate {
    let service = service(feature);
    let requires = requirement(feature);
    let low = v.active.as_ref().is_some_and(|t| t.kind.class() == Class::Low);
    let refused = service.is_some_and(|s| v.refused.iter().any(|r| r == s));
    let (link, reason) = match requires {
        Requirement::WiredUp if v.up.iter().any(|t| t.kind == Kind::Wired) => (LinkState::Ready, None),
        Requirement::WiredUp => (
            LinkState::NeedsCable,
            Some(match &v.active {
                None => "Unavailable: the phone is not connected. Connect it by cable.".to_string(),
                Some(t) => format!(
                    "Unavailable over {}: screen mirroring and screen audio use Apple's USB screen capture and need the cable.",
                    t.kind.as_str()
                ),
            }),
        ),
        Requirement::NotBluetoothOnly if low || refused => (LinkState::Bandwidth, Some(format!("Unavailable: {}.", OpenError::Bandwidth))),
        _ if service.is_none() => (LinkState::Native, None),
        _ if WIFI_ONLY.contains(&feature) && v.active.as_ref().map(|t| t.kind) != Some(Kind::Wifi) => (LinkState::Native, None),
        _ if v.active.is_none() => (LinkState::NoTransport, None),
        _ => (LinkState::Ready, None),
    };
    Gate {
        feature: feature.to_string(),
        service,
        requires,
        link,
        transport: v.active.clone(),
        allowed: reason.is_none(),
        reason,
    }
}

/// The gate for one feature, from the last link state seen.
pub fn check(feature: &str) -> Gate {
    evaluate(feature, &view())
}

/// Every feature in the registry, hidden ones included.
pub fn all() -> Vec<Gate> {
    let v = view();
    crate::features::registry().iter().map(|f| evaluate(f.spec().id, &v)).collect()
}

fn refresh(link: &Link) {
    let s = link.status();
    let v = View { active: s.active, up: s.transports.into_iter().filter_map(|t| t.transport).collect(), refused: s.refused };
    *VIEW.write().unwrap_or_else(|e| e.into_inner()) = v;
}

/// Follows the link's events and emits `features://gate` on every change. Call once from the
/// app's setup, after `datalinkcmds::start`.
pub fn start(app: &AppHandle) {
    let link = Link::global();
    let mut rx = link.events();
    // seeded after subscribing, so a change in between is not lost
    refresh(link);
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut last = all();
        loop {
            match rx.recv().await {
                Ok(Event::Probe { .. } | Event::Speed { .. } | Event::Failed { .. }) => continue,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
            refresh(link);
            let now = all();
            if now != last {
                let _ = h.emit("features://gate", &now);
                last = now;
            }
        }
    });
}

#[tauri::command]
pub fn feature_gates() -> Vec<Gate> {
    all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(active: Kind, also: &[Kind], refused: &[&str]) -> View {
        let mut up = vec![TransportId::of(active)];
        up.extend(also.iter().map(|k| TransportId::of(*k)));
        View { active: Some(TransportId::of(active)), up, refused: refused.iter().map(|s| s.to_string()).collect() }
    }

    fn allowed(v: &View) -> Vec<&'static str> {
        crate::features::registry().iter().map(|f| f.spec().id).filter(|id| evaluate(id, v).allowed).collect()
    }

    fn all_ids() -> Vec<&'static str> {
        crate::features::registry().iter().map(|f| f.spec().id).collect()
    }

    #[test]
    fn bluetooth_only_refuses_camera_and_screen() {
        let bt = on(Kind::Bluetooth, &[], &["camera", "screen"]);
        let want: Vec<_> = all_ids().into_iter().filter(|id| !matches!(*id, "camera" | "screen-mirror")).collect();
        assert_eq!(allowed(&bt), want);
        // the class alone refuses the camera, before the availability event lands
        assert_eq!(evaluate("camera", &on(Kind::Bluetooth, &[], &[])).link, LinkState::Bandwidth);
    }

    /// The audio-only rows ride their feature's gate: cable for screen audio, native for AirPlay.
    #[test]
    fn audio_rows_share_their_features_gate() {
        let feature_of = |row: &str| {
            crate::features::registry().iter().map(|f| f.spec()).find(|s| s.rows().iter().any(|v| v.id == row)).map(|s| s.id)
        };
        assert_eq!(feature_of("screen-audio"), Some("screen-mirror"));
        assert_eq!(feature_of("airplay-audio"), Some("airplay"));
        assert_eq!(requirement("screen-mirror"), Requirement::WiredUp);
        assert_eq!(evaluate("screen-mirror", &on(Kind::Wifi, &[], &[])).link, LinkState::NeedsCable);
        assert_eq!(evaluate("airplay", &on(Kind::Wired, &[], &[])).link, LinkState::Native);
        assert!(evaluate("airplay", &View::default()).allowed);
    }

    #[test]
    fn screen_needs_the_cable_up_not_active() {
        assert!(evaluate("screen-mirror", &on(Kind::Wired, &[], &[])).allowed);
        assert!(evaluate("screen-mirror", &on(Kind::Wifi, &[Kind::Wired], &[])).allowed, "wifi active, cable up");
        assert_eq!(evaluate("screen-mirror", &on(Kind::Wifi, &[], &[])).link, LinkState::NeedsCable);
        assert_eq!(evaluate("screen-mirror", &View::default()).link, LinkState::NeedsCable);
        assert!(evaluate("camera", &on(Kind::Wifi, &[], &[])).allowed);
    }

    #[test]
    fn the_rest_start_with_anything() {
        let rest: Vec<_> = all_ids().into_iter().filter(|id| *id != "screen-mirror").collect();
        assert_eq!(allowed(&View::default()), rest);
        assert_eq!(evaluate("camera", &View::default()).link, LinkState::NoTransport);
        assert_eq!(evaluate("notifications", &on(Kind::Bluetooth, &[], &[])).link, LinkState::Native);
        assert_eq!(evaluate("airplay", &View::default()).link, LinkState::Native);
        assert_eq!(evaluate("files-windows", &on(Kind::Bluetooth, &[], &[])).link, LinkState::Ready);
    }

    #[test]
    fn general_info_uses_the_app_on_wifi_only() {
        let g = |v: &View| evaluate("device-status", v);
        assert_eq!(g(&on(Kind::Wifi, &[], &[])).link, LinkState::Ready);
        assert_eq!(g(&on(Kind::Wired, &[Kind::Wifi], &[])).link, LinkState::Native);
        assert_eq!(g(&on(Kind::Bluetooth, &[], &[])).link, LinkState::Native);
        assert_eq!(g(&View::default()).link, LinkState::Native);
        assert!(g(&View::default()).allowed && g(&on(Kind::Bluetooth, &[], &["status"])).allowed);
        assert_eq!(g(&View::default()).service, Some("status"));
    }
}
