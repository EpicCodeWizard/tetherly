//! Tauri commands and the event for the data link (`datalink` crate, contract in
//! `app\docs\datalink.md`). The onboarding UI is the owner's; these are what it calls.
//!
//! Commands: `datalink_connect {transport: "wired" | "bluetooth"}` and `datalink_status`, both
//! returning `datalink::Status`. Event: `datalink://event` (payload `datalink::Event`, tagged by
//! `kind`).

use crate::linkprofiles::{probe_opts, RunGuard};
use datalink::{Hint, Link, Status};
use linkprobe::watch::Trigger;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::broadcast::error::RecvError;

/// Supplies the probe options (with the Bluetooth connector) and the profile job lock, and
/// forwards every link event to the UI. Call once from the app's setup.
pub fn start(app: &AppHandle) {
    datalink::setup::set_hooks(datalink::setup::Hooks {
        probe_opts: Arc::new(probe_opts),
        // quiet: the probe's end must not re-trigger the connectivity watcher into a loop
        job_lock: Arc::new(|| RunGuard::begin_quiet().ok().map(|(g, t)| (Box::new(g) as Box<dyn Send>, t))),
    });
    // `tetherly.exe --tool` children (the files tester's mount, scheduled steps) use this link
    datalink::share::serve(true);
    let mut rx = Link::global().events();
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(e) => {
                    let _ = h.emit("datalink://event", e);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}

/// The connectivity watcher's OS events, passed on so the link switches without polling.
pub fn hint(t: &Trigger) {
    let Some(l) = Link::get() else { return };
    let h = match t {
        Trigger::Usb => Hint::Usb,
        Trigger::PhoneApp => Hint::PhoneApp,
        Trigger::Bluetooth => Hint::Bluetooth,
        Trigger::Network => Hint::Network,
        Trigger::AppOpened | Trigger::JobEnded => return,
    };
    l.hint(h);
}

/// Clean shutdown: `bye` on every up transport.
pub fn shutdown() {
    if let Some(l) = Link::get() {
        l.shutdown("app exit");
    }
}

#[tauri::command]
pub async fn datalink_connect(transport: String) -> Result<Status, String> {
    match transport.as_str() {
        "wired" => datalink::setup::connect_wired().await,
        "bluetooth" => datalink::setup::connect_bluetooth().await,
        other => Err(format!("unknown transport \"{other}\": use wired or bluetooth")),
    }
}

#[tauri::command]
pub fn datalink_status() -> Status {
    Link::global().status()
}
