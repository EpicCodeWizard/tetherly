//! Keeps a [`Store`] in step with the phone over the data link. The list channel (`interactive`)
//! opens first; once its first batch is in, the thumbnail channel (`bulk`) opens beside it, so
//! names show before any picture. Both send the store's token, so a known phone sends only what
//! changed. A channel that ends `moved` is opened again at once; any other end waits for the
//! link's next event (no timers).

use std::io;
use std::sync::Arc;

use contacts_ios::wire::{self, ty, Begin, Hello, PhoneError, Photo, Token, HEADER_LEN, SERVICE, VERSION};
use contacts_ios::Record;
use datalink::{Channel, ChannelStatus, Event as LinkEvent, Link, OpenError, Priority};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

use crate::store::{Phase, Store, SyncState};

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Thumbnails applied before the UI hears about them.
const PHOTO_BATCH: usize = 32;

/// Runs until the future is dropped.
pub async fn run(store: Arc<Store>, log: Log) {
    let link = Link::global();
    let mut events = link.events();
    let mut wait = false;
    loop {
        if wait && !next_link_event(&mut events).await {
            return;
        }
        let ch = match link.open_async(SERVICE, Priority::Interactive).await {
            Ok(ch) => ch,
            Err(e) => {
                log(&format!("contacts: {e}"));
                store.set_state(SyncState { phase: Phase::Offline, message: Some(open_error(&e)), ..Default::default() });
                wait = true;
                continue;
            }
        };
        log(&format!("contacts: connected ({})", ch.transport));
        let status = ch.status_watch();
        let (failed, resync) = list_session(&store, ch, &log).await;
        if resync {
            wait = false;
            continue;
        }
        let moved = *status.borrow() == ChannelStatus::Moved;
        if !failed {
            store.update_state(|s| {
                s.phase = Phase::Offline;
                s.transport = None;
                s.photos_pending = false;
                s.message = (!moved).then(|| i18n::t("phone.backend.contacts.channelClosed").to_string());
            });
        }
        wait = !moved;
    }
}

pub fn open_error(e: &OpenError) -> String {
    match e {
        OpenError::NoTransport => i18n::t("phone.backend.contacts.notConnected").into(),
        OpenError::UnknownService(_) => i18n::t("phone.backend.contacts.openApp").into(),
        other => i18n::tf("phone.backend.contacts.cannotSync", &[("error", other)]),
    }
}

/// False once the link is gone for good.
async fn next_link_event(events: &mut broadcast::Receiver<LinkEvent>) -> bool {
    loop {
        match events.recv().await {
            Ok(LinkEvent::Active { .. } | LinkEvent::Up { .. } | LinkEvent::Availability { .. }) => return true,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => return false,
        }
    }
}

pub(crate) async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut h = [0u8; HEADER_LEN];
    match r.read_exact(&mut h).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let hd = wire::Header::parse(&h)?;
    let mut body = vec![0; hd.len];
    r.read_exact(&mut body).await?;
    Ok(Some((hd.ty, wire::unpack(hd.flags, body)?)))
}

fn json<T: serde::de::DeserializeOwned>(b: &[u8]) -> io::Result<T> {
    serde_json::from_slice(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn hello(t: u8, token: Token) -> Vec<u8> {
    wire::encode_json(t, &Hello { v: VERSION, token })
}

fn phone_error(store: &Store, b: &[u8]) {
    let e: PhoneError = json(b).unwrap_or(PhoneError { code: "failed".into(), msg: String::new() });
    let message = match e.code.as_str() {
        "off" => i18n::t("phone.backend.contacts.off").to_string(),
        "denied" => i18n::t("phone.backend.contacts.denied").to_string(),
        _ if e.msg.is_empty() => i18n::t("phone.backend.contacts.readFailed").to_string(),
        _ => i18n::tf("phone.backend.contacts.readFailedWhy", &[("error", &e.msg)]),
    };
    store.update_state(|s| {
        s.phase = Phase::Error;
        s.message = Some(message);
    });
}

/// Serves one list channel until it ends: (the phone reported an error, a resync was asked for).
async fn list_session(store: &Arc<Store>, mut ch: Channel, log: &Log) -> (bool, bool) {
    let transport = ch.transport.kind.as_str().to_string();
    store.set_state(SyncState { phase: Phase::Syncing, transport: Some(transport.clone()), ..Default::default() });
    if ch.write_all(&hello(ty::HELLO, store.token())).await.is_err() {
        return (false, false);
    }
    let mut photos: Option<tokio::task::JoinHandle<()>> = None;
    let mut failed = false;
    let mut resync = false;
    let end = loop {
        let frame = tokio::select! {
            f = read_frame(&mut ch) => f,
            _ = store.resync_requested() => {
                resync = true;
                break None;
            }
        };
        let (t, body) = match frame {
            Ok(Some(f)) => f,
            Ok(None) => break None,
            Err(e) => break Some(e),
        };
        let r: io::Result<()> = (|| {
            match t {
                ty::BEGIN => {
                    let b: Begin = json(&body)?;
                    failed = false;
                    store.begin_list(b.full);
                    store.update_state(|s| s.phase = Phase::Syncing);
                }
                ty::RECORDS => store.upsert(json::<Vec<Record>>(&body)?),
                ty::DELETED => store.delete(json::<Vec<String>>(&body)?),
                ty::SYNCED => {
                    store.end_list(json(&body)?);
                    store.update_state(|s| {
                        s.phase = Phase::Live;
                        s.message = None;
                    });
                }
                ty::ERROR => {
                    failed = true;
                    phone_error(store, &body);
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(e) = r {
            break Some(e);
        }
        if t == ty::SYNCED && photos.is_none() {
            let (s, l) = (store.clone(), log.clone());
            photos = Some(tokio::spawn(async move { photo_session(s, l).await }));
        }
    };
    if let Some(e) = end {
        log(&format!("contacts: list channel failed ({e})"));
    }
    if let Some(p) = photos {
        p.abort();
    }
    (failed, resync)
}

async fn photo_session(store: Arc<Store>, log: Log) {
    let mut ch = match Link::global().open_async(SERVICE, Priority::Bulk).await {
        Ok(ch) => ch,
        Err(e) => {
            log(&format!("contacts: thumbnails: {e}"));
            return;
        }
    };
    if ch.write_all(&hello(ty::PHOTOS, store.photo_token())).await.is_err() {
        return;
    }
    let mut changed = Vec::new();
    loop {
        let (t, body) = match read_frame(&mut ch).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                log(&format!("contacts: thumbnail channel failed ({e})"));
                break;
            }
        };
        match t {
            ty::BEGIN => {
                let Ok(b) = json::<Begin>(&body) else { break };
                store.begin_photos(b.full);
                store.update_state(|s| s.photos_pending = true);
            }
            ty::PHOTO => {
                let Ok(p) = Photo::parse(&body) else { break };
                let id = p.id.clone();
                if store.put_photo(p) {
                    changed.push(id);
                }
                if changed.len() >= PHOTO_BATCH {
                    store.photos_changed(std::mem::take(&mut changed));
                }
            }
            ty::SYNCED => {
                store.photos_changed(std::mem::take(&mut changed));
                let Ok(tok) = json::<Token>(&body) else { break };
                store.end_photos(tok);
                store.update_state(|s| s.photos_pending = false);
            }
            _ => {}
        }
    }
    store.photos_changed(changed);
    store.update_state(|s| s.photos_pending = false);
}
