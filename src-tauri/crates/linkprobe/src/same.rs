//! The same-network set (client2same.py): every socket on the adapter that shares the
//! phone's Wi-Fi subnet, sends pinned to it with IP_UNICAST_IF, only its addresses in the blob.

use crate::engine::{spawn_lines, Engine, Link, LinkTx, Role};
use crate::methods::consts::*;
use crate::methods::{Initiator, MethodId, SamePorts, Set};
use crate::net::{self, Pin};
use crate::netinfo::{self, Adapter};
use crate::rtc::{Rtc, RtcOpts};
use crate::side::SideOpts;
use crate::tls::{self, Cert};
use crate::BoxFut;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;

const T: Duration = Duration::from_secs(5);

/// A Bonjour service seen: instance name, addresses, port.
type Found = (String, Vec<IpAddr>, u16);

// ---------------------------------------------------------------- discovery text formats

pub fn ssdp_msearch(from: &str) -> String {
    format!("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {SSDP_ST}\r\nX-P2P-FROM: {from}\r\n\r\n")
}

pub fn ssdp_reply(from: &str, ip: &str, port: u16) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=60\r\nST: {SSDP_ST}\r\nUSN: uuid:p2ptest-{from}::{SSDP_ST}\r\nLOCATION: http://{ip}:{port}/\r\nX-P2P-FROM: {from}\r\n\r\n"
    )
}

const WSD_NS: &str = "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\"";

fn uuid4() -> String {
    let h = crate::wire::rand_hex(16);
    format!("{}-{}-4{}-a{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
}

pub fn wsd_probe(from: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope {WSD_NS}><s:Header><a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action><a:MessageID>urn:uuid:{}</a:MessageID><a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To></s:Header><s:Body><d:Probe><d:Types>p2p:PeerFrom-{from}</d:Types></d:Probe></s:Body></s:Envelope>",
        uuid4()
    )
}

pub fn wsd_match(from: &str, ip: &str, port: u16) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope {WSD_NS}><s:Header><a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action><a:MessageID>urn:uuid:{}</a:MessageID></s:Header><s:Body><d:ProbeMatches><d:ProbeMatch><d:Types>p2p:PeerFrom-{from}</d:Types><d:XAddrs>http://{ip}:{port}/</d:XAddrs></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>",
        uuid4()
    )
}

fn http_hostport(after: &str) -> Option<(Ipv4Addr, u16)> {
    let rest = after.trim_start().strip_prefix("http://")?;
    let hp: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ':').collect();
    let (h, p) = hp.split_once(':')?;
    Some((h.parse().ok()?, p.parse().ok()?))
}

pub fn parse_ssdp(t: &str, peer: &str) -> Option<(Ipv4Addr, u16)> {
    if !t.contains(&format!("X-P2P-FROM: {peer}")) {
        return None;
    }
    let up = t.to_ascii_uppercase();
    let i = up.find("LOCATION:")?;
    http_hostport(&t[i + 9..])
}

pub fn parse_wsd(t: &str, peer: &str) -> Option<(Ipv4Addr, u16)> {
    if !t.contains("ProbeMatches") || !t.contains(&format!("PeerFrom-{peer}")) {
        return None;
    }
    let i = t.find("XAddrs>")?;
    http_hostport(&t[i + 7..])
}

// ---------------------------------------------------------------- the set

pub struct Same {
    eng: Arc<Engine>,
    opts: Arc<SideOpts>,
    cert: Option<Cert>,
    pub shared: Adapter,
    v6: Vec<Adapter>,
    pub ports: SamePorts,
    u4: Option<Arc<UdpSocket>>,
    u6: Option<Arc<UdpSocket>>,
    m4: Option<Arc<UdpSocket>>,
    m6: Option<Arc<UdpSocket>>,
    peer: Mutex<Option<Value>>,
    found_bonjour: Arc<Mutex<Vec<Found>>>,
    mdns: Mutex<Option<mdns_sd::ServiceDaemon>>,
    pub rtc: tokio::sync::Mutex<Option<Rtc>>,
    quic_client: Mutex<Option<quinn::Endpoint>>,
    pub notes: Mutex<Vec<String>>,
}

impl Drop for Same {
    fn drop(&mut self) {
        if let Some(d) = self.mdns.lock().unwrap().take() {
            let _ = d.shutdown();
        }
    }
}

fn id(n: &str) -> MethodId {
    MethodId::new(Set::Same, n)
}

impl Same {
    fn pin(&self) -> Pin {
        (!self.shared.ip.is_loopback()).then_some(self.shared.index)
    }

    fn v4(&self) -> Ipv4Addr {
        match self.shared.ip {
            IpAddr::V4(a) => a,
            IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
        }
    }

    fn iface(&self) -> Option<String> {
        Some(format!("{}, bound", self.shared.tag()))
    }

    fn note(&self, s: String) {
        self.eng.log(format!("[same] {s}"));
        self.notes.lock().unwrap().push(s);
    }

    /// Starts every listener of this side on the shared adapter.
    pub async fn start(eng: Arc<Engine>, opts: Arc<SideOpts>, cert: Option<Cert>, shared: Adapter, table: &[Adapter]) -> Arc<Same> {
        let v6: Vec<Adapter> = table.iter().filter(|a| a.ip.is_ipv6() && a.index == shared.index && !shared.ip.is_loopback()).cloned().collect();
        let ports = opts.same_ports.clone();
        let pin = (!shared.ip.is_loopback()).then_some(shared.index);
        let ip4 = shared.ip;
        let mut notes = Vec::new();
        let mut udp = |addr: SocketAddr, bcast: bool, what: &str| match net::tokio_udp(addr, bcast, pin) {
            Ok(s) => Some(s),
            Err(e) => {
                notes.push(format!("{what} {addr} FAILED: {e}"));
                None
            }
        };
        let u4 = udp(SocketAddr::new(ip4, ports.udp), true, "udp4");
        let u6 = if v6.is_empty() { None } else { udp(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), ports.udp), false, "udp6") };
        let (m4, m6) = if opts.multicast {
            // multicast and broadcast receive on the wildcard address; the group is joined on the shared adapter
            let m4 = udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), ports.mcast), false, "mcast4");
            if let (Some(s), IpAddr::V4(a)) = (&m4, ip4) {
                let _ = s.join_multicast_v4(MCAST4.parse().unwrap(), a);
                let _ = s.set_multicast_ttl_v4(1);
                let _ = net::set_multicast_if_v4(s, a);
            }
            let m6 = if v6.is_empty() { None } else { udp(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), ports.mcast), false, "mcast6") };
            if let Some(s) = &m6 {
                let _ = s.join_multicast_v6(&MCAST6.parse().unwrap(), shared.index);
            }
            (m4, m6)
        } else {
            (None, None)
        };
        let me = Arc::new(Same {
            eng: eng.clone(),
            opts: opts.clone(),
            cert,
            shared,
            v6,
            ports,
            u4,
            u6,
            m4,
            m6,
            peer: Mutex::new(None),
            found_bonjour: Arc::default(),
            mdns: Mutex::new(None),
            rtc: tokio::sync::Mutex::new(None),
            quic_client: Mutex::new(None),
            notes: Mutex::new(notes),
        });
        me.start_servers().await;
        me
    }

    fn server_hosts(&self) -> Vec<SocketAddr> {
        let mut v = vec![SocketAddr::new(self.shared.ip, 0)];
        for a in &self.v6 {
            if let IpAddr::V6(ip) = a.ip {
                v.push(if netinfo::is_link_local6(&ip) { net::v6_scoped(ip, 0, a.index) } else { SocketAddr::new(a.ip, 0) });
            }
        }
        v
    }

    fn listen(&self, label: &'static str, port: u16, all: bool, fastopen: bool) -> Vec<tokio::net::TcpListener> {
        let mut out = Vec::new();
        let hosts = if all { self.server_hosts() } else { vec![SocketAddr::new(self.shared.ip, 0)] };
        for mut h in hosts {
            h.set_port(port);
            match net::tcp_listener(h, self.pin(), fastopen) {
                Ok((l, note)) => {
                    if let Some(n) = note {
                        self.note(format!("{label}: {n}"));
                    }
                    out.push(l)
                }
                Err(e) => self.note(format!("{label} {h} FAILED: {e}")),
            }
        }
        out
    }

    fn tag_of(&self, local: SocketAddr) -> String {
        if local.ip() == self.shared.ip || self.v6.iter().any(|a| a.ip == local.ip()) {
            self.shared.tag()
        } else {
            format!("if ? {}", local.ip())
        }
    }

    async fn start_servers(self: &Arc<Self>) {
        let eng = self.eng.clone();
        let role = eng.role;
        // plain line servers
        let mut line_ports = vec![("tcp", self.ports.tcp, true, false)];
        if role == Role::Pc {
            line_ports.push(("tfo", self.ports.tfo, false, true));
        } else {
            line_ports.push(("bonjour", self.ports.bonjour, false, false));
        }
        for (label, port, all, tfo) in line_ports {
            for l in self.listen(label, port, all, tfo) {
                let me = self.clone();
                net::spawn_accept(eng.clone(), l, move |s, peer, local| {
                    let via = format!("{label}-in {} [{}]", peer.ip(), me.tag_of(local));
                    spawn_lines(me.eng.clone(), Set::Same, s, via);
                    async {}
                });
            }
        }
        for l in self.listen("http", self.ports.http, true, false) {
            let me = self.clone();
            net::spawn_accept(eng.clone(), l, move |s, peer, local| {
                let via = format!("http-in {} [{}]", peer.ip(), me.tag_of(local));
                net::http_serve(me.eng.clone(), Set::Same, s, via)
            });
        }
        for l in self.listen("ws", self.ports.ws, false, false) {
            let me = self.clone();
            net::spawn_accept(eng.clone(), l, move |s, peer, _| {
                let me = me.clone();
                async move {
                    if let Ok(ws) = tokio_tungstenite::accept_async(s).await {
                        net::spawn_ws(me.eng.clone(), Set::Same, ws, format!("websocket-in {}", peer.ip()));
                    }
                }
            });
        }
        // TLS servers and QUIC: the PC only (the phone is their client)
        if let (Role::Pc, Some(cert)) = (role, self.cert.clone()) {
            match cert.server_config(None) {
                Ok(cfg) => {
                    let acc = tokio_rustls::TlsAcceptor::from(cfg);
                    for (label, port) in [("tls", self.ports.tls), ("https", self.ports.https), ("wss", self.ports.wss)] {
                        for l in self.listen(label, port, false, false) {
                            let me = self.clone();
                            let acc = acc.clone();
                            net::spawn_accept(eng.clone(), l, move |s, peer, local| {
                                let me = me.clone();
                                let acc = acc.clone();
                                async move {
                                    let Ok(t) = acc.accept(s).await else { return };
                                    let via = format!("{label}-in {} [{}]", peer.ip(), me.tag_of(local));
                                    match label {
                                        "tls" => {
                                            spawn_lines(me.eng.clone(), Set::Same, t, via);
                                        }
                                        "https" => net::http_serve(me.eng.clone(), Set::Same, t, via).await,
                                        _ => {
                                            if let Ok(ws) = tokio_tungstenite::accept_async(t).await {
                                                net::spawn_ws(me.eng.clone(), Set::Same, ws, via);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
                Err(e) => self.note(format!("TLS config failed: {e}")),
            }
            match net::udp_socket(SocketAddr::new(self.shared.ip, self.ports.quic), false, self.pin()) {
                Ok(sock) => match crate::quic::serve(eng.clone(), Set::Same, sock, &cert, Arc::new(|_, _| {})) {
                    Ok(_) => self.note(format!("quic :{} up (streams + datagrams)", self.ports.quic)),
                    Err(e) => self.note(format!("quic FAILED: {e}")),
                },
                Err(e) => self.note(format!("quic FAILED: {e}")),
            }
        }
        for (sock, label) in [(&self.u4, "udp4"), (&self.u6, "udp6"), (&self.m4, "mcast4"), (&self.m6, "mcast6")] {
            if let Some(s) = sock {
                net::spawn_udp(eng.clone(), Set::Same, s.clone(), label.into(), None);
            }
        }
        if self.opts.multicast {
            self.start_discovery_listeners();
        }
        if self.opts.mdns {
            self.start_mdns();
        }
    }

    fn start_discovery_listeners(self: &Arc<Self>) {
        let IpAddr::V4(ip) = self.shared.ip else { return };
        for (name, port) in [("ssdp", SSDP_PORT), ("wsd", WSD_PORT)] {
            let s = match net::tokio_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port), false, self.pin()) {
                Ok(s) => s,
                Err(e) => {
                    self.note(format!("{name} listener FAILED ({e}); outbound {name} search still works"));
                    continue;
                }
            };
            let _ = s.join_multicast_v4(SSDP_GROUP.parse().unwrap(), ip);
            let me_ = self.eng.role.me();
            let peer = self.eng.role.peer();
            let tcp = self.ports.tcp;
            let log = self.eng.clone();
            let extra: net::Extra = Arc::new(move |d, from, sock| {
                let t = String::from_utf8_lossy(d);
                let answer = if name == "ssdp" {
                    (t.starts_with("M-SEARCH") && t.contains(SSDP_ST) && t.contains(&format!("X-P2P-FROM: {peer}"))).then(|| ssdp_reply(me_, &ip.to_string(), tcp))
                } else {
                    (t.contains("/discovery/Probe</a:Action>") && t.contains(&format!("p2p:PeerFrom-{peer}"))).then(|| wsd_match(me_, &ip.to_string(), tcp))
                };
                if let Some(a) = answer {
                    let _ = sock.try_send_to(a.as_bytes(), from);
                    log.log(format!("[{name}] answered {from}"));
                }
                true
            });
            net::spawn_udp(self.eng.clone(), Set::Same, s, name.into(), Some(extra));
        }
    }

    fn start_mdns(self: &Arc<Self>) {
        use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
        let d = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => return self.note(format!("mDNS FAILED: {e}")),
        };
        let _ = d.disable_interface(IfKind::All);
        let _ = d.enable_interface(IfKind::Addr(self.shared.ip));
        let me_ = self.eng.role.me();
        let name = if self.eng.role == Role::Phone {
            format!("{PHONE_INSTANCE}-{}", &self.eng.token[..6])
        } else {
            format!("tetherly-{me_}-{}", &self.eng.token[..6])
        };
        let port = if self.eng.role == Role::Pc { self.ports.tcp } else { self.ports.bonjour };
        match ServiceInfo::new(SVC_TYPE, &name, &format!("{name}.local."), self.shared.ip, port, &[("role", me_)][..]) {
            Ok(info) => {
                if let Err(e) = d.register(info) {
                    self.note(format!("mDNS register FAILED: {e}"));
                }
            }
            Err(e) => self.note(format!("mDNS record FAILED: {e}")),
        }
        match d.browse(SVC_TYPE) {
            Ok(rx) => {
                let found = self.found_bonjour.clone();
                let want_phone = self.eng.role == Role::Pc;
                let eng = self.eng.clone();
                tokio::spawn(async move {
                    loop {
                        let ev = tokio::select! {
                            e = rx.recv_async() => e,
                            _ = eng.cancel.cancelled() => break,
                        };
                        let Ok(ev) = ev else { break };
                        if let ServiceEvent::ServiceResolved(info) = ev {
                            let full = info.get_fullname().to_string();
                            if full.starts_with(PHONE_INSTANCE) == want_phone {
                                let addrs: Vec<IpAddr> = info.get_addresses().iter().copied().collect();
                                eng.log(format!("[bonjour] discovered {full} -> {addrs:?}:{}", info.get_port()));
                                found.lock().unwrap().push((full, addrs, info.get_port()));
                            }
                        }
                    }
                });
                self.note("mDNS/DNS-SD: advertising _tetherly-link._tcp and browsing".into());
            }
            Err(e) => self.note(format!("mDNS browse FAILED: {e}")),
        }
        *self.mdns.lock().unwrap() = Some(d);
    }

    // ---------------------------------------------------------------- blobs

    /// This side's blob (`rtc` is the answer on the PC, the offer on the phone).
    pub fn blob(&self, rtc_sdp: Option<String>) -> Value {
        let mask = self.shared.netmask_v4().map(|m| m.to_string()).unwrap_or_default();
        let mut ips4 = json!([{ "a": self.shared.ip.to_string(), "mask": mask }]);
        let ips6: Vec<Value> = self.v6.iter().map(|a| json!({"a": a.ip.to_string(), "scope": a.index})).collect();
        let mut o = json!({
            "t": "info", "from": self.eng.role.me(), "token": self.eng.token, "host": self.opts.host,
            "ips6": ips6, "ports": self.ports.to_json(self.eng.role == Role::Phone),
        });
        if self.eng.role == Role::Phone {
            ips4[0]["if"] = json!(self.shared.alias);
            if let Some(s) = rtc_sdp {
                o["rtc_offer"] = json!(s);
            }
        } else {
            o["cert"] = json!(self.cert.as_ref().map(|c| c.pin.clone()).unwrap_or_default());
            o["rtc_answer"] = rtc_sdp.map(Value::String).unwrap_or(Value::Null);
        }
        o["ips4"] = ips4;
        o
    }

    pub fn set_peer(&self, blob: Value) {
        if let Some(t) = blob.get("token").and_then(|t| t.as_str()) {
            self.eng.set_peer_token(Set::Same, t);
        }
        *self.peer.lock().unwrap() = Some(blob);
    }

    pub fn rtc_opts(&self) -> RtcOpts {
        RtcOpts { ice_servers: vec![], only_ips: Some(vec![self.shared.ip]), loopback: self.opts.loopback }
    }

    fn peer(&self) -> Value {
        self.peer.lock().unwrap().clone().unwrap_or(Value::Null)
    }

    fn peer_v4(&self) -> Vec<Ipv4Addr> {
        let p = self.peer();
        p["ips4"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["a"].as_str()?.parse::<Ipv4Addr>().ok())
            .filter(|a| self.opts.loopback || !a.is_loopback())
            .collect()
    }

    fn peer_v4_masks(&self) -> Vec<(Ipv4Addr, u8)> {
        let p = self.peer();
        p["ips4"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| {
                let a = x["a"].as_str()?.parse().ok()?;
                let m: Ipv4Addr = x["mask"].as_str().unwrap_or("255.255.255.0").parse().ok()?;
                Some((a, netinfo::mask_prefix(m)))
            })
            .collect()
    }

    fn peer_v6(&self, link_local: bool) -> Vec<Ipv6Addr> {
        let p = self.peer();
        let mut v: Vec<Ipv6Addr> = p["ips6"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["a"].as_str()?.split('%').next()?.parse().ok())
            .filter(|a: &Ipv6Addr| netinfo::is_link_local6(a) == link_local)
            .collect();
        v.dedup();
        v
    }

    fn pport(&self) -> SamePorts {
        SamePorts::from_json(&self.peer()["ports"])
    }

    fn ll_scopes(&self) -> Vec<u32> {
        let mut v: Vec<u32> =
            self.v6.iter().filter(|a| matches!(a.ip, IpAddr::V6(ip) if netinfo::is_link_local6(&ip))).map(|a| a.index).collect();
        v.dedup();
        v
    }

    // ---------------------------------------------------------------- outbound

    async fn stream_ping(self: &Arc<Self>, m: &str, to: SocketAddr) -> Result<Option<String>, String> {
        let s = net::connect_bound(to, to.is_ipv4().then_some(self.shared.ip), self.pin(), T).await.map_err(|e| e.to_string())?;
        let tag = s.local_addr().map(|l| self.tag_of(l)).unwrap_or_default();
        let tx = LinkTx::Chan(spawn_lines(self.eng.clone(), Set::Same, s, format!("{m} {to} [{tag}]")));
        let v = self.eng.ping(Set::Same, m, &tx, T, Duration::from_secs(2)).await;
        if v.is_some() {
            self.eng.keep_link(&id(m), Link { tx, addr: to.to_string(), iface: Some(tag) });
        }
        Ok(v)
    }

    async fn dgram_ping(self: &Arc<Self>, m: &str, tx: LinkTx, addr: String, timeout: Duration) -> Result<Option<String>, String> {
        let v = self.eng.ping(Set::Same, m, &tx, timeout, Duration::from_millis(500)).await;
        if v.is_some() {
            self.eng.keep_link(&id(m), Link { tx, addr, iface: Some(self.shared.tag()) });
        }
        Ok(v)
    }

    async fn multi(&self, m: &str, items: crate::Attempts) {
        self.eng.multi(&id(m), items, self.iface()).await
    }

    async fn t_tcp(self: &Arc<Self>, m: &'static str) {
        let p = self.pport().tcp;
        let items: Vec<(String, BoxFut<_>)> = match m {
            "tcp" => self.peer_v4().into_iter().map(|ip| {
                let me = self.clone();
                let a = SocketAddr::new(IpAddr::V4(ip), p);
                (a.to_string(), Box::pin(async move { me.stream_ping(m, a).await }) as BoxFut<_>)
            }).collect(),
            "tcp6ll" => {
                let mut v = Vec::new();
                for a in self.peer_v6(true) {
                    for sc in self.ll_scopes() {
                        let me = self.clone();
                        let to = net::v6_scoped(a, p, sc);
                        v.push((format!("[{a}%{sc}]:{p}"), Box::pin(async move { me.stream_ping(m, to).await }) as BoxFut<_>));
                    }
                }
                v
            }
            _ => self.peer_v6(false).into_iter().map(|a| {
                let me = self.clone();
                let to = SocketAddr::new(IpAddr::V6(a), p);
                (to.to_string(), Box::pin(async move { me.stream_ping(m, to).await }) as BoxFut<_>)
            }).collect(),
        };
        self.multi(m, items).await
    }

    async fn t_udp(self: &Arc<Self>, m: &'static str) {
        let p = self.pport().udp;
        let mut targets: Vec<SocketAddr> = Vec::new();
        let sock = match m {
            "udp" | "bcast" | "dbcast" => self.u4.clone(),
            _ => self.u6.clone(),
        };
        let Some(sock) = sock else {
            return self.eng.fail(&id(m), "local UDP socket unavailable");
        };
        let mut timeout = T;
        match m {
            "udp" => targets = self.peer_v4().into_iter().map(|ip| SocketAddr::new(IpAddr::V4(ip), p)).collect(),
            "udp6ll" => {
                for a in self.peer_v6(true) {
                    for sc in self.ll_scopes() {
                        targets.push(net::v6_scoped(a, p, sc));
                    }
                }
            }
            "udp6" => targets = self.peer_v6(false).into_iter().map(|a| SocketAddr::new(IpAddr::V6(a), p)).collect(),
            "bcast" => {
                timeout = Duration::from_secs(6);
                targets.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), p));
            }
            _ => {
                timeout = Duration::from_secs(6);
                let mut bcs: Vec<Ipv4Addr> = Vec::new();
                let mine = (self.v4(), self.shared.prefix);
                for (ip, pre) in std::iter::once(mine).chain(self.peer_v4_masks()) {
                    if let Some(b) = netinfo::broadcast_of(ip, pre) {
                        if !bcs.contains(&b) {
                            bcs.push(b);
                        }
                    }
                }
                targets = bcs.into_iter().map(|b| SocketAddr::new(IpAddr::V4(b), p)).collect();
            }
        }
        let items = targets
            .into_iter()
            .map(|a| {
                let me = self.clone();
                let tx = LinkTx::Udp(sock.clone(), a);
                (a.to_string(), Box::pin(async move { me.dgram_ping(m, tx, a.to_string(), timeout).await }) as BoxFut<_>)
            })
            .collect();
        self.multi(m, items).await
    }

    async fn t_mcast(self: &Arc<Self>, m: &'static str) {
        let p = self.pport().mcast;
        let (sock, to) = if m == "mcast4" {
            (self.m4.clone(), SocketAddr::new(MCAST4.parse().unwrap(), p))
        } else {
            let sc = self.ll_scopes().first().copied().unwrap_or(0);
            (self.m6.clone(), net::v6_scoped(MCAST6.parse().unwrap(), p, sc))
        };
        let Some(sock) = sock else {
            return self.eng.fail(&id(m), "multicast socket unavailable");
        };
        if m == "mcast6" {
            for sc in self.ll_scopes() {
                let _ = net::set_multicast_if_v6(&sock, sc);
            }
        }
        let me = self.clone();
        let tx = LinkTx::Udp(sock, to);
        let items = vec![(to.to_string(), Box::pin(async move { me.dgram_ping(m, tx, to.to_string(), Duration::from_secs(6)).await }) as BoxFut<_>)];
        self.multi(m, items).await
    }

    async fn t_bonjour(self: &Arc<Self>) {
        if !self.opts.mdns {
            return self.eng.na(&id("bonjour"), "mDNS disabled");
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(12);
        while self.found_bonjour.lock().unwrap().is_empty() && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let found = self.found_bonjour.lock().unwrap().clone();
        let mut items: Vec<(String, BoxFut<_>)> = Vec::new();
        for (name, addrs, port) in found {
            for a in addrs {
                if matches!(a, IpAddr::V6(x) if netinfo::is_link_local6(&x)) {
                    continue;
                }
                let me = self.clone();
                let to = SocketAddr::new(a, port);
                let label = format!("{}@{to}", name.split('.').next().unwrap_or(""));
                items.push((label, Box::pin(async move { me.stream_ping("bonjour", to).await })));
            }
        }
        if items.is_empty() {
            return self.eng.fail(&id("bonjour"), "phone service _tetherly-link._tcp not discovered (mDNS filtered or Local Network permission denied)");
        }
        self.multi("bonjour", items).await
    }

    async fn t_mdnsname(self: &Arc<Self>) {
        let mut h = self.peer()["host"].as_str().unwrap_or("").to_string();
        if h.is_empty() || h == "localhost" {
            return self.eng.fail(&id("mdnsname"), "phone did not report a hostname");
        }
        if !h.ends_with(".local") {
            h = format!("{}.local", h.split('.').next().unwrap_or(&h));
        }
        let p = self.pport().tcp;
        let addrs: Vec<SocketAddr> = match tokio::time::timeout(Duration::from_secs(6), tokio::net::lookup_host((h.as_str(), p))).await {
            Ok(Ok(it)) => it.filter(|a| a.is_ipv4()).collect(),
            Ok(Err(e)) => return self.eng.fail(&id("mdnsname"), format!("could not resolve {h}: {e}")),
            Err(_) => return self.eng.fail(&id("mdnsname"), format!("could not resolve {h}: timed out")),
        };
        let items = addrs
            .into_iter()
            .map(|a| {
                let me = self.clone();
                (format!("{h}->{}", a.ip()), Box::pin(async move { me.stream_ping("mdnsname", a).await }) as BoxFut<_>)
            })
            .collect();
        self.multi("mdnsname", items).await
    }

    async fn mcast_search(&self, port: u16, payload: String, ssdp: bool) -> Vec<(Ipv4Addr, u16)> {
        let IpAddr::V4(ip) = self.shared.ip else { return vec![] };
        let Ok(s) = net::tokio_udp(SocketAddr::new(self.shared.ip, 0), false, self.pin()) else { return vec![] };
        let _ = s.set_multicast_ttl_v4(2);
        let _ = net::set_multicast_if_v4(&s, ip);
        let group = SocketAddr::new(SSDP_GROUP.parse().unwrap(), port);
        let peer = self.eng.role.peer();
        let mut found = Vec::new();
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut buf = vec![0u8; 8192];
        while tokio::time::Instant::now() < end && found.is_empty() {
            let _ = s.send_to(payload.as_bytes(), group).await;
            let tick = tokio::time::Instant::now() + Duration::from_secs(1);
            while let Ok(Ok((n, _))) = tokio::time::timeout_at(tick, s.recv_from(&mut buf)).await {
                let t = String::from_utf8_lossy(&buf[..n]);
                let r = if ssdp { parse_ssdp(&t, peer) } else { parse_wsd(&t, peer) };
                if let Some(r) = r {
                    if !found.contains(&r) {
                        found.push(r);
                    }
                }
            }
        }
        found
    }

    async fn t_search(self: &Arc<Self>, m: &'static str) {
        if !self.opts.multicast {
            return self.eng.na(&id(m), "multicast disabled");
        }
        let me_ = self.eng.role.me();
        let found = if m == "ssdp" {
            self.mcast_search(SSDP_PORT, ssdp_msearch(me_), true).await
        } else {
            self.mcast_search(WSD_PORT, wsd_probe(me_), false).await
        };
        if found.is_empty() {
            return self.eng.fail(&id(m), "no answer (the phone needs the multicast entitlement, or multicast is filtered)");
        }
        let items = found
            .into_iter()
            .map(|(h, p)| {
                let me = self.clone();
                let to = SocketAddr::new(IpAddr::V4(h), p);
                (format!("{} {to}", if m == "ssdp" { "LOCATION" } else { "XAddrs" }), Box::pin(async move { me.stream_ping(m, to).await }) as BoxFut<_>)
            })
            .collect();
        self.multi(m, items).await
    }

    async fn http_ping(self: &Arc<Self>, m: &'static str, to: SocketAddr, tls_pin: Option<String>) -> Result<Option<String>, String> {
        let me = self.clone();
        let host = to.to_string();
        let pin = tls_pin.clone();
        // each PING is one request; the PONG is the response body
        let tx = LinkTx::Fn(Arc::new(move |msg: String| {
            let me = me.clone();
            let host = host.clone();
            let pin = pin.clone();
            tokio::spawn(async move {
                let Ok(s) = net::connect_bound(to, to.is_ipv4().then_some(me.shared.ip), me.pin(), T).await else { return };
                let tag = s.local_addr().map(|l| me.tag_of(l)).unwrap_or_default();
                let body = match &pin {
                    None => net::http_get(s, &host, &msg).await,
                    Some(p) => match tls_connect(s, p).await {
                        Ok(t) => net::http_get(t, &host, &msg).await,
                        Err(e) => Err(std::io::Error::other(e)),
                    },
                };
                if let Ok(b) = body {
                    me.eng.dispatch(Set::Same, &b, &format!("{m} {to} [{tag}]"), &|_| {});
                }
            });
        }));
        let v = self.eng.ping(Set::Same, m, &tx, T, Duration::from_secs(2)).await;
        if v.is_some() {
            // the measurement repeats the probe (RTT only)
            self.eng.keep_link(&id(m), Link { tx, addr: to.to_string(), iface: Some(self.shared.tag()) });
        }
        Ok(v)
    }

    async fn ws_ping(self: &Arc<Self>, m: &'static str, to: SocketAddr, tls_pin: Option<String>) -> Result<Option<String>, String> {
        let s = net::connect_bound(to, to.is_ipv4().then_some(self.shared.ip), self.pin(), T).await.map_err(|e| e.to_string())?;
        let tag = s.local_addr().map(|l| self.tag_of(l)).unwrap_or_default();
        let via = format!("{m} {to} [{tag}]");
        let tx = match tls_pin {
            None => {
                let (ws, _) = tokio_tungstenite::client_async(format!("ws://{to}/"), s).await.map_err(|e| e.to_string())?;
                net::spawn_ws(self.eng.clone(), Set::Same, ws, via)
            }
            Some(p) => {
                let t = tls_connect(s, &p).await?;
                let (ws, _) = tokio_tungstenite::client_async(format!("wss://{to}/"), t).await.map_err(|e| e.to_string())?;
                net::spawn_ws(self.eng.clone(), Set::Same, ws, via)
            }
        };
        let tx = LinkTx::Chan(tx);
        let v = self.eng.ping(Set::Same, m, &tx, T, Duration::from_secs(2)).await;
        if v.is_some() {
            self.eng.keep_link(&id(m), Link { tx, addr: to.to_string(), iface: Some(tag) });
        }
        Ok(v)
    }

    async fn t_http_ws(self: &Arc<Self>, m: &'static str) {
        let pp = self.pport();
        let pin = self.peer()["cert"].as_str().map(|s| s.to_string());
        let (port, tls) = match m {
            "http" => (pp.http, None),
            "https" => (pp.https, pin.clone()),
            "ws" => (pp.ws, None),
            _ => (pp.wss, pin.clone()),
        };
        if matches!(m, "https" | "wss") && tls.as_deref().unwrap_or("").is_empty() {
            return self.eng.fail(&id(m), "peer blob has no certificate pin");
        }
        let items = self
            .peer_v4()
            .into_iter()
            .map(|ip| {
                let me = self.clone();
                let to = SocketAddr::new(IpAddr::V4(ip), port);
                let tls = tls.clone();
                let fut: BoxFut<_> = if m.starts_with("http") {
                    Box::pin(async move { me.http_ping(m, to, tls).await })
                } else {
                    Box::pin(async move { me.ws_ping(m, to, tls).await })
                };
                (to.to_string(), fut)
            })
            .collect();
        self.multi(m, items).await
    }

    /// Phone side only: tls and tfo (line streams to the PC's servers).
    async fn t_phone_stream(self: &Arc<Self>, m: &'static str) {
        let pp = self.pport();
        let pin = self.peer()["cert"].as_str().unwrap_or("").to_string();
        let items = self
            .peer_v4()
            .into_iter()
            .map(|ip| {
                let me = self.clone();
                let pin = pin.clone();
                let to = SocketAddr::new(IpAddr::V4(ip), if m == "tls" { pp.tls } else { pp.tfo });
                let fut: BoxFut<_> = Box::pin(async move {
                    if m == "tfo" {
                        return me.stream_ping(m, to).await;
                    }
                    let s = net::connect_bound(to, Some(me.shared.ip), me.pin(), T).await.map_err(|e| e.to_string())?;
                    let t = tls_connect(s, &pin).await?;
                    let tx = LinkTx::Chan(spawn_lines(me.eng.clone(), Set::Same, t, format!("tls {to}")));
                    let v = me.eng.ping(Set::Same, m, &tx, T, Duration::from_secs(2)).await;
                    if v.is_some() {
                        me.eng.keep_link(&id(m), Link { tx, addr: to.to_string(), iface: Some(me.shared.tag()) });
                    }
                    Ok(v)
                });
                (to.to_string(), fut)
            })
            .collect();
        self.multi(m, items).await
    }

    /// Phone side only: quic and quicdg over one connection.
    async fn t_phone_quic(self: &Arc<Self>) {
        let pp = self.pport();
        let pin = self.peer()["cert"].as_str().unwrap_or("").to_string();
        let ep = {
            let mut g = self.quic_client.lock().unwrap();
            if g.is_none() {
                *g = quinn::Endpoint::client(SocketAddr::new(self.shared.ip, 0)).ok();
            }
            g.clone()
        };
        let Some(ep) = ep else {
            self.eng.fail(&id("quic"), "no QUIC client socket");
            return self.eng.fail(&id("quicdg"), "no QUIC client socket");
        };
        let mut bad = Vec::new();
        for ip in self.peer_v4() {
            let to = SocketAddr::new(IpAddr::V4(ip), pp.quic);
            match crate::quic::connect(self.eng.clone(), Set::Same, &ep, to, &pin).await {
                Ok((sl, dl)) => {
                    for (m, l) in [("quic", sl), ("quicdg", dl)] {
                        match self.eng.ping(Set::Same, m, &l.tx, T, Duration::from_millis(500)).await {
                            Some(v) => {
                                self.eng.ok(&id(m), format!("{to} <- {v}"), self.iface());
                                self.eng.keep_link(&id(m), l);
                            }
                            None => self.eng.fail(&id(m), format!("{to}: no PONG")),
                        }
                    }
                    return;
                }
                Err(e) => bad.push(format!("{to}: {e}")),
            }
        }
        let d = if bad.is_empty() { "no candidate addresses".to_string() } else { bad.join("; ") };
        self.eng.fail(&id("quic"), d.clone());
        self.eng.fail(&id("quicdg"), d);
    }

    async fn t_icmp(self: &Arc<Self>) {
        let IpAddr::V4(src) = self.shared.ip else { return self.eng.fail(&id("icmp"), "no IPv4 on the shared adapter") };
        let key_ok = self.eng.peer_token(Set::Same).is_some();
        let items = self
            .peer_v4()
            .into_iter()
            .map(|ip| {
                let me = self.clone();
                let fut: BoxFut<_> = Box::pin(async move {
                    if !key_ok {
                        return Ok(None);
                    }
                    let msg = crate::wire::make_msg("icmp", me.eng.role.me(), "PING", &crate::wire::rand_hex(8), &crate::wire::key_for(&me.eng.token));
                    let r = tokio::task::spawn_blocking(move || crate::icmp::echo(src, ip, msg.as_bytes(), Duration::from_secs(2)))
                        .await
                        .map_err(|e| e.to_string())??;
                    if !r.payload_echoed {
                        return Err("echo reply without our payload".into());
                    }
                    me.eng.keep_link(&id("icmp"), Link { tx: LinkTx::Fn(Arc::new(|_| {})), addr: ip.to_string(), iface: Some(me.shared.tag()) });
                    Ok(Some(format!("echo-reply from {ip} (phone kernel echoed the payload, {} ms)", r.rtt.as_millis())))
                });
                (ip.to_string(), fut)
            })
            .collect();
        self.multi("icmp", items).await
    }

    async fn t_webrtc(self: &Arc<Self>, m: &'static str) {
        if !crate::rtc::wait_session(&self.rtc, &self.eng.cancel).await {
            return self.eng.fail(&id(m), "no WebRTC session (no offer or answer)");
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(45);
        let mut link = None;
        while tokio::time::Instant::now() < end && !self.eng.cancel.is_cancelled() {
            link = self.eng.link(&id(m));
            if link.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let Some(l) = link else {
            return self.eng.fail(&id(m), "data channel never opened (ICE failed or answer not applied)");
        };
        match self.eng.ping(Set::Same, m, &l.tx, Duration::from_secs(10), Duration::from_millis(500)).await {
            None => self.eng.fail(&id(m), "channel open but no PONG"),
            Some(v) => {
                let pair = match self.rtc.lock().await.as_ref() {
                    Some(r) => r.pair().await,
                    None => String::new(),
                };
                if pair.contains("relay") {
                    self.eng.relay(&id(m), v);
                } else {
                    self.eng.ok(&id(m), format!("{v} [{pair}]"), self.iface());
                }
            }
        }
    }

    /// Every outbound test of this set, through the PC's testing queue ([`Engine::queue`]).
    pub async fn run_out(self: &Arc<Self>) {
        let role = self.eng.role;
        let mut futs: Vec<BoxFut<()>> = Vec::new();
        for info in crate::methods::METHODS.iter().filter(|x| x.set == Set::Same) {
            let m = info.name;
            if !self.opts.wants(&id(m)) {
                continue;
            }
            if role == Role::Pc && info.initiator == Initiator::Phone {
                self.eng.na(&id(m), "the phone is the client for this one; see the in column");
                continue;
            }
            let me = self.clone();
            let f: BoxFut<()> = match m {
                "tcp" | "tcp6ll" | "tcp6" => Box::pin(async move { me.t_tcp(m).await }),
                "udp" | "udp6ll" | "udp6" | "bcast" | "dbcast" => {
                    if !me.opts.multicast && matches!(m, "bcast" | "dbcast") {
                        me.eng.na(&id(m), "broadcast disabled");
                        continue;
                    }
                    Box::pin(async move { me.t_udp(m).await })
                }
                "mcast4" | "mcast6" => Box::pin(async move { me.t_mcast(m).await }),
                "bonjour" => Box::pin(async move { me.t_bonjour().await }),
                "mdnsname" => Box::pin(async move { me.t_mdnsname().await }),
                "ssdp" | "wsd" => Box::pin(async move { me.t_search(m).await }),
                "http" | "ws" | "https" | "wss" => Box::pin(async move { me.t_http_ws(m).await }),
                "tls" | "tfo" => Box::pin(async move { me.t_phone_stream(m).await }),
                "quic" => Box::pin(async move { me.t_phone_quic().await }),
                "quicdg" => continue,
                "icmp" => {
                    if role == Role::Phone {
                        me.eng.na(&id(m), "not emulated by the fake phone");
                        continue;
                    }
                    Box::pin(async move { me.t_icmp().await })
                }
                "webrtc" | "webrtcu" => Box::pin(async move { me.t_webrtc(m).await }),
                // llmnr and netbios: the phone queries Windows' own responders
                _ => {
                    me.eng.na(&id(m), "answered by Windows itself; not emulated by the fake phone");
                    continue;
                }
            };
            // every test reports, whatever hangs: one that never ends is a failure of its own
            // (never silence), with a bound well past its own timeouts
            let bound = if matches!(m, "webrtc" | "webrtcu") { Duration::from_secs(75) } else { Duration::from_secs(20) };
            let eng = self.eng.clone();
            let f: BoxFut<()> = Box::pin(async move {
                if tokio::time::timeout(bound, f).await.is_err() {
                    eng.fail(&id(m), format!("the test did not end within {} s", bound.as_secs()));
                }
            });
            futs.push(self.eng.queue(id(m), f));
        }
        // the testing queue: a few at a time, in registry order
        futures_util::future::join_all(futs).await;
    }
}

/// TLS client with the pinned certificate (the phone's role).
pub async fn tls_connect<S>(s: S, pin: &str) -> Result<tokio_rustls::client::TlsStream<S>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let c = tokio_rustls::TlsConnector::from(tls::client_config(pin, None)?);
    tokio::time::timeout(T, c.connect(tls::server_name(), s)).await.map_err(|_| "TLS handshake timed out".to_string())?.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssdp_and_wsd_formats() {
        let r = ssdp_reply("ios", "192.168.1.5", 47001);
        assert_eq!(parse_ssdp(&r, "ios"), Some(("192.168.1.5".parse().unwrap(), 47001)));
        assert_eq!(parse_ssdp(&r, "win"), None);
        assert!(ssdp_msearch("win").contains("X-P2P-FROM: win"));
        let w = wsd_match("ios", "192.168.1.5", 47001);
        assert_eq!(parse_wsd(&w, "ios"), Some(("192.168.1.5".parse().unwrap(), 47001)));
        assert!(wsd_probe("win").contains("p2p:PeerFrom-win"));
    }
}
