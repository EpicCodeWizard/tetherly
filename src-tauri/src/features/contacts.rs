//! Contacts: the phone's contacts over the data link's `contacts` service (`contacts_windows`).
//! The row runs the sync; the list itself is read through the Tauri commands below at any time,
//! from the cache in `%APPDATA%\Tetherly\contacts` while the phone is away.
//!
//! Commands: `contacts_list {query?, offset?, limit?}` -> `Page`, `contacts_get {id}` ->
//! `Contact | null`, `contacts_photo {id}` -> data URL or null. Event `contacts://changed`
//! (`contacts_windows::Change`) for the applied batches and sync state changes, at most 4 a second.

use std::sync::mpsc::Receiver;
use std::time::Duration;

use contacts_windows::api::{self, Options};
use contacts_windows::{Change, Contact, Page};
use tauri::{AppHandle, Emitter};
use tetherly_windows::Ctx;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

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

/// At most one `contacts://changed` per this: a sync of thousands of contacts applies hundreds of
/// batches, and each event is a script run and a list reload in every window that listens.
const CHANGED_EVERY: Duration = Duration::from_millis(250);
/// More ids than this in one coalesced event: a reset instead (the store's own limit).
const MAX_IDS: usize = 500;

/// Folds `next` into `acc`: the ids add up, the total and sync state are the newest.
fn merge(acc: &mut Change, next: Change) {
    if acc.reset || next.reset {
        *acc = Change { reset: true, total: next.total, state: next.state, ..Change::default() };
        return;
    }
    acc.upserted.extend(next.upserted);
    acc.deleted.extend(next.deleted);
    acc.photos.extend(next.photos);
    acc.total = next.total;
    acc.state = next.state;
    if acc.upserted.len() + acc.deleted.len() + acc.photos.len() > MAX_IDS {
        *acc = Change { reset: true, total: acc.total, state: std::mem::take(&mut acc.state), ..Change::default() };
    }
}

/// Forwards the store's changes to `contacts://changed`. Call once from the app's setup. The
/// first change after a quiet [`CHANGED_EVERY`] goes at once; changes within it are merged and go
/// at its end.
pub fn start(app: &AppHandle) {
    let mut rx = api::subscribe();
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let reset = || Change { reset: true, ..Default::default() };
        let mut last: Option<Instant> = None;
        'outer: loop {
            let mut acc = match rx.recv().await {
                Ok(c) => c,
                Err(RecvError::Lagged(_)) => reset(),
                Err(RecvError::Closed) => break,
            };
            if let Some(due) = last.map(|t| t + CHANGED_EVERY) {
                loop {
                    let left = due.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(left, rx.recv()).await {
                        Err(_) => break,
                        Ok(Ok(c)) => merge(&mut acc, c),
                        Ok(Err(RecvError::Lagged(_))) => merge(&mut acc, reset()),
                        Ok(Err(RecvError::Closed)) => {
                            let _ = h.emit("contacts://changed", acc);
                            break 'outer;
                        }
                    }
                }
            }
            last = Some(Instant::now());
            let _ = h.emit("contacts://changed", acc);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| i.to_string()).collect()
    }

    #[test]
    fn merge_adds_ids_and_keeps_the_newest_total() {
        let mut a = Change { upserted: ids(2), total: 2, ..Default::default() };
        merge(&mut a, Change { deleted: ids(1), photos: ids(3), total: 5, ..Default::default() });
        assert_eq!((a.upserted.len(), a.deleted.len(), a.photos.len(), a.total, a.reset), (2, 1, 3, 5, false));
    }

    #[test]
    fn merge_turns_into_a_reset() {
        let mut a = Change { upserted: ids(2), ..Default::default() };
        merge(&mut a, Change { reset: true, total: 9, ..Default::default() });
        assert!(a.reset && a.upserted.is_empty());
        assert_eq!(a.total, 9);
        // a reset stays one
        merge(&mut a, Change { upserted: ids(1), total: 10, ..Default::default() });
        assert!(a.reset && a.upserted.is_empty());
        assert_eq!(a.total, 10);

        let mut b = Change { upserted: ids(300), ..Default::default() };
        merge(&mut b, Change { photos: ids(300), total: 600, ..Default::default() });
        assert!(b.reset && b.photos.is_empty());
        assert_eq!(b.total, 600);
    }
}
