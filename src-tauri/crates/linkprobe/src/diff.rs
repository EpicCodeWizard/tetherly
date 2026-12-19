//! The cross-network set (client2diff.py): STUN, NAT type, router port mappings (NAT-PMP,
//! PCP, UPnP-IGD), then UDP and TCP to every candidate, hole punching, port prediction,
//! birthday spraying, TCP simultaneous open, QUIC over a punched path and WebRTC with STUN.

use crate::engine::{spawn_lines, Engine, Link, LinkTx, Role};
use crate::methods::{Initiator, MethodId, Set};
use crate::net;
use crate::netinfo;
use crate::quic::QuicServer;
use crate::rtc::{Rtc, RtcOpts};
use crate::side::SideOpts;
use crate::tls::Cert;
use crate::BoxFut;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::oneshot;

pub const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
/// The shortest a queued punching test punches, however late its turn came.
pub const MIN_PUNCH: Duration = Duration::from_secs(10);

fn id(n: &str) -> MethodId {
    MethodId::new(Set::Diff, n)
}

// ---------------------------------------------------------------- STUN

pub fn stun_request(txid: &[u8; 12]) -> Vec<u8> {
    let mut v = vec![0x00, 0x01, 0x00, 0x00];
    v.extend(MAGIC);
    v.extend(txid);
    v
}

/// A Binding success response: (transaction id, mapped address).
pub fn stun_parse(d: &[u8]) -> Option<([u8; 12], Option<SocketAddrV4>)> {
    if d.len() < 20 || d[0..2] != [0x01, 0x01] || d[4..8] != MAGIC {
        return None;
    }
    let mut txid = [0u8; 12];
    txid.copy_from_slice(&d[8..20]);
    let n = u16::from_be_bytes([d[2], d[3]]) as usize;
    let end = d.len().min(20 + n);
    let mut i = 20;
    let mut res = None;
    while i + 4 <= end {
        let t = u16::from_be_bytes([d[i], d[i + 1]]);
        let l = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        let v = &d[i + 4..(i + 4 + l).min(end)];
        if (t == 0x0020 || t == 0x8020) && v.len() >= 8 && v[1] == 1 {
            let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
            let ip = Ipv4Addr::new(v[4] ^ MAGIC[0], v[5] ^ MAGIC[1], v[6] ^ MAGIC[2], v[7] ^ MAGIC[3]);
            res = Some(SocketAddrV4::new(ip, port));
        } else if t == 0x0001 && v.len() >= 8 && v[1] == 1 && res.is_none() {
            res = Some(SocketAddrV4::new(Ipv4Addr::new(v[4], v[5], v[6], v[7]), u16::from_be_bytes([v[2], v[3]])));
        }
        i += 4 + ((l + 3) & !3);
    }
    Some((txid, res))
}

/// A Binding success with XOR-MAPPED-ADDRESS (tests' fake STUN server).
pub fn stun_response(txid: &[u8; 12], mapped: SocketAddrV4) -> Vec<u8> {
    let mut v = vec![0x01, 0x01, 0x00, 0x0c];
    v.extend(MAGIC);
    v.extend(txid);
    v.extend([0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
    v.extend((mapped.port() ^ 0x2112).to_be_bytes());
    let o = mapped.ip().octets();
    v.extend([o[0] ^ MAGIC[0], o[1] ^ MAGIC[1], o[2] ^ MAGIC[2], o[3] ^ MAGIC[3]]);
    v
}

type StunPending = Arc<Mutex<HashMap<[u8; 12], oneshot::Sender<Option<SocketAddrV4>>>>>;

fn on_stun(p: &StunPending, d: &[u8]) {
    if let Some((tx, res)) = stun_parse(d) {
        if let Some(s) = p.lock().unwrap().remove(&tx) {
            let _ = s.send(res);
        }
    }
}

// ---------------------------------------------------------------- port mapping formats

pub fn natpmp_map_request(udp: bool, port: u16, lease: u32) -> Vec<u8> {
    let mut v = vec![0u8, if udp { 1 } else { 2 }, 0, 0];
    v.extend(port.to_be_bytes());
    v.extend(port.to_be_bytes());
    v.extend(lease.to_be_bytes());
    v
}

/// RFC 6887 MAP request: header with the client IP as IPv4-mapped IPv6, then MAP data.
pub fn pcp_map_request(udp: bool, port: u16, local: Ipv4Addr, nonce: &[u8; 12]) -> Vec<u8> {
    let mut v = vec![2u8, 1, 0, 0];
    v.extend(3600u32.to_be_bytes());
    v.extend([0u8; 10]);
    v.extend([0xff, 0xff]);
    v.extend(local.octets());
    v.extend(nonce);
    v.extend([if udp { 17 } else { 6 }, 0, 0, 0]);
    v.extend(port.to_be_bytes());
    v.extend(port.to_be_bytes());
    v.extend([0u8; 10]);
    v.extend([0xff, 0xff]);
    v.extend([0u8; 4]);
    v
}

fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hp, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (h, p) = match hp.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (hp, 80),
    };
    Some((h.to_string(), p, path.to_string()))
}

pub fn url_join(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") {
        return rel.to_string();
    }
    let Some((h, p, path)) = split_url(base) else { return rel.to_string() };
    if rel.starts_with('/') {
        format!("http://{h}:{p}{rel}")
    } else {
        let dir = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(0)];
        format!("http://{h}:{p}{dir}{rel}")
    }
}

async fn http_request(url: &str, soap: Option<(&str, String)>) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (h, p, path) = split_url(url).ok_or("bad url")?;
    let mut s = tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect((h.as_str(), p)))
        .await
        .map_err(|_| "timeout")?
        .map_err(|e| e.to_string())?;
    let req = match &soap {
        None => format!("GET {path} HTTP/1.0\r\nHost: {h}:{p}\r\nConnection: close\r\n\r\n"),
        Some((action, body)) => format!(
            "POST {path} HTTP/1.0\r\nHost: {h}:{p}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    };
    s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut out)).await.map_err(|_| "timeout")?.map_err(|e| e.to_string())?;
    let t = String::from_utf8_lossy(&out).into_owned();
    if !t.starts_with("HTTP/1.1 200") && !t.starts_with("HTTP/1.0 200") {
        return Err(t.lines().next().unwrap_or("no response").to_string());
    }
    Ok(t)
}

fn xml_tag<'a>(t: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let i = t.find(&open)? + open.len();
    let j = t[i..].find(&format!("</{tag}>"))? + i;
    Some(t[i..j].trim())
}

// ---------------------------------------------------------------- the set

pub struct Diff {
    eng: Arc<Engine>,
    opts: Arc<SideOpts>,
    cert: Option<Cert>,
    u4: Option<Arc<UdpSocket>>,
    u6: Option<Arc<UdpSocket>>,
    quic: Option<QuicServer>,
    quic_client: Option<quinn::Endpoint>,
    stun_pending: StunPending,
    locals: Vec<IpAddr>,
    pub nat: Mutex<Value>,
    pub setup_notes: Mutex<BTreeMap<String, String>>,
    cands: Mutex<Value>,
    maps: Mutex<Vec<(String, String, SocketAddrV4)>>,
    peer: Mutex<Option<Value>>,
    pub rtc: tokio::sync::Mutex<Option<Rtc>>,
    simopen_done: Mutex<(bool, bool)>,
}

impl Diff {
    /// Binds the listeners (UDP, TCP, QUIC) on every interface.
    pub async fn start(eng: Arc<Engine>, opts: Arc<SideOpts>, cert: Option<Cert>, table: &[netinfo::Adapter]) -> Arc<Diff> {
        let p = opts.diff_ports.clone();
        let bind = opts.diff_bind;
        let stun_pending: StunPending = Arc::default();
        let mut notes = BTreeMap::new();
        let u4 = net::tokio_udp(SocketAddr::new(bind, p.udp), false, None).map_err(|e| notes.insert("udp4".into(), format!("FAILED {e}"))).ok();
        let u6 = if opts.diff_v6 {
            net::tokio_udp(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), p.udp), false, None).ok()
        } else {
            None
        };
        let sp = stun_pending.clone();
        let extra: net::Extra = Arc::new(move |d, _, _| {
            if crate::quic::is_stun(d) {
                on_stun(&sp, d);
                true
            } else {
                false
            }
        });
        for (s, l) in [(&u4, "udp4"), (&u6, "udp6")] {
            if let Some(s) = s {
                net::spawn_udp(eng.clone(), Set::Diff, s.clone(), l.into(), Some(extra.clone()));
            }
        }
        let mut tcp_addrs = vec![SocketAddr::new(bind, p.tcp)];
        if opts.diff_v6 {
            tcp_addrs.push(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), p.tcp));
        }
        for a in tcp_addrs {
            match net::tcp_listener(a, None, false) {
                Ok((l, _)) => net::spawn_accept(eng.clone(), l, {
                    let eng = eng.clone();
                    move |s, peer, _| {
                        spawn_lines(eng.clone(), Set::Diff, s, format!("tcp-in {peer}"));
                        async {}
                    }
                }),
                Err(e) => {
                    notes.insert(format!("tcp {a}"), format!("FAILED {e}"));
                }
            }
        }
        let (mut quic, mut quic_client) = (None, None);
        let qaddr = SocketAddr::new(bind, p.quic);
        match (eng.role, &cert) {
            (Role::Pc, Some(c)) => match net::udp_socket(qaddr, false, None) {
                Ok(sock) => {
                    let sp = stun_pending.clone();
                    match crate::quic::serve(eng.clone(), Set::Diff, sock, c, Arc::new(move |d, _| on_stun(&sp, d))) {
                        Ok(q) => quic = Some(q),
                        Err(e) => {
                            notes.insert("quic".into(), format!("FAILED {e}"));
                        }
                    }
                }
                Err(e) => {
                    notes.insert("quic".into(), format!("FAILED {e}"));
                }
            },
            (Role::Phone, _) => quic_client = quinn::Endpoint::client(qaddr).ok(),
            _ => {}
        }
        let locals = match &opts.diff_locals {
            Some(v) => v.clone(),
            None => table.iter().map(|a| a.ip).collect(),
        };
        Arc::new(Diff {
            eng,
            opts,
            cert,
            u4,
            u6,
            quic,
            quic_client,
            stun_pending,
            locals,
            nat: Mutex::new(json!({})),
            setup_notes: Mutex::new(notes),
            cands: Mutex::new(json!({"udp": [], "tcp": [], "quic": []})),
            maps: Mutex::new(Vec::new()),
            peer: Mutex::new(None),
            rtc: tokio::sync::Mutex::new(None),
            simopen_done: Mutex::new((false, false)),
        })
    }

    fn note(&self, k: &str, v: String) {
        self.eng.log(format!("[diff setup] {k}: {v}"));
        self.setup_notes.lock().unwrap().insert(k.into(), v);
    }

    async fn resolve_stun(&self) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        for s in &self.opts.stun_servers {
            match tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host(s.as_str())).await {
                Ok(Ok(it)) => {
                    if let Some(a) = it.into_iter().find(|a| a.is_ipv4()) {
                        if !out.iter().any(|o| o.ip() == a.ip()) {
                            out.push(a);
                        }
                    }
                }
                _ => self.eng.log(format!("[stun] cannot resolve {s}")),
            }
        }
        out
    }

    async fn stun_query(&self, send: &(dyn Fn(&[u8], SocketAddr) + Sync), server: SocketAddr) -> Option<SocketAddrV4> {
        let txid: [u8; 12] = rand::random();
        let (tx, mut rx) = oneshot::channel();
        self.stun_pending.lock().unwrap().insert(txid, tx);
        let req = stun_request(&txid);
        let mut res = None;
        for _ in 0..3 {
            send(&req, server);
            match tokio::time::timeout(Duration::from_millis(1500), &mut rx).await {
                Ok(Ok(r)) => {
                    res = r;
                    break;
                }
                Ok(Err(_)) => break,
                Err(_) => {}
            }
        }
        self.stun_pending.lock().unwrap().remove(&txid);
        res
    }

    /// STUN, NAT type and port mappings, then the candidate list. Takes up to ~15 s.
    pub async fn setup(self: &Arc<Self>) {
        let servers = self.resolve_stun().await;
        let (mut ma, mut mb, mut mq) = (None, None, None);
        if let (Some(u4), false) = (&self.u4, servers.is_empty()) {
            let u = u4.clone();
            let send = move |d: &[u8], to: SocketAddr| {
                let _ = u.try_send_to(d, to);
            };
            ma = self.stun_query(&send, servers[0]).await;
            if servers.len() > 1 {
                mb = self.stun_query(&send, servers[1]).await;
            }
        }
        if let (Some(q), false) = (&self.quic, servers.is_empty()) {
            let raw = q.raw.clone();
            let send = move |d: &[u8], to: SocketAddr| {
                let _ = raw.send_to(d, to);
            };
            mq = self.stun_query(&send, servers[0]).await;
        }
        let pair = |m: Option<SocketAddrV4>| m.map(|a| json!([a.ip().to_string(), a.port()])).unwrap_or(Value::Null);
        let mut nat = json!({"mapA": pair(ma), "mapB": pair(mb), "mapQ": pair(mq)});
        match (ma, mb) {
            (Some(a), Some(b)) => {
                let d = b.port() as i64 - a.port() as i64;
                nat["delta"] = json!(d);
                nat["type"] = json!(if d == 0 { "cone (endpoint-independent mapping)".to_string() } else { format!("symmetric (port delta {d})") });
            }
            _ => {
                nat["delta"] = json!(0);
                nat["type"] = json!(if servers.is_empty() { "unknown (no STUN server)" } else { "unknown (STUN failed: UDP blocked?)" });
            }
        }
        nat["preserved"] = json!(ma.is_some_and(|a| a.port() == self.opts.diff_ports.udp));
        self.note("stun", format!("A={ma:?} B={mb:?} quicsock={mq:?}"));
        self.note("nat", format!("{}; port preserved={}", nat["type"].as_str().unwrap_or("?"), nat["preserved"]));
        *self.nat.lock().unwrap() = nat;
        if self.opts.port_mapping {
            self.port_mappings().await;
        }
        self.build_cands();
        let me = self.clone();
        tokio::spawn(async move { me.keepalive(servers).await });
    }

    async fn keepalive(&self, servers: Vec<SocketAddr>) {
        let Some(s) = servers.first().copied() else { return };
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                _ = self.eng.cancel.cancelled() => return,
            }
            let req = stun_request(&rand::random());
            if let Some(u) = &self.u4 {
                let _ = u.try_send_to(&req, s);
            }
            if let Some(q) = &self.quic {
                let _ = q.raw.send_to(&req, s);
            }
        }
    }

    fn gateway_and_local(&self) -> Option<(Ipv4Addr, Ipv4Addr)> {
        let local = self.locals.iter().find_map(|a| match a {
            IpAddr::V4(v) if !v.is_loopback() && !v.is_link_local() => Some(*v),
            _ => None,
        })?;
        let gw = match self.opts.gateway {
            Some(IpAddr::V4(g)) => g,
            _ => {
                let t = netinfo::adapters();
                let p = netinfo::primary_adapter(&t)?;
                match p.gateway {
                    Some(IpAddr::V4(g)) => g,
                    _ => return None,
                }
            }
        };
        Some((gw, local))
    }

    async fn udp_request(&self, to: SocketAddr, payload: &[u8], tries: u32) -> Option<Vec<u8>> {
        let s = UdpSocket::bind("0.0.0.0:0").await.ok()?;
        let mut buf = vec![0u8; 1500];
        for i in 0..tries {
            let _ = s.send_to(payload, to).await;
            let wait = Duration::from_millis(800 * (1 << i));
            if let Ok(Ok((n, from))) = tokio::time::timeout(wait, s.recv_from(&mut buf)).await {
                if from.ip() == to.ip() {
                    return Some(buf[..n].to_vec());
                }
            }
        }
        None
    }

    fn mapping_list(&self) -> Vec<(bool, u16, &'static str)> {
        let p = &self.opts.diff_ports;
        vec![(true, p.udp, "udp"), (false, p.tcp, "tcp"), (true, p.quic, "quic")]
    }

    async fn natpmp(&self, gw: Ipv4Addr) -> String {
        let to = SocketAddr::new(IpAddr::V4(gw), self.opts.pmp_port);
        let Some(r) = self.udp_request(to, &[0, 0], 3).await else { return "no NAT-PMP response".into() };
        if r.len() < 12 || r[1] != 128 || r[2..4] != [0, 0] {
            return "no NAT-PMP response".into();
        }
        let ext = Ipv4Addr::new(r[8], r[9], r[10], r[11]);
        let mut got = Vec::new();
        for (udp, port, kind) in self.mapping_list() {
            if let Some(r) = self.udp_request(to, &natpmp_map_request(udp, port, 3600), 3).await {
                if r.len() >= 16 && r[2..4] == [0, 0] {
                    let ep = u16::from_be_bytes([r[10], r[11]]);
                    self.maps.lock().unwrap().push((kind.into(), "natpmp".into(), SocketAddrV4::new(ext, ep)));
                    got.push(format!("{kind}/{port}->{ext}:{ep}"));
                }
            }
        }
        format!("external {ext}; {}", if got.is_empty() { "mapping refused".into() } else { got.join(", ") })
    }

    async fn pcp(&self, gw: Ipv4Addr, local: Ipv4Addr) -> String {
        let to = SocketAddr::new(IpAddr::V4(gw), self.opts.pmp_port);
        let (mut got, mut last) = (Vec::new(), "no PCP response".to_string());
        for (udp, port, kind) in self.mapping_list() {
            let Some(r) = self.udp_request(to, &pcp_map_request(udp, port, local, &rand::random()), 2).await else { continue };
            if r.len() >= 60 && r[0] == 2 && r[1] == 0x81 && r[3] == 0 {
                let ep = u16::from_be_bytes([r[42], r[43]]);
                let eip = Ipv4Addr::new(r[56], r[57], r[58], r[59]);
                self.maps.lock().unwrap().push((kind.into(), "pcp".into(), SocketAddrV4::new(eip, ep)));
                got.push(format!("{kind}/{port}->{eip}:{ep}"));
            } else {
                last = format!("PCP result code {} (version {})", r.get(3).copied().unwrap_or(0), r[0]);
            }
        }
        if got.is_empty() {
            last
        } else {
            got.join(", ")
        }
    }

    async fn upnp(&self, local: Ipv4Addr) -> String {
        let Ok(s) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(local), 0)).await else { return "no socket".into() };
        for st in [
            "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
            "urn:schemas-upnp-org:service:WANIPConnection:1",
            "urn:schemas-upnp-org:service:WANIPConnection:2",
            "urn:schemas-upnp-org:service:WANPPPConnection:1",
        ] {
            let m = format!("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n");
            let _ = s.send_to(m.as_bytes(), "239.255.255.250:1900").await;
        }
        let mut locs: Vec<String> = Vec::new();
        let end = tokio::time::Instant::now() + Duration::from_millis(2500);
        let mut buf = vec![0u8; 4096];
        while let Ok(Ok((n, _))) = tokio::time::timeout_at(end, s.recv_from(&mut buf)).await {
            let t = String::from_utf8_lossy(&buf[..n]);
            for l in t.lines() {
                if l.len() > 9 && l[..9].eq_ignore_ascii_case("location:") {
                    let v = l[9..].trim().to_string();
                    if !locs.contains(&v) {
                        locs.push(v);
                    }
                }
            }
        }
        if locs.is_empty() {
            return "no UPnP IGD found".into();
        }
        for loc in &locs {
            let Ok(xml) = http_request(loc, None).await else { continue };
            for blk in xml.split("<service>").skip(1) {
                let (Some(st), Some(cu)) = (xml_tag(blk, "serviceType"), xml_tag(blk, "controlURL")) else { continue };
                if !(st.contains("WANIPConnection") || st.contains("WANPPPConnection")) {
                    continue;
                }
                let ctrl = url_join(loc, cu);
                let soap = |action: &str, args: String| {
                    (
                        format!("{st}#{action}"),
                        format!("<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{st}\">{args}</u:{action}></s:Body></s:Envelope>"),
                    )
                };
                let (a, b) = soap("GetExternalIPAddress", String::new());
                let ext: Option<Ipv4Addr> = match http_request(&ctrl, Some((&a, b))).await {
                    Ok(t) => xml_tag(&t, "NewExternalIPAddress").and_then(|x| x.parse().ok()),
                    Err(_) => None,
                };
                let mut got = Vec::new();
                for (udp, port, kind) in self.mapping_list() {
                    let proto = if udp { "UDP" } else { "TCP" };
                    let args = format!("<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{local}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>tetherly</NewPortMappingDescription><NewLeaseDuration>3600</NewLeaseDuration>");
                    let (a, b) = soap("AddPortMapping", args);
                    match http_request(&ctrl, Some((&a, b))).await {
                        Ok(_) => {
                            if let Some(e) = ext {
                                self.maps.lock().unwrap().push((kind.into(), "upnp".into(), SocketAddrV4::new(e, port)));
                            }
                            got.push(format!("{kind}/{port}"));
                        }
                        Err(e) => got.push(format!("{kind}/{port} refused ({})", e.chars().take(40).collect::<String>())),
                    }
                }
                return format!("IGD {loc} external {ext:?}: {}", got.join(", "));
            }
        }
        format!("IGD found at {locs:?} but no usable WAN service")
    }

    async fn port_mappings(&self) {
        let Some((gw, local)) = self.gateway_and_local() else {
            self.note("gateway", "none".into());
            return;
        };
        self.note("gateway", gw.to_string());
        let (a, b, c) = tokio::join!(self.natpmp(gw), self.pcp(gw, local), self.upnp(local));
        self.note("natpmp", a);
        self.note("pcp", b);
        self.note("upnp", c);
    }

    fn build_cands(&self) {
        let p = &self.opts.diff_ports;
        let mut c: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        let mut add = |kind: &'static str, ip: String, port: u16, typ: &str| {
            let e = json!({"ip": ip, "port": port, "type": typ});
            let v = c.entry(kind).or_default();
            if !v.contains(&e) {
                v.push(e);
            }
        };
        for ip in &self.locals {
            match ip {
                IpAddr::V4(a) => {
                    if a.is_loopback() && !self.opts.loopback {
                        continue;
                    }
                    let t = netinfo::v4type(*a);
                    add("udp", a.to_string(), p.udp, t);
                    add("tcp", a.to_string(), p.tcp, t);
                    add("quic", a.to_string(), p.quic, t);
                }
                IpAddr::V6(a) => {
                    if let Some(t) = netinfo::v6type(*a) {
                        add("udp", a.to_string(), p.udp, t);
                        add("tcp", a.to_string(), p.tcp, t);
                    }
                }
            }
        }
        let nat = self.nat.lock().unwrap().clone();
        if let Some(a) = nat["mapA"].as_array() {
            let ip = a[0].as_str().unwrap_or("").to_string();
            add("udp", ip.clone(), a[1].as_u64().unwrap_or(0) as u16, "srflx");
            add("tcp", ip, p.tcp, "pp");
        }
        if let Some(a) = nat["mapQ"].as_array() {
            add("quic", a[0].as_str().unwrap_or("").to_string(), a[1].as_u64().unwrap_or(0) as u16, "srflx");
        }
        for (kind, typ, ext) in self.maps.lock().unwrap().iter() {
            let k: &'static str = match kind.as_str() {
                "tcp" => "tcp",
                "quic" => "quic",
                _ => "udp",
            };
            add(k, ext.ip().to_string(), ext.port(), typ);
        }
        let mut out = json!({"udp": [], "tcp": [], "quic": []});
        for (k, v) in c {
            out[k] = Value::Array(v);
        }
        self.eng.log(format!("[cands] {out}"));
        *self.cands.lock().unwrap() = out;
    }

    pub fn blob(&self, rtc_sdp: Option<String>) -> Value {
        let mut o = json!({
            "t": "info", "from": self.eng.role.me(), "token": self.eng.token, "host": self.opts.host,
            "nat": self.nat.lock().unwrap().clone(), "cands": self.cands.lock().unwrap().clone(),
        });
        if self.eng.role == Role::Pc {
            o["cert"] = json!(self.cert.as_ref().map(|c| c.pin.clone()).unwrap_or_default());
            o["rtc_answer"] = rtc_sdp.map(Value::String).unwrap_or(Value::Null);
        } else if let Some(s) = rtc_sdp {
            o["rtc_offer"] = json!(s);
        }
        o
    }

    pub fn ports(&self) -> crate::methods::DiffPorts {
        self.opts.diff_ports.clone()
    }

    pub fn set_peer(&self, blob: Value) {
        if let Some(t) = blob.get("token").and_then(|t| t.as_str()) {
            self.eng.set_peer_token(Set::Diff, t);
        }
        *self.peer.lock().unwrap() = Some(blob);
    }

    pub fn rtc_opts(&self) -> RtcOpts {
        RtcOpts {
            ice_servers: self.opts.stun_servers.iter().map(|s| format!("stun:{s}")).collect(),
            only_ips: self.opts.diff_locals.clone(),
            loopback: self.opts.loopback,
        }
    }

    fn peer(&self) -> Value {
        self.peer.lock().unwrap().clone().unwrap_or(Value::Null)
    }

    fn peer_cands(&self, kind: &str) -> Vec<(SocketAddr, String)> {
        self.peer()["cands"][kind]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let ip: IpAddr = e["ip"].as_str()?.parse().ok()?;
                let port = e["port"].as_u64()? as u16;
                Some((SocketAddr::new(ip, port), e["type"].as_str()?.to_string()))
            })
            .collect()
    }

    fn sock_for(&self, a: &SocketAddr) -> Option<Arc<UdpSocket>> {
        if a.is_ipv6() {
            self.u6.clone()
        } else {
            self.u4.clone()
        }
    }

    async fn dgram(self: &Arc<Self>, m: String, tx: LinkTx, addr: String, timeout: Duration, interval: Duration) -> Result<Option<String>, String> {
        let v = self.eng.ping(Set::Diff, &m, &tx, timeout, interval).await;
        if v.is_some() {
            self.eng.keep_link(&id(&m), Link { tx, addr, iface: None });
        }
        Ok(v)
    }

    /// UDP to each of the peer's candidates of type `typ` (method `udp-<typ>`).
    async fn udp_punch(self: &Arc<Self>, typ: &str, window: Duration) {
        let m = format!("udp-{typ}");
        let mut items: Vec<(String, BoxFut<_>)> = Vec::new();
        for (a, t) in self.peer_cands("udp") {
            if t != typ {
                continue;
            }
            let Some(sock) = self.sock_for(&a) else { continue };
            let me = self.clone();
            let tx = LinkTx::Udp(sock, a);
            let mm = m.clone();
            items.push((a.to_string(), Box::pin(async move { me.dgram(mm, tx, a.to_string(), window, Duration::from_millis(300)).await })));
        }
        self.eng.multi(&id(&m), items, None).await
    }

    async fn udp_predict(self: &Arc<Self>, window: Duration) {
        let pn = self.peer()["nat"].clone();
        let d = pn["delta"].as_i64().unwrap_or(0);
        let mb = pn["mapB"].as_array().and_then(|a| Some((a[0].as_str()?.parse::<IpAddr>().ok()?, a[1].as_u64()? as i64)));
        let (Some((ip, base)), Some(u4)) = (mb, self.u4.clone()) else {
            return self.eng.na(&id("udp-predict"), "peer NAT mapping is not port-sequential");
        };
        if d == 0 {
            return self.eng.na(&id("udp-predict"), "peer NAT mapping is not port-sequential");
        }
        let items = (1..25)
            .map(|k| {
                let port = (base + d * k).rem_euclid(65536) as u16;
                let a = SocketAddr::new(ip, port);
                let me = self.clone();
                let tx = LinkTx::Udp(u4.clone(), a);
                (a.to_string(), Box::pin(async move { me.dgram("udp-predict".into(), tx, a.to_string(), window.mul_f32(0.7), Duration::from_millis(500)).await }) as BoxFut<_>)
            })
            .collect();
        self.eng.multi(&id("udp-predict"), items, None).await
    }

    async fn udp_birthday(self: &Arc<Self>, window: Duration) {
        let mine = self.nat.lock().unwrap()["type"].as_str().unwrap_or("").to_string();
        let theirs = self.peer()["nat"]["type"].as_str().unwrap_or("").to_string();
        if !mine.contains("symmetric") && !theirs.contains("symmetric") {
            return self.eng.na(&id("udp-birthday"), "neither NAT is symmetric");
        }
        let Some((target, _)) = self.peer_cands("udp").into_iter().find(|(_, t)| t == "srflx") else {
            return self.eng.fail(&id("udp-birthday"), "peer has no STUN address");
        };
        let Some(u4) = self.u4.clone() else { return self.eng.fail(&id("udp-birthday"), "no UDP socket") };
        let t = window.min(Duration::from_secs(45));
        let mut items: Vec<(String, BoxFut<_>)> = Vec::new();
        for i in 0..64 {
            let Ok(s) = net::tokio_udp(SocketAddr::new(self.opts.diff_bind, 0), false, None) else { break };
            net::spawn_udp(self.eng.clone(), Set::Diff, s.clone(), "bday".into(), None);
            let me = self.clone();
            let tx = LinkTx::Udp(s, target);
            items.push((format!("fan{i}"), Box::pin(async move { me.dgram("udp-birthday".into(), tx, target.to_string(), t, Duration::from_secs(1)).await })));
        }
        let spray = LinkTx::Fn(Arc::new(move |m: String| {
            for _ in 0..32 {
                let port: u16 = rand::random::<u16>().max(1024);
                let _ = u4.try_send_to(m.as_bytes(), SocketAddr::new(target.ip(), port));
            }
        }));
        let me = self.clone();
        items.push(("spray".into(), Box::pin(async move { Ok(me.eng.ping(Set::Diff, "udp-birthday", &spray, t, Duration::from_millis(100)).await) })));
        self.eng.multi(&id("udp-birthday"), items, None).await
    }

    /// TCP to each of the peer's candidates of type `typ` (method `tcp-<typ>`).
    async fn tcp_direct(self: &Arc<Self>, typ: &str) {
        let m = format!("tcp-{typ}");
        let mut items: Vec<(String, BoxFut<_>)> = Vec::new();
        for (a, t) in self.peer_cands("tcp") {
            if t != typ {
                continue;
            }
            let me = self.clone();
            let mm = m.clone();
            items.push((
                a.to_string(),
                Box::pin(async move {
                    let mut last = None;
                    for i in 0..4 {
                        match net::connect_bound(a, None, None, Duration::from_secs(4)).await {
                            Ok(s) => {
                                let tx = LinkTx::Chan(spawn_lines(me.eng.clone(), Set::Diff, s, format!("{mm} {a}")));
                                if let Some(v) = me.eng.ping(Set::Diff, &mm, &tx, Duration::from_secs(6), Duration::from_secs(2)).await {
                                    me.eng.keep_link(&id(&mm), Link { tx, addr: a.to_string(), iface: None });
                                    return Ok(Some(v));
                                }
                            }
                            Err(e) => last = Some(e.to_string()),
                        }
                        if i < 3 && !me.eng.cancel.is_cancelled() {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                    last.map_or(Ok(None), Err)
                }),
            ));
        }
        self.eng.multi(&id(&m), items, None).await
    }

    /// TCP simultaneous open to the peer's public candidates: `low` primes with a low-TTL SYN
    /// first (`tcp-lowttl`), else plain (`tcp-simopen`).
    async fn tcp_simopen(self: &Arc<Self>, low: bool, window: Duration) {
        let m = if low { "tcp-lowttl" } else { "tcp-simopen" };
        let mut targets: Vec<SocketAddr> = Vec::new();
        for (a, t) in self.peer_cands("tcp") {
            if matches!(t.as_str(), "pp" | "upnp" | "natpmp" | "pcp" | "public") && a.is_ipv4() && !targets.contains(&a) {
                targets.push(a);
            }
        }
        if targets.is_empty() {
            self.eng.fail(&id(m), "peer has no public TCP candidates");
            return;
        }
        let futs = targets.into_iter().map(|to| {
            let me = self.clone();
            async move { me.simopen_loop(to, window, low).await }
        });
        futures_util::future::join_all(futs).await;
        self.eng.fail(&id(m), "no simultaneous open within window");
    }

    async fn simopen_loop(self: &Arc<Self>, to: SocketAddr, window: Duration, low: bool) {
        let end = tokio::time::Instant::now() + window;
        let m = if low { "tcp-lowttl" } else { "tcp-simopen" };
        while tokio::time::Instant::now() < end && !self.eng.cancel.is_cancelled() {
            let done = *self.simopen_done.lock().unwrap();
            if (low && done.1) || (!low && done.0) {
                return;
            }
            let _ = self.simopen_once(m, to, low).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn simopen_once(self: &Arc<Self>, m: &'static str, to: SocketAddr, low: bool) -> std::io::Result<()> {
        use socket2::{Domain, Protocol, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        s.set_reuse_address(true)?;
        s.bind(&SocketAddr::new(self.opts.diff_bind, self.opts.diff_ports.tcp).into())?;
        if low {
            s.set_ttl_v4(4)?;
        }
        s.set_nonblocking(true)?;
        let raw = socket2::SockRef::from(&s).try_clone()?;
        let sock = tokio::net::TcpSocket::from_std_stream(s.into());
        let fut = sock.connect(to);
        tokio::pin!(fut);
        if low {
            if let Ok(r) = tokio::time::timeout(Duration::from_millis(250), &mut fut).await {
                r?;
            }
            raw.set_ttl_v4(64)?;
        }
        let st = tokio::time::timeout(Duration::from_millis(if low { 3750 } else { 2500 }), fut)
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no simultaneous open"))??;
        let tx = LinkTx::Chan(spawn_lines(self.eng.clone(), Set::Diff, st, format!("{m} {to}")));
        if let Some(v) = self.eng.ping(Set::Diff, m, &tx, Duration::from_secs(6), Duration::from_secs(2)).await {
            self.eng.ok(&id(m), format!("{to} <- {v}"), None);
            self.eng.keep_link(&id(m), Link { tx, addr: to.to_string(), iface: None });
            let mut d = self.simopen_done.lock().unwrap();
            if low {
                d.1 = true;
            } else {
                d.0 = true;
            }
        }
        Ok(())
    }

    /// PC: punch from the QUIC socket until the phone's QUIC connection arrives.
    async fn quic_punch_pc(self: &Arc<Self>, window: Duration) {
        let Some(q) = &self.quic else { return self.eng.na(&id("quic-punch"), "no QUIC server") };
        let targets: Vec<SocketAddr> = self.peer_cands("quic").into_iter().map(|x| x.0).collect();
        let end = tokio::time::Instant::now() + window;
        while tokio::time::Instant::now() < end && !self.eng.cancel.is_cancelled() && self.eng.state(&id("quic-punch")).inbound.is_none() {
            for a in &targets {
                let _ = q.raw.send_to(b"P2P1|punch", a);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.eng.na(&id("quic-punch"), "the phone is the QUIC client (see the in column); the PC kept punching from its QUIC socket");
    }

    /// Phone: QUIC client to each of the PC's QUIC candidates.
    async fn quic_punch_phone(self: &Arc<Self>) {
        let Some(ep) = self.quic_client.clone() else { return self.eng.fail(&id("quic-punch"), "no QUIC socket") };
        let pin = self.peer()["cert"].as_str().unwrap_or("").to_string();
        let items = self
            .peer_cands("quic")
            .into_iter()
            .map(|(a, _)| {
                let me = self.clone();
                let ep = ep.clone();
                let pin = pin.clone();
                (
                    a.to_string(),
                    Box::pin(async move {
                        let (sl, _) = tokio::time::timeout(Duration::from_secs(8), crate::quic::connect(me.eng.clone(), Set::Diff, &ep, a, &pin))
                            .await
                            .map_err(|_| "QUIC handshake timed out".to_string())??;
                        let v = me.eng.ping(Set::Diff, "quic-punch", &sl.tx, Duration::from_secs(6), Duration::from_secs(1)).await;
                        if v.is_some() {
                            me.eng.keep_link(&id("quic-punch"), sl);
                        }
                        Ok(v)
                    }) as BoxFut<_>,
                )
            })
            .collect();
        self.eng.multi(&id("quic-punch"), items, None).await
    }

    async fn t_webrtc(self: &Arc<Self>, m: &'static str, wait: Duration) {
        if !crate::rtc::wait_session(&self.rtc, &self.eng.cancel).await {
            return self.eng.fail(&id(m), "no WebRTC session (no offer or answer)");
        }
        let end = tokio::time::Instant::now() + wait;
        let mut link = None;
        while tokio::time::Instant::now() < end && !self.eng.cancel.is_cancelled() {
            link = self.eng.link(&id(m));
            if link.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let Some(l) = link else {
            return self.eng.fail(&id(m), "data channel never opened (ICE failed: both NATs symmetric / UDP blocked; TURN would be needed)");
        };
        match self.eng.ping(Set::Diff, m, &l.tx, Duration::from_secs(10), Duration::from_millis(500)).await {
            None => self.eng.fail(&id(m), "open but no PONG"),
            Some(v) => {
                let pair = match self.rtc.lock().await.as_ref() {
                    Some(r) => r.pair().await,
                    None => String::new(),
                };
                if pair.contains("relay") {
                    self.eng.relay(&id(m), v);
                } else {
                    self.eng.ok(&id(m), format!("{v} [{pair}]"), None);
                }
            }
        }
    }

    /// Every outbound test of this set, one per method in registry order, through the PC's
    /// testing queue ([`Engine::queue`]). The phone punches for `window` from the run's start: a
    /// test that waited its turn punches for what is left of it, never less than [`MIN_PUNCH`].
    pub async fn run_out(self: &Arc<Self>, window: Duration) {
        let end = tokio::time::Instant::now() + window;
        let left = move || end.saturating_duration_since(tokio::time::Instant::now()).max(MIN_PUNCH);
        let udp: Vec<String> = self.peer_cands("udp").into_iter().map(|x| x.1).collect();
        let tcp: Vec<String> = self.peer_cands("tcp").into_iter().map(|x| x.1).collect();
        let pc = self.eng.role == Role::Pc;
        let mut futs: Vec<BoxFut<()>> = Vec::new();
        for info in crate::methods::METHODS.iter().filter(|x| x.set == Set::Diff) {
            let m = info.name;
            if !self.opts.wants(&id(m)) {
                continue;
            }
            let me = self.clone();
            let f: BoxFut<()> = match m {
                "udp-predict" => Box::pin(async move { me.udp_predict(left()).await }),
                "udp-birthday" => Box::pin(async move { me.udp_birthday(left()).await }),
                "tcp-simopen" => Box::pin(async move { me.tcp_simopen(false, left()).await }),
                "tcp-lowttl" => Box::pin(async move { me.tcp_simopen(true, left()).await }),
                "quic-punch" if pc => Box::pin(async move { me.quic_punch_pc(left()).await }),
                "quic-punch" => Box::pin(async move { me.quic_punch_phone().await }),
                "webrtc" | "webrtcu" => Box::pin(async move { me.t_webrtc(m, left()).await }),
                _ => match m.split_once('-') {
                    Some(("udp", typ)) if udp.iter().any(|t| t == typ) => Box::pin(async move { me.udp_punch(typ, left()).await }),
                    Some(("tcp", typ)) if tcp.iter().any(|t| t == typ) => Box::pin(async move { me.tcp_direct(typ).await }),
                    // the peer offered no candidate of this type: n/a below, no test to queue
                    _ => continue,
                },
            };
            futs.push(self.eng.queue(id(m), f));
        }
        futures_util::future::join_all(futs).await;
        for info in crate::methods::METHODS.iter().filter(|x| x.set == Set::Diff) {
            if self.opts.wants(&id(info.name)) {
                let why = if self.eng.role == Role::Pc && info.initiator == Initiator::Phone {
                    "the phone is the client for this one; see the in column"
                } else {
                    "peer offered no candidate of this type"
                };
                self.eng.na(&id(info.name), why);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_round_trip() {
        let tx = [7u8; 12];
        let r = stun_response(&tx, "203.0.113.5:40000".parse().unwrap());
        assert!(crate::quic::is_stun(&r));
        assert_eq!(stun_parse(&r), Some((tx, Some("203.0.113.5:40000".parse().unwrap()))));
        assert!(stun_parse(&stun_request(&tx)).is_none());
    }

    #[test]
    fn pcp_and_natpmp_layout() {
        let req = pcp_map_request(true, 47101, "192.168.1.20".parse().unwrap(), &[1u8; 12]);
        assert_eq!(req.len(), 60);
        assert_eq!((req[0], req[1]), (2, 1));
        assert_eq!(&req[18..24], &[0xff, 0xff, 192, 168, 1, 20]);
        assert_eq!(req[36], 17);
        assert_eq!(u16::from_be_bytes([req[40], req[41]]), 47101);
        assert_eq!(u16::from_be_bytes([req[42], req[43]]), 47101);
        assert_eq!(natpmp_map_request(false, 47102, 3600).len(), 12);
    }

    #[test]
    fn urls() {
        assert_eq!(url_join("http://192.168.1.1:5000/rootDesc.xml", "/ctl/IPConn"), "http://192.168.1.1:5000/ctl/IPConn");
        assert_eq!(url_join("http://192.168.1.1:5000/a/b.xml", "c"), "http://192.168.1.1:5000/a/c");
        assert_eq!(split_url("http://10.0.0.1/x"), Some(("10.0.0.1".into(), 80, "/x".into())));
        assert_eq!(xml_tag("<a><NewExternalIPAddress> 1.2.3.4 </NewExternalIPAddress>", "NewExternalIPAddress"), Some("1.2.3.4"));
    }
}
