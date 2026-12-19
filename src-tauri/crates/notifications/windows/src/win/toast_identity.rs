//! The AUMID a mirrored notification is posted under. The toast header's name
//! and icon come from the AUMID registration, not from the toast: a known app
//! gets `AncsBridge.App.v4.<bundle>` (or `.tile` while it has no icon), anything else the
//! generic identity.

use crate::model::NotificationRecord;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub display_name: String,
    /// Absolute path, empty when there is none.
    pub icon_uri: String,
    /// `icon_uri` is the letter tile, waiting for the real icon.
    #[serde(default)]
    pub placeholder: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Generic,
    /// `placeholder`: its icon is the letter tile.
    App {
        aumid: String,
        placeholder: bool,
    },
}

pub type Writer = Arc<dyn Fn(&str, &Registration) -> Result<(), String> + Send + Sync>;
pub type TileMaker = Arc<dyn Fn(char) -> Option<String> + Send + Sync>;
pub type Exists = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type Reader = Arc<dyn Fn(&str) -> Option<Registration> + Send + Sync>;

/// Shared by every Toaster of a run and by the icon fetch threads.
#[derive(Clone)]
pub struct Identities {
    inner: Arc<Inner>,
}

struct Inner {
    done: Mutex<HashMap<String, Registration>>,
    /// AUMIDs whose remembered icon was checked this run. Locked after `done`.
    checked: Mutex<std::collections::HashSet<String>>,
    path: Option<PathBuf>,
    write: Writer,
    tile: TileMaker,
    exists: Exists,
    _read: Reader,
    /// Last generation saved, so an older snapshot never overwrites a newer one.
    saved: Mutex<u64>,
    generation: std::sync::atomic::AtomicU64,
}

pub fn default_path() -> Option<PathBuf> {
    crate::app_names::default_path().map(|p| p.with_file_name("toast-identities.json"))
}

/// Capped under the 128-char AUMID limit. Windows binds a header icon to an AUMID
/// at its first toast and never re-reads `IconUri`, so this identity is only ever
/// shown with the app's real icon; bump `vN` whenever icons change in a way the
/// shell would not pick up (v3 had apps stuck on a blank).
pub fn tile_aumid(app_id: &str) -> String {
    format!("{}.tile", app_aumid(app_id))
}

pub fn app_aumid(app_id: &str) -> String {
    if app_id.is_empty() {
        return super::AUMID.to_string();
    }
    let sanitized: String = app_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut aumid = format!("AncsBridge.App.v4.{sanitized}");
    aumid.truncate(114);
    aumid
}

/// A name that is only the bundle id means the phone gave none.
pub fn known_name(rec: &NotificationRecord) -> Option<&str> {
    let n = rec.app_name.as_str();
    (!n.is_empty() && n != rec.app_id && !rec.app_id.is_empty()).then_some(n)
}

pub fn header_name(rec: &NotificationRecord) -> String {
    known_name(rec)
        .unwrap_or(super::AUMID_DISPLAY_NAME)
        .to_string()
}

pub fn placeholder_letter(name: &str) -> char {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('#')
}

impl Identities {
    /// `path` `None`: the record is kept in memory only.
    pub fn new(path: Option<PathBuf>) -> Self {
        let tiles = crate::app_names::default_path()
            .map(|p| p.with_file_name("tiles"))
            .unwrap_or_else(|| std::env::temp_dir().join("ancs-bridge-tiles"));
        // drawing a tile costs a few ms; do the common ones off the toast path
        let warm = tiles.clone();
        let _ = std::thread::Builder::new()
            .name("ancs-tiles".into())
            .spawn(move || {
                for c in ('A'..='Z').chain('0'..='9') {
                    let _ = letter_tile(&warm, c);
                }
            });
        let memo: Mutex<HashMap<char, String>> = Mutex::new(HashMap::new());
        Self::with(
            path,
            Arc::new(|aumid: &str, r: &Registration| {
                let icon = (!r.icon_uri.is_empty()).then_some(r.icon_uri.as_str());
                crate::win::registry::register_aumid_full(aumid, &r.display_name, icon)
                    .map_err(|e| e.to_string())
            }),
            Arc::new(move |c| {
                if let Some(p) = memo.lock().unwrap().get(&c) {
                    return Some(p.clone());
                }
                match letter_tile(&tiles, c) {
                    Ok(p) => {
                        memo.lock().unwrap().insert(c, p.clone());
                        Some(p)
                    }
                    Err(e) => {
                        tracing::debug!("letter tile failed: {e}");
                        None
                    }
                }
            }),
            Arc::new(|p| Path::new(p).is_file()),
            Arc::new(|aumid| {
                use crate::win::registry::read_aumid_value;
                let display_name = read_aumid_value(aumid, "DisplayName")?;
                let icon_uri = read_aumid_value(aumid, "IconUri")?;
                let is_tile = Path::new(&icon_uri)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("letter-"));
                (!display_name.is_empty() && Path::new(&icon_uri).is_file()).then_some(
                    Registration {
                        display_name,
                        icon_uri,
                        placeholder: is_tile,
                    },
                )
            }),
        )
    }

    pub fn with(
        path: Option<PathBuf>,
        write: Writer,
        tile: TileMaker,
        exists: Exists,
        read: Reader,
    ) -> Self {
        let done = path.as_deref().map(load).unwrap_or_default();
        Identities {
            inner: Arc::new(Inner {
                done: Mutex::new(done),
                checked: Mutex::new(std::collections::HashSet::new()),
                path,
                write,
                tile,
                exists,
                _read: read,
                saved: Mutex::new(0),
                generation: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    /// Registers first when the app is new or its name or icon changed. `icon`
    /// may not exist on disk yet.
    pub fn choose(&self, app_id: &str, name: Option<&str>, icon: Option<&str>) -> Choice {
        let name = match name {
            Some(n) if !n.is_empty() && !app_id.is_empty() => n,
            _ => return Choice::Generic,
        };
        let aumid = app_aumid(app_id);
        let mut done = self.inner.done.lock().unwrap();
        if self.inner.checked.lock().unwrap().insert(aumid.clone()) {
            // a remembered icon no longer on disk would draw a blank header
            let gone = done
                .get(&aumid)
                .is_some_and(|r| r.icon_uri.is_empty() || !(self.inner.exists)(&r.icon_uri));
            if gone {
                done.remove(&aumid);
            }
        }
        let prev = done.get(&aumid).filter(|r| !r.placeholder);
        let real = icon
            .filter(|p| prev.is_some_and(|r| r.icon_uri == *p) || (self.inner.exists)(p))
            .or_else(|| prev.map(|r| r.icon_uri.as_str()));
        if let Some(p) = real {
            let want = Registration {
                display_name: name.to_string(),
                icon_uri: p.to_string(),
                placeholder: false,
            };
            return match self.register(&mut done, &aumid, want) {
                true => Choice::App {
                    aumid,
                    placeholder: false,
                },
                false => Choice::Generic,
            };
        }
        // no real icon: a separate identity carries the letter tile, so the real one is
        // never first seen without its icon
        let tile = tile_aumid(app_id);
        let want = Registration {
            display_name: name.to_string(),
            icon_uri: (self.inner.tile)(placeholder_letter(name)).unwrap_or_default(),
            placeholder: true,
        };
        match self.register(&mut done, &tile, want) {
            true => Choice::App {
                aumid: tile,
                placeholder: true,
            },
            false => Choice::Generic,
        }
    }

    /// Writes `want` under `aumid` unless it is already registered so.
    fn register(
        &self,
        done: &mut HashMap<String, Registration>,
        aumid: &str,
        want: Registration,
    ) -> bool {
        if done.get(aumid) == Some(&want) {
            return true;
        }
        match (self.inner.write)(aumid, &want) {
            Ok(()) => {
                done.insert(aumid.to_string(), want);
                self.save_later(done);
                true
            }
            Err(e) => {
                tracing::debug!(aumid = %aumid, "per-app AUMID registration failed, using the generic one: {e}");
                false
            }
        }
    }

    /// The real icon for `app_id` landed: register the app's real identity with it,
    /// so its next toast moves off the tile. True when a registration was written.
    pub fn icon_ready(&self, app_id: &str, icon: Option<&str>) -> bool {
        let Some(icon) = icon.filter(|p| !p.is_empty()) else {
            return false;
        };
        let mut done = self.inner.done.lock().unwrap();
        let Some(name) = done
            .get(&tile_aumid(app_id))
            .map(|r| r.display_name.clone())
        else {
            return false;
        };
        let aumid = app_aumid(app_id);
        let want = Registration {
            display_name: name,
            icon_uri: icon.to_string(),
            placeholder: false,
        };
        if done.get(&aumid) == Some(&want) {
            return false;
        }
        self.register(&mut done, &aumid, want)
    }

    /// Every per-app AUMID registered so far (real and tile).
    pub fn known_aumids(&self) -> Vec<String> {
        self.inner.done.lock().unwrap().keys().cloned().collect()
    }

    #[cfg(test)]
    pub fn registration(&self, app_id: &str) -> Option<Registration> {
        self.inner
            .done
            .lock()
            .unwrap()
            .get(&app_aumid(app_id))
            .cloned()
    }

    fn save_later(&self, done: &HashMap<String, Registration>) {
        let Some(path) = self.inner.path.clone() else {
            return;
        };
        let generation = self
            .inner
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let snapshot = done.clone();
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new()
            .name("ancs-identities".into())
            .spawn(move || {
                let mut saved = inner.saved.lock().unwrap();
                if *saved >= generation {
                    return;
                }
                match save(&path, &snapshot) {
                    Ok(()) => *saved = generation,
                    Err(e) => tracing::debug!("could not save toast identities: {e}"),
                }
            });
        if let Err(e) = spawned {
            tracing::debug!("could not save toast identities: {e}");
        }
    }

    #[cfg(test)]
    fn wait_saved(&self) {
        let want = self
            .inner
            .generation
            .load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..500 {
            if *self.inner.saved.lock().unwrap() >= want {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("save did not finish");
    }
}

fn load(path: &Path) -> HashMap<String, Registration> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<HashMap<String, Registration>>(&t).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, r)| !k.is_empty() && !r.display_name.is_empty())
        .collect()
}

fn save(path: &Path, done: &HashMap<String, Registration>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let sorted: std::collections::BTreeMap<_, _> = done.iter().collect();
    let text = serde_json::to_string_pretty(&sorted).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

const TILE_PX: i32 = 96;
/// Readable under a white letter on light and dark backgrounds.
const TILE_BG: u32 = 0x6B6B6B;

/// `<dir>\letter-<codepoint>.png`, drawn once and reused. Keep tiles on other
/// paths than real icons: the shell notices an icon change by path.
pub fn letter_tile(dir: &Path, letter: char) -> Result<String, String> {
    let out = dir.join(format!("letter-{:04x}.png", letter as u32));
    if out.is_file() {
        return Ok(out.to_string_lossy().into_owned());
    }
    let mut img = draw_letter(letter)?;
    crate::icons::apply_rounded_mask(&mut img, 18);
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // write then rename: the shell may read the icon as soon as it exists
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        "letter-{:04x}.{}.{}.tmp",
        letter as u32,
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    img.save_with_format(&tmp, image::ImageFormat::Png)
        .map_err(|e| format!("encode: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &out) {
        let _ = std::fs::remove_file(&tmp);
        if !out.is_file() {
            return Err(format!("rename: {e}"));
        }
    }
    Ok(out.to_string_lossy().into_owned())
}

fn draw_letter(letter: char) -> Result<image::RgbaImage, String> {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::*;
    let s = TILE_PX;
    // SAFETY: memory DC and DIB section we own; `bits` holds s*s u32, flushed before reading.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: s,
                biHeight: -s,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) if !bits.is_null() => b,
            _ => {
                let _ = DeleteDC(dc);
                return Err("CreateDIBSection failed".into());
            }
        };
        let old_bmp = SelectObject(dc, bmp.into());
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (s * s) as usize);
        px.fill(TILE_BG);
        let font = CreateFontW(
            -(s * 56 / 100),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        let mut text: Vec<u16> = letter.to_string().encode_utf16().collect();
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: s,
            bottom: s,
        };
        DrawTextW(
            dc,
            &mut text,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let _ = GdiFlush();
        let mut img = image::RgbaImage::new(s as u32, s as u32);
        for (i, p) in img.pixels_mut().enumerate() {
            let v = px[i];
            *p = image::Rgba([(v >> 16) as u8, (v >> 8) as u8, v as u8, 255]);
        }
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(font.into());
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        Ok(img)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Log = Arc<Mutex<Vec<(String, Registration)>>>;

    fn fake(path: Option<PathBuf>, on_disk: &'static [&'static str]) -> (Identities, Log) {
        fake_in_registry(path, on_disk, None)
    }

    fn fake_in_registry(
        path: Option<PathBuf>,
        on_disk: &'static [&'static str],
        existing: Option<Registration>,
    ) -> (Identities, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let ids = Identities::with(
            path,
            Arc::new(move |a: &str, r: &Registration| {
                l.lock().unwrap().push((a.to_string(), r.clone()));
                Ok(())
            }),
            Arc::new(|c| Some(format!("C:/tiles/letter-{:04x}.png", c as u32))),
            Arc::new(move |p| on_disk.contains(&p)),
            Arc::new(move |_| existing.clone()),
        );
        (ids, log)
    }

    const GMAIL: &str = "com.google.Gmail";
    const GMAIL_ICON: &str = "C:/icons/com_google_gmail.r18.png";

    #[test]
    fn name_known_icon_unknown_gives_the_app_identity_with_a_tile() {
        let (ids, log) = fake(None, &[]);
        let c = ids.choose(GMAIL, Some("Gmail"), None);
        assert_eq!(
            c,
            Choice::App {
                aumid: "AncsBridge.App.v4.com.google.Gmail.tile".into(),
                placeholder: true
            }
        );
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, "AncsBridge.App.v4.com.google.Gmail.tile");
        assert_eq!(log[0].1.display_name, "Gmail");
        assert_eq!(log[0].1.icon_uri, "C:/tiles/letter-0047.png");
        assert!(log[0].1.placeholder);
    }

    #[test]
    fn name_unknown_gives_the_generic_identity_and_writes_nothing() {
        let (ids, log) = fake(None, &[GMAIL_ICON]);
        assert_eq!(ids.choose(GMAIL, None, Some(GMAIL_ICON)), Choice::Generic);
        assert_eq!(ids.choose(GMAIL, Some(""), None), Choice::Generic);
        assert_eq!(ids.choose("", Some("Gmail"), None), Choice::Generic);
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn icon_landing_later_updates_the_registration_once() {
        let (ids, log) = fake(None, &[GMAIL_ICON]);
        ids.choose(GMAIL, Some("Gmail"), None);
        assert!(ids.icon_ready(GMAIL, Some(GMAIL_ICON)));
        assert!(!ids.icon_ready(GMAIL, Some(GMAIL_ICON)));
        assert!(!ids.icon_ready(GMAIL, None));
        {
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 2);
            assert_eq!(log[1].1.display_name, "Gmail");
            assert_eq!(log[1].1.icon_uri, GMAIL_ICON);
            assert!(!log[1].1.placeholder);
        }
        assert_eq!(
            ids.choose(GMAIL, Some("Gmail"), Some(GMAIL_ICON)),
            Choice::App {
                aumid: app_aumid(GMAIL),
                placeholder: false
            }
        );
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[test]
    fn icon_for_an_app_never_registered_is_ignored() {
        let (ids, log) = fake(None, &[GMAIL_ICON]);
        assert!(!ids.icon_ready(GMAIL, Some(GMAIL_ICON)));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn known_app_costs_no_write_and_no_file_check() {
        let checks = Arc::new(AtomicUsize::new(0));
        let c2 = checks.clone();
        let writes = Arc::new(AtomicUsize::new(0));
        let w2 = writes.clone();
        let ids = Identities::with(
            None,
            Arc::new(move |_: &str, _: &Registration| {
                w2.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }),
            Arc::new(|_| None),
            Arc::new(move |_| {
                c2.fetch_add(1, Ordering::Relaxed);
                true
            }),
            Arc::new(|_| None),
        );
        ids.choose(GMAIL, Some("Gmail"), Some(GMAIL_ICON));
        assert_eq!(
            (
                writes.load(Ordering::Relaxed),
                checks.load(Ordering::Relaxed)
            ),
            (1, 1)
        );
        for _ in 0..3 {
            ids.choose(GMAIL, Some("Gmail"), Some(GMAIL_ICON));
            ids.choose(GMAIL, Some("Gmail"), None);
        }
        assert_eq!(
            (
                writes.load(Ordering::Relaxed),
                checks.load(Ordering::Relaxed)
            ),
            (1, 1)
        );
        ids.choose(GMAIL, Some("Gmail 2"), None);
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        let r = ids.registration(GMAIL).unwrap();
        assert_eq!(
            (r.display_name.as_str(), r.icon_uri.as_str()),
            ("Gmail 2", GMAIL_ICON)
        );
    }

    #[test]
    fn real_identity_is_never_first_seen_without_its_icon() {
        let (ids, log) = fake(None, &[GMAIL_ICON]);
        assert_eq!(
            ids.choose(GMAIL, Some("Gmail"), None),
            Choice::App {
                aumid: tile_aumid(GMAIL),
                placeholder: true
            }
        );
        // the real identity is registered with the icon before any toast uses it
        assert!(ids.icon_ready(GMAIL, Some(GMAIL_ICON)));
        assert!(log
            .lock()
            .unwrap()
            .iter()
            .all(|(a, r)| a != &app_aumid(GMAIL) || r.icon_uri == GMAIL_ICON));
        assert_eq!(
            ids.choose(GMAIL, Some("Gmail"), None),
            Choice::App {
                aumid: app_aumid(GMAIL),
                placeholder: false
            }
        );
    }

    #[test]
    fn icon_path_that_is_not_on_disk_gets_the_tile() {
        let (ids, _) = fake(None, &[]);
        assert_eq!(
            ids.choose(GMAIL, Some("Gmail"), Some("C:/missing.png")),
            Choice::App {
                aumid: tile_aumid(GMAIL),
                placeholder: true
            }
        );
    }

    #[test]
    fn failed_registration_falls_back_to_generic() {
        let ids = Identities::with(
            None,
            Arc::new(|_: &str, _: &Registration| Err("denied".into())),
            Arc::new(|_| None),
            Arc::new(|_| true),
            Arc::new(|_| None),
        );
        assert_eq!(ids.choose(GMAIL, Some("Gmail"), None), Choice::Generic);
        assert!(ids.registration(GMAIL).is_none());
    }

    #[test]
    fn registrations_are_remembered_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "ancs-toast-ids-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("toast-identities.json");
        let (ids, _) = fake(Some(path.clone()), &[GMAIL_ICON]);
        ids.choose(GMAIL, Some("Gmail"), None);
        ids.icon_ready(GMAIL, Some(GMAIL_ICON));
        ids.wait_saved();
        let (again, log) = fake(Some(path.clone()), &[GMAIL_ICON]);
        assert_eq!(
            again.choose(GMAIL, Some("Gmail"), Some(GMAIL_ICON)),
            Choice::App {
                aumid: app_aumid(GMAIL),
                placeholder: false
            }
        );
        assert!(log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembered_icon_that_left_the_disk_is_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "ancs-toast-ids-gone-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("toast-identities.json");
        let (ids, _) = fake(Some(path.clone()), &[GMAIL_ICON]);
        ids.choose(GMAIL, Some("Gmail"), Some(GMAIL_ICON));
        ids.wait_saved();
        let (again, log) = fake(Some(path.clone()), &[]);
        assert_eq!(
            again.choose(GMAIL, Some("Gmail"), None),
            Choice::App {
                aumid: tile_aumid(GMAIL),
                placeholder: true
            }
        );
        {
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0].1.icon_uri, "C:/tiles/letter-0047.png");
        }
        again.choose(GMAIL, Some("Gmail"), None);
        assert_eq!(log.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_and_letters() {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[0, 0, 4, 1, 1, 0, 0, 0]).unwrap();
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[crate::ancs::RawAttribute {
            id: 0,
            value: GMAIL.as_bytes().to_vec(),
        }]);
        assert_eq!(known_name(&rec), None);
        assert_eq!(header_name(&rec), "Tetherly");
        rec.app_name = "Gmail".into();
        assert_eq!(known_name(&rec), Some("Gmail"));
        assert_eq!(header_name(&rec), "Gmail");
        assert_eq!(placeholder_letter("gmail"), 'G');
        assert_eq!(placeholder_letter("  9GAG"), '9');
        assert_eq!(placeholder_letter("..."), '#');
    }

    #[test]
    fn app_aumid_sanitizes_and_prefixes() {
        assert_eq!(
            app_aumid("com.apple.MobileSMS"),
            "AncsBridge.App.v4.com.apple.MobileSMS"
        );
        assert_eq!(
            app_aumid("com.foo/bar baz"),
            "AncsBridge.App.v4.com.foo_bar_baz"
        );
        assert_eq!(app_aumid(""), super::super::AUMID);
    }

    #[test]
    fn letter_tile_is_a_rounded_grey_square() {
        let dir = std::env::temp_dir().join(format!(
            "ancs-tile-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let p = letter_tile(&dir, 'G').unwrap();
        assert!(p.ends_with("letter-0047.png"));
        let img = image::open(&p).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (TILE_PX as u32, TILE_PX as u32));
        assert_eq!(img.get_pixel(0, 0).0[3], 0, "corner is transparent");
        assert_eq!(
            img.get_pixel(4, TILE_PX as u32 / 2).0,
            [0x6B, 0x6B, 0x6B, 255]
        );
        let white = img
            .pixels()
            .filter(|p| p.0[0] > 0xF0 && p.0[3] == 255)
            .count();
        assert!(white > 50, "letter drawn: {white} white pixels");
        assert_eq!(letter_tile(&dir, 'G').unwrap(), p);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
