//! App icons for toasts: a bundle-id map in `app-icons.json`, filled from
//! Apple's iTunes lookup API on a miss. The first toast from a new app waits
//! for its icon; `prefetch` starts the download as soon as the bundle id is known.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub use notifications_ios::config::DEFAULT_FETCH_WAIT_MS;
/// A failed request (offline, timeout) is not repeated sooner than this.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Called with the rounded icon path (or `None`) when a pending fetch ends.
pub type IconWaiter = Box<dyn FnOnce(Option<String>) + Send>;

/// Relative paths resolve against the JSON file's directory. A missing or
/// malformed file yields an empty map.
pub fn load_map(path: &Path) -> HashMap<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return HashMap::new(),
    };
    let raw: HashMap<String, String> = match serde_json::from_str(&text) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("could not parse icon map {}: {e}", path.display());
            return HashMap::new();
        }
    };
    let base = map_base_dir(path);
    raw.into_iter()
        .filter(|(k, _)| k != "_comment")
        .map(|(k, v)| (k, resolve_path(Some(&base), &v)))
        .collect()
}

fn resolve_path(base: Option<&Path>, v: &str) -> String {
    let p = Path::new(v);
    if p.is_absolute() {
        v.to_string()
    } else if let Some(base) = base {
        base.join(p).to_string_lossy().into_owned()
    } else {
        v.to_string()
    }
}

/// Always absolute: toast images need absolute `file:///` URIs, and a relative
/// one is read from the drive root and fails silently.
fn map_base_dir(json_path: &Path) -> PathBuf {
    let parent = json_path.parent().unwrap_or_else(|| Path::new(""));
    if parent.is_absolute() {
        return parent.to_path_buf();
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    if parent.as_os_str().is_empty() {
        cwd
    } else {
        cwd.join(parent)
    }
}

/// Shared by every `Toaster` of a run, so fetched icons and misses survive
/// reconnects.
#[derive(Clone)]
pub struct IconCache {
    inner: Arc<Inner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    /// Asked once per run.
    NoMatch,
    /// Asked again after `RETRY_AFTER`.
    Failed(Instant),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// Absolute path.
    Icon(String),
    NoMatch,
    Failed,
}

/// Blocking.
pub type Fetcher = Arc<dyn Fn(&str) -> Fetched + Send + Sync>;

struct Fetch {
    /// `None` while running, then the icon path before rounding.
    done: Mutex<Option<Option<String>>>,
    cv: Condvar,
    waiters: Mutex<Vec<IconWaiter>>,
}

impl Fetch {
    fn wait(&self, wait: Duration) -> Option<String> {
        let done = self.done.lock().unwrap();
        if wait.is_zero() {
            return done.clone().flatten();
        }
        let (done, _) = self
            .cv
            .wait_timeout_while(done, wait, |d| d.is_none())
            .unwrap();
        done.clone().flatten()
    }
}

#[derive(Default)]
struct Fetches {
    running: HashMap<String, Arc<Fetch>>,
    missed: HashMap<String, Miss>,
}

struct Inner {
    /// bundle id to absolute icon path.
    map: Mutex<HashMap<String, String>>,
    /// Lock order: this, then `map`.
    fetches: Mutex<Fetches>,
    json_path: PathBuf,
    fetch: bool,
    fetcher: Fetcher,
    /// Percent (0..=50) of the shorter side.
    corner_percent: u8,
    /// ms; 0 = never block.
    wait_ms: AtomicU64,
    /// Source path to rounded copy, so a toast does not stat or re-encode.
    rounded: Mutex<HashMap<String, String>>,
}

impl IconCache {
    pub fn new(json_path: PathBuf, fetch: bool, corner_percent: u8) -> Self {
        let icons_dir = map_base_dir(&json_path).join("icons");
        let region = fetch.then(user_region).flatten();
        let fetcher: Fetcher =
            Arc::new(
                move |bid: &str| match fetch_icon(bid, &icons_dir, region.as_deref()) {
                    Ok(Some(p)) => Fetched::Icon(p),
                    Ok(None) => {
                        tracing::debug!(app_id = %bid, "no App Store icon for bundle id");
                        Fetched::NoMatch
                    }
                    Err(e) => {
                        tracing::debug!(app_id = %bid, "icon fetch failed: {e}");
                        Fetched::Failed
                    }
                },
            );
        Self::with_fetcher(json_path, fetch, corner_percent, fetcher)
    }

    pub fn with_fetcher(
        json_path: PathBuf,
        fetch: bool,
        corner_percent: u8,
        fetcher: Fetcher,
    ) -> Self {
        let map = load_map(&json_path);
        IconCache {
            inner: Arc::new(Inner {
                map: Mutex::new(map),
                fetches: Mutex::new(Fetches::default()),
                json_path,
                fetch,
                fetcher,
                corner_percent: corner_percent.min(50),
                wait_ms: AtomicU64::new(DEFAULT_FETCH_WAIT_MS as u64),
                rounded: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn set_fetch_wait(&self, wait: Duration) {
        self.inner.wait_ms.store(
            wait.as_millis().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    /// Returns false (and drops `f`) when no fetch is in progress.
    pub fn when_ready(&self, app_id: &str, f: IconWaiter) -> bool {
        // same lock the worker retires the fetch under, so `f` is always called
        let fetches = self.inner.fetches.lock().unwrap();
        match fetches.running.get(app_id) {
            Some(fetch) => {
                fetch.waiters.lock().unwrap().push(f);
                true
            }
            None => false,
        }
    }

    /// Non-blocking; call as soon as a bundle id is known.
    pub fn prefetch(&self, app_id: &str) {
        let _ = self.start(app_id);
    }

    /// One download at a time on one background thread.
    pub fn prefetch_all(&self, app_ids: Vec<String>) {
        if !self.inner.fetch || app_ids.is_empty() {
            return;
        }
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("ancs-icons-warm".into())
            .spawn(move || {
                for id in app_ids {
                    if let Some(fetch) = me.start(&id) {
                        fetch.wait(Duration::from_secs(20));
                    }
                }
            });
    }

    /// `None` when the icon is known, fetching is off, or an earlier try found nothing.
    fn start(&self, app_id: &str) -> Option<Arc<Fetch>> {
        if app_id.is_empty() || !self.inner.fetch {
            return None;
        }
        let mut fetches = self.inner.fetches.lock().unwrap();
        if let Some(fetch) = fetches.running.get(app_id) {
            return Some(fetch.clone());
        }
        if self.inner.map.lock().unwrap().contains_key(app_id) {
            return None;
        }
        match fetches.missed.get(app_id) {
            Some(Miss::NoMatch) => return None,
            Some(Miss::Failed(at)) if at.elapsed() < RETRY_AFTER => return None,
            _ => {}
        }
        let fetch = Arc::new(Fetch {
            done: Mutex::new(None),
            cv: Condvar::new(),
            waiters: Mutex::new(Vec::new()),
        });
        fetches.running.insert(app_id.to_string(), fetch.clone());
        drop(fetches);
        spawn_fetch(self.inner.clone(), app_id.to_string(), fetch.clone());
        Some(fetch)
    }

    /// Blocks up to the fetch wait for an app not in the map. A mapped path is
    /// returned even if its file is missing.
    pub fn resolve(&self, app_id: &str) -> Option<String> {
        if app_id.is_empty() {
            return None;
        }
        let raw = self.resolve_raw(app_id)?;
        Some(self.inner.rounded_for(&raw))
    }

    fn resolve_raw(&self, app_id: &str) -> Option<String> {
        let known = || self.inner.map.lock().unwrap().get(app_id).cloned();
        if let Some(p) = known() {
            return Some(p);
        }
        let Some(fetch) = self.start(app_id) else {
            // a fetch may have landed since the check
            return known();
        };
        let wait = Duration::from_millis(self.inner.wait_ms.load(Ordering::Relaxed));
        fetch.wait(wait)
    }
}

impl Inner {
    fn rounded_for(&self, raw: &str) -> String {
        if let Some(p) = self.rounded.lock().unwrap().get(raw) {
            return p.clone();
        }
        let out = round_corners(raw, self.corner_percent);
        if Path::new(&out).is_file() {
            self.rounded
                .lock()
                .unwrap()
                .insert(raw.to_string(), out.clone());
        }
        out
    }
}

/// `src` itself when rounding is off or fails: rounding must never cost a logo.
fn round_corners(src: &str, corner_percent: u8) -> String {
    if corner_percent == 0 {
        return src.to_string();
    }
    match rounded_variant(Path::new(src), corner_percent) {
        Ok(Some(p)) => p,
        Ok(None) => src.to_string(),
        Err(e) => {
            tracing::debug!(src = %src, "corner rounding failed, using square icon: {e}");
            src.to_string()
        }
    }
}

/// Cached as `<stem>.r<pct>.png`. `Ok(None)`: the source file is absent.
fn rounded_variant(src: &Path, corner_percent: u8) -> Result<Option<String>, String> {
    if !src.is_file() {
        return Ok(None);
    }
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("icon");
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    let out = dir.join(format!("{stem}.r{corner_percent}.png"));

    if is_up_to_date(&out, src) {
        return Ok(Some(out.to_string_lossy().into_owned()));
    }

    // decode by content: iTunes artwork is often a JPEG named .png
    let img = image::ImageReader::open(src)
        .map_err(|e| format!("open: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("guess format: {e}"))?
        .decode()
        .map_err(|e| format!("decode: {e}"))?;
    let mut rgba = img.to_rgba8();
    apply_rounded_mask(&mut rgba, corner_percent);
    rgba.save_with_format(&out, image::ImageFormat::Png)
        .map_err(|e| format!("encode: {e}"))?;
    Ok(Some(out.to_string_lossy().into_owned()))
}

fn is_up_to_date(out: &Path, src: &Path) -> bool {
    let (Ok(om), Ok(sm)) = (std::fs::metadata(out), std::fs::metadata(src)) else {
        return false;
    };
    match (om.modified(), sm.modified()) {
        (Ok(ot), Ok(st)) => ot >= st,
        _ => false,
    }
}

/// Anti-aliased rounded-rectangle alpha mask; radius is `corner_percent`% of
/// the shorter side, capped at 50.
pub(crate) fn apply_rounded_mask(img: &mut image::RgbaImage, corner_percent: u8) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let pct = corner_percent.min(50) as f32 / 100.0;
    let r = (w.min(h) as f32) * pct;
    if r <= 0.0 {
        return;
    }
    let (wf, hf) = (w as f32, h as f32);
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // only the four r x r corners are curved
            let cx = if px < r {
                r - px
            } else if px > wf - r {
                px - (wf - r)
            } else {
                0.0
            };
            let cy = if py < r {
                r - py
            } else if py > hf - r {
                py - (hf - r)
            } else {
                0.0
            };
            if cx == 0.0 || cy == 0.0 {
                continue;
            }
            let d = (cx * cx + cy * cy).sqrt();
            let coverage = (r + 0.5 - d).clamp(0.0, 1.0);
            if coverage < 1.0 {
                let p = img.get_pixel_mut(x, y);
                p.0[3] = (p.0[3] as f32 * coverage).round() as u8;
            }
        }
    }
}

fn spawn_fetch(inner: Arc<Inner>, app_id: String, fetch: Arc<Fetch>) {
    let run = move || {
        let outcome = (inner.fetcher)(&app_id);
        let raw = match &outcome {
            Fetched::Icon(abs_path) => {
                // persist under the map lock so concurrent fetches can't clobber the JSON
                let mut map = inner.map.lock().unwrap();
                map.insert(app_id.clone(), abs_path.clone());
                if let Err(e) = persist(&inner.json_path, &app_id, abs_path) {
                    tracing::warn!("could not update {}: {e}", inner.json_path.display());
                } else {
                    tracing::info!(app_id = %app_id, "fetched app icon");
                }
                Some(abs_path.clone())
            }
            Fetched::NoMatch | Fetched::Failed => None,
        };
        // round off the notification path
        let rounded = raw.as_deref().map(|p| inner.rounded_for(p));
        let waiters = {
            let mut fetches = inner.fetches.lock().unwrap();
            fetches.running.remove(&app_id);
            match outcome {
                Fetched::Icon(_) => fetches.missed.remove(&app_id),
                Fetched::NoMatch => fetches.missed.insert(app_id.clone(), Miss::NoMatch),
                Fetched::Failed => fetches
                    .missed
                    .insert(app_id.clone(), Miss::Failed(Instant::now())),
            };
            std::mem::take(&mut *fetch.waiters.lock().unwrap())
        };
        *fetch.done.lock().unwrap() = Some(raw);
        fetch.cv.notify_all();
        for f in waiters {
            f(rounded.clone());
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("ancs-icon".into())
        .spawn(run)
    {
        tracing::debug!("could not start an icon fetch: {e}");
    }
}

/// The bundle id of the search result that is the phone app called `name`
/// (store titles add subtitles; Apple's own apps carry an "Apple " prefix).
pub fn pick_bundle_for_name(name: &str, results: &serde_json::Value) -> Option<String> {
    let want = name.trim().to_lowercase();
    if want.is_empty() {
        return None;
    }
    let items = results["results"].as_array()?;
    let field = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or("").to_lowercase();
    let exact = |r: &&serde_json::Value| field(r, "trackName") == want;
    // "<name> - tagline" is the app; "<name> word" is usually a sibling ("Spotify Kids")
    let prefixed = |r: &&serde_json::Value| {
        let t = field(r, "trackName");
        t.strip_prefix(&want).is_some_and(|rest| {
            rest.trim_start()
                .starts_with(['-', ':', '|', '\u{2013}', '\u{2014}'])
        })
    };
    let apple = |r: &&serde_json::Value| {
        field(r, "artistName").starts_with("apple")
            && field(r, "trackName") == format!("apple {want}")
    };
    items
        .iter()
        .find(exact)
        .or_else(|| items.iter().find(apple))
        .or_else(|| items.iter().find(prefixed))
        .and_then(|r| r["bundleId"].as_str())
        .map(str::to_string)
}

/// Blocking; callers bound it.
pub fn search_bundle_id(name: &str) -> Result<Option<String>, String> {
    let resp = agent()
        .get("https://itunes.apple.com/search")
        .query("term", name)
        .query("entity", "software")
        .query("limit", "15")
        .call()
        .map_err(|e| format!("search request: {e}"))?;
    let body = resp
        .into_string()
        .map_err(|e| format!("search read: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("search json: {e}"))?;
    Ok(pick_bundle_for_name(name, &json))
}

impl IconCache {
    pub fn fetch_enabled(&self) -> bool {
        self.inner.fetch
    }
}

/// Bounded waits (a toast may be waiting) and one kept-alive connection.
fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(2500))
            .timeout(Duration::from_secs(4))
            .build()
    })
}

/// Two-letter store code ("GB", "IN").
fn user_region() -> Option<String> {
    #[cfg(windows)]
    {
        let r = windows::System::UserProfile::GlobalizationPreferences::HomeGeographicRegion()
            .ok()?
            .to_string_lossy();
        (r.len() == 2 && r.chars().all(|c| c.is_ascii_alphabetic())).then(|| r.to_uppercase())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn artwork_url(json: &serde_json::Value) -> Option<String> {
    let r = json["results"].get(0)?;
    ["artworkUrl512", "artworkUrl100", "artworkUrl60"]
        .iter()
        .find_map(|k| r[*k].as_str())
        .filter(|u| !u.is_empty())
        .map(str::to_string)
}

/// `country` `None`: the default store.
fn lookup_artwork(bid: &str, country: Option<&str>) -> Result<Option<String>, String> {
    let mut req = agent()
        .get("https://itunes.apple.com/lookup")
        .query("bundleId", bid);
    if let Some(c) = country {
        req = req.query("country", c);
    }
    let body = req
        .call()
        .map_err(|e| format!("lookup request: {e}"))?
        .into_string()
        .map_err(|e| format!("lookup read: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("lookup json: {e}"))?;
    Ok(artwork_url(&json))
}

fn twice<T>(mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    match f() {
        Ok(v) => Ok(v),
        Err(first) => {
            tracing::debug!("icon request failed, trying once more: {first}");
            std::thread::sleep(Duration::from_millis(250));
            f()
        }
    }
}

/// Tries the default store, then `region` (an app sold only there is absent
/// from the default one). `None`: no matching app or no artwork.
fn fetch_icon(bid: &str, icons_dir: &Path, region: Option<&str>) -> Result<Option<String>, String> {
    let mut url = twice(|| lookup_artwork(bid, None))?;
    if url.is_none() {
        if let Some(r) = region.filter(|r| !r.eq_ignore_ascii_case("US")) {
            url = twice(|| lookup_artwork(bid, Some(r)))?;
        }
    }
    let Some(url) = url else {
        return Ok(None);
    };

    let bytes = twice(|| {
        let mut bytes = Vec::new();
        agent()
            .get(&url)
            .call()
            .map_err(|e| format!("image request: {e}"))?
            .into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| format!("image read: {e}"))?;
        Ok(bytes)
    })?;
    if bytes.is_empty() {
        return Err("image is empty".into());
    }

    std::fs::create_dir_all(icons_dir).map_err(|e| format!("create icons dir: {e}"))?;
    let path = icons_dir.join(format!("{}.png", sanitize_filename(bid)));
    // write then rename: the map never points at a half-written file
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("write icon: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path).map_err(|e2| format!("save icon: {e}; {e2}"))?;
    }
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Matches curated icon sets: `com.apple.MobileSMS` becomes `com_apple_mobilesms`.
fn sanitize_filename(bid: &str) -> String {
    bid.chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Stored relative to the JSON file's directory so the map stays portable.
fn persist(json_path: &Path, bid: &str, abs_path: &str) -> Result<(), String> {
    let mut obj: serde_json::Map<String, serde_json::Value> =
        match std::fs::read_to_string(json_path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_default(),
            Err(_) => serde_json::Map::new(),
        };
    let base = map_base_dir(json_path);
    let rel = Path::new(abs_path)
        .strip_prefix(&base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| abs_path.replace('\\', "/"));
    obj.insert(bid.to_string(), serde_json::Value::String(rel));
    let text = serde_json::to_string_pretty(&obj).map_err(|e| e.to_string())?;
    std::fs::write(json_path, text).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_map_skips_comment_and_resolves_relative() {
        let dir = std::env::temp_dir().join(format!("ancs-icons-load-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app-icons.json");
        std::fs::write(
            &path,
            r#"{ "_comment": "x", "com.a": "icons/a.png", "com.b": "C:/abs/b.png" }"#,
        )
        .unwrap();
        let map = load_map(&path);
        let _ = std::fs::remove_file(&path);
        assert!(!map.contains_key("_comment"));
        let a = map.get("com.a").unwrap();
        assert!(a.ends_with("a.png"));
        assert!(a.contains("icons"));
        assert!(
            Path::new(a).is_absolute(),
            "resolved icon path must be absolute: {a}"
        );
        assert_eq!(map.get("com.b").map(String::as_str), Some("C:/abs/b.png"));
    }

    #[test]
    fn map_base_dir_is_absolute_for_bare_and_relative_paths() {
        let cwd = std::env::current_dir().unwrap();
        // the default bare filename once gave a broken file:///icons/... URI
        let base = map_base_dir(Path::new("app-icons.json"));
        assert!(base.is_absolute());
        assert_eq!(base, cwd);
        let base = map_base_dir(Path::new("cfg/app-icons.json"));
        assert!(base.is_absolute());
        assert_eq!(base, cwd.join("cfg"));
        assert_eq!(
            map_base_dir(Path::new("C:/data/app-icons.json")),
            PathBuf::from("C:/data")
        );
    }

    #[test]
    fn missing_map_is_empty() {
        assert!(load_map(Path::new("C:/definitely/not/here.json")).is_empty());
    }

    #[test]
    fn filename_sanitization_matches_convention() {
        assert_eq!(
            sanitize_filename("com.apple.MobileSMS"),
            "com_apple_mobilesms"
        );
        assert_eq!(
            sanitize_filename("com.apple.business-essentials"),
            "com_apple_business-essentials"
        );
        assert_eq!(sanitize_filename("com.symantec.nms"), "com_symantec_nms");
    }

    #[test]
    fn persist_adds_relative_entry_preserving_others() {
        let dir =
            std::env::temp_dir().join(format!("ancs-icons-persist-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app-icons.json");
        std::fs::write(&path, r#"{ "com.existing": "icons/existing.png" }"#).unwrap();
        let abs = dir.join("icons").join("com.new.png");
        persist(&path, "com.new", &abs.to_string_lossy()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let obj: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(obj["com.existing"], "icons/existing.png");
        assert_eq!(obj["com.new"], "icons/com.new.png");
    }

    #[test]
    fn resolve_returns_mapped_and_triggers_no_fetch_when_disabled() {
        let cache = IconCache::new(PathBuf::from("nonexistent.json"), false, 0);
        cache
            .inner
            .map
            .lock()
            .unwrap()
            .insert("com.a".into(), "C:/x/a.png".into());
        assert_eq!(cache.resolve("com.a"), Some("C:/x/a.png".to_string()));
        assert_eq!(cache.resolve("com.unknown"), None);
        let fetches = cache.inner.fetches.lock().unwrap();
        assert!(fetches.running.is_empty() && fetches.missed.is_empty());
    }

    fn cache_with(
        tag: &str,
        f: impl Fn(&str) -> Fetched + Send + Sync + 'static,
    ) -> (IconCache, Arc<std::sync::atomic::AtomicUsize>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ancs-icons-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = calls.clone();
        let cache = IconCache::with_fetcher(
            dir.join("app-icons.json"),
            true,
            0,
            Arc::new(move |bid: &str| {
                c2.fetch_add(1, Ordering::Relaxed);
                f(bid)
            }),
        );
        (cache, calls, dir)
    }

    #[test]
    fn first_resolve_waits_for_the_download() {
        let (cache, calls, dir) = cache_with("wait", |_| {
            std::thread::sleep(Duration::from_millis(150));
            Fetched::Icon("C:/x/new.png".into())
        });
        let t = Instant::now();
        assert_eq!(cache.resolve("com.new"), Some("C:/x/new.png".to_string()));
        assert!(t.elapsed() >= Duration::from_millis(140));
        let t = Instant::now();
        assert_eq!(cache.resolve("com.new"), Some("C:/x/new.png".to_string()));
        assert!(t.elapsed() < Duration::from_millis(100));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(load_map(&dir.join("app-icons.json")).contains_key("com.new"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefetch_makes_the_resolve_wait_shorter_and_shares_one_download() {
        let (cache, calls, dir) = cache_with("prefetch", |_| {
            std::thread::sleep(Duration::from_millis(400));
            Fetched::Icon("C:/x/p.png".into())
        });
        cache.prefetch("com.p");
        cache.prefetch("com.p");
        std::thread::sleep(Duration::from_millis(250));
        let t = Instant::now();
        assert_eq!(cache.resolve("com.p"), Some("C:/x/p.png".to_string()));
        assert!(
            t.elapsed() < Duration::from_millis(380),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_download_times_out_then_reaches_the_waiter() {
        let (cache, _, dir) = cache_with("slow", |_| {
            std::thread::sleep(Duration::from_millis(300));
            Fetched::Icon("C:/x/slow.png".into())
        });
        cache.set_fetch_wait(Duration::from_millis(20));
        assert_eq!(cache.resolve("com.slow"), None);
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(cache.when_ready(
            "com.slow",
            Box::new(move |p| {
                let _ = tx.send(p);
            })
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some("C:/x/slow.png".to_string())
        );
        assert!(!cache.when_ready("com.slow", Box::new(|_| {})));
        assert_eq!(cache.resolve("com.slow"), Some("C:/x/slow.png".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_match_is_asked_once_and_a_failure_is_not_repeated_at_once() {
        let (cache, calls, dir) = cache_with("miss", |bid| {
            if bid == "com.none" {
                Fetched::NoMatch
            } else {
                Fetched::Failed
            }
        });
        for _ in 0..3 {
            assert_eq!(cache.resolve("com.none"), None);
            assert_eq!(cache.resolve("com.offline"), None);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        {
            let mut fetches = cache.inner.fetches.lock().unwrap();
            assert_eq!(fetches.missed.get("com.none"), Some(&Miss::NoMatch));
            let long_ago = Instant::now().checked_sub(RETRY_AFTER * 2).unwrap();
            fetches
                .missed
                .insert("com.offline".into(), Miss::Failed(long_ago));
        }
        assert_eq!(cache.resolve("com.offline"), None);
        assert_eq!(cache.resolve("com.none"), None);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn artwork_url_prefers_the_largest() {
        let j = serde_json::json!({"results": [{"artworkUrl100": "b", "artworkUrl512": "a"}]});
        assert_eq!(artwork_url(&j).as_deref(), Some("a"));
        let j = serde_json::json!({"results": [{"artworkUrl100": "b"}]});
        assert_eq!(artwork_url(&j).as_deref(), Some("b"));
        assert_eq!(artwork_url(&serde_json::json!({"results": []})), None);
        assert_eq!(artwork_url(&serde_json::json!({})), None);
    }

    #[test]
    fn round_corners_off_or_missing_returns_source() {
        assert_eq!(round_corners("C:/x/a.png", 0), "C:/x/a.png");
        assert_eq!(
            round_corners("C:/definitely/not/here.png", 20),
            "C:/definitely/not/here.png"
        );
    }

    #[test]
    fn round_corners_produces_transparent_corner_png() {
        let dir =
            std::env::temp_dir().join(format!("ancs-icons-round-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("square.png");
        let mut img = image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 0, 0, 255]));
        img.put_pixel(32, 32, image::Rgba([255, 0, 0, 255]));
        img.save(&src).unwrap();

        let rounded = round_corners(&src.to_string_lossy(), 50);
        assert_ne!(rounded, src.to_string_lossy(), "should produce a new file");
        let out = image::ImageReader::open(&rounded)
            .unwrap()
            .decode()
            .unwrap()
            .to_rgba8();
        assert_eq!(out.get_pixel(0, 0).0[3], 0, "corner should be transparent");
        let c = out.get_pixel(32, 32);
        assert_eq!(c.0[3], 255, "center should stay opaque");
        assert_eq!(c.0[0], 255, "center should stay red");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_the_phone_app_by_name() {
        let r = serde_json::json!({"results": [
            {"trackName": "Spotify Kids", "bundleId": "com.spotify.kids", "artistName": "Spotify"},
            {"trackName": "Spotify - Music and Podcasts", "bundleId": "com.spotify.client", "artistName": "Spotify"},
        ]});
        assert_eq!(
            pick_bundle_for_name("Spotify", &r).as_deref(),
            Some("com.spotify.client")
        );
        let r = serde_json::json!({"results": [
            {"trackName": "Music Player", "bundleId": "x.player", "artistName": "Someone"},
            {"trackName": "Apple Music", "bundleId": "com.apple.Music", "artistName": "Apple"},
        ]});
        assert_eq!(
            pick_bundle_for_name("Music", &r).as_deref(),
            Some("com.apple.Music")
        );
        let r = serde_json::json!({"results": [
            {"trackName": "Podcasts", "bundleId": "com.apple.podcasts", "artistName": "Apple"},
        ]});
        assert_eq!(
            pick_bundle_for_name("podcasts", &r).as_deref(),
            Some("com.apple.podcasts")
        );
        let r = serde_json::json!({"results": [
            {"trackName": "Spotifyish", "bundleId": "nope", "artistName": "X"},
        ]});
        assert_eq!(pick_bundle_for_name("Spotify", &r), None);
        assert_eq!(pick_bundle_for_name("", &r), None);
        assert_eq!(pick_bundle_for_name("x", &serde_json::json!({})), None);
    }
}

#[cfg(test)]
mod live_search {
    /// What the first toast from a new app waits for (network).
    #[test]
    #[ignore = "queries the public iTunes lookup API and downloads artwork"]
    fn live_icon_fetch() {
        let dir = std::env::temp_dir().join(format!("ancs-live-icons-{}", std::process::id()));
        let region = super::user_region();
        println!("region: {region:?}");
        for bid in [
            "com.burbn.instagram",
            "net.whatsapp.WhatsApp",
            "com.google.Gmail",
            "com.example.no-such-app",
        ] {
            let t = std::time::Instant::now();
            let r = super::fetch_icon(bid, &dir, region.as_deref());
            println!("{bid:>26} {:>5} ms -> {r:?}", t.elapsed().as_millis());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "queries the public iTunes Search API"]
    fn live_app_store_search() {
        for name in ["Spotify", "Music", "Podcasts", "YouTube", "Audible"] {
            println!("{name:>10} -> {:?}", super::search_bundle_id(name));
        }
    }
}
