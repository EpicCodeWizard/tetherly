//! `%APPDATA%\Tetherly\datalink.json`: this PC's id; per connection profile the wifi targets that
//! worked (what the search tries when nothing is up); per pair of networks (`nets`, keyed by
//! [`pair_key`]: the PC's `linkprobe::netkey::identity`, the gateway's MAC and the subnet, never a
//! name, and the phone's network, [`phone_key`]) the measured speed of every wifi method and what
//! the probe found for each; the file-wide speeds of the
//! cable and Bluetooth (they do not depend on the network); and `bluetooth_known`, which records
//! that the phone's Bluetooth link came up once, and `bluetooth_bonded`, that the PC paired with
//! the phone over LE; `last_link`, the kind of the last link that was active.
//!
//! The Wi-Fi workflow decides from `nets`: a method with a speed saved for this pair is ranked
//! by it at once and not tested again. Entries keyed by the PC's identity alone are from before
//! the pair keys (or from a run before the phone reported its network); the first pair with the
//! phone on Wi-Fi takes such an entry over ([`net_pair`]). Files from before (`cache_version` < 2) kept speeds and
//! probe results per profile, so per network name in effect; those are dropped on load.

use crate::transport::WifiTarget;
use crate::wire::PhoneNet;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProfileLink {
    #[serde(default)]
    pub wifi: Vec<WifiTarget>,
    /// Before cache version 2: speeds per profile. Dropped on load; speeds live in `nets`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub speeds: BTreeMap<String, f64>,
    /// Before cache version 2: probe results per profile. Dropped on load.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub probed: BTreeMap<String, Probed>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Probed {
    pub worked: bool,
    pub at_ms: u64,
}

/// What is cached for one network identity.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NetCache {
    /// Transport id text (`wifi:same:tcp`) to Mbit/s, measured on this network.
    #[serde(default)]
    pub speeds: BTreeMap<String, f64>,
    /// Method id text (`same:tcp`) to what the last probe on this network found for it.
    #[serde(default)]
    pub probed: BTreeMap<String, Probed>,
    /// The phone's Wi-Fi network (its `wifi_net`) when the probe last ran on this network: the
    /// probe runs again only when this network or the phone's changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_net: Option<String>,
    /// A run for the methods no earlier run reached (a resume) ended on this pair: there is never
    /// a second automatic one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
}

/// The cache layout: 2 keys speeds and probe results by network identity.
/// 3: failures cached by builds that took an authentication mismatch (a superseded run's
/// listeners answering with the old token) for a method that does not work are dropped.
pub const CACHE_VERSION: u32 = 3;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct File {
    #[serde(default)]
    pub cache_version: u32,
    /// Network identity to its cache.
    #[serde(default)]
    pub nets: BTreeMap<String, NetCache>,
    #[serde(default)]
    pub pc_id: String,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileLink>,
    /// Transport id text to Mbit/s for the cable and Bluetooth (and wifi while no network identity
    /// is known).
    #[serde(default)]
    pub speeds: BTreeMap<String, f64>,
    #[serde(default)]
    pub bluetooth_known: bool,
    /// The PC paired with the phone over LE once (the data pair's encryption needs the bond).
    #[serde(default)]
    pub bluetooth_bonded: bool,
    /// The kind of the last link the features used (the active one), kept across restarts: the
    /// Bluetooth request goes over it, or asks the user when it was Bluetooth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_link: Option<crate::transport::Kind>,
    /// PC network identity to the phone's network ([`phone_key`]) last seen with it: the pair a
    /// restart uses until the phone's first report.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_phone: BTreeMap<String, String>,
}

static LOCK: Mutex<()> = Mutex::new(());
static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Test harness only: keeps the tests away from the real `%APPDATA%` file.
#[cfg(feature = "test-harness")]
pub fn set_path(p: PathBuf) {
    let _ = PATH.set(p);
}

pub fn path() -> PathBuf {
    if let Some(p) = PATH.get() {
        return p.clone();
    }
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("datalink.json")
}

fn read() -> File {
    std::fs::read(path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

// temp file and rename: a crash never leaves half a file
fn write(f: &File) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

pub fn update<T>(f: impl FnOnce(&mut File) -> T) -> T {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = read();
    let r = f(&mut file);
    let _ = write(&file);
    r
}

/// A random id made once per PC, sent in `hello`.
pub fn pc_id() -> String {
    update(|f| {
        if f.pc_id.is_empty() {
            f.pc_id = linkprobe::profiles::new_id();
        }
        f.pc_id.clone()
    })
}

/// The whole file.
pub fn load() -> File {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read()
}

/// Forgets everything but this PC's id: the wifi targets of every profile, every saved speed and
/// probe result, and what was known of the phone's Bluetooth.
pub fn clear() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pc = read().pc_id;
    let _ = write(&File { pc_id: pc, cache_version: CACHE_VERSION, ..Default::default() });
}

/// Drops the profile-keyed speeds and probe results of older files (they went by the profile, so
/// two networks of the same name shared them). Once per file.
pub fn migrate() {
    let v = load().cache_version;
    if v < CACHE_VERSION {
        update(|f| {
            if v < 2 {
                for p in f.profiles.values_mut() {
                    p.speeds.clear();
                    p.probed.clear();
                }
            }
            // every cached failure may be a poisoned one: tested again; successes stay
            for n in f.nets.values_mut() {
                n.probed.retain(|_, p| p.worked);
            }
            f.cache_version = CACHE_VERSION;
        });
    }
}

/// The phone's side of a cache key, from its `net` report: `wifi:<its IPv4 subnet>` (`wifi` from
/// a phone build that does not send it), `cellular`, or `offline`.
pub fn phone_key(n: &PhoneNet) -> String {
    match (n.wifi, &n.wifi_net, n.cellular) {
        // the subnet and the network's public address: two routers numbering their LANs alike
        // are two caches; one router's two bands are one
        (true, Some(net), _) => match &n.wifi_id {
            Some(id) => format!("wifi:{net}@{id}"),
            None => format!("wifi:{net}"),
        },
        (true, None, _) => "wifi".into(),
        (false, _, true) => "cellular".into(),
        _ => "offline".into(),
    }
}

/// The cache key of the PC's network identity `pc` with the phone on `phone` ([`phone_key`]);
/// the PC's identity alone while the phone's network is not known.
pub fn pair_key(pc: &str, phone: Option<&str>) -> String {
    match phone {
        Some(p) => format!("{pc}|{p}"),
        None => pc.to_string(),
    }
}

/// The cache of a pair of networks. A pair with the phone on Wi-Fi and nothing saved yet takes
/// over the PC network's entry from before the pair keys when that entry was made with the phone
/// on this Wi-Fi (or on one not recorded) and holds a method that worked: those results were
/// found with the phone on Wi-Fi.
pub fn net_pair(pc: &str, phone: Option<&str>) -> NetCache {
    let key = pair_key(pc, phone);
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = read();
    if let Some(c) = f.nets.get(&key) {
        return c.clone();
    }
    // keys from before the network's public address was part of them (`wifi:<subnet>`): the
    // first pair keyed with it takes the old entry over, once (the old key goes); the probe that
    // always runs then confirms or replaces what it holds
    if let Some((bare, _)) = key.split_once('@') {
        if let Some(old) = f.nets.remove(bare) {
            f.nets.insert(key, old.clone());
            let _ = write(&f);
            return old;
        }
    }
    let Some(p) = phone.filter(|p| *p == "wifi" || p.starts_with("wifi:")) else { return NetCache::default() };
    let old = f.nets.get(pc).filter(|c| {
        let same_wifi = c.phone_net.as_ref().map_or(true, |n| p == "wifi" || p == format!("wifi:{n}"));
        same_wifi && (c.probed.values().any(|x| x.worked) || !c.speeds.is_empty())
    });
    let Some(old) = old.cloned() else { return NetCache::default() };
    f.nets.insert(key, old.clone());
    let _ = write(&f);
    old
}

/// The phone's network last seen with the PC on `pc`: the recorded one, else (files from before it
/// was recorded) the pair of `pc` probed last.
pub fn last_phone(pc: &str) -> Option<String> {
    let f = load();
    if let Some(p) = f.last_phone.get(pc) {
        return Some(p.clone());
    }
    let prefix = format!("{pc}|");
    f.nets
        .iter()
        .filter_map(|(k, c)| Some((k.strip_prefix(&prefix)?, c.probed.values().map(|p| p.at_ms).max()?)))
        .max_by_key(|(_, at)| *at)
        .map(|(p, _)| p.to_string())
}

/// Records `phone` as the phone's network with the PC on `pc` (a write only when it changed).
pub fn set_last_phone(pc: &str, phone: &str) {
    if load().last_phone.get(pc).map(String::as_str) == Some(phone) {
        return;
    }
    update(|f| {
        f.last_phone.insert(pc.to_string(), phone.to_string());
    });
}

/// Marks the pair `key` resumed (see [`NetCache::resumed`]).
pub fn set_resumed(key: &str) {
    update(|f| f.nets.entry(key.to_string()).or_default().resumed = true);
}

/// The cache of one key of `nets` as it is (a PC identity, or a [`pair_key`]).
pub fn net(id: &str) -> NetCache {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read().nets.get(id).cloned().unwrap_or_default()
}

pub fn profile(id: &str) -> ProfileLink {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read().profiles.get(id).cloned().unwrap_or_default()
}
