//! The key a connection profile is tied to: which network the PC is on, without relying on the
//! network's display name (two places can both be called "Home" or "eduroam").
//!
//! Two parts, both made from Win32 or COM APIs (no `netsh`, no PowerShell):
//!
//! 1. `nlm_id`: the Network List Manager's id of the connected network that the adapter belongs
//!    to (`INetwork::GetNetworkId`). Windows keeps one id per network profile, so every access
//!    point of a big network such as eduroam shares it. Windows Vista or later (so Windows 10 1809
//!    has it); `INetworkListManager`, `INetwork`, `INetworkConnection`.
//! 2. `signature`: a SHA-256 over the Wi-Fi SSID (`WlanQueryInterface` current connection,
//!    Windows Vista or later, looked up at run time) and the default gateway's MAC
//!    (`GetIpNetEntry2` / `ResolveIpNetEntry2`, Windows Vista or later). The MAC is hashed, never
//!    stored. The BSSID is never used: one SSID has many access points.
//!
//! Wired, hotspot and unknown networks still produce a key, see [`NetworkKey::from_facts`].

use crate::netinfo::{self, Adapter};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::IpAddr;

pub const KEY_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetKind {
    Wifi,
    /// Ethernet or any other adapter that is not Wi-Fi.
    Wired,
    /// The PC's own Mobile hotspot (Wi-Fi Direct virtual adapter).
    Hotspot,
    /// No adapter was found.
    Unknown,
}

/// How two keys matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// Same Network List Manager id.
    Exact,
    /// Same SSID and gateway hash (or the wired and hotspot equivalents).
    Signature,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkKey {
    pub version: u32,
    pub kind: NetKind,
    /// `{GUID}` of the network in the Network List Manager.
    pub nlm_id: Option<String>,
    /// Hex SHA-256 fallback, see the module docs. None when there is nothing to hash.
    pub signature: Option<String>,
    /// For display only (the network's name). Never compared.
    pub label: String,
}

/// What the Win32 and COM calls found, before it becomes a key. The raw MAC lives only here, in
/// memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetworkFacts {
    pub kind: Option<NetKind>,
    pub nlm_id: Option<String>,
    pub nlm_name: Option<String>,
    pub ssid: Option<String>,
    pub gateway_mac: Option<String>,
    /// `192.168.1.0/24`
    pub subnet: Option<String>,
}

impl NetworkKey {
    /// Never fails. The signature is, in order of what is known:
    /// - SSID and gateway MAC: Wi-Fi networks;
    /// - the SSID alone, or the gateway MAC alone (wired networks, and Wi-Fi whose gateway is
    ///   not answering ARP);
    /// - the subnet (the PC's Mobile hotspot has no gateway: `192.168.137.0/24`, so every PC
    ///   hotspot counts as one network);
    /// - none: a key with only the kind; it matches nothing.
    pub fn from_facts(f: &NetworkFacts) -> NetworkKey {
        let kind = f.kind.unwrap_or(NetKind::Unknown);
        let signature = if f.ssid.is_some() || f.gateway_mac.is_some() {
            Some(digest(&["wifi-or-wired", f.ssid.as_deref().unwrap_or(""), &f.gateway_mac.as_deref().unwrap_or("").to_ascii_lowercase()]))
        } else {
            f.subnet.as_deref().map(|s| digest(&["subnet", s]))
        };
        let label = f
            .nlm_name
            .clone()
            .or_else(|| f.ssid.clone())
            .unwrap_or_else(|| match kind {
                NetKind::Wifi => "Wi-Fi".into(),
                NetKind::Wired => "Wired network".into(),
                NetKind::Hotspot => "Mobile hotspot".into(),
                NetKind::Unknown => "Unknown network".into(),
            });
        NetworkKey { version: KEY_VERSION, kind, nlm_id: f.nlm_id.clone().map(|s| s.to_ascii_uppercase()), signature, label }
    }

    /// The NLM id first, then the signature, else None. The label is never compared.
    pub fn matches(&self, other: &NetworkKey) -> Option<MatchKind> {
        if let (Some(a), Some(b)) = (&self.nlm_id, &other.nlm_id) {
            if a.eq_ignore_ascii_case(b) {
                return Some(MatchKind::Exact);
            }
        }
        match (&self.signature, &other.signature) {
            (Some(a), Some(b)) if a == b => Some(MatchKind::Signature),
            _ => None,
        }
    }
}

/// The network's identity for caches keyed per network (the data link's per-method speeds and
/// probe results): the gateway's MAC and the subnet, with the kind and the SSID alongside. Unlike
/// [`NetworkKey::matches`] it never goes by the Network List Manager's profile (one profile can
/// span many routers) or by a name: two networks called "Home" behind different routers, or on
/// different subnets, are different networks here. Hashed, so no MAC or SSID is stored. None when
/// neither the gateway's MAC nor the subnet is known.
pub fn identity(f: &NetworkFacts) -> Option<String> {
    if f.gateway_mac.is_none() && f.subnet.is_none() {
        return None;
    }
    let kind = match f.kind.unwrap_or(NetKind::Unknown) {
        NetKind::Wifi => "wifi",
        NetKind::Wired => "wired",
        NetKind::Hotspot => "hotspot",
        NetKind::Unknown => "unknown",
    };
    let mac = f.gateway_mac.as_deref().unwrap_or("").to_ascii_lowercase();
    Some(digest(&["identity", kind, f.ssid.as_deref().unwrap_or(""), &mac, f.subnet.as_deref().unwrap_or("")]))
}

/// [`identity`] of the network on the default route (or of the adapter owning `local_ip`). No
/// Network List Manager call: only the adapter table, the SSID and the gateway's neighbor entry.
pub fn current_identity(local_ip: Option<IpAddr>) -> Option<String> {
    let table = netinfo::adapters();
    let a = local_ip.and_then(|ip| table.iter().find(|a| a.ip == ip).cloned()).or_else(|| netinfo::primary_adapter(&table))?;
    let f = NetworkFacts {
        kind: Some(if a.is_wifi_direct() {
            NetKind::Hotspot
        } else if a.ieee80211 {
            NetKind::Wifi
        } else {
            NetKind::Wired
        }),
        ssid: if a.is_wifi() { netinfo::ssid_of(&a.guid) } else { None },
        gateway_mac: match a.gateway {
            Some(IpAddr::V4(g)) => netinfo::neighbor_mac(g, a.index),
            _ => None,
        },
        subnet: match a.ip {
            IpAddr::V4(ip) => Some(netinfo::subnet_of(ip, a.prefix)),
            IpAddr::V6(_) => None,
        },
        ..Default::default()
    };
    identity(&f)
}

fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    h.update(b"tetherly-network-v1");
    for p in parts {
        h.update(b"|");
        h.update(p.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Where profiles get the current network from; tests use a fixed one.
pub trait NetworkSource: std::fmt::Debug + Send + Sync {
    /// The key of the network the PC is on. `local_ip` names the adapter the link uses (the
    /// stored link's `local_ip`); None: the adapter that holds the default route.
    fn current(&self, local_ip: Option<IpAddr>) -> NetworkKey;
}

/// The real thing: Win32 and COM.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemNetwork;

impl NetworkSource for SystemNetwork {
    fn current(&self, local_ip: Option<IpAddr>) -> NetworkKey {
        current_network_for(local_ip)
    }
}

/// A key that never changes (tests).
#[derive(Debug, Clone)]
pub struct FixedNetwork(pub NetworkKey);

impl NetworkSource for FixedNetwork {
    fn current(&self, _: Option<IpAddr>) -> NetworkKey {
        self.0.clone()
    }
}

/// The key of the network on the default route.
pub fn current_network() -> NetworkKey {
    current_network_for(None)
}

/// The key of the network an adapter is on: the adapter owning `local_ip`, else the default
/// route's.
pub fn current_network_for(local_ip: Option<IpAddr>) -> NetworkKey {
    let table = netinfo::adapters();
    let adapter = local_ip
        .and_then(|ip| table.iter().find(|a| a.ip == ip).cloned())
        .or_else(|| netinfo::primary_adapter(&table));
    NetworkKey::from_facts(&match &adapter {
        Some(a) => facts_of(a),
        None => NetworkFacts::default(),
    })
}

/// Reads everything about one adapter's network.
pub fn facts_of(a: &Adapter) -> NetworkFacts {
    let (nlm_id, nlm_name) = match nlm_network(&a.guid) {
        Some((i, n)) => (Some(i), Some(n).filter(|n| !n.is_empty())),
        None => (None, None),
    };
    NetworkFacts {
        kind: Some(if a.is_wifi_direct() {
            NetKind::Hotspot
        } else if a.ieee80211 {
            NetKind::Wifi
        } else {
            NetKind::Wired
        }),
        nlm_id,
        nlm_name,
        ssid: if a.is_wifi() { netinfo::ssid_of(&a.guid) } else { None },
        gateway_mac: match a.gateway {
            Some(IpAddr::V4(g)) => netinfo::neighbor_mac(g, a.index),
            _ => None,
        },
        subnet: match a.ip {
            IpAddr::V4(ip) => Some(netinfo::subnet_of(ip, a.prefix)),
            IpAddr::V6(_) => None,
        },
    }
}

/// Id and name of the connected network the adapter (`{GUID}`) belongs to, from the Network
/// List Manager. Runs on its own thread so the COM apartment never clashes with the caller's.
pub fn nlm_network(adapter_guid: &str) -> Option<(String, String)> {
    let guid = adapter_guid.to_string();
    std::thread::Builder::new().name("linkprobe-nlm".into()).spawn(move || nlm_on_this_thread(&guid)).ok()?.join().ok()?
}

fn nlm_on_this_thread(adapter_guid: &str) -> Option<(String, String)> {
    use windows::Win32::Networking::NetworkListManager::{INetworkListManager, NetworkListManager, NLM_ENUM_NETWORK_CONNECTED};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
    // SAFETY: COM calls on a thread that initialised COM itself and uninitialises it at the end;
    // every interface pointer is released when it drops, before CoUninitialize.
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return None;
        }
        let found = (|| -> windows::core::Result<Option<(String, String)>> {
            let mgr: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
            let nets = mgr.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)?;
            loop {
                let mut one = [None];
                let mut got = 0u32;
                let _ = nets.Next(&mut one, Some(&mut got));
                let Some(net) = one[0].take().filter(|_| got == 1) else { break };
                let conns = net.GetNetworkConnections()?;
                loop {
                    let mut c = [None];
                    let mut n = 0u32;
                    let _ = conns.Next(&mut c, Some(&mut n));
                    let Some(conn) = c[0].take().filter(|_| n == 1) else { break };
                    if netinfo::guid_str(&conn.GetAdapterId()?).eq_ignore_ascii_case(adapter_guid) {
                        let id = netinfo::guid_str(&net.GetNetworkId()?);
                        let name = net.GetName().map(|b| b.to_string()).unwrap_or_default();
                        return Ok(Some((id, name)));
                    }
                }
            }
            Ok(None)
        })();
        CoUninitialize();
        found.ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(ssid: Option<&str>, mac: Option<&str>) -> NetworkFacts {
        NetworkFacts { kind: Some(NetKind::Wifi), ssid: ssid.map(Into::into), gateway_mac: mac.map(Into::into), ..Default::default() }
    }

    #[test]
    fn the_name_never_decides() {
        let mut a = facts(Some("Home"), Some("AA:BB:CC:00:00:01"));
        a.nlm_name = Some("Home".into());
        let mut b = facts(Some("Home"), Some("AA:BB:CC:00:00:02"));
        b.nlm_name = Some("Home".into());
        let (ka, kb) = (NetworkKey::from_facts(&a), NetworkKey::from_facts(&b));
        assert_eq!(ka.label, kb.label);
        assert_eq!(ka.matches(&kb), None, "same SSID, another router: another network");
    }

    #[test]
    fn nlm_id_wins_and_ignores_case() {
        let mut a = facts(Some("eduroam"), Some("aa:aa:aa:aa:aa:aa"));
        a.nlm_id = Some("{abc}".into());
        let mut b = facts(Some("eduroam"), None);
        b.nlm_id = Some("{ABC}".into());
        assert_eq!(NetworkKey::from_facts(&a).matches(&NetworkKey::from_facts(&b)), Some(MatchKind::Exact));
    }

    #[test]
    fn signature_is_the_fallback() {
        let a = NetworkKey::from_facts(&facts(Some("Work"), Some("AA:BB:CC:DD:EE:FF")));
        let b = NetworkKey::from_facts(&facts(Some("Work"), Some("aa:bb:cc:dd:ee:ff")));
        assert_eq!(a.matches(&b), Some(MatchKind::Signature));
        let c = NetworkKey::from_facts(&facts(Some("Work2"), Some("aa:bb:cc:dd:ee:ff")));
        assert_eq!(a.matches(&c), None);
    }

    #[test]
    fn no_raw_mac_or_ssid_in_the_signature() {
        let k = NetworkKey::from_facts(&facts(Some("SecretNet"), Some("AA:BB:CC:DD:EE:FF")));
        let j = serde_json::to_string(&k).unwrap();
        assert!(!j.to_ascii_lowercase().contains("aa:bb:cc"), "{j}");
        assert_eq!(k.signature.as_ref().unwrap().len(), 64);
    }

    #[test]
    fn wired_hotspot_and_unknown_still_get_a_key() {
        let wired = NetworkKey::from_facts(&NetworkFacts { kind: Some(NetKind::Wired), gateway_mac: Some("00:11:22:33:44:55".into()), ..Default::default() });
        assert_eq!(wired.kind, NetKind::Wired);
        assert!(wired.signature.is_some());
        let hotspot = NetworkKey::from_facts(&NetworkFacts { kind: Some(NetKind::Hotspot), subnet: Some("192.168.137.0/24".into()), ..Default::default() });
        assert!(hotspot.signature.is_some());
        assert_eq!(hotspot.label, "Mobile hotspot");
        let none = NetworkKey::from_facts(&NetworkFacts::default());
        assert_eq!((none.kind, none.signature.clone()), (NetKind::Unknown, None));
        assert_eq!(none.matches(&none), None, "a key with nothing to compare matches nothing");
    }

    #[test]
    fn identity_is_router_and_subnet_not_name() {
        let home = |mac: &str, subnet: &str| NetworkFacts { kind: Some(NetKind::Wifi), ssid: Some("Home".into()), nlm_name: Some("Home".into()), gateway_mac: Some(mac.into()), subnet: Some(subnet.into()), ..Default::default() };
        let a = identity(&home("AA:BB:CC:00:00:01", "192.168.1.0/24")).unwrap();
        assert_eq!(identity(&home("aa:bb:cc:00:00:01", "192.168.1.0/24")).unwrap(), a, "the MAC's case does not matter");
        assert_ne!(identity(&home("AA:BB:CC:00:00:02", "192.168.1.0/24")).unwrap(), a, "same SSID, another router");
        assert_ne!(identity(&home("AA:BB:CC:00:00:01", "192.168.2.0/24")).unwrap(), a, "same router MAC, another subnet");
        // the NLM id never decides: one Windows profile can span routers
        let mut x = home("AA:BB:CC:00:00:01", "192.168.1.0/24");
        x.nlm_id = Some("{abc}".into());
        assert_eq!(identity(&x).unwrap(), a);
        assert_eq!(identity(&NetworkFacts { ssid: Some("Home".into()), ..Default::default() }), None, "a name alone is no identity");
        assert!(!a.contains("aa:bb") && a.len() == 64);
    }

    /// Read-only: asks Windows about this PC's network. Never fails.
    #[test]
    fn reads_this_pcs_network() {
        let k = current_network();
        assert_eq!(k.version, KEY_VERSION);
        eprintln!("{k:?} identity {:?}", current_identity(None));
    }
}
