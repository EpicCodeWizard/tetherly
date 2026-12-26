//! The phone's library as the window sees it: payload types, one album's listing
//! loaded block by block, and the text helpers (dates, counts, sizes).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::Shared;
use gpui_kit::*;
use serde::Deserialize;
use tetherly_core::features::photos as api;

use crate::i18n::{t, tf};

// ---- payloads ----

/// One asset; `created` and `modified` are ms since the epoch.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Item {
    pub id: Arc<str>,
    pub kind: Kind,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub w: u32,
    pub h: u32,
    pub dur: Option<f64>,
    pub fav: bool,
}

impl Default for Item {
    fn default() -> Self {
        Item { id: Arc::from(""), kind: Kind::Photo, created: None, modified: None, w: 0, h: 0, dur: None, fav: false }
    }
}

impl Item {
    pub fn key(&self) -> Key {
        Key::new(&self.id, self.modified)
    }

    pub fn as_ref(&self) -> Ref {
        Ref { id: self.id.clone(), modified: self.modified }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Photo,
    Video,
    Live,
}

/// An asset a thumbnail is wanted for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Ref {
    pub id: Arc<str>,
    pub modified: Option<i64>,
}

impl Ref {
    pub fn key(&self) -> Key {
        Key::new(&self.id, self.modified)
    }
}

/// The thumbnail cache key: id and modification time (`refKey`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub id: Arc<str>,
    pub modified: i64,
}

impl Key {
    pub fn new(id: &Arc<str>, modified: Option<i64>) -> Self {
        Key { id: id.clone(), modified: modified.unwrap_or(i64::MIN) }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlbumKind {
    #[default]
    Library,
    Smart,
    User,
    Shared,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Album {
    pub id: Arc<str>,
    pub title: String,
    pub kind: AlbumKind,
    pub count: u64,
    /// the newest item; phones before wire version 2 leave it out
    pub cover: Option<Ref>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Page {
    total: usize,
    items: Vec<Item>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    #[default]
    Download,
    Upload,
    View,
}

/// `photos://progress`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Progress {
    pub job: u64,
    pub kind: JobKind,
    pub state: String,
    pub count: u64,
    pub done: u64,
    pub failed: u64,
    pub files: Option<Vec<String>>,
    pub bytes: Option<u64>,
    pub total: Option<u64>,
    pub fraction: Option<f64>,
    pub error: Option<String>,
    pub folder: Option<String>,
}

impl Progress {
    pub fn ended(&self) -> bool {
        matches!(self.state.as_str(), "finished" | "failed" | "cancelled")
    }
}

/// `photos_info`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Info {
    pub name: Option<String>,
    pub size: Option<u64>,
    pub uti: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub place: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub focal: Option<f64>,
    pub focal35: Option<f64>,
    pub aperture: Option<f64>,
    pub exposure: Option<f64>,
    pub iso: Option<f64>,
    pub ev: Option<f64>,
    pub edited: Option<bool>,
}

// ---- running core's commands ----

/// Runs a core future on core's runtime; the result comes back to whoever awaits (a `cx.spawn`).
pub fn bg<R: Send + 'static>(f: impl Future<Output = R> + Send + 'static) -> impl Future<Output = Option<R>> {
    let (tx, rx) = oneshot::channel();
    tetherly_core::rt::spawn(async move {
        let _ = tx.send(f.await);
    });
    async move { rx.await.ok() }
}

/// A command that may fail; a dropped runtime reads as an error too.
pub fn bg_try<R: Send + 'static>(f: impl Future<Output = Result<R, String>> + Send + 'static) -> impl Future<Output = Result<R, String>> {
    let r = bg(f);
    async move { r.await.unwrap_or_else(|| Err("cancelled".into())) }
}

pub async fn albums() -> Result<Vec<Album>, String> {
    let v = bg_try(api::photos_albums()).await?;
    serde_json::from_value(v).map_err(|e| e.to_string())
}

pub async fn list_first(album: Arc<str>) -> Result<Option<Ref>, String> {
    let alb = if album.is_empty() { None } else { Some(album.to_string()) };
    let v = bg_try(api::photos_list(alb, Some(0), Some(1))).await?;
    let p: Page = serde_json::from_value(v).map_err(|e| e.to_string())?;
    Ok(p.items.first().map(|i| i.as_ref()))
}

// ---- one album's listing ----

/// Listing blocks: small enough to come back fast, big enough that a long scroll is few calls.
pub const BLOCK: usize = 500;

struct Block {
    generation: u64,
    items: Vec<Item>,
}

/// One album's listing, newest first as the phone sends it, loaded block by block as the views
/// need it. A change notice bumps `generation`: blocks reload on their next use and the old ones show
/// until then.
pub struct AlbumData {
    pub album: Arc<str>,
    pub total: Option<usize>,
    pub error: SharedString,
    blocks: HashMap<usize, Block>,
    loading: HashSet<usize>,
    generation: u64,
    all: Option<Shared<Task<Result<(), String>>>>,
    pub version: u64,
}

async fn fetch(album: Arc<str>, k: usize) -> Result<Page, String> {
    let alb = if album.is_empty() { None } else { Some(album.to_string()) };
    let v = bg_try(api::photos_list(alb, Some((k * BLOCK) as u32), Some(BLOCK as u32))).await?;
    serde_json::from_value::<Page>(v).map_err(|e| e.to_string())
}

impl AlbumData {
    pub fn new(album: Arc<str>) -> Self {
        AlbumData {
            album,
            total: None,
            error: SharedString::default(),
            blocks: HashMap::new(),
            loading: HashSet::new(),
            generation: 0,
            all: None,
            version: 0,
        }
    }

    /// The item at list index `i` (0 is the newest).
    pub fn item(&self, i: usize) -> Option<&Item> {
        self.blocks.get(&(i / BLOCK)).and_then(|b| b.items.get(i % BLOCK))
    }

    fn needs(&self, k: usize) -> bool {
        self.blocks.get(&k).is_none_or(|b| b.generation < self.generation)
    }

    /// Loads the blocks covering list indices [lo, hi).
    pub fn ensure(&mut self, lo: isize, hi: isize, cx: &mut Context<Self>) {
        let Some(total) = self.total else {
            self.load(0, cx);
            return;
        };
        let a = (lo.max(0) as usize) / BLOCK;
        let b = total.div_ceil(BLOCK).min((hi.max(0) as usize).div_ceil(BLOCK));
        for k in a..b {
            if self.needs(k) {
                self.load(k, cx);
            }
        }
    }

    fn load(&mut self, k: usize, cx: &mut Context<Self>) {
        if !self.loading.insert(k) {
            return;
        }
        let generation = self.generation;
        let album = self.album.clone();
        cx.spawn(async move |this, cx| {
            let r = fetch(album, k).await;
            let _ = this.update(cx, |d, cx| d.apply(k, generation, r, cx));
        })
        .detach();
    }

    fn apply(&mut self, k: usize, generation: u64, r: Result<Page, String>, cx: &mut Context<Self>) {
        self.loading.remove(&k);
        match r {
            Ok(p) => {
                self.blocks.insert(k, Block { generation, items: p.items });
                // the total moved: blocks past the end are stale
                if self.total != Some(p.total) {
                    self.blocks.retain(|key, _| key * BLOCK < p.total);
                    self.total = Some(p.total);
                }
                self.error = SharedString::default();
            }
            Err(e) => self.error = e.into(),
        }
        self.version += 1;
        cx.notify();
    }

    /// Every block, two at a time (Years and Months need every date). One run at a time.
    pub fn load_all(&mut self, cx: &mut Context<Self>) -> Shared<Task<Result<(), String>>> {
        if let Some(t) = &self.all {
            return t.clone();
        }
        let task = cx
            .spawn(async move |this, cx| {
                let first = this.update(cx, |d, _| (d.total, d.album.clone(), d.generation)).map_err(|e| e.to_string())?;
                let (total, album) = match first.0 {
                    Some(t) => (t, first.1),
                    None => {
                        let r = fetch(first.1.clone(), 0).await;
                        this.update(cx, |d, cx| d.apply(0, first.2, r, cx)).map_err(|e| e.to_string())?;
                        let (t, e) = this.update(cx, |d, _| (d.total, d.error.clone())).map_err(|e| e.to_string())?;
                        match t {
                            Some(t) => (t, first.1),
                            None => return Err(if e.is_empty() { "No listing".to_string() } else { e.to_string() }),
                        }
                    }
                };
                let n = total.div_ceil(BLOCK);
                let next = Arc::new(AtomicUsize::new(0));
                let worker = |mut cx: AsyncApp| {
                    let this = this.clone();
                    let next = next.clone();
                    let album = album.clone();
                    async move {
                        loop {
                            let k = next.fetch_add(1, Ordering::Relaxed);
                            if k >= n {
                                break;
                            }
                            let Ok(Some(generation)) = this.update(&mut cx, |d, _| d.needs(k).then_some(d.generation)) else { continue };
                            let _ = this.update(&mut cx, |d, _| d.loading.insert(k));
                            let r = fetch(album.clone(), k).await;
                            let _ = this.update(&mut cx, |d, cx| d.apply(k, generation, r, cx));
                        }
                    }
                };
                futures::join!(worker(cx.clone()), worker(cx.clone()));
                let e = this.update(cx, |d, _| d.error.clone()).map_err(|e| e.to_string())?;
                if e.is_empty() { Ok(()) } else { Err(e.to_string()) }
            })
            .shared();
        self.all = Some(task.clone());
        // forget the run once it ends, so a later call starts a fresh one
        let done = task.clone();
        cx.spawn(async move |this, cx| {
            let _ = done.await;
            let _ = this.update(cx, |d, _| d.all = None);
        })
        .detach();
        task
    }

    pub fn loaded(&self) -> usize {
        self.blocks.values().map(|b| b.items.len()).sum()
    }

    pub fn complete(&self) -> bool {
        self.total.is_some_and(|t| self.loaded() >= t)
    }

    /// The phone changed something (or the link came back): reload what is in use.
    pub fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.version += 1;
        cx.notify();
    }

    /// Optimistic favorite change, until the next listing says otherwise.
    pub fn patch_fav(&mut self, id: &str, fav: bool, cx: &mut Context<Self>) {
        for b in self.blocks.values_mut() {
            if let Some(it) = b.items.iter_mut().find(|x| &*x.id == id) {
                it.fav = fav;
            }
        }
        self.version += 1;
        cx.notify();
    }
}

// ---- formatting ----

/// Long-edge sizes the phone renders; the backend snaps the same way.
pub fn thumb_px(css: f32, scale: f32) -> u32 {
    let want = css * scale.max(1.0);
    [128u32, 256, 512, 1024].into_iter().find(|s| *s as f32 >= want).unwrap_or(1024)
}

/// A number with the user's digit grouping (`toLocaleString`).
pub fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn count(n: u64) -> SharedString {
    let c = num(n);
    if n == 1 { tf("photos.count.itemOne", &[("count", &c)]) } else { tf("photos.count.itemMany", &[("count", &c)]) }
}

pub fn count_kinds(photos: u64, videos: u64) -> SharedString {
    let p = num(photos);
    let v = num(videos);
    let ps = if photos == 1 { tf("photos.count.photoOne", &[("count", &p)]) } else { tf("photos.count.photoMany", &[("count", &p)]) };
    let vs = if videos == 1 { tf("photos.count.videoOne", &[("count", &v)]) } else { tf("photos.count.videoMany", &[("count", &v)]) };
    if videos == 0 {
        return ps;
    }
    if photos == 0 {
        return vs;
    }
    tf("photos.count.photosAndVideos", &[("photos", &ps), ("videos", &vs)])
}

pub fn dur(s: f64) -> String {
    let secs = s.max(0.0).round() as u64;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let sec = secs % 60;
    if h > 0 { format!("{h}:{m:02}:{sec:02}") } else { format!("{m}:{sec:02}") }
}

pub fn bytes(n: u64) -> SharedString {
    let gb = 1u64 << 30;
    let mb = 1u64 << 20;
    if n >= gb {
        tf("photos.bytes.gb", &[("n", &format!("{:.1}", n as f64 / gb as f64))])
    } else if n >= mb {
        tf("photos.bytes.mb", &[("n", &format!("{:.1}", n as f64 / mb as f64))])
    } else {
        tf("photos.bytes.kb", &[("n", &((n as f64 / 1024.0).round() as u64).max(1))])
    }
}

/// What a picture is: "Video, 0:14, December 13, 2026 at 9:41 AM".
pub fn alt_text(it: &Item) -> SharedString {
    let kind = match it.kind {
        Kind::Video => tf("photos.alt.video", &[("dur", &dur(it.dur.unwrap_or(0.0)))]),
        Kind::Live => t("photos.alt.live"),
        Kind::Photo => t("photos.alt.photo"),
    };
    let Some(ms) = it.created else { return kind };
    let d = Date::from_ms(ms);
    tf("photos.alt.withDate", &[("kind", &kind), ("day", &d.fmt("MMMM d, yyyy")), ("time", &d.time())])
}

/// A local calendar date from ms since the epoch, formatted the Windows way for the user's locale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Date {
    pub year: i32,
    /// 0 to 11, as JS months
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub weekday: u32,
    /// days since the epoch (local)
    pub days: i64,
}

impl Date {
    pub fn from_ms(ms: i64) -> Date {
        let local = local_ms(ms);
        let days = local.div_euclid(86_400_000);
        let rem = local.rem_euclid(86_400_000);
        let (y, m, d) = civil(days);
        Date {
            year: y,
            month: m - 1,
            day: d,
            hour: (rem / 3_600_000) as u32,
            minute: ((rem / 60_000) % 60) as u32,
            weekday: ((days + 4).rem_euclid(7)) as u32,
            days,
        }
    }

    pub fn ymd(year: i32, month: u32, day: u32) -> Date {
        let days = days_from_civil(year, month + 1, day);
        Date { year, month, day, hour: 0, minute: 0, weekday: ((days + 4).rem_euclid(7)) as u32, days }
    }

    pub fn now() -> Date {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        Date::from_ms(ms)
    }

    /// A Windows date picture ("MMMM", "MMM d, yyyy", "dddd").
    pub fn fmt(&self, picture: &str) -> String {
        win::date(self, picture)
    }

    pub fn time(&self) -> String {
        win::time(self)
    }

    pub fn month_name(&self) -> String {
        self.fmt("MMMM")
    }

    pub fn weekday_name(&self) -> String {
        self.fmt("dddd")
    }

    pub fn short_day_year(&self) -> String {
        self.fmt("MMM d, yyyy")
    }

    pub fn month_short_year(&self) -> String {
        self.fmt("MMM yyyy")
    }

    /// "Today", "Yesterday", a weekday this week, "December 13", or with the year when it is not
    /// this one.
    pub fn day_label(&self) -> String {
        let now = Date::now();
        let days = now.days - self.days;
        if days == 0 {
            return t("photos.today").to_string();
        }
        if days == 1 {
            return t("photos.yesterday").to_string();
        }
        if days > 1 && days < 7 {
            return self.weekday_name();
        }
        if self.year == now.year { self.fmt("MMMM d") } else { self.fmt("MMMM d, yyyy") }
    }
}

/// The span the visible rows cover: one day, or two dates (`rangeText`).
pub fn range_text(first: Option<i64>, last: Option<i64>) -> SharedString {
    let (Some(f), Some(l)) = (first, last) else { return SharedString::default() };
    let a = Date::from_ms(f.min(l));
    let b = Date::from_ms(f.max(l));
    if a.days == b.days {
        return a.short_day_year().into();
    }
    if a.year == b.year {
        return tf("photos.range.sameYear", &[("from", &a.fmt("MMM d")), ("to", &b.fmt("MMM d")), ("year", &b.year)]);
    }
    tf("photos.range.span", &[("from", &a.month_short_year()), ("to", &b.month_short_year())])
}

// days since 1970-01-01 to (year, month 1..12, day), Howard Hinnant's algorithm
fn civil(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// UTC ms to local ms (Windows' current bias; the same rule the backend's file times use).
fn local_ms(ms: i64) -> i64 {
    win::local_ms(ms)
}

#[cfg(windows)]
mod win {
    use super::Date;
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    use windows::core::{HSTRING, PCWSTR};

    const EPOCH_100NS: i64 = 116_444_736_000_000_000;

    pub fn local_ms(ms: i64) -> i64 {
        let ft = ms.saturating_mul(10_000).saturating_add(EPOCH_100NS);
        if ft < 0 {
            return ms;
        }
        let src = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let mut out = FILETIME::default();
        if unsafe { FileTimeToLocalFileTime(&src, &mut out) }.is_err() {
            return ms;
        }
        let v = ((out.dwHighDateTime as i64) << 32) | out.dwLowDateTime as i64;
        (v - EPOCH_100NS) / 10_000
    }

    fn st(d: &Date) -> SYSTEMTIME {
        SYSTEMTIME {
            wYear: d.year.clamp(1601, 30827) as u16,
            wMonth: (d.month + 1) as u16,
            wDayOfWeek: d.weekday as u16,
            wDay: d.day as u16,
            wHour: d.hour as u16,
            wMinute: d.minute as u16,
            wSecond: 0,
            wMilliseconds: 0,
        }
    }

    fn out(buf: &[u16], n: i32) -> String {
        if n <= 1 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..(n - 1) as usize])
    }

    pub fn date(d: &Date, picture: &str) -> String {
        let s = st(d);
        let pic = HSTRING::from(picture);
        let mut buf = [0u16; 96];
        let n = unsafe { GetDateFormatEx(PCWSTR::null(), Default::default(), Some(&s), &pic, Some(&mut buf), PCWSTR::null()) };
        out(&buf, n)
    }

    pub fn time(d: &Date) -> String {
        let s = st(d);
        let mut buf = [0u16; 64];
        let n = unsafe { GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(&s), PCWSTR::null(), Some(&mut buf)) };
        out(&buf, n)
    }
}

#[cfg(not(windows))]
mod win {
    use super::Date;
    pub fn local_ms(ms: i64) -> i64 {
        ms
    }
    pub fn date(d: &Date, _: &str) -> String {
        format!("{}-{:02}-{:02}", d.year, d.month + 1, d.day)
    }
    pub fn time(d: &Date) -> String {
        format!("{}:{:02}", d.hour, d.minute)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // the glob above brings gpui's `test` attribute; the std one wins by name
    use ::core::prelude::v1::test;

    #[test]
    fn civil_dates_round_trip() {
        for days in [-1000i64, 0, 59, 10_957, 20_811, 30_000] {
            let (y, m, d) = civil(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil(0), (1970, 1, 1));
    }

    #[test]
    fn durations_and_numbers() {
        assert_eq!(dur(14.2), "0:14");
        assert_eq!(dur(3725.0), "1:02:05");
        assert_eq!(num(2500), "2,500");
        assert_eq!(num(999), "999");
        assert_eq!(num(1_234_567), "1,234,567");
        assert_eq!(thumb_px(190.0, 1.0), 256);
        assert_eq!(thumb_px(190.0, 1.5), 512);
    }
}
