//! The host's entry points: [`run`] syncs while the feature row runs; the rest read the store at
//! any time (the cache shows before the phone is reached). The store lives in
//! `%APPDATA%\Tetherly\contacts`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use contacts_ios::Record;
use serde::Serialize;
use tetherly_windows::Ctx;
use tokio::sync::broadcast;

use crate::store::{Change, Phase, Store, SyncState};

pub const EXIT_FAILURE: i32 = 1;
/// The most `list` returns at once.
pub const MAX_PAGE: usize = 500;

#[derive(Clone, Debug, Default)]
pub struct Options {}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("contacts")
}

/// The process-wide store, loaded from disk on first use.
pub fn store() -> &'static Arc<Store> {
    static STORE: OnceLock<Arc<Store>> = OnceLock::new();
    STORE.get_or_init(|| Arc::new(Store::open(dir())))
}

pub fn subscribe() -> broadcast::Receiver<Change> {
    store().subscribe()
}

/// Syncs until the row is stopped. Status lines go to the row as `status` events.
pub fn run(_opts: Options, ctx: Ctx) -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            ctx.err(&format!("error: cannot start the async runtime ({e})"));
            return EXIT_FAILURE;
        }
    };
    let s = store().clone();
    let log_ctx = ctx.clone();
    let log: crate::sync::Log = Arc::new(move |l: &str| log_ctx.err(l));
    ctx.ready(&format!("{} contacts cached", s.len()));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx = Mutex::new(Some(tx));
    ctx.stop.on_stop(move || {
        if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
    });
    let mut changes = s.subscribe();
    let status_ctx = ctx.clone();
    let st = s.clone();
    rt.block_on(async move {
        let status = async move {
            let mut last = String::new();
            loop {
                match changes.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
                let line = status_line(&st.state(), st.len());
                if line != last {
                    status_ctx.event("status", &serde_json::json!({ "text": line }).to_string());
                    last = line;
                }
            }
        };
        tokio::select! {
            _ = crate::sync::run(s.clone(), log) => {}
            _ = status => {}
            _ = rx => {}
        }
    });
    store().set_state(SyncState { phase: Phase::Offline, ..Default::default() });
    0
}

pub fn status_line(s: &SyncState, n: usize) -> String {
    let via = s.transport.as_deref().map(|t| format!(" over {t}")).unwrap_or_default();
    match s.phase {
        Phase::Live if s.photos_pending => format!("{n} contacts{via}, loading photos"),
        Phase::Live => format!("{n} contacts{via}, up to date"),
        Phase::Syncing => format!("Syncing{via}, {n} contacts so far"),
        Phase::Error | Phase::Offline => match &s.message {
            Some(m) => format!("{n} contacts saved. {m}"),
            None => format!("{n} contacts saved"),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LabeledValue {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Address {
    pub label: String,
    pub street: String,
    pub city: String,
    pub state: String,
    pub postal_code: String,
    pub country: String,
}

/// One contact for `contacts_get`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub is_organization: bool,
    pub name_prefix: String,
    pub given_name: String,
    pub middle_name: String,
    pub family_name: String,
    pub name_suffix: String,
    pub nickname: String,
    pub organization: String,
    pub department: String,
    pub job_title: String,
    pub phones: Vec<LabeledValue>,
    pub emails: Vec<LabeledValue>,
    pub addresses: Vec<Address>,
    /// `YYYY-MM-DD`, or `--MM-DD` without a year.
    pub birthday: Option<String>,
    pub note: Option<String>,
    /// The phone has a thumbnail; `has_photo` is whether the PC has it yet.
    pub photo_on_phone: bool,
    pub has_photo: bool,
}

/// One list row for `contacts_list`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub organization: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub has_photo: bool,
    /// Shown in bold in lists; empty for companies.
    pub family_name: String,
    /// The index letter the row sorts under (`A`..`Z`, else `#`).
    pub section: String,
}

fn section(sort_key: &str) -> String {
    match sort_key.chars().next() {
        Some(c) if c.is_alphabetic() => c.to_uppercase().collect::<String>().chars().take(1).collect(),
        _ => "#".into(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Page {
    /// Contacts matching the query.
    pub total: usize,
    pub offset: usize,
    pub items: Vec<Summary>,
    /// All contacts on the PC.
    pub count: usize,
    pub state: SyncState,
}

fn opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn lv(v: &[contacts_ios::Labeled]) -> Vec<LabeledValue> {
    v.iter().map(|l| LabeledValue { label: l.0.clone(), value: l.1.clone() }).collect()
}

pub fn contact(s: &Store, r: Record) -> Contact {
    Contact {
        name: r.display_name(),
        has_photo: s.has_photo(&r.i),
        is_organization: r.k,
        phones: lv(&r.t),
        emails: lv(&r.e),
        addresses: r
            .a
            .iter()
            .map(|a| Address {
                label: a.label.clone(),
                street: a.street.clone(),
                city: a.city.clone(),
                state: a.state.clone(),
                postal_code: a.postal_code.clone(),
                country: a.country.clone(),
            })
            .collect(),
        birthday: opt(&r.b),
        note: opt(&r.x),
        photo_on_phone: r.im,
        id: r.i,
        name_prefix: r.p,
        given_name: r.g,
        middle_name: r.m,
        family_name: r.f,
        name_suffix: r.s,
        nickname: r.n,
        organization: r.o,
        department: r.d,
        job_title: r.j,
    }
}

pub fn list_in(s: &Store, query: &str, offset: usize, limit: usize) -> Page {
    let (total, ids) = s.search(query, offset, limit.min(MAX_PAGE));
    let items = ids
        .into_iter()
        .filter_map(|id| s.get(&id))
        .map(|r| Summary {
            name: r.display_name(),
            has_photo: s.has_photo(&r.i),
            organization: r.o.clone(),
            phone: r.t.first().map(|l| l.1.clone()),
            email: r.e.first().map(|l| l.1.clone()),
            family_name: if r.k { String::new() } else { r.f.clone() },
            section: section(&r.sort_key()),
            id: r.i,
        })
        .collect();
    Page { total, offset, items, count: s.len(), state: s.state() }
}

pub fn list(query: &str, offset: usize, limit: usize) -> Page {
    list_in(store(), query, offset, limit)
}

pub fn get(id: &str) -> Option<Contact> {
    let s = store();
    s.get(id).map(|r| contact(s, r))
}

/// The thumbnail as a `data:` URL an `<img>` can show.
pub fn photo_data_url(id: &str) -> Option<String> {
    let b = store().photo(id)?;
    let mime = if b.starts_with(&[0x89, b'P', b'N', b'G']) { "image/png" } else if b.starts_with(b"GIF8") { "image/gif" } else { "image/jpeg" };
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(b)))
}

/// Drops the sync tokens: the phone sends every contact and thumbnail again.
pub fn resync() {
    store().request_resync();
}

/// The phone was removed from this PC: every cached contact and thumbnail goes.
pub fn forget() {
    store().clear();
}

/// Asks the phone for the changes since the last sync (keeps the tokens: not a full resend).
pub fn sync_now() {
    store().request_sync();
}

/// Reads the cache from disk and builds the number index ahead of the first call.
pub fn warm() {
    store().warm();
}

/// The contact name for a caller's number (`+44 20 7946 0018` matches `020 7946 0018`).
pub fn lookup_number(number: &str) -> Option<String> {
    store().name_for_number(number)
}

/// (contact id, name, has photo, the number's label) for a number.
pub fn contact_for_number(number: &str) -> Option<(String, String, bool, String)> {
    let s = store();
    let (id, name, label) = s.contact_for_number(number)?;
    let photo = s.has_photo(&id);
    Some((id, name, photo, label))
}
