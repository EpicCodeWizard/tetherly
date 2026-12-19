//! The three transports. Each gives the session a carrier and, where it can, extra streams, and a
//! token that is cancelled by its own up/down event. None of them knows about features.

use crate::wire::{self, DATA_PORT};
use crate::BoxFut;
use linkprobe::methods::{MethodId, Set};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}
/// One reliable ordered duplex byte stream.
pub type Carrier = Box<dyn AsyncStream>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Wired,
    Wifi,
    Bluetooth,
}

impl Kind {
    pub fn class(self) -> Class {
        match self {
            Kind::Bluetooth => Class::Low,
            _ => Class::High,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Wired => "wired",
            Kind::Wifi => "wifi",
            Kind::Bluetooth => "bluetooth",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    High,
    Low,
}

/// Which transport: the kind, plus the probe method for wifi (several wifi transports can be up).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TransportId {
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl TransportId {
    pub fn of(kind: Kind) -> TransportId {
        TransportId { kind, name: String::new() }
    }
}

impl std::fmt::Display for TransportId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.name.is_empty() {
            f.write_str(self.kind.as_str())
        } else {
            write!(f, "{}:{}", self.kind.as_str(), self.name)
        }
    }
}

pub trait Transport: Send + Sync {
    fn id(&self) -> TransportId;
    fn kind(&self) -> Kind {
        self.id().kind
    }
    fn class(&self) -> Class {
        self.kind().class()
    }
    /// The preamble token: zeros on wired and Bluetooth, the profile's PC token hash on wifi.
    fn token(&self) -> [u8; 32] {
        [0; 32]
    }
    fn max_frame(&self) -> usize {
        match self.class() {
            Class::High => wire::MAX_FRAME_HIGH,
            Class::Low => wire::MAX_FRAME_LOW,
        }
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>>;
    fn supports_streams(&self) -> bool;
    fn open_stream(&self) -> BoxFut<io::Result<Carrier>> {
        Box::pin(async { Err(io::Error::new(io::ErrorKind::Unsupported, "this transport has one carrier only")) })
    }
    /// Cancelled by the transport's own down event (cable out, BLE link lost, address gone).
    fn gone(&self) -> CancellationToken;
    /// A new transport to the same place, for the repair of a dropped one (None: not repairable).
    fn fresh(&self) -> Option<Arc<dyn Transport>> {
        None
    }
    /// The PC address it is bound to (wifi), so it goes at once when the PC loses that address.
    fn local_ip(&self) -> Option<IpAddr> {
        None
    }
    /// The phone address it dials (wifi), so an address with no route is skipped until the
    /// network changes.
    fn remote(&self) -> Option<SocketAddr> {
        None
    }
}

// ---------------------------------------------------------------------- wired

use crate::transport_usbmux as usbmux_client;

/// usbmux to the phone's port 47140. Each stream is its own usbmux connection.
pub struct Wired {
    pub device_id: i64,
    gone: CancellationToken,
}

impl Wired {
    /// The first phone on USB.
    pub async fn find() -> io::Result<Wired> {
        let devs = usbmux_client().list_devices().await.map_err(|e| io::Error::other(format!("usbmux: {e}")))?;
        let d = devs.iter().find(|d| d.is_usb()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no iPhone on the cable"))?;
        Ok(Wired { device_id: d.device_id, gone: CancellationToken::new() })
    }

    /// A phone usbmux just reported attached.
    pub fn on(device_id: i64) -> Wired {
        Wired { device_id, gone: CancellationToken::new() }
    }

    async fn connect(device_id: i64) -> io::Result<Carrier> {
        match usbmux_client().connect(device_id, DATA_PORT).await {
            Ok((0, Some(s))) => Ok(Box::new(s)),
            // usbmuxd results: 2 BADDEV (the device id is gone: re-plugged or its driver
            // changed), 3 CONNREFUSED (nothing listens on the phone's port)
            Ok((2, _)) => Err(io::Error::new(io::ErrorKind::NotFound, "the iPhone left usbmux (usbmux result 2): it was re-plugged or its driver changed")),
            Ok((3, _)) => Err(io::Error::new(io::ErrorKind::ConnectionRefused, "Tetherly is not listening on the cable (usbmux result 3): open it on the iPhone")),
            Ok((n, _)) => Err(io::Error::new(io::ErrorKind::ConnectionRefused, format!("usbmux refused the connection (result {n})"))),
            Err(e) => Err(io::Error::other(format!("usbmux: {e}"))),
        }
    }
}

impl Transport for Wired {
    fn id(&self) -> TransportId {
        TransportId::of(Kind::Wired)
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>> {
        Box::pin(Self::connect(self.device_id))
    }
    fn supports_streams(&self) -> bool {
        true
    }
    fn open_stream(&self) -> BoxFut<io::Result<Carrier>> {
        Box::pin(Self::connect(self.device_id))
    }
    fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }
    fn fresh(&self) -> Option<Arc<dyn Transport>> {
        // detached: usbmux no longer has the device, nothing to repair
        (!self.gone.is_cancelled()).then(|| Arc::new(Wired::on(self.device_id)) as Arc<dyn Transport>)
    }
}

// ---------------------------------------------------------------------- wifi

/// One wireless way to the phone's data port, taken from a probe method that worked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WifiTarget {
    pub method: MethodId,
    /// The phone's address the probe reached, with the data port.
    pub addr: SocketAddr,
    pub local_ip: Option<IpAddr>,
    pub if_index: Option<u32>,
    /// Goodput the probe measured for the method (slower direction), Mbit/s.
    #[serde(default)]
    pub probe_mbps: Option<f64>,
}

/// How a probe method can carry the data stream with the PC dialing. Only methods where the PC
/// reached the phone at an address that is the phone's own (no router mapping of the probe's
/// port, no hole punch) qualify: the phone's data port sits on that same address.
pub fn carriage(m: &MethodId) -> Option<&'static str> {
    match (m.set, m.name.as_str()) {
        (Set::Same, "tcp" | "tcp6" | "tcp6ll" | "bonjour" | "mdnsname" | "ssdp" | "wsd" | "http" | "ws") => Some("tcp"),
        (Set::Diff, "tcp-host" | "tcp-ipv6" | "tcp-overlay" | "tcp-teredo") => Some("tcp"),
        _ => None,
    }
}

pub struct Wifi {
    pub target: WifiTarget,
    token: [u8; 32],
    gone: CancellationToken,
}

impl Wifi {
    pub fn new(target: WifiTarget, pc_token: &str) -> Wifi {
        Wifi { target, token: token_of(pc_token), gone: CancellationToken::new() }
    }

    async fn connect(t: WifiTarget) -> io::Result<Carrier> {
        let pin = t.if_index.filter(|_| t.local_ip.is_some_and(|l| !l.is_loopback()));
        // a link-local IPv6 address needs the PC's interface: without a scope the connect fails
        // at once, so each interface with a link-local address of its own is tried
        let scopes = link_local_scopes(&t);
        if !scopes.is_empty() {
            let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no interface with a link-local IPv6 address");
            for (scope, _) in scopes {
                let mut a = t.addr;
                if let SocketAddr::V6(v6) = &mut a {
                    v6.set_scope_id(scope);
                }
                match linkprobe::net::connect_bound(a, None, Some(scope), Duration::from_secs(3)).await {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        return Ok(Box::new(s));
                    }
                    Err(e) => last = io::Error::new(e.kind(), format!("{a}: {e}")),
                }
            }
            return Err(last);
        }
        let s = linkprobe::net::connect_bound(t.addr, t.local_ip, pin, Duration::from_secs(4)).await.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", t.addr)))?;
        let _ = s.set_nodelay(true);
        Ok(Box::new(s))
    }
}

/// For a link-local IPv6 target with no interface of its own (scope 0 and no saved interface): the
/// PC's interfaces that have a link-local IPv6 address, Wi-Fi first, with that address.
fn link_local_scopes(t: &WifiTarget) -> Vec<(u32, IpAddr)> {
    let SocketAddr::V6(v6) = t.addr else { return vec![] };
    if (v6.ip().segments()[0] & 0xffc0) != 0xfe80 || v6.scope_id() != 0 || t.if_index.is_some() {
        return vec![];
    }
    let mut v: Vec<(bool, u32, IpAddr)> = linkprobe::netinfo::adapters()
        .into_iter()
        .filter(|a| matches!(a.ip, IpAddr::V6(ip) if (ip.segments()[0] & 0xffc0) == 0xfe80))
        .map(|a| (!a.ieee80211, a.index, a.ip))
        .collect();
    v.sort();
    v.dedup_by_key(|x| x.1);
    v.into_iter().map(|(_, i, ip)| (i, ip)).collect()
}

/// The preamble token: SHA-256 of the profile's PC token text.
pub fn token_of(pc_token: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(pc_token.as_bytes()).into()
}

impl Transport for Wifi {
    fn id(&self) -> TransportId {
        TransportId { kind: Kind::Wifi, name: self.target.method.to_string() }
    }
    fn token(&self) -> [u8; 32] {
        self.token
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>> {
        Box::pin(Self::connect(self.target.clone()))
    }
    fn supports_streams(&self) -> bool {
        true
    }
    fn open_stream(&self) -> BoxFut<io::Result<Carrier>> {
        Box::pin(Self::connect(self.target.clone()))
    }
    fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }
    fn fresh(&self) -> Option<Arc<dyn Transport>> {
        Some(Arc::new(Wifi { target: self.target.clone(), token: self.token, gone: CancellationToken::new() }))
    }
    fn local_ip(&self) -> Option<IpAddr> {
        self.target.local_ip
    }
    fn remote(&self) -> Option<SocketAddr> {
        Some(self.target.addr)
    }
}

// ---------------------------------------------------------------------- bluetooth

/// The data pair of the PC's link service (`8B1F5A33`/`8B1F5A34`, the phone app connects to the
/// PC). One carrier per phone open, no extra streams: the raw byte stream is cut into chunks of ATT MTU - 3, one write or notification each.
pub struct Bluetooth {
    name_hint: String,
    gone: CancellationToken,
    taken: Mutex<bool>,
}

impl Bluetooth {
    pub fn new(name_hint: &str) -> Bluetooth {
        Bluetooth { name_hint: name_hint.into(), gone: CancellationToken::new(), taken: Mutex::new(false) }
    }

    async fn connect(hint: String, gone: CancellationToken) -> io::Result<Carrier> {
        // never pairs: the phone connects to the PC on setup's bond
        let notes: bluetooth::bond::Notes = Arc::new(|n| crate::link::Link::global().pairing_note(n));
        let (central, rx) = tokio::task::spawn_blocking(move || bluetooth::datalink::connect(&hint, Duration::from_secs(8), &notes))
            .await
            .map_err(io::Error::other)?
            .map_err(|e| io::Error::new(io::ErrorKind::NotConnected, e))?;
        let g = gone.clone();
        let _ = central.on_disconnect(move || g.cancel());
        let chunk = central.mtu().max(23) - 3;
        let central = Arc::new(central);
        // a few chunks of buffer only: what sits here is ahead of every ping (see `ble_window`)
        let (app, mine) = tokio::io::duplex(ble_window(chunk));
        let (mut rd, mut wr) = tokio::io::split(mine);
        // notifications: a blocking receiver that ends when the Central is dropped
        let (ntx, mut nrx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("datalink-ble-rx".into())
            .spawn(move || {
                while let Ok(c) = rx.recv() {
                    if ntx.send(c).is_err() {
                        break;
                    }
                }
            })
            .map_err(io::Error::other)?;
        let g = gone.clone();
        tokio::spawn(async move {
            while let Some(c) = nrx.recv().await {
                if wr.write_all(&c).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
            g.cancel();
        });
        // writes with response, one at a time, on a thread of their own (WinRT joins block)
        let (wtx, mut wrx) = tokio::sync::mpsc::channel::<Vec<u8>>(2);
        let g = gone.clone();
        std::thread::Builder::new()
            .name("datalink-ble-tx".into())
            .spawn(move || {
                while let Some(c) = wrx.blocking_recv() {
                    if central.write(&c).is_err() {
                        break;
                    }
                }
                g.cancel();
                drop(central);
            })
            .map_err(io::Error::other)?;
        tokio::spawn(async move {
            let mut buf = vec![0u8; chunk];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if wtx.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Box::new(app))
    }
}

/// The Bluetooth carrier's buffer: four chunks (at least 1 KB). At about 15 KB/s every byte
/// buffered below the session's scheduler delays a ping, so this stays well under a second.
pub fn ble_window(chunk: usize) -> usize {
    (chunk * 4).max(1024)
}

impl Transport for Bluetooth {
    fn id(&self) -> TransportId {
        TransportId::of(Kind::Bluetooth)
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>> {
        // one subscription is one connection on the phone: a second carrier would replace the first
        let first = !std::mem::replace(&mut *self.taken.lock().unwrap_or_else(|e| e.into_inner()), true);
        let (hint, gone) = (self.name_hint.clone(), self.gone.clone());
        Box::pin(async move {
            if !first {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the Bluetooth carrier is already open"));
            }
            Self::connect(hint, gone).await
        })
    }
    fn supports_streams(&self) -> bool {
        false
    }
    fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }
    fn fresh(&self) -> Option<Arc<dyn Transport>> {
        Some(Arc::new(Bluetooth::new(&self.name_hint)))
    }
}
