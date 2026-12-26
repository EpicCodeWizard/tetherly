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

/// The name the phone's own cards (favorites, then recents) give a number, read from the cached
/// book in place: the call event's fallback when the app's contacts do not know the number.
/// First card wins, as in [`index::Index::build`].
pub fn name_for_number(number: &str) -> Option<String> {
    let k = index::number_key(number)?;
    if BOOK.read().unwrap_or_else(|e| e.into_inner()).is_none() {
        let _ = book();
    }
    let g = BOOK.read().unwrap_or_else(|e| e.into_inner());
    let b = g.as_ref()?;
    b.favorites
        .iter()
        .chain(b.history.iter())
        .filter(|c| !c.name.is_empty())
        .find(|c| c.tels.iter().any(|t| index::number_key(&t.number).as_deref() == Some(k.as_str())))
        .map(|c| c.name.clone())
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

/// Why opening the RFCOMM channel failed: the phone never saw a PBAP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
    /// `connect` (or `socket`) failed with this WSA error.
    Wsa(i32),
    /// No answer within this many seconds; the socket was closed.
    TimedOut(u64),
    /// Another RFCOMM connect to the phone (HFP or PBAP) held the turn the whole time.
    Busy,
    /// Winsock or a thread could not start.
    Setup(String),
}

/// `WSAENOBUFS`: Microsoft documents it for a Bluetooth `connect` as "unrecoverable out-of-memory
/// error". After a burst of short sessions the phone answered every connect with it, across
/// Tetherly restarts and a re-pair, while paging still worked (0.4 to 3.9 s per try): the
/// phone's L2CAP "no resources" refusal (result 0x0004), not this PC running out. Only spacing
/// the connects out lets it recover (`bluetooth::hfp::builtin::btsock::BURST_MAX`).
pub const WSAENOBUFS: i32 = 10055;

impl ConnectError {
    pub fn wsa(&self) -> Option<i32> {
        match self {
            ConnectError::Wsa(e) => Some(*e),
            _ => None,
        }
    }

    /// For logs and the error text.
    pub fn text(&self) -> String {
        match self {
            ConnectError::Wsa(e) => format!("RFCOMM connect failed (WSA {e})"),
            ConnectError::TimedOut(s) => format!("RFCOMM connect timed out after {s} s"),
            ConnectError::Busy => "another Bluetooth connect to the iPhone is still running".into(),
            ConnectError::Setup(e) => e.clone(),
        }
    }
}

/// What kind of failure a pull was. Only `Refused` is an answer about the grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The phone refused the OBEX session (Forbidden or Unauthorized): Sync Contacts is off, or
    /// iOS's own question is still up.
    Refused,
    /// The phone's PBAP server serves another client (0xD3).
    Busy,
    /// The PC could not open the RFCOMM channel: a socket error or a connect timeout.
    Unreachable(ConnectError),
    /// The channel opened, then the OBEX session failed (a timeout, the phone closing it). iOS may
    /// be holding the session while its question is up.
    Session,
    /// No paired iPhone record on this PC.
    NoPhone,
    /// Anything else (an unexpected OBEX code).
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullError {
    pub kind: Failure,
    /// User-facing text (en.json).
    pub text: String,
}

impl PullError {
    fn new(kind: Failure, text: impl Into<String>) -> Self {
        PullError { kind, text: text.into() }
    }
}

impl std::fmt::Display for PullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<PullError> for String {
    fn from(e: PullError) -> String {
        e.text
    }
}

/// The failure an OBEX response code means. None: OK.
pub fn obex_failure(code: u8) -> Option<Failure> {
    match code {
        obex::OK => None,
        0xC3 | 0xC1 => Some(Failure::Refused),
        0xD3 => Some(Failure::Busy),
        _ => Some(Failure::Other),
    }
}

/// Pulls from the phone, updates the cache and returns the new book. A failed connect is not
/// tried again here: the caller's pace spaces the next one out. (Dropping the classic link on
/// WSAENOBUFS and connecting again never helped: the link was already down both times on 25 Dec,
/// and the phone refused the extra connect too.)
#[cfg(all(windows, feature = "builtin"))]
pub fn pull(which: Which) -> Result<Book, PullError> {
    use std::time::Duration;

    use obex::{app, name, typ, Client, Hdr, OK};

    let _g = PULLING.lock().unwrap_or_else(|e| e.into_inner());
    let (addr, _) = bluetooth::hfp::builtin::btsock::iphone_bt_address()
        .map_err(|e| PullError::new(Failure::Other, e))?
        .ok_or_else(|| PullError::new(Failure::NoPhone, i18n::t("phone.backend.noPairedIphone")))?;
    let s = sock::BtSock::connect(addr, sock::PSE, Duration::from_secs(20)).map_err(|e| {
        let text = i18n::tf("phone.backend.contactsUnreachable", &[("error", &e.text())]);
        PullError::new(Failure::Unreachable(e), text)
    })?;
    let session = |e: String| PullError::new(Failure::Session, e);
    let mut c = Client::new(Box::new(s), 0xFFFF);
    let target = || Hdr::Bytes(obex::hi::TARGET, obex::PBAP_TARGET.to_vec());
    let mut r = c.connect(vec![target(), app(&[(0x10, 0x0000_03FFu32.to_be_bytes().to_vec())])], Duration::from_secs(20)).map_err(session)?;
    if r.code == 0xC0 {
        r = c.connect(vec![target()], Duration::from_secs(20)).map_err(session)?;
    }
    if r.code != OK {
        // which refusal it was (Forbidden or Unauthorized): the user-facing text merges them
        bluetooth::btlog::log(serde_json::json!({ "svc": "pbap", "refused": obex::code_text(r.code), "at": "connect" }));
    }
    match obex_failure(r.code) {
        None => {}
        Some(Failure::Refused) => return Err(PullError::new(Failure::Refused, i18n::t("phone.backend.syncContactsOff"))),
        Some(Failure::Busy) => return Err(PullError::new(Failure::Busy, i18n::t("phone.backend.contactsBusy"))),
        Some(k) => return Err(PullError::new(k, i18n::tf("phone.backend.contactsRefused", &[("code", &obex::code_text(r.code))]))),
    }
    let mut fetch = |object: &str| -> Result<Vec<Card>, PullError> {
        let g = c
            .get(
                vec![name(object), typ("x-bt/phonebook"), app(&[(0x06, PROPS.to_vec()), (0x07, vec![1]), (0x04, vec![0xFF, 0xFF]), (0x05, vec![0, 0])])],
                Duration::from_secs(30),
                Duration::from_secs(120),
            )
            .map_err(session)?;
        if g.code != OK {
            bluetooth::btlog::log(serde_json::json!({ "svc": "pbap", "refused": obex::code_text(g.code), "at": object }));
        }
        match g.code {
            OK => Ok(vcard::parse(&String::from_utf8_lossy(&g.body))),
            // no favorites object on this phone
            0xC4 => Ok(Vec::new()),
            0xC3 => Err(PullError::new(Failure::Refused, i18n::t("phone.backend.syncContactsOff"))),
            other => Err(PullError::new(Failure::Other, format!("{object}: {}", obex::code_text(other)))),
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
pub fn pull(_which: Which) -> Result<Book, PullError> {
    let _g = PULLING.lock();
    Err(PullError::new(Failure::Other, i18n::t("phone.backend.pbapNeedsBuiltin")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phones_cards_name_a_caller_in_any_format() {
        let tel = |n: &str| Tel { label: "mobile".into(), number: n.into() };
        *BOOK.write().unwrap() = Some(Book {
            favorites: vec![Card { name: "Gus Hale".into(), tels: vec![tel("+1 (917) 555-0142")], ..Default::default() }],
            history: vec![
                Card { name: String::new(), tels: vec![tel("+19175550199")], ..Default::default() },
                Card { name: "Hal Fox".into(), tels: vec![tel("917-555-0199")], ..Default::default() },
            ],
            ..Default::default()
        });
        assert_eq!(name_for_number("9175550142").as_deref(), Some("Gus Hale"));
        assert_eq!(name_for_number("+1 917 555 0142").as_deref(), Some("Gus Hale"));
        assert_eq!(name_for_number("(917) 555-0199").as_deref(), Some("Hal Fox"), "a nameless card is skipped");
        assert_eq!(name_for_number("9175550100"), None);
        assert_eq!(name_for_number(""), None);
    }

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

    #[test]
    fn obex_codes_classify() {
        assert_eq!(obex_failure(obex::OK), None);
        // Forbidden and Unauthorized: the only answers about the grant
        assert_eq!(obex_failure(0xC3), Some(Failure::Refused));
        assert_eq!(obex_failure(0xC1), Some(Failure::Refused));
        assert_eq!(obex_failure(0xD3), Some(Failure::Busy));
        assert_eq!(obex_failure(0xC4), Some(Failure::Other));
    }

    #[test]
    fn connect_errors_keep_their_code() {
        assert_eq!(ConnectError::Wsa(WSAENOBUFS).wsa(), Some(10055));
        assert_eq!(ConnectError::Wsa(10055).text(), "RFCOMM connect failed (WSA 10055)");
        assert_eq!(ConnectError::TimedOut(20).wsa(), None);
        assert!(ConnectError::TimedOut(20).text().contains("20 s"));
        assert_eq!(ConnectError::Busy.wsa(), None);
        let e: String = PullError::new(Failure::Unreachable(ConnectError::Wsa(10060)), "x").into();
        assert_eq!(e, "x");
    }
}
