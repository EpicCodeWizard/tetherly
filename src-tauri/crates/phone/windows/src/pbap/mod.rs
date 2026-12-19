//! PBAP 1.2 client (PCE) over OBEX on RFCOMM: favorites (`telecom/fav.vcf`) and the combined call
//! history (`telecom/cch.vcf`) from the phone, cached in `%LOCALAPPDATA%\Tetherly\phone\pbap.json`
//! so the lists show at once. Needs Sync Contacts on for this PC in the iPhone's Bluetooth
//! settings. Every pull is blocking: run it off the UI thread.

pub mod index;
pub mod obex;
#[cfg(all(windows, feature = "builtin"))]
mod sock;
pub mod vcard;

use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

pub use vcard::{CallKind, Card, Tel};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Book {
    #[serde(default)]
    pub favorites: Vec<Card>,
    #[serde(default)]
    pub history: Vec<Card>,
    /// Unix seconds of the last good pull of each.
    #[serde(default)]
    pub favorites_at: Option<u64>,
    #[serde(default)]
    pub history_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Favorites,
    History,
    Both,
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("phone")
}

fn path() -> PathBuf {
    dir().join("pbap.json")
}

static BOOK: RwLock<Option<Book>> = RwLock::new(None);

/// The cached book (read from disk on first use).
pub fn book() -> Book {
    if let Some(b) = BOOK.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return b.clone();
    }
    let b: Book = std::fs::read(path()).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    *BOOK.write().unwrap_or_else(|e| e.into_inner()) = Some(b.clone());
    b
}

fn store(b: &Book) {
    *BOOK.write().unwrap_or_else(|e| e.into_inner()) = Some(b.clone());
    let p = path();
    let _ = std::fs::create_dir_all(dir());
    let tmp = p.with_extension("json.tmp");
    if let Ok(j) = serde_json::to_vec(b) {
        if std::fs::write(&tmp, j).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// The phone was removed from this PC: favorites and call history go, here and on disk.
pub fn forget() {
    let _turn = PULLING.lock().unwrap_or_else(|e| e.into_inner());
    *BOOK.write().unwrap_or_else(|e| e.into_inner()) = Some(Book::default());
    let _ = std::fs::remove_file(path());
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One pull at a time: the phone serves one PBAP session.
static PULLING: Mutex<()> = Mutex::new(());

/// PropertySelector: VERSION FN N TEL X-IRMC-CALL-DATETIME (no photos: those come from the app).
const PROPS: [u8; 8] = [0, 0, 0, 0, 0x10, 0, 0, 0x87];

/// Pulls from the phone, updates the cache and returns the new book.
#[cfg(all(windows, feature = "builtin"))]
pub fn pull(which: Which) -> Result<Book, String> {
    use std::time::Duration;

    use obex::{app, name, typ, Client, Hdr, OK};

    let _g = PULLING.lock().unwrap_or_else(|e| e.into_inner());
    let (addr, _) = bluetooth::hfp::builtin::btsock::iphone_bt_address()?.ok_or(i18n::t("phone.backend.noPairedIphone"))?;
    let s = sock::BtSock::connect(addr, sock::PSE, Duration::from_secs(20)).map_err(|e| i18n::tf("phone.backend.contactsUnreachable", &[("error", &e)]))?;
    let mut c = Client::new(Box::new(s), 0xFFFF);
    let target = || Hdr::Bytes(obex::hi::TARGET, obex::PBAP_TARGET.to_vec());
    let mut r = c.connect(vec![target(), app(&[(0x10, 0x0000_03FFu32.to_be_bytes().to_vec())])], Duration::from_secs(20))?;
    if r.code == 0xC0 {
        r = c.connect(vec![target()], Duration::from_secs(20))?;
    }
    match r.code {
        OK => {}
        0xC3 | 0xC1 => return Err(i18n::t("phone.backend.syncContactsOff").into()),
        0xD3 => return Err(i18n::t("phone.backend.contactsBusy").into()),
        other => return Err(i18n::tf("phone.backend.contactsRefused", &[("code", &obex::code_text(other))])),
    }
    let mut fetch = |object: &str| -> Result<Vec<Card>, String> {
        let g = c.get(
            vec![name(object), typ("x-bt/phonebook"), app(&[(0x06, PROPS.to_vec()), (0x07, vec![1]), (0x04, vec![0xFF, 0xFF]), (0x05, vec![0, 0])])],
            Duration::from_secs(30),
            Duration::from_secs(120),
        )?;
        match g.code {
            OK => Ok(vcard::parse(&String::from_utf8_lossy(&g.body))),
            // no favorites object on this phone
            0xC4 => Ok(Vec::new()),
            0xC3 => Err(i18n::t("phone.backend.syncContactsOff").into()),
            other => Err(format!("{object}: {}", obex::code_text(other))),
        }
    };
    let mut b = book();
    let mut err = None;
    if which != Which::History {
        match fetch("telecom/fav.vcf") {
            Ok(v) => {
                b.favorites = v;
                b.favorites_at = Some(now());
            }
            Err(e) => err = Some(e),
        }
    }
    if which != Which::Favorites {
        match fetch("telecom/cch.vcf") {
            Ok(v) => {
                b.history = v;
                b.history_at = Some(now());
            }
            Err(e) => err = err.or(Some(e)),
        }
    }
    c.disconnect();
    drop(c);
    store(&b);
    // a partial pull is still cached; the caller reads `book()` either way
    match err {
        Some(e) => Err(e),
        None => Ok(b),
    }
}

#[cfg(not(all(windows, feature = "builtin")))]
pub fn pull(_which: Which) -> Result<Book, String> {
    let _g = PULLING.lock();
    Err(i18n::t("phone.backend.pbapNeedsBuiltin").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_round_trips() {
        let b = Book {
            favorites: vec![Card { name: "A".into(), tels: vec![Tel { label: "mobile".into(), number: "1".into() }], ..Default::default() }],
            history: vec![Card { call: Some(CallKind::Missed), at: Some("2026-01-01T00:00:00".into()), ..Default::default() }],
            favorites_at: Some(1),
            history_at: None,
        };
        let j = serde_json::to_string(&b).unwrap();
        let back: Book = serde_json::from_str(&j).unwrap();
        assert_eq!(back.favorites, b.favorites);
        assert_eq!(back.history, b.history);
        assert_eq!(serde_json::from_str::<Book>("{}").unwrap().history.len(), 0);
    }
}
