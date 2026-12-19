//! Connection profiles: a remembered link per network ("Home", "Work"), kept in
//! `%APPDATA%\Tetherly\profiles.json`.
//!
//! A profile is `{id, name, network, link, created, updated, last_used}`. The id is a random
//! UUID; names are free text and may repeat. The network is a [`NetworkKey`] (Network List
//! Manager id plus a hashed SSID and gateway signature), so two profiles both called "Home" on
//! different networks both work. [`ProfileStore::find_for_key`] matches the NLM id first, then the
//! signature, then nothing; several matches resolve to the most recently used.
//!
//! The file is written atomically (temp file in the same folder, flushed, then renamed over the
//! target). An old `link.json` is migrated once into a profile named "Default".

use crate::ble::TransportChoice;
use crate::coord::{unix_ms, WireProfile};
use crate::netkey::{MatchKind, NetworkKey, NetworkSource, SystemNetwork};
use crate::store::{self, StoredLink};
use crate::{Outcome, ProbeOpts, ProbeReport, ProgressFn};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub const FILE_VERSION: u32 = 1;
const MAX_NAME: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    /// What the user typed. Duplicates are fine.
    pub name: String,
    pub network: NetworkKey,
    /// None: the probe on this network found no wireless method ("only Bluetooth and wired").
    pub link: Option<StoredLink>,
    /// The transport this profile uses for the control session; None follows the global default.
    #[serde(default)]
    pub transport: Option<TransportChoice>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub last_used_ms: u64,
}

/// What a UI needs to list a profile: no tokens, no keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub name: String,
    pub network_label: String,
    pub network_kind: crate::netkey::NetKind,
    /// `tcp (same)`; None when no wireless method worked there.
    pub method: Option<String>,
    /// None: follows the global default.
    pub transport: Option<TransportChoice>,
    pub active: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub last_used_ms: u64,
}

impl Profile {
    pub fn summary(&self, active: bool) -> ProfileSummary {
        ProfileSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            network_label: self.network.label.clone(),
            network_kind: self.network.kind,
            method: self.link.as_ref().map(|l| l.method.to_string()),
            transport: self.transport,
            active,
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
            last_used_ms: self.last_used_ms,
        }
    }

    /// The `profile` message body: the link without the private key.
    pub fn wire(&self, active: bool) -> WireProfile {
        WireProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            active,
            network: serde_json::json!({"label": self.network.label, "kind": self.network.kind}),
            link: self.link.as_ref().map(StoredLink::public),
            transport: self.transport.and_then(|t| serde_json::to_value(t).ok()).and_then(|v| v.as_str().map(str::to_string)),
            created_ms: self.created_ms,
            updated_ms: self.updated_ms,
            last_used_ms: self.last_used_ms,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfilesFile {
    pub version: u32,
    /// The profile the app uses when it cannot tell the network.
    pub active: Option<String>,
    /// The global transport setting; a profile's own setting overrides it.
    #[serde(default)]
    pub default_transport: TransportChoice,
    pub profiles: Vec<Profile>,
}

/// A profile found for the network the PC is on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileMatch {
    pub profile: ProfileSummary,
    pub how: MatchKind,
}

/// A new profile before its probe has run: the probe builds the [`Profile`] from it, after the
/// link is chosen, with the network key of the adapter the link uses.
#[derive(Clone, Debug)]
pub struct ProfileDraft {
    pub id: String,
    pub name: String,
    pub created_ms: u64,
    /// Stored in the profile; None follows the global default.
    pub transport: Option<TransportChoice>,
    pub net: Arc<dyn NetworkSource>,
}

impl ProfileDraft {
    pub fn new(name: &str, net: Arc<dyn NetworkSource>) -> Result<ProfileDraft, String> {
        Ok(ProfileDraft { id: new_id(), name: clean_name(name)?, created_ms: unix_ms(), transport: None, net })
    }
}

/// Builds the profile for a finished probe. The key is read for the adapter the link used
/// (`local_ip`), off the async threads: it asks Windows (COM, ARP).
pub async fn build_profile(d: &ProfileDraft, link: Option<StoredLink>) -> Profile {
    let ip: Option<IpAddr> = link.as_ref().and_then(|l| l.local_ip.as_deref()).and_then(|s| s.parse().ok());
    let net = d.net.clone();
    let network = tokio::task::spawn_blocking(move || net.current(ip)).await.unwrap_or_else(|_| crate::netkey::NetworkKey::from_facts(&Default::default()));
    let now = unix_ms();
    Profile { id: d.id.clone(), name: d.name.clone(), network, link, transport: d.transport, created_ms: d.created_ms, updated_ms: now, last_used_ms: now }
}

/// A random version 4 UUID.
pub fn new_id() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn clean_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("the profile needs a name".into());
    }
    Ok(n.chars().take(MAX_NAME).collect())
}

/// The best profile for `key`: NLM id matches first, then signature matches; among several, the
/// most recently used (then most recently updated).
pub fn best_match<'a>(profiles: &'a [Profile], key: &NetworkKey) -> Option<(&'a Profile, MatchKind)> {
    for tier in [MatchKind::Exact, MatchKind::Signature] {
        let best = profiles
            .iter()
            .filter(|p| p.network.matches(key) == Some(tier))
            .max_by_key(|p| (p.last_used_ms, p.updated_ms));
        if let Some(p) = best {
            return Some((p, tier));
        }
    }
    None
}

/// Serializes every read-modify-write of the file inside this process.
static LOCK: Mutex<()> = Mutex::new(());

/// The profile file and where it gets the current network from.
#[derive(Clone, Debug)]
pub struct ProfileStore {
    path: PathBuf,
    legacy: Option<PathBuf>,
    net: Arc<dyn NetworkSource>,
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("profiles.json")
}

impl ProfileStore {
    /// `%APPDATA%\Tetherly\profiles.json`, migrating `link.json`, with the real network.
    pub fn system() -> ProfileStore {
        ProfileStore { path: default_path(), legacy: Some(store::legacy_path()), net: Arc::new(SystemNetwork) }
    }

    pub fn new(path: PathBuf, legacy: Option<PathBuf>, net: Arc<dyn NetworkSource>) -> ProfileStore {
        ProfileStore { path, legacy, net }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn network_source(&self) -> Arc<dyn NetworkSource> {
        self.net.clone()
    }

    /// The key of the network the PC is on now.
    pub fn current_network(&self) -> NetworkKey {
        self.net.current(None)
    }

    // ------------------------------------------------------------------ file

    fn read(&self) -> ProfilesFile {
        match std::fs::read(&self.path) {
            Ok(b) => match serde_json::from_slice::<ProfilesFile>(&b) {
                Ok(mut f) if f.version >= 1 && f.version <= FILE_VERSION => {
                    // version 1 links have no plan: they read as plan-less and derive one on demand
                    if f.version < FILE_VERSION {
                        f.version = FILE_VERSION;
                        for p in &mut f.profiles {
                            if let Some(l) = &mut p.link {
                                l.version = store::FILE_VERSION;
                            }
                        }
                    }
                    f
                }
                _ => {
                    // keep what could not be read; never overwrite it silently
                    let bad = self.path.with_extension("json.bad");
                    let _ = std::fs::rename(&self.path, bad);
                    ProfilesFile { version: FILE_VERSION, ..Default::default() }
                }
            },
            Err(_) => self.migrate().unwrap_or(ProfilesFile { version: FILE_VERSION, ..Default::default() }),
        }
    }

    /// Runs only while `profiles.json` does not exist: the old `link.json` becomes the profile
    /// "Default", keyed to the current network, and is renamed `link.json.migrated`.
    fn migrate(&self) -> Option<ProfilesFile> {
        let legacy = self.legacy.as_ref()?;
        let link = store::load_legacy(legacy)?;
        let ip: Option<IpAddr> = link.local_ip.as_deref().and_then(|s| s.parse().ok());
        let now = unix_ms();
        let p = Profile {
            id: new_id(),
            name: "Default".into(),
            network: self.net.current(ip),
            transport: None,
            created_ms: link.chosen_at_ms.min(now),
            updated_ms: now,
            last_used_ms: now,
            link: Some(link),
        };
        let f = ProfilesFile { version: FILE_VERSION, active: Some(p.id.clone()), profiles: vec![p], ..Default::default() };
        self.write(&f).ok()?;
        let mut done = legacy.clone().into_os_string();
        done.push(".migrated");
        if std::fs::rename(legacy, &done).is_err() {
            let _ = std::fs::remove_file(legacy);
        }
        Some(f)
    }

    /// Temp file next to the target, flushed to disk, then renamed over it: a crash leaves the
    /// old file or the new one, never half of either.
    fn write(&self, f: &ProfilesFile) -> Result<(), String> {
        use std::io::Write;
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
        }
        let tmp = self.path.with_extension(format!("json.{}.{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let bytes = serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?;
        let res = (|| {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &self.path)
        })();
        res.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot save {}: {e}", self.path.display())
        })
    }

    fn modify<T>(&self, f: impl FnOnce(&mut ProfilesFile) -> Result<T, String>) -> Result<T, String> {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.read();
        let out = f(&mut file)?;
        self.write(&file)?;
        Ok(out)
    }

    // ------------------------------------------------------------------ queries

    pub fn load(&self) -> ProfilesFile {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.read()
    }

    pub fn profiles(&self) -> Vec<Profile> {
        self.load().profiles
    }

    pub fn get(&self, id: &str) -> Option<Profile> {
        self.load().profiles.into_iter().find(|p| p.id == id)
    }

    pub fn active_id(&self) -> Option<String> {
        self.load().active
    }

    /// The global transport setting ("Bluetooth" is `Auto`, "Wired only" is `Wired`).
    pub fn default_transport(&self) -> TransportChoice {
        self.load().default_transport
    }

    /// What a profile uses: its own setting, else the global one.
    pub fn effective_transport(&self, p: &Profile) -> TransportChoice {
        p.transport.unwrap_or_else(|| self.default_transport())
    }

    pub fn set_default_transport(&self, t: TransportChoice) -> Result<(), String> {
        self.modify(|f| {
            f.default_transport = t;
            Ok(())
        })
    }

    /// None: follow the global setting again.
    pub fn set_transport(&self, id: &str, t: Option<TransportChoice>) -> Result<Profile, String> {
        self.modify(|f| {
            let p = f.profiles.iter_mut().find(|p| p.id == id).ok_or("no such profile")?;
            p.transport = t;
            p.updated_ms = unix_ms();
            Ok(p.clone())
        })
    }

    /// The profile for `key`, see [`best_match`].
    pub fn find_for_key(&self, key: &NetworkKey) -> Option<(Profile, MatchKind)> {
        let f = self.load();
        best_match(&f.profiles, key).map(|(p, k)| (p.clone(), k))
    }

    /// The profile for the network the PC is on now.
    pub fn for_current_network(&self) -> Option<(Profile, MatchKind)> {
        self.find_for_key(&self.current_network())
    }

    // ------------------------------------------------------------------ changes

    /// Adds the profile, or replaces the one with the same id.
    pub fn upsert(&self, p: Profile, make_active: bool) -> Result<(), String> {
        self.modify(|f| {
            match f.profiles.iter_mut().find(|x| x.id == p.id) {
                Some(x) => *x = p.clone(),
                None => f.profiles.push(p.clone()),
            }
            if make_active || f.active.is_none() {
                f.active = Some(p.id.clone());
            }
            Ok(())
        })
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Profile, String> {
        let name = clean_name(name)?;
        self.modify(|f| {
            let p = f.profiles.iter_mut().find(|p| p.id == id).ok_or("no such profile")?;
            p.name = name;
            p.updated_ms = unix_ms();
            Ok(p.clone())
        })
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        self.modify(|f| {
            let n = f.profiles.len();
            f.profiles.retain(|p| p.id != id);
            if f.profiles.len() == n {
                return Err("no such profile".into());
            }
            if f.active.as_deref() == Some(id) {
                f.active = f.profiles.iter().max_by_key(|p| p.last_used_ms).map(|p| p.id.clone());
            }
            Ok(())
        })
    }

    /// Makes it the active profile and counts as a use.
    pub fn set_active(&self, id: &str) -> Result<Profile, String> {
        self.modify(|f| {
            let p = f.profiles.iter_mut().find(|p| p.id == id).ok_or("no such profile")?;
            p.last_used_ms = unix_ms();
            let p = p.clone();
            f.active = Some(id.to_string());
            Ok(p)
        })
    }

    /// Notes that the profile's link worked just now.
    pub fn mark_used(&self, id: &str) -> Result<(), String> {
        self.modify(|f| {
            let p = f.profiles.iter_mut().find(|p| p.id == id).ok_or("no such profile")?;
            p.last_used_ms = unix_ms();
            Ok(())
        })
    }

    /// Replaces the link of a profile (after a reconnect), and, when given, its network key.
    pub fn set_link(&self, id: &str, link: Option<StoredLink>, network: Option<NetworkKey>) -> Result<Profile, String> {
        self.modify(|f| {
            let p = f.profiles.iter_mut().find(|p| p.id == id).ok_or("no such profile")?;
            p.link = link;
            if let Some(n) = network {
                p.network = n;
            }
            p.updated_ms = unix_ms();
            p.last_used_ms = p.updated_ms;
            Ok(p.clone())
        })
    }

    /// The phone was removed from this PC: every profile (each holds that phone's link, tokens and
    /// keys) goes, and an old `link.json` with it so it is not migrated back. The global transport
    /// setting stays. Returns how many profiles there were.
    pub fn forget_all(&self) -> Result<usize, String> {
        if let Some(l) = &self.legacy {
            let _ = std::fs::remove_file(l);
        }
        self.modify(|f| {
            let n = f.profiles.len();
            f.profiles.clear();
            f.active = None;
            Ok(n)
        })
    }

    // ------------------------------------------------------------------ the API the app binds

    pub fn summaries(&self) -> Vec<ProfileSummary> {
        let f = self.load();
        f.profiles.iter().map(|p| p.summary(f.active.as_deref() == Some(p.id.as_str()))).collect()
    }

    pub fn match_for_current_network(&self) -> Option<ProfileMatch> {
        let f = self.load();
        let key = self.current_network();
        best_match(&f.profiles, &key).map(|(p, how)| ProfileMatch { profile: p.summary(f.active.as_deref() == Some(p.id.as_str())), how })
    }

    /// Runs the probe (cable required) and saves what it finds under the current network. The
    /// probe's own `profile` field is set here. `LinkChosen` and `NetworkUnavailable` both save a
    /// profile (the second one without a link); `Failed` and `Cancelled` save nothing.
    ///
    /// `transport`: the control channel for this profile and from now on (None: the global
    /// setting, and the profile follows it).
    pub async fn create(&self, name: &str, transport: Option<TransportChoice>, mut opts: ProbeOpts, progress: ProgressFn, cancel: CancellationToken) -> Result<Created, String> {
        if opts.mode == Some(crate::MeasureMode::UltraQuick) {
            return Err("ultraquick only lists methods and makes no profile: use list_methods".into());
        }
        let mut draft = ProfileDraft::new(name, self.net.clone())?;
        draft.transport = transport;
        opts.choice = transport.unwrap_or_else(|| self.default_transport());
        opts.profile = Some(draft);
        let report = crate::probe(opts, progress, cancel).await;
        let mut summary = None;
        if matches!(report.outcome, Outcome::LinkChosen | Outcome::NetworkUnavailable) {
            if let Some(p) = report.profile.clone() {
                self.upsert(p.clone(), true)?;
                summary = Some(p.summary(true));
            }
        }
        Ok(Created { outcome: report.outcome, message: report.message.clone(), profile: summary, report })
    }
}

/// What [`ProfileStore::create`] gives back.
#[derive(Clone, Debug)]
pub struct Created {
    pub outcome: Outcome,
    pub message: String,
    pub profile: Option<ProfileSummary>,
    pub report: ProbeReport,
}

// ---------------------------------------------------------------------- free API (real store)

/// The key of the network the PC is on, see [`NetworkKey`].
pub fn current_network() -> NetworkKey {
    crate::netkey::current_network()
}

pub fn list_profiles() -> Vec<ProfileSummary> {
    ProfileStore::system().summaries()
}

pub fn profile_for_current_network() -> Option<ProfileMatch> {
    ProfileStore::system().match_for_current_network()
}

pub async fn create_profile(name: &str, transport: Option<TransportChoice>, opts: ProbeOpts, progress: ProgressFn, cancel: CancellationToken) -> Result<Created, String> {
    ProfileStore::system().create(name, transport, opts, progress, cancel).await
}

pub fn default_transport() -> TransportChoice {
    ProfileStore::system().default_transport()
}

pub fn set_default_transport(t: TransportChoice) -> Result<(), String> {
    ProfileStore::system().set_default_transport(t)
}

pub fn set_profile_transport(id: &str, t: Option<TransportChoice>) -> Result<ProfileSummary, String> {
    let s = ProfileStore::system();
    let p = s.set_transport(id, t)?;
    Ok(p.summary(s.active_id().as_deref() == Some(id)))
}

pub fn rename_profile(id: &str, name: &str) -> Result<ProfileSummary, String> {
    let s = ProfileStore::system();
    let p = s.rename(id, name)?;
    Ok(p.summary(s.active_id().as_deref() == Some(id)))
}

pub fn delete_profile(id: &str) -> Result<(), String> {
    ProfileStore::system().delete(id)
}

pub fn set_active(id: &str) -> Result<ProfileSummary, String> {
    ProfileStore::system().set_active(id).map(|p| p.summary(true))
}

/// See [`ProfileStore::forget_all`].
pub fn forget_all() -> Result<usize, String> {
    ProfileStore::system().forget_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netkey::{FixedNetwork, NetKind, NetworkFacts};
    use crate::methods::{MethodId, Set};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("linkprobe-profiles-{tag}-{}-{}", std::process::id(), new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn key(nlm: Option<&str>, ssid: Option<&str>, mac: Option<&str>, label: &str) -> NetworkKey {
        let mut k = NetworkKey::from_facts(&NetworkFacts {
            kind: Some(NetKind::Wifi),
            nlm_id: nlm.map(Into::into),
            nlm_name: Some(label.into()),
            ssid: ssid.map(Into::into),
            gateway_mac: mac.map(Into::into),
            ..Default::default()
        });
        k.label = label.into();
        k
    }

    fn link(method: &str) -> StoredLink {
        StoredLink {
            version: store::FILE_VERSION,
            chosen_at_ms: 5,
            method: MethodId::new(Set::Same, method),
            reliable: true,
            client: "pc".into(),
            peer_addr: Some("192.168.1.5:47001".into()),
            phone_detail: None,
            local_ip: Some("192.168.1.20".into()),
            if_index: Some(4),
            iface: None,
            ports: serde_json::json!({"tcp": 47001}),
            pc_token: "pc".into(),
            phone_token: "phone".into(),
            cert_pin: None,
            cert_der: Some("c2VjcmV0".into()),
            cert_key: Some("a2V5".into()),
            network: Default::default(),
            media: None,
            metrics: None,
            plan: None,
        }
    }

    fn profile(name: &str, k: NetworkKey, used: u64) -> Profile {
        Profile { id: new_id(), name: name.into(), network: k, link: Some(link("tcp")), transport: None, created_ms: 1, updated_ms: used, last_used_ms: used }
    }

    fn store_in(dir: &Path, k: NetworkKey) -> ProfileStore {
        ProfileStore::new(dir.join("profiles.json"), Some(dir.join("link.json")), Arc::new(FixedNetwork(k)))
    }

    #[test]
    fn ids_are_random_v4_uuids() {
        let (a, b) = (new_id(), new_id());
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(a.as_bytes()[14], b'4');
        assert!(matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn round_trip() {
        let d = tmp("rt");
        let s = store_in(&d, key(Some("{A}"), None, None, "x"));
        assert!(s.profiles().is_empty());
        let p = profile("Home", key(Some("{A}"), Some("Home"), Some("aa:bb:cc:dd:ee:01"), "Home"), 10);
        s.upsert(p.clone(), true).unwrap();
        let again = store_in(&d, key(None, None, None, "y"));
        assert_eq!(again.profiles(), vec![p.clone()]);
        assert_eq!(again.active_id(), Some(p.id.clone()));
        assert_eq!(again.get(&p.id).unwrap().link.unwrap().cert_key.as_deref(), Some("a2V5"), "the private key stays in the file");
        // the UI view and the wire view hold no key
        assert!(!serde_json::to_string(&p.summary(true)).unwrap().contains("a2V5"));
        let w = serde_json::to_string(&p.wire(true)).unwrap();
        assert!(!w.contains("cert_key") && !w.contains("cert_der") && w.contains("pc_token"), "{w}");
        // rename, set_active, delete
        again.rename(&p.id, "  Home sweet home ").unwrap();
        assert_eq!(again.get(&p.id).unwrap().name, "Home sweet home");
        assert!(again.rename(&p.id, "   ").is_err());
        assert!(again.rename("nope", "x").is_err());
        let q = profile("Work", key(Some("{B}"), None, None, "Work"), 20);
        again.upsert(q.clone(), false).unwrap();
        assert_eq!(again.active_id(), Some(p.id.clone()));
        again.set_active(&q.id).unwrap();
        assert_eq!(again.active_id(), Some(q.id.clone()));
        again.delete(&q.id).unwrap();
        assert_eq!(again.active_id(), Some(p.id.clone()), "the active profile falls back to another one");
        assert!(again.delete(&q.id).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn forget_all_drops_every_profile_and_keeps_the_transport_setting() {
        let d = tmp("forget");
        let s = store_in(&d, key(Some("{A}"), None, None, "x"));
        s.upsert(profile("Home", key(Some("{A}"), None, None, "Home"), 10), true).unwrap();
        s.upsert(profile("Work", key(Some("{B}"), None, None, "Work"), 20), false).unwrap();
        let t = TransportChoice::Wired;
        s.set_default_transport(t).unwrap();
        std::fs::write(d.join("link.json"), b"{}").unwrap();
        assert_eq!(s.forget_all().unwrap(), 2);
        let again = store_in(&d, key(Some("{A}"), None, None, "x"));
        assert!(again.profiles().is_empty());
        assert_eq!(again.active_id(), None);
        assert_eq!(again.default_transport(), t);
        assert!(!d.join("link.json").exists(), "the old link is not migrated back");
        assert!(!std::fs::read_to_string(d.join("profiles.json")).unwrap().contains("a2V5"), "no key left");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn duplicate_names_on_different_networks_both_work() {
        let d = tmp("dup");
        let net_a = key(Some("{AAAA}"), Some("Home"), Some("aa:aa:aa:aa:aa:01"), "Home");
        let net_b = key(Some("{BBBB}"), Some("Home"), Some("bb:bb:bb:bb:bb:02"), "Home");
        let s = store_in(&d, net_a.clone());
        let (pa, pb) = (profile("Home", net_a.clone(), 1), profile("Home", net_b.clone(), 2));
        s.upsert(pa.clone(), false).unwrap();
        s.upsert(pb.clone(), false).unwrap();
        assert_eq!(s.profiles().len(), 2);
        assert_eq!(s.find_for_key(&net_a).unwrap().0.id, pa.id);
        assert_eq!(s.find_for_key(&net_b).unwrap().0.id, pb.id);
        // a third network with the same display name matches neither
        assert!(s.find_for_key(&key(Some("{CCCC}"), Some("Home"), Some("cc:cc:cc:cc:cc:03"), "Home")).is_none());
        assert_ne!(pa.id, pb.id);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn matching_order_and_most_recent() {
        let by_sig = key(None, Some("Work"), Some("aa:aa:aa:aa:aa:aa"), "Work");
        let by_nlm = key(Some("{N}"), Some("Other"), Some("bb:bb:bb:bb:bb:bb"), "Other");
        // the PC is now on a network whose NLM id is {N} and whose SSID and gateway are Work's
        let now = key(Some("{N}"), Some("Work"), Some("aa:aa:aa:aa:aa:aa"), "now");
        let old_sig = profile("sig-old", by_sig.clone(), 1);
        let new_sig = profile("sig-new", by_sig.clone(), 9);
        let nlm = profile("nlm", by_nlm.clone(), 2);
        let all = vec![old_sig.clone(), new_sig.clone(), nlm.clone()];
        let (p, how) = best_match(&all, &now).unwrap();
        assert_eq!((p.name.as_str(), how), ("nlm", MatchKind::Exact), "the NLM id beats a more recently used signature match");
        // without the NLM profile: signature, and of two the most recently used
        let (p, how) = best_match(&all[..2], &now).unwrap();
        assert_eq!((p.name.as_str(), how), ("sig-new", MatchKind::Signature));
        // two exact matches: the most recently used
        let a = profile("a", by_nlm.clone(), 3);
        let b = profile("b", by_nlm.clone(), 7);
        assert_eq!(best_match(&[a, b], &now).unwrap().0.name, "b");
        // nothing matches
        assert!(best_match(&all, &key(Some("{Z}"), Some("Zed"), Some("cc:cc:cc:cc:cc:cc"), "z")).is_none());
        assert!(best_match(&[], &now).is_none());
    }

    #[test]
    fn migrates_link_json_once() {
        let d = tmp("mig");
        let k = key(Some("{HOME}"), Some("Home"), Some("aa:aa:aa:aa:aa:aa"), "Home");
        let s = store_in(&d, k.clone());
        // an old link.json: raw gateway_mac under the old field name
        let mut v = serde_json::to_value(link("udp")).unwrap();
        v["network"] = serde_json::json!({"ssid": "Home", "gateway": "192.168.1.1", "gateway_mac": "AA:BB:CC:DD:EE:FF", "local_ip": "192.168.1.20", "if_alias": "Wi-Fi"});
        std::fs::write(d.join("link.json"), serde_json::to_vec(&v).unwrap()).unwrap();
        let ps = s.profiles();
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].name, "Default");
        assert_eq!(ps[0].network, k, "keyed to the current network");
        let l = ps[0].link.as_ref().unwrap();
        assert_eq!(l.method.name, "udp");
        assert_eq!(l.network.gateway_hash.as_deref(), Some(crate::netinfo::hash_mac("AA:BB:CC:DD:EE:FF").as_str()));
        assert!(!std::fs::read_to_string(d.join("profiles.json")).unwrap().to_ascii_lowercase().contains("aa:bb:cc:dd:ee:ff"), "no raw MAC is stored");
        assert_eq!(s.active_id(), Some(ps[0].id.clone()));
        assert!(!d.join("link.json").exists());
        assert!(d.join("link.json.migrated").exists());
        // a second link.json does not migrate again: profiles.json exists
        std::fs::write(d.join("link.json"), serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(store_in(&d, k).profiles().len(), 1);
        // no link.json and no profiles.json: nothing is created
        let d2 = tmp("mig-none");
        let s2 = store_in(&d2, key(None, None, None, "x"));
        assert!(s2.profiles().is_empty());
        assert!(!d2.join("profiles.json").exists());
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(d2);
    }

    #[test]
    fn a_bad_file_is_kept_not_overwritten() {
        let d = tmp("bad");
        std::fs::write(d.join("profiles.json"), b"{ not json").unwrap();
        let s = store_in(&d, key(None, None, None, "x"));
        assert!(s.profiles().is_empty());
        assert!(d.join("profiles.json.bad").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn writes_are_atomic() {
        let d = tmp("atomic");
        let s = store_in(&d, key(None, None, None, "x"));
        // a crashed earlier write left a temp file: it never counts
        std::fs::write(d.join("profiles.json.999.0.tmp"), b"{ half a file").unwrap();
        s.upsert(profile("first", key(Some("{1}"), None, None, "1"), 1), true).unwrap();
        // many writers at once: the file always parses and holds every profile
        let mut hs = Vec::new();
        for t in 0..8 {
            let s = s.clone();
            hs.push(std::thread::spawn(move || {
                for i in 0..10 {
                    s.upsert(profile(&format!("p{t}-{i}"), key(Some(&format!("{{{t}-{i}}}")), None, None, "n"), 1), false).unwrap();
                    let f: ProfilesFile = serde_json::from_slice(&std::fs::read(s.path()).unwrap()).expect("never a half-written file");
                    assert_eq!(f.version, FILE_VERSION);
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(s.profiles().len(), 81);
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp") && !n.starts_with("profiles.json.999"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn transport_setting_global_and_per_profile() {
        let d = tmp("transport");
        let s = store_in(&d, key(Some("{A}"), None, None, "x"));
        assert_eq!(s.default_transport(), TransportChoice::Auto, "Bluetooth when available is the default");
        let p = profile("Home", key(Some("{A}"), None, None, "Home"), 1);
        s.upsert(p.clone(), true).unwrap();
        assert_eq!(s.effective_transport(&s.get(&p.id).unwrap()), TransportChoice::Auto);
        s.set_default_transport(TransportChoice::Wired).unwrap();
        assert_eq!(s.effective_transport(&s.get(&p.id).unwrap()), TransportChoice::Wired, "a profile follows the global setting");
        s.set_transport(&p.id, Some(TransportChoice::Auto)).unwrap();
        let q = s.get(&p.id).unwrap();
        assert_eq!(s.effective_transport(&q), TransportChoice::Auto, "its own setting wins");
        assert_eq!(q.wire(true).transport.as_deref(), Some("auto"));
        s.set_transport(&p.id, None).unwrap();
        assert_eq!(s.effective_transport(&s.get(&p.id).unwrap()), TransportChoice::Wired);
        // it survives a reload, and an old file without the fields reads as Auto
        assert_eq!(store_in(&d, key(None, None, None, "y")).default_transport(), TransportChoice::Wired);
        let old: ProfilesFile = serde_json::from_str(r#"{"version":1,"active":null,"profiles":[]}"#).unwrap();
        assert_eq!(old.default_transport, TransportChoice::Auto);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn names_are_trimmed_and_limited() {
        assert_eq!(clean_name("  Work  ").unwrap(), "Work");
        assert_eq!(clean_name(&"x".repeat(100)).unwrap().len(), MAX_NAME);
        assert!(clean_name("").is_err());
    }
}
