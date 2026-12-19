//! The usbmux client on tokio (clipboard, phone status): the same frames and requests as the
//! blocking client, plus the device watcher.

use super::{Ident, KeyOrder, encode_frame, parse_device};
use crate::plist::{self, Layout, Node};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub use super::{HEADER_SIZE, wire_port as swap_port};

/// Largest body the async readers take.
pub const MAX_BODY: usize = 1024 * 1024;

/// csmuxd's endpoint ([`super::endpoint`]).
pub fn default_endpoint() -> SocketAddr {
    super::endpoint()
}

/// Accepts `host:port`.
pub fn check_addr(s: &str) -> Result<String, String> {
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => Ok(s.to_owned()),
        _ => Err(format!("expected host:port, got \"{s}\"")),
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// TCP_NODELAY; the error names the address.
pub async fn connect_tcp(addr: &str) -> io::Result<TcpStream> {
    let s = TcpStream::connect(addr).await.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("cannot reach Apple Mobile Device Service at {addr} ({e})"),
        )
    })?;
    s.set_nodelay(true)?;
    Ok(s)
}

pub async fn send<S: AsyncWrite + Unpin>(s: &mut S, body: &[u8], tag: u32) -> io::Result<()> {
    s.write_all(&encode_frame(body, tag)).await?;
    s.flush().await
}

/// One frame's body and tag; None on a clean close before the header.
pub async fn read_frame<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Option<(Vec<u8>, u32)>> {
    let mut h = [0u8; HEADER_SIZE];
    let mut got = 0;
    while got < HEADER_SIZE {
        let n = s.read(&mut h[got..]).await?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got == 0 {
        return Ok(None);
    }
    if got < HEADER_SIZE {
        return Err(bad("usbmux header truncated"));
    }
    let len = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
    let ty = u32::from_le_bytes(h[8..12].try_into().unwrap());
    let tag = u32::from_le_bytes(h[12..16].try_into().unwrap());
    if len < HEADER_SIZE || len - HEADER_SIZE > MAX_BODY {
        return Err(bad("usbmux message length out of range"));
    }
    if ty != 8 {
        return Err(bad("usbmux message is not a plist"));
    }
    let mut body = vec![0u8; len - HEADER_SIZE];
    s.read_exact(&mut body)
        .await
        .map_err(|_| bad("usbmux body truncated"))?;
    Ok(Some((body, tag)))
}

/// XML or binary; the root must be a dict.
pub fn parse_reply(body: &[u8]) -> io::Result<Node> {
    match plist::parse_any(body) {
        Some(n @ Node::Dict(_)) => Ok(n),
        Some(_) => Err(bad("usbmux body is not a dict")),
        None => Err(bad("usbmux body is not a valid plist")),
    }
}

/// One message; None on a clean close.
pub async fn read_message<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Option<(Node, u32)>> {
    match read_frame(s).await? {
        Some((body, tag)) => Ok(Some((parse_reply(&body)?, tag))),
        None => Ok(None),
    }
}

/// Sends `body` and reads the reply.
pub async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, body: &[u8], tag: u32) -> io::Result<Node> {
    send(s, body, tag).await?;
    read_message(s)
        .await?
        .map(|m| m.0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "usbmux closed the connection"))
}

/// A frame of `kv` in `layout`, as test fakes and the daemon side write them.
pub fn encode_message(kv: Vec<(String, Node)>, tag: u32, layout: Layout) -> Vec<u8> {
    encode_frame(plist::to_xml(&Node::Dict(kv), layout).as_bytes(), tag)
}

pub fn get_int(d: &Node, key: &str) -> Option<i64> {
    match d.get(key)? {
        Node::Int(i) => Some(*i),
        _ => None,
    }
}

pub fn get_string<'a>(d: &'a Node, key: &str) -> Option<&'a str> {
    d.get_string(key)
}

pub struct UsbDevice {
    pub id: i64,
    pub serial: Option<String>,
}

/// The first device attached over USB (Wi-Fi sync entries are skipped).
pub fn first_usb_device(reply: &Node) -> Option<UsbDevice> {
    let list = reply.get("DeviceList")?.as_array()?;
    list.iter().find_map(|dev| {
        let props = dev.get("Properties");
        if props.and_then(|p| p.get_string("ConnectionType")) != Some("USB") {
            return None;
        }
        Some(UsbDevice {
            id: get_int(dev, "DeviceID")?,
            serial: props.and_then(|p| p.get_string("SerialNumber")).map(str::to_owned),
        })
    })
}

/// Every listed device as (DeviceID, ConnectionType, SerialNumber).
pub fn devices(reply: &Node) -> Vec<(i64, String, String)> {
    let Some(list) = reply.get("DeviceList").and_then(Node::as_array) else {
        return vec![];
    };
    list.iter()
        .filter_map(|dev| {
            let props = dev.get("Properties");
            let s = |k| props.and_then(|p| p.get_string(k)).unwrap_or("").to_owned();
            Some((get_int(dev, "DeviceID")?, s("ConnectionType"), s("SerialNumber")))
        })
        .collect()
}

/// One ListDevices exchange.
pub async fn list_devices(addr: &str, ident: &Ident) -> io::Result<Node> {
    let mut c = connect_tcp(addr).await?;
    exchange(&mut c, ident.request_with("ListDevices", &[]).as_bytes(), 1).await
}

pub enum Connect {
    Open(TcpStream),
    NoDevice,
    /// usbmux answered with a non-zero Number (2: nothing listening on that port).
    Refused {
        device: i64,
        number: Option<i64>,
    },
}

/// ListDevices (tag 1), then Connect (tag 2) on a second socket, to the first USB device.
pub async fn link_connect(addr: &str, ident: &Ident, port: u16) -> io::Result<Connect> {
    let device = first_usb_device(&list_devices(addr, ident).await?);
    let Some(device) = device else {
        return Ok(Connect::NoDevice);
    };
    let mut c = connect_tcp(addr).await?;
    let msg = ident.request_with(
        "Connect",
        &[
            ("DeviceID", Node::Int(device.id)),
            ("PortNumber", Node::Int(swap_port(port) as i64)),
        ],
    );
    let reply = exchange(&mut c, msg.as_bytes(), 2).await?;
    match get_int(&reply, "Number") {
        Some(0) => Ok(Connect::Open(c)),
        number => Ok(Connect::Refused {
            device: device.id,
            number,
        }),
    }
}

/// The client's own error; the clipboard turns it into its error with the same variant and text.
#[derive(Debug)]
pub enum UsbmuxError {
    Timeout(String),
    Io(io::Error),
    Other(String),
}

impl std::fmt::Display for UsbmuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Io(e) => write!(f, "io: {:?}", e.kind()),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for UsbmuxError {}

impl From<io::Error> for UsbmuxError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::TimedOut => Self::Timeout(e.to_string()),
            // protocol errors carry their own text
            io::ErrorKind::InvalidData => Self::Other(e.to_string()),
            _ => Self::Io(e),
        }
    }
}

pub type UsbmuxResult<T> = Result<T, UsbmuxError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbmuxDevice {
    pub device_id: i64,
    pub connection_type: String,
}

impl UsbmuxDevice {
    pub fn is_usb(&self) -> bool {
        self.connection_type == "USB"
    }
}

pub enum UsbmuxEvent {
    Attached(UsbmuxDevice),
    Detached(i64),
}

fn usbmux_device(d: &Node) -> Option<UsbmuxDevice> {
    let id = get_int(d, "DeviceID")?;
    let connection_type = parse_device(d).map(|x| x.connection_type).unwrap_or_default();
    Some(UsbmuxDevice {
        device_id: id,
        connection_type,
    })
}

/// A request/reply client with a per-request reply timeout.
pub struct UsbmuxClient {
    pub endpoint: SocketAddr,
    pub ident: Ident,
    tag: AtomicU32,
    pub reply_timeout: Duration,
}

impl UsbmuxClient {
    pub fn new(endpoint: Option<SocketAddr>, ident: Ident, reply_timeout: Duration) -> Self {
        Self {
            endpoint: endpoint.unwrap_or_else(default_endpoint),
            ident,
            tag: AtomicU32::new(0),
            reply_timeout,
        }
    }

    async fn open(&self) -> UsbmuxResult<TcpStream> {
        let s = TcpStream::connect(self.endpoint).await?;
        let _ = s.set_nodelay(true);
        Ok(s)
    }

    async fn request(&self, s: &mut TcpStream, req: Node) -> UsbmuxResult<Node> {
        let tag = self.tag.fetch_add(1, Ordering::SeqCst) + 1;
        let body = plist::to_xml(&req, self.ident.layout);
        let fut = async {
            s.write_all(&encode_frame(body.as_bytes(), tag)).await?;
            s.flush().await?;
            read_message(s)
                .await?
                .map(|m| m.0)
                .ok_or_else(|| UsbmuxError::Other("usbmux closed the connection".into()))
        };
        tokio::time::timeout(self.reply_timeout, fut)
            .await
            .map_err(|_| UsbmuxError::Timeout("usbmux did not reply in time".into()))?
    }

    pub async fn list_devices(&self) -> UsbmuxResult<Vec<UsbmuxDevice>> {
        let mut s = self.open().await?;
        let reply = self.request(&mut s, self.ident.request_node("ListDevices", &[])).await?;
        Ok(reply
            .get("DeviceList")
            .and_then(Node::as_array)
            .unwrap_or_default()
            .iter()
            .filter(|d| matches!(d, Node::Dict(_)))
            .filter_map(usbmux_device)
            .collect())
    }

    pub async fn listen(&self) -> UsbmuxResult<TcpStream> {
        let mut s = self.open().await?;
        let reply = self.request(&mut s, self.ident.request_node("Listen", &[])).await?;
        if get_string(&reply, "MessageType") != Some("Result") || get_int(&reply, "Number") != Some(0) {
            return Err(UsbmuxError::Other("usbmux refused Listen".into()));
        }
        Ok(s)
    }

    pub async fn next_event(s: &mut TcpStream) -> UsbmuxResult<Option<UsbmuxEvent>> {
        loop {
            let Some((m, _)) = read_message(s).await? else {
                return Ok(None);
            };
            match get_string(&m, "MessageType") {
                Some("Attached") => {
                    if let Some(d) = usbmux_device(&m) {
                        return Ok(Some(UsbmuxEvent::Attached(d)));
                    }
                }
                Some("Detached") => {
                    if let Some(id) = get_int(&m, "DeviceID") {
                        return Ok(Some(UsbmuxEvent::Detached(id)));
                    }
                }
                _ => {}
            }
        }
    }

    /// Ok((0, Some(stream))) is the raw pipe; 2 or 3 is a cheap refusal.
    pub async fn connect(&self, device_id: i64, port: u16) -> UsbmuxResult<(i64, Option<TcpStream>)> {
        let mut s = self.open().await?;
        let req = self.ident.request_node(
            "Connect",
            &[
                ("DeviceID", Node::Int(device_id)),
                ("PortNumber", Node::Int(swap_port(port) as i64)),
            ],
        );
        let reply = self.request(&mut s, req).await?;
        let n = get_int(&reply, "Number")
            .ok_or_else(|| UsbmuxError::Other("usbmux Connect reply without Number".into()))?;
        if n == 0 { Ok((0, Some(s))) } else { Ok((n, None)) }
    }
}

/// USB devices attached right now, kept current by a Listen session that restarts.
pub struct DeviceWatcher {
    attached: Mutex<Vec<i64>>,
    changed: watch::Sender<u64>,
    pub listen_count: AtomicU32,
}

impl DeviceWatcher {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            attached: Mutex::new(Vec::new()),
            changed: watch::channel(0).0,
            listen_count: AtomicU32::new(0),
        })
    }

    pub fn attached(&self) -> Vec<i64> {
        self.attached.lock().unwrap().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn signal(&self) {
        self.changed.send_modify(|v| *v += 1);
    }

    pub async fn run(self: Arc<Self>, client: Arc<UsbmuxClient>, retry: Duration, ct: CancellationToken) {
        while !ct.is_cancelled() {
            self.listen_count.fetch_add(1, Ordering::SeqCst);
            let session = async {
                let mut s = client.listen().await?;
                while let Some(e) = UsbmuxClient::next_event(&mut s).await? {
                    self.apply(e);
                }
                Ok::<(), UsbmuxError>(())
            };
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = session => {}
            }
            // service gone or restarted: Listen reports the current devices again
            self.attached.lock().unwrap().clear();
            self.signal();
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = tokio::time::sleep(retry) => {}
            }
        }
        self.attached.lock().unwrap().clear();
        self.signal();
    }

    fn apply(&self, e: UsbmuxEvent) {
        let changed = {
            let mut a = self.attached.lock().unwrap();
            match e {
                UsbmuxEvent::Attached(d) => {
                    let c = d.is_usb() && !a.contains(&d.device_id);
                    if c {
                        a.push(d.device_id);
                    }
                    c
                }
                UsbmuxEvent::Detached(id) => {
                    let before = a.len();
                    a.retain(|&x| x != id);
                    a.len() != before
                }
            }
        };
        if changed {
            self.signal();
        }
    }
}

/// Requests in the order of the old ClipBridge/statusmirror clients.
pub const fn ident(name: &'static str, order: KeyOrder, layout: Layout) -> Ident {
    Ident {
        prog_name: name,
        client_version: name,
        order,
        lib_version: None,
        layout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: Ident = ident("ClipBridge", KeyOrder::TypeFirst, Layout::Lines);

    #[test]
    fn list_devices_request_layout() {
        let body = plist::to_xml(&CLIP.request_node("ListDevices", &[]), CLIP.layout);
        let b = encode_frame(body.as_bytes(), 1);
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()) as usize, b.len());
        let body = std::str::from_utf8(&b[16..]).unwrap();
        assert!(body.contains("<key>MessageType</key>\n<string>ListDevices</string>\n"));
        let d = parse_reply(&b[16..]).unwrap();
        assert_eq!(get_string(&d, "ProgName"), Some("ClipBridge"));
        assert_eq!(swap_port(47431), 0x47B9);
    }

    const DEVICES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>DeviceList</key>
	<array>
		<dict>
			<key>DeviceID</key><integer>7</integer>
			<key>Properties</key>
			<dict><key>ConnectionType</key><string>Network</string><key>SerialNumber</key><string>00008110-WIFI</string></dict>
		</dict>
		<dict>
			<key>DeviceID</key><integer>3</integer>
			<key>Properties</key>
			<dict><key>ConnectionType</key><string>USB</string><key>SerialNumber</key><string>00008110-USB</string></dict>
		</dict>
	</array>
</dict>
</plist>
"#;

    #[test]
    fn picks_first_usb_device() {
        let v = parse_reply(DEVICES.as_bytes()).unwrap();
        let d = first_usb_device(&v).unwrap();
        assert_eq!(d.id, 3);
        assert_eq!(d.serial.as_deref(), Some("00008110-USB"));
        assert_eq!(devices(&v).len(), 2);
        let v = parse_reply(DEVICES.replace("<string>USB</string>", "<string>Network</string>").as_bytes()).unwrap();
        assert!(first_usb_device(&v).is_none());
        let empty = parse_reply(b"<plist version=\"1.0\"><dict><key>DeviceList</key><array/></dict></plist>").unwrap();
        assert!(first_usb_device(&empty).is_none());
    }

    #[test]
    fn addr_check() {
        assert!(check_addr("127.0.0.1:27015").is_ok());
        assert!(check_addr("localhost").is_err());
        assert!(check_addr(":5").is_err());
        assert!(check_addr("h:99999").is_err());
    }

    #[tokio::test]
    async fn frames_round_trip_and_reject_bad_lengths() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        send(&mut a, CLIP.request_with("Listen", &[]).as_bytes(), 9).await.unwrap();
        let (m, tag) = read_message(&mut b).await.unwrap().unwrap();
        assert_eq!((get_string(&m, "MessageType"), tag), (Some("Listen"), 9));
        let mut h = super::super::encode_header((MAX_BODY + 1) as u32, 1).to_vec();
        h.extend_from_slice(b"x");
        a.write_all(&h).await.unwrap();
        assert!(read_message(&mut b).await.is_err());
        let (a, mut b) = tokio::io::duplex(64);
        drop(a);
        assert!(read_message(&mut b).await.unwrap().is_none());
    }
}
