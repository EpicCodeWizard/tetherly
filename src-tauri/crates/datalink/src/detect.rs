//! What the workflows try and ask: the links of a kind the PC could bring up now from what is
//! saved and what the OS already knows (no scan, no probe), the network the PC is on (its identity
//! keys the per-method cache), the link probe, and the speed test. The app uses [`System`]; the
//! test harness puts its fake phone in instead ([`Link::set_detect`]).

use crate::link::{Link, PHONE_NAME_HINT};
use crate::session::Session;
use crate::speed::SpeedResult;
use crate::store::ProfileLink;
use crate::transport::{Kind, Transport, TransportId, WifiTarget};
use crate::{probe, speed, store, BoxFut};
use linkprobe::netkey::NetworkKey;
use linkprobe::profiles::{Profile, ProfileStore};
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

/// One link to try.
#[derive(Clone)]
pub enum Candidate {
    /// The phone is on USB (usbmux device id).
    Wired(i64),
    /// The phone is paired and connected, advertising, or its Bluetooth link came up before.
    Bluetooth,
    /// A wifi target of `profile` (saved, or one the probe just found). Targets with the same
    /// transport id are tried in order until one comes up.
    Wifi { target: WifiTarget, pc_token: String, profile: String },
    /// Any other transport (the test harness).
    Other(Arc<dyn Transport>),
}

impl Candidate {
    pub fn kind(&self) -> Kind {
        self.id().kind
    }

    /// The transport it brings up.
    pub fn id(&self) -> TransportId {
        match self {
            Candidate::Wired(_) => TransportId::of(Kind::Wired),
            Candidate::Bluetooth => TransportId::of(Kind::Bluetooth),
            Candidate::Wifi { target, .. } => TransportId { kind: Kind::Wifi, name: target.method.to_string() },
            Candidate::Other(t) => t.id(),
        }
    }
}

pub trait Detect: Send + Sync {
    /// When the link starts and on every usb hint: OS watches the link keeps itself.
    fn start(&self, _link: &'static Link) {}
    /// The links of `kinds` to try now. Fast: no scan and no probe. The caller skips ones that
    /// are up.
    fn candidates(&self, link: &'static Link, kinds: &'static [Kind]) -> BoxFut<Vec<Candidate>>;
    /// The network the PC is on now: its identity (the cache key), its profile, and the wifi
    /// methods that could carry data on it. None: no network.
    fn network(&self, link: &'static Link) -> BoxFut<Option<NetScope>>;
    /// Runs the link probe for `req.methods` over `req.via` and returns the methods that work as
    /// candidates (not brought up: the workflow does that). Saves the profile a full probe makes.
    fn discover(&self, link: &'static Link, req: ProbeRequest) -> BoxFut<ProbeDone>;
    /// The speed test of a transport that just came up.
    fn speed(&self, s: Arc<Session>) -> BoxFut<Result<SpeedResult, String>>;
    /// What the PC's Bluetooth stack knows of the phone now (the background retry's question).
    fn bluetooth_seen(&self, link: &'static Link) -> BoxFut<BluetoothSeen>;
    /// The PC's network as a text that changes only when it really changes (addresses, prefixes,
    /// gateways): a Wi-Fi hint that leaves it as it was is an echo of a run's own effects.
    fn fingerprint(&self, link: &'static Link) -> BoxFut<String>;
    /// Opens a usbmux `Listen` session: its events in order (first the devices attached now),
    /// the receiver closed when the session ends. Err: usbmux does not take it now (Apple's
    /// service is stopped or restarting). None: no usbmux here, so nothing listens.
    fn usb_listen(&self) -> BoxFut<Option<Result<UsbEvents, String>>> {
        Box::pin(async { None })
    }
}

/// What a usbmux `Listen` session reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbEvent {
    /// A device was attached (`usb`: over USB, not the network).
    Attached { device: i64, usb: bool },
    Detached(i64),
}

/// The events of one `Listen` session; closed when it ends.
pub type UsbEvents = tokio::sync::mpsc::UnboundedReceiver<UsbEvent>;

/// The network the PC is on, as the per-method cache sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct NetScope {
    /// The network identity (`linkprobe::netkey::identity`): the cache key.
    pub id: String,
    /// This network's profile; None: no profile yet (the probe makes one).
    pub profile: Option<String>,
    /// Method id text of every wifi method that could carry data here.
    pub methods: Vec<String>,
}

/// What carries the probe's coordination to the phone.
#[derive(Clone)]
pub enum Via {
    /// usbmux to the phone's port 47130.
    Wired,
    /// The Bluetooth LE coordination service.
    Bluetooth,
    /// A `_probe` channel on this data link session (any transport, Wi-Fi included).
    Link(Arc<Session>),
}

impl Via {
    pub fn kind(&self) -> Kind {
        match self {
            Via::Wired => Kind::Wired,
            Via::Bluetooth => Kind::Bluetooth,
            Via::Link(s) => s.tid.kind,
        }
    }
}

#[derive(Clone)]
pub struct ProbeRequest {
    pub via: Via,
    pub profile: Option<String>,
    /// The methods to probe (method id text).
    pub methods: Vec<String>,
    /// The profile's link is chosen again (no profile for this network yet, or the manual run).
    pub full: bool,
    /// The probe is cancelled after this long (its report then says so).
    pub limit: std::time::Duration,
}

/// What the PC's Bluetooth stack knows of the phone without a scan or a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BluetoothSeen {
    /// The PC's radio is on (or its state cannot be read: the bring-up then says why).
    pub radio_on: bool,
    /// A device named like the phone is paired, classic or LE.
    pub paired: bool,
    /// The phone's Tetherly advertisement was heard just now.
    pub heard: bool,
}

/// The Bluetooth bring-up is worth a try: the radio is on and anything points at the phone (see
/// [`Link::bluetooth_worth_trying`]).
pub fn bluetooth_worth_trying(seen: BluetoothSeen, known: bool, phone_says: bool) -> bool {
    seen.radio_on && (known || seen.paired || seen.heard || phone_says)
}

#[derive(Default)]
pub struct ProbeDone {
    /// The profile the results are saved under (made by a full probe).
    pub profile: Option<String>,
    /// Per method id text: whether it worked. Empty when the probe could not run.
    pub results: Vec<(String, bool)>,
    pub outcome: Option<linkprobe::Outcome>,
    pub message: String,
    /// The methods that work now, as links to bring up (from a run that did not complete too,
    /// when it saw them working and has their token).
    pub found: Vec<Candidate>,
    /// A run that did not complete: the methods (id text) it saw working before it ended.
    pub confirmed: Vec<String>,
    /// It ended because the carrier its coordination ran over dropped.
    pub carrier_lost: bool,
    /// It never started: another profile job held the phone's coordination port.
    pub busy: bool,
    /// Some method reached the phone but did not authenticate (credentials out of sync): its
    /// result is not cached and the run is redone at once with fresh ones.
    pub auth_mismatch: bool,
}

impl ProbeDone {
    /// The probe ran and says which methods work (else the workflow falls back to the cache).
    pub fn ran(&self) -> bool {
        !self.results.is_empty()
    }
}

/// The real thing: usbmux, the paired phone, every saved profile, the linkprobe probe.
pub struct System;

impl Detect for System {
    fn start(&self, link: &'static Link) {
        link.ensure_usb_listen();
    }

    fn candidates(&self, link: &'static Link, kinds: &'static [Kind]) -> BoxFut<Vec<Candidate>> {
        Box::pin(async move {
            let mut out = Vec::new();
            if kinds.contains(&Kind::Wired) {
                if let Ok(devs) = crate::transport_usbmux().list_devices().await {
                    out.extend(devs.iter().find(|d| d.is_usb()).map(|d| Candidate::Wired(d.device_id)));
                }
            }
            if kinds.contains(&Kind::Bluetooth) {
                let seen = system_seen().await;
                if link.bluetooth_worth_trying(seen) {
                    out.push(Candidate::Bluetooth);
                }
            }
            if kinds.contains(&Kind::Wifi) {
                let wifi = tokio::task::spawn_blocking(move || {
                    let ps = ProfileStore::system();
                    let (profiles, current) = (ps.profiles(), ps.current_network());
                    if let Some((p, _)) = linkprobe::profiles::best_match(&profiles, &current) {
                        link.use_profile(&p.id);
                    }
                    let have: HashSet<IpAddr> = linkprobe::netinfo::adapters().into_iter().map(|a| a.ip).collect();
                    let mut c = wifi_candidates(&profiles, &current, &store::load().profiles, &have);
                    let no_route = link.no_route();
                    c.retain(|(t, _, _)| !no_route.contains(&t.addr));
                    c
                })
                .await
                .unwrap_or_default();
                out.extend(wifi.into_iter().map(|(target, pc_token, profile)| Candidate::Wifi { target, pc_token, profile }));
            }
            out
        })
    }

    fn network(&self, link: &'static Link) -> BoxFut<Option<NetScope>> {
        Box::pin(async move { probe::system_network(link).await })
    }

    fn discover(&self, link: &'static Link, req: ProbeRequest) -> BoxFut<ProbeDone> {
        Box::pin(async move { probe::system_discover(link, req).await })
    }

    fn speed(&self, s: Arc<Session>) -> BoxFut<Result<SpeedResult, String>> {
        Box::pin(async move { speed::run(&s).await })
    }

    fn bluetooth_seen(&self, _link: &'static Link) -> BoxFut<BluetoothSeen> {
        Box::pin(system_seen())
    }

    fn fingerprint(&self, _link: &'static Link) -> BoxFut<String> {
        Box::pin(async { tokio::task::spawn_blocking(|| linkprobe::watch::net_events::fingerprint(&linkprobe::netinfo::adapters())).await.unwrap_or_default() })
    }

    fn usb_listen(&self) -> BoxFut<Option<Result<UsbEvents, String>>> {
        Box::pin(async {
            use usb::usbmux::aio::{UsbmuxClient, UsbmuxEvent};
            let mut s = match crate::transport_usbmux().listen().await {
                Ok(s) => s,
                Err(e) => return Some(Err(e.to_string())),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                loop {
                    let e = tokio::select! {
                        e = UsbmuxClient::next_event(&mut s) => e,
                        // the link stopped listening (shutdown)
                        _ = tx.closed() => return,
                    };
                    // EOF or an error: Apple's service stopped or restarted
                    let Ok(Some(e)) = e else { return };
                    let e = match e {
                        UsbmuxEvent::Attached(d) => UsbEvent::Attached { device: d.device_id, usb: d.is_usb() },
                        UsbmuxEvent::Detached(id) => UsbEvent::Detached(id),
                    };
                    if tx.send(e).is_err() {
                        return;
                    }
                }
            });
            Some(Ok(rx))
        })
    }
}

async fn system_seen() -> BluetoothSeen {
    tokio::task::spawn_blocking(|| {
        let s = bluetooth::coord::seen(PHONE_NAME_HINT);
        BluetoothSeen { radio_on: s.radio_on, paired: s.paired, heard: s.heard }
    })
    .await
    .unwrap_or_default()
}

/// The wifi targets of every saved profile, not only this network's: the phone is often still
/// reachable at a saved address (another route, cellular, an overlay). This network's profiles
/// come first, then the most recently used. A local address this PC no longer has is dropped, so
/// the OS picks the route. One candidate per target (method and address): profiles often share
/// one. A target the PC has no route to (IPv6 without any IPv6 address of that scope here) is
/// left out.
pub fn wifi_candidates(profiles: &[Profile], current: &NetworkKey, saved: &BTreeMap<String, ProfileLink>, have: &HashSet<IpAddr>) -> Vec<(WifiTarget, String, String)> {
    let mut ps: Vec<&Profile> = profiles.iter().filter(|p| p.link.is_some()).collect();
    ps.sort_by_key(|p| (std::cmp::Reverse(p.network.matches(current).is_some()), std::cmp::Reverse(p.last_used_ms)));
    let mut out = Vec::new();
    let mut seen: HashSet<(String, std::net::SocketAddr)> = HashSet::new();
    for p in ps {
        let Some(l) = &p.link else { continue };
        let pl = saved.get(&p.id);
        let mut targets = pl.map(|x| x.wifi.clone()).unwrap_or_default();
        if targets.is_empty() {
            targets.extend(l.peer_addr.as_deref().filter(|_| l.client == "pc").and_then(|a| probe::target(l.method.clone(), a, Some(l), probe::goodput(l.metrics.as_ref()))));
        }
        for mut t in targets {
            if !routable(t.addr.ip(), have) || !seen.insert((t.method.to_string(), t.addr)) {
                continue;
            }
            if t.local_ip.is_some_and(|ip| !have.contains(&ip)) {
                t.local_ip = None;
                t.if_index = None;
            }
            out.push((t, l.pc_token.clone(), p.id.clone()));
        }
    }
    out
}

/// Whether the PC has an address that could reach `to`: IPv4 needs any IPv4 address, global or
/// unique local IPv6 a global or unique local IPv6 address, link-local IPv6 a link-local one.
/// With no adapter list at all nothing is ruled out.
pub fn routable(to: IpAddr, have: &HashSet<IpAddr>) -> bool {
    if have.is_empty() || to.is_loopback() {
        return true;
    }
    let link_local = |ip: &std::net::Ipv6Addr| (ip.segments()[0] & 0xffc0) == 0xfe80;
    match to {
        IpAddr::V4(_) => have.iter().any(|a| a.is_ipv4() && !a.is_loopback()),
        IpAddr::V6(v6) => {
            let want_ll = link_local(&v6);
            have.iter().any(|a| match a {
                IpAddr::V6(h) => !h.is_loopback() && link_local(h) == want_ll,
                _ => false,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linkprobe::methods::{MethodId, Set};
    use linkprobe::netkey::NetKind;
    use linkprobe::StoredLink;

    fn net(id: &str) -> NetworkKey {
        NetworkKey { version: 1, kind: NetKind::Wifi, nlm_id: Some(id.into()), signature: None, label: id.into() }
    }

    fn link(m: MethodId, peer: &str, local: &str) -> StoredLink {
        StoredLink {
            version: 2,
            chosen_at_ms: 1,
            method: m,
            reliable: true,
            client: "pc".into(),
            peer_addr: Some(peer.into()),
            phone_detail: None,
            local_ip: Some(local.into()),
            if_index: Some(4),
            iface: None,
            ports: serde_json::json!({}),
            pc_token: "tok".into(),
            phone_token: "ph".into(),
            cert_pin: None,
            cert_der: None,
            cert_key: None,
            network: Default::default(),
            media: None,
            metrics: None,
            plan: None,
        }
    }

    fn profile(id: &str, n: NetworkKey, used: u64, l: Option<StoredLink>) -> Profile {
        Profile { id: id.into(), name: id.into(), network: n, link: l, transport: None, created_ms: 1, updated_ms: used, last_used_ms: used }
    }

    #[test]
    fn every_saved_profile_is_a_candidate_this_network_first() {
        let same = MethodId::new(Set::Same, "tcp");
        let host = MethodId::new(Set::Diff, "tcp-host");
        let profiles = vec![
            profile("away", net("away"), 50, Some(link(host.clone(), "203.0.113.7:40000", "10.0.0.9"))),
            profile("home", net("home"), 10, Some(link(same.clone(), "192.168.1.5:47001", "192.168.1.20"))),
            profile("bt-only", net("cafe"), 99, None),
        ];
        let mut saved = BTreeMap::new();
        let away_target = WifiTarget { method: host.clone(), addr: "203.0.113.7:47140".parse().unwrap(), local_ip: Some("10.0.0.9".parse().unwrap()), if_index: Some(7), probe_mbps: Some(20.0) };
        let away = ProfileLink { wifi: vec![away_target], ..Default::default() };
        saved.insert("away".to_string(), away);
        let have: HashSet<IpAddr> = ["192.168.1.20".parse().unwrap()].into();

        let c = wifi_candidates(&profiles, &net("home"), &saved, &have);
        assert_eq!(c.len(), 2, "the Bluetooth-only profile has no wifi target");
        // this network's profile first, from its stored link, data port and local address kept
        assert_eq!(c[0].2, "home");
        assert_eq!(c[0].0.method, same);
        assert_eq!(c[0].0.addr, "192.168.1.5:47140".parse::<std::net::SocketAddr>().unwrap());
        assert_eq!(c[0].0.local_ip, Some("192.168.1.20".parse().unwrap()));
        assert_eq!(c[0].1, "tok");
        // another network's saved target too: the stale local address goes
        assert_eq!(c[1].2, "away");
        assert_eq!(c[1].0.probe_mbps, Some(20.0));
        assert_eq!(c[1].0.local_ip, None);
        assert_eq!(c[1].0.if_index, None);
    }

    #[test]
    fn one_candidate_per_target_and_none_without_a_route() {
        let v6 = MethodId::new(Set::Diff, "tcp-ipv6");
        let v4 = MethodId::new(Set::Same, "tcp");
        let six = "[2001:db8::5]:47001";
        // five profiles share the phone's IPv6 address, as happens in practice
        let mut profiles: Vec<Profile> = (0..5).map(|i| profile(&format!("p{i}"), net(&format!("n{i}")), i, Some(link(v6.clone(), six, "10.0.0.9")))).collect();
        profiles.push(profile("home", net("home"), 9, Some(link(v4.clone(), "192.168.1.5:47001", "192.168.1.20"))));
        let saved = BTreeMap::new();
        // IPv4 only on this PC: the IPv6 target is left out
        let v4_only: HashSet<IpAddr> = ["192.168.1.20".parse().unwrap(), "fe80::1".parse().unwrap()].into();
        let c = wifi_candidates(&profiles, &net("home"), &saved, &v4_only);
        assert_eq!(c.len(), 1, "{:?}", c.iter().map(|x| x.0.addr).collect::<Vec<_>>());
        assert_eq!(c[0].0.method, v4);
        // with a global IPv6 address: the shared target once, not five times
        let dual: HashSet<IpAddr> = ["192.168.1.20".parse().unwrap(), "2001:db8::77".parse().unwrap()].into();
        let c = wifi_candidates(&profiles, &net("home"), &saved, &dual);
        assert_eq!(c.iter().filter(|x| x.0.method == v6).count(), 1);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn bluetooth_is_tried_when_paired_heard_known_or_reported() {
        let on = |paired, heard| BluetoothSeen { radio_on: true, paired, heard };
        assert!(!bluetooth_worth_trying(on(false, false), false, false), "nothing points at the phone");
        assert!(bluetooth_worth_trying(on(true, false), false, false), "paired (classic counts), never up before");
        assert!(bluetooth_worth_trying(on(false, true), false, false), "advertisement heard");
        assert!(bluetooth_worth_trying(on(false, false), false, true), "the phone says its Bluetooth is on");
        assert!(bluetooth_worth_trying(on(false, false), true, false), "came up before");
        assert!(!bluetooth_worth_trying(BluetoothSeen { radio_on: false, paired: true, heard: true }, true, true), "radio off");
    }
}
