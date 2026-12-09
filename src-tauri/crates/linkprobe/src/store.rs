//! The chosen link (kept inside a connection profile, see [`crate::profiles`]) and its quick
//! re-test on the next start. `link.json`, where a single link used to live, is only read once
//! by the profile migration.

use crate::engine::{spawn_lines, Engine, Event, LinkTx, Metrics, Role};
use crate::methods::{MethodId, Set};
use crate::net;
use crate::netinfo::{self, NetworkIdentity};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 2: links carry the per-class `plan` (older files have none and read as version 1).
pub const FILE_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaLink {
    pub method: MethodId,
    pub peer_addr: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredLink {
    pub version: u32,
    /// Unix ms when it was chosen.
    pub chosen_at_ms: u64,
    pub method: MethodId,
    pub reliable: bool,
    /// Who opened the connection during the probe: "pc" or "phone".
    pub client: String,
    /// The phone's address and port the PC reached (when the PC was the client).
    pub peer_addr: Option<String>,
    /// The phone's own result line for the method (where it reached the PC).
    pub phone_detail: Option<String>,
    pub local_ip: Option<String>,
    pub if_index: Option<u32>,
    /// `if Wi-Fi wifi 192.168.1.20` style label.
    pub iface: Option<String>,
    /// The set's ports, as in the blobs.
    pub ports: serde_json::Value,
    pub pc_token: String,
    pub phone_token: String,
    /// SHA-256 pin of the PC certificate (tls, https, wss, quic).
    pub cert_pin: Option<String>,
    /// DER certificate and PKCS#8 key, base64, so the PC serves the same pinned certificate later.
    pub cert_der: Option<String>,
    pub cert_key: Option<String>,
    pub network: NetworkIdentity,
    pub media: Option<MediaLink>,
    pub metrics: Option<Metrics>,
    /// Per-class route plan (live video, live audio, interactive, message, bulk). Absent in files
    /// written before version 2: [`StoredLink::plan_or_derive`] builds one from `metrics`.
    #[serde(default)]
    pub plan: Option<linkxfer::plan::LinkPlan>,
}

impl StoredLink {
    /// The stored plan, or one derived from the stored metrics for this link's own method (what a
    /// version 1 file can offer). None when there is neither.
    pub fn plan_or_derive(&self) -> Option<linkxfer::plan::LinkPlan> {
        if let Some(p) = &self.plan {
            return Some(p.clone());
        }
        let c = crate::select::Candidate { id: self.method.clone(), pc_out: true, phone_out: false, relay: false, metrics: self.metrics.clone() };
        self.metrics.as_ref()?;
        Some(crate::select::plan_for(&[c], None, 0.0))
    }

    /// Without the certificate and its private key (for a UI or a log).
    pub fn redacted(&self) -> StoredLink {
        StoredLink { cert_der: None, cert_key: None, ..self.clone() }
    }

    /// What goes to the phone in `choose.link`: everything but the private key.
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("cert_key");
            o.remove("cert_der");
        }
        v
    }

    pub fn cert(&self) -> Option<crate::tls::Cert> {
        let b = base64::engine::general_purpose::STANDARD;
        Some(crate::tls::Cert::from_parts(b.decode(self.cert_der.as_ref()?).ok()?, b.decode(self.cert_key.as_ref()?).ok()?))
    }
}

/// Where the single link lived before connection profiles. Read only, by the migration.
pub fn legacy_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("link.json")
}

/// Reads an old `link.json` (migration only).
pub fn load_legacy(path: &Path) -> Option<StoredLink> {
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    // older files kept the gateway's raw MAC: keep only its hash
    if let Some(n) = v.get_mut("network").and_then(|n| n.as_object_mut()) {
        if let Some(m) = n.remove("gateway_mac").and_then(|m| m.as_str().map(str::to_string)) {
            n.insert("gateway_hash".into(), netinfo::hash_mac(&m).into());
        }
    }
    let l: StoredLink = serde_json::from_value(v).ok()?;
    (l.version >= 1 && l.version <= FILE_VERSION).then_some(StoredLink { version: FILE_VERSION, ..l })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum Revalidation {
    /// The stored link answered.
    Valid { link: StoredLink, rtt_ms: f64 },
    /// Run a full probe (over USB).
    NeedsProbe { reason: String },
}

#[derive(Clone, Debug)]
pub struct RevalidateOpts {
    /// How long to try (PC client) or to wait for the phone's PING (phone client).
    pub timeout: Duration,
    /// Skip the network identity check (tests on loopback).
    pub skip_identity: bool,
    /// Replaces the adapter list (tests).
    pub adapters: Option<Vec<netinfo::Adapter>>,
}

impl Default for RevalidateOpts {
    fn default() -> Self {
        RevalidateOpts { timeout: Duration::from_secs(4), skip_identity: false, adapters: None }
    }
}

/// Methods a stored link can be re-tested on without coordination: one side dials an address
/// that does not change between runs, over a line stream or plain UDP.
fn redial_kind(id: &MethodId) -> Option<&'static str> {
    match (id.set, id.name.as_str()) {
        (Set::Same, "tcp" | "tcp6" | "tcp6ll" | "bonjour" | "mdnsname" | "ssdp" | "wsd" | "tfo") => Some("tcp"),
        (Set::Same, "udp" | "udp6" | "udp6ll") => Some("udp"),
        (Set::Diff, n) if n.starts_with("tcp-") && n != "tcp-simopen" && n != "tcp-lowttl" => Some("tcp"),
        (Set::Diff, "udp-host" | "udp-public" | "udp-overlay" | "udp-ipv6" | "udp-teredo" | "udp-upnp" | "udp-natpmp" | "udp-pcp") => Some("udp"),
        _ => None,
    }
}

/// True when [`revalidate`] can test a link of this method on its own (no coordination needed).
pub fn redialable(id: &MethodId) -> bool {
    redial_kind(id).is_some()
}

fn need(reason: impl Into<String>) -> Revalidation {
    Revalidation::NeedsProbe { reason: reason.into() }
}

/// Re-tests the stored link: same network, then one PING/PONG over the stored method with the
/// stored keys. Anything else (WebRTC, hole punching, QUIC) needs the USB coordination, so it
/// answers NeedsProbe.
pub async fn revalidate(link: &StoredLink, o: &RevalidateOpts) -> Revalidation {
    let link = link.clone();
    let Some(kind) = redial_kind(&link.method) else {
        return need(format!("{} needs the USB link to set up again", link.method));
    };
    let table = o.adapters.clone().unwrap_or_else(netinfo::adapters);
    let local: Option<IpAddr> = link.local_ip.as_deref().and_then(|s| s.parse().ok());
    let adapter = local.and_then(|ip| table.iter().find(|a| a.ip == ip).cloned());
    if link.method.set == Set::Same && adapter.is_none() {
        return need("this PC no longer has the address the link used");
    }
    if !o.skip_identity {
        let cur = match &adapter {
            Some(a) => netinfo::identity_of(a),
            None => match netinfo::primary_adapter(&table) {
                Some(a) => netinfo::identity_of(&a),
                None => return need("no network"),
            },
        };
        if !cur.same_network(&link.network) {
            return need("the PC is on another network");
        }
    }
    let (etx, _erx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let cancel = CancellationToken::new();
    let eng = Engine::new(Role::Pc, Some(link.pc_token.clone()), etx, cancel.clone());
    eng.set_peer_token(link.method.set, &link.phone_token);
    let set = link.method.set;
    let name = link.method.name.clone();
    let pin = adapter.as_ref().filter(|a| !a.ip.is_loopback()).map(|a| a.index);
    let started = std::time::Instant::now();
    let r = if link.client == "pc" {
        let Some(to) = link.peer_addr.as_deref().and_then(|s| s.parse::<SocketAddr>().ok()) else {
            return need("no stored peer address");
        };
        match kind {
            "tcp" => match net::connect_bound(to, local.filter(|l| l.is_ipv4() == to.is_ipv4()), pin, o.timeout).await {
                Ok(s) => {
                    let tx = LinkTx::Chan(spawn_lines(eng.clone(), set, s, format!("{name} {to}")));
                    eng.ping(set, &name, &tx, o.timeout, Duration::from_millis(700)).await
                }
                Err(e) => {
                    cancel.cancel();
                    return need(format!("{to}: {e}"));
                }
            },
            _ => {
                let bind = SocketAddr::new(local.filter(|l| l.is_ipv4() == to.is_ipv4()).unwrap_or(if to.is_ipv4() { [0, 0, 0, 0].into() } else { std::net::Ipv6Addr::UNSPECIFIED.into() }), 0);
                match net::tokio_udp(bind, false, pin) {
                    Ok(s) => {
                        net::spawn_udp(eng.clone(), set, s.clone(), name.clone(), None);
                        eng.ping(set, &name, &LinkTx::Udp(s, to), o.timeout, Duration::from_millis(300)).await
                    }
                    Err(e) => {
                        cancel.cancel();
                        return need(e.to_string());
                    }
                }
            }
        }
    } else {
        // the phone dials: listen on the stored port and wait for its PING
        let port = stored_port(&link, kind);
        let Some(port) = port else { return need("no stored port") };
        let ip = local.unwrap_or(IpAddr::V4([0, 0, 0, 0].into()));
        let addr = SocketAddr::new(ip, port);
        let ok = if kind == "tcp" {
            match net::tcp_listener(addr, pin, false) {
                Ok((l, _)) => {
                    let e2 = eng.clone();
                    net::spawn_accept(eng.clone(), l, move |s, peer, _| {
                        spawn_lines(e2.clone(), set, s, format!("{peer}"));
                        async {}
                    });
                    true
                }
                Err(_) => false,
            }
        } else {
            match net::tokio_udp(addr, false, pin) {
                Ok(s) => {
                    net::spawn_udp(eng.clone(), set, s, name.clone(), None);
                    true
                }
                Err(_) => false,
            }
        };
        if !ok {
            cancel.cancel();
            return need(format!("cannot listen on {addr}"));
        }
        let end = std::time::Instant::now() + o.timeout;
        let mut via = None;
        while std::time::Instant::now() < end {
            via = eng.state(&link.method).inbound;
            if via.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        via
    };
    cancel.cancel();
    match r {
        Some(_) => Revalidation::Valid { rtt_ms: started.elapsed().as_secs_f64() * 1000.0, link },
        None => need("the stored link did not answer"),
    }
}

fn stored_port(link: &StoredLink, kind: &str) -> Option<u16> {
    let key = match (link.method.set, kind) {
        (Set::Same, "tcp") if link.method.name == "tfo" => "tfo",
        (_, "tcp") => "tcp",
        _ => "udp",
    };
    link.ports.get(key).and_then(|v| v.as_u64()).map(|p| p as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redial_kinds() {
        assert_eq!(redial_kind(&MethodId::new(Set::Same, "tcp6")), Some("tcp"));
        assert_eq!(redial_kind(&MethodId::new(Set::Diff, "udp-srflx")), None);
        assert_eq!(redial_kind(&MethodId::new(Set::Diff, "tcp-simopen")), None);
        assert_eq!(redial_kind(&MethodId::new(Set::Same, "webrtc")), None);
    }
}
