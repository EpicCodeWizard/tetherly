//! Contacts: the phone's contacts over the data link's `contacts` service (`contacts_windows`).
//! The row runs the sync; the list itself is read through the Tauri commands below at any time,
//! from the cache in `%APPDATA%\Tetherly\contacts` while the phone is away.
//!
//! Commands: `contacts_list {query?, offset?, limit?}` -> `Page`, `contacts_get {id}` ->
//! `Contact | null`, `contacts_photo {id}` -> data URL or null. Event `contacts://changed`
//! (`contacts_windows::Change`) for every applied batch and sync state change.

use std::sync::mpsc::Receiver;

use contacts_windows::api::{self, Options};
use contacts_windows::{Contact, Page};
use tauri::{AppHandle, Emitter};
use tetherly_windows::Ctx;
use tokio::sync::broadcast::error::RecvError;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct Contacts;

impl Feature for Contacts {
    fn spec(&self) -> Spec {
        Spec::new("contacts", i18n::t("settings.featureGroup.phone"), Kind::Toggle)
            .variant("contacts", i18n::t("settings.feature.contacts.label"), i18n::t("settings.feature.contacts.note"))
            .command("resync", i18n::t("settings.feature.contacts.resync"), None)
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let c = ctx.clone();
        let _ = std::thread::Builder::new().name("commands-contacts".into()).spawn(move || {
            for call in commands {
                match call.id.as_str() {
                    "resync" => api::resync(),
                    other => c.err(&format!("unknown command {other}")),
                }
            }
        });
        api::run(Options::default(), ctx)
    }
}

/// Forwards every store change to `contacts://changed`. Call once from the app's setup.
pub fn start(app: &AppHandle) {
    let mut rx = api::subscribe();
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(c) => {
                    let _ = h.emit("contacts://changed", c);
                }
                Err(RecvError::Lagged(_)) => {
                    let _ = h.emit("contacts://changed", contacts_windows::Change { reset: true, ..Default::default() });
                }
                Err(RecvError::Closed) => break,
            }
        }
    });
}

#[tauri::command]
pub async fn contacts_list(query: Option<String>, offset: Option<usize>, limit: Option<usize>) -> Page {
    api::list(query.as_deref().unwrap_or(""), offset.unwrap_or(0), limit.unwrap_or(100))
}

#[tauri::command]
pub async fn contacts_get(id: String) -> Option<Contact> {
    api::get(&id)
}

#[tauri::command]
pub async fn contacts_photo(id: String) -> Option<String> {
    api::photo_data_url(&id)
}
