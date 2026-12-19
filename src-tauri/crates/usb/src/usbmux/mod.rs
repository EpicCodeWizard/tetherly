//! usbmux client on 127.0.0.1, never another host. Which daemon answers is the PC's driver
//! mode ([`Mode`], one value for the process, [`port`]): Apple's service (Apple Mobile Device
//! Service / AppleMobileDeviceProcess on 127.0.0.1:27015, the default) with the phone on Apple's
//! driver, or csmuxd on 127.0.0.1:27016 when the owner chose Tetherly's own driver for this PC.
//! The phone's actual driver wins over the mode ([`set_route`]): on libusb0 csmuxd serves it, on
//! Apple's driver Apple's usbmux does.
//! A 16-byte little-endian header {length, version 1, message 8 (plist), tag}, then an XML plist;
//! after a successful Connect the socket is a raw byte pipe to the phone's port.
//!
//! Every feature uses this one client. What differed between them (names in the requests, key
//! order, plist layout, the port, timeouts, frame limits, wording of their errors) is a [`Client`]
//! value each feature defines once; the bytes each one sends are unchanged.

pub mod aio;

use crate::plist::{self, Layout, Node};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU8, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

pub const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// csmuxd's usbmux port on 127.0.0.1. Its own port, so it runs beside Apple's service (which
/// keeps 27015) without touching it. Connect through [`port`] or [`endpoint`].
pub const CSMUXD_PORT: u16 = 27016;
/// Apple's usbmux (Apple Mobile Device Service, or AppleMobileDeviceProcess of the Apple Devices
/// app) on 127.0.0.1.
pub const APPLE_PORT: u16 = 27015;
pub const HEADER_SIZE: usize = 16;

pub const RESULT_OK: i64 = 0;
pub const RESULT_BAD_COMMAND: i64 = 1;
pub const RESULT_BAD_DEVICE: i64 = 2;
pub const RESULT_CONN_REFUSED: i64 = 3;
pub const RESULT_BAD_VERSION: i64 = 6;

static TAG: AtomicU32 = AtomicU32::new(1);

/// Who serves usbmux for the phone on this PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The phone stays on Apple's driver; Apple's service serves usbmux (the default).
    Apple,
    /// The owner chose Tetherly's own driver ("Continue Anyways"): the phone on libusb0, csmuxd
    /// serves usbmux.
    Csmuxd,
}

/// The port that serves usbmux in `mode`.
pub const fn port_for(mode: Mode) -> u16 {
    match mode {
        Mode::Apple => APPLE_PORT,
        Mode::Csmuxd => CSMUXD_PORT,
    }
}

const MODE_UNSET: u8 = 0;
const MODE_APPLE: u8 = 1;
const MODE_CSMUXD: u8 = 2;
/// The one source of truth for the process; loaded from [`mode_file`] at first use.
static MODE: AtomicU8 = AtomicU8::new(MODE_UNSET);
/// The file's content for [`Mode::Csmuxd`]; anything else (or no file) is [`Mode::Apple`].
const OWN_DRIVER: &str = "own-driver";

/// `%LOCALAPPDATA%\Tetherly\usb-driver.txt`: the owner's choice for this PC.
pub fn mode_file() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("Tetherly").join("usb-driver.txt"))
}

fn parse_mode(text: &str) -> Mode {
    if text.trim() == OWN_DRIVER { Mode::Csmuxd } else { Mode::Apple }
}

/// The driver mode of this PC.
pub fn mode() -> Mode {
    match MODE.load(Ordering::SeqCst) {
        MODE_APPLE => Mode::Apple,
        MODE_CSMUXD => Mode::Csmuxd,
        _ => {
            let m = mode_file().and_then(|p| std::fs::read_to_string(p).ok()).map_or(Mode::Apple, |t| parse_mode(&t));
            let _ = MODE.compare_exchange(MODE_UNSET, mode_code(m), Ordering::SeqCst, Ordering::SeqCst);
            m
        }
    }
}

fn mode_code(m: Mode) -> u8 {
    match m {
        Mode::Apple => MODE_APPLE,
        Mode::Csmuxd => MODE_CSMUXD,
    }
}

/// Sets the mode for the process and, with `persist`, remembers it for this PC.
pub fn set_mode(m: Mode, persist: bool) -> Result<(), String> {
    if persist {
        let p = mode_file().ok_or("LOCALAPPDATA is not set")?;
        match m {
            Mode::Csmuxd => {
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
                }
                std::fs::write(&p, OWN_DRIVER).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            Mode::Apple => match std::fs::remove_file(&p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", p.display())),
                _ => {}
            },
        }
    }
    MODE.store(mode_code(m), Ordering::SeqCst);
    Ok(())
}

/// The driver the phone is on right now, when known: it decides who serves usbmux over
/// [`mode`]. On libusb0 only csmuxd sees the phone (Continue Anyways, a screen mirror session, a
/// phone left there); on Apple's driver only Apple's usbmux does, whatever the mode says. 0: no
/// phone seen, [`mode`] decides.
static ROUTE: AtomicU8 = AtomicU8::new(MODE_UNSET);

/// Routes every client to the daemon that serves the phone's driver now (`Some(Csmuxd)` on
/// libusb0, `Some(Apple)` on Apple's driver), or back to [`mode`] (`None`: no phone). True when
/// the port changed (Listen sessions on the old port are stale).
pub fn set_route(m: Option<Mode>) -> bool {
    let before = port();
    ROUTE.store(m.map_or(MODE_UNSET, mode_code), Ordering::SeqCst);
    port() != before
}

/// The route [`set_route`] set, if any.
pub fn route() -> Option<Mode> {
    match ROUTE.load(Ordering::SeqCst) {
        MODE_APPLE => Some(Mode::Apple),
        MODE_CSMUXD => Some(Mode::Csmuxd),
        _ => None,
    }
}

/// Who serves usbmux now: the phone's driver ([`set_route`]), else [`mode`].
pub fn serving() -> Mode {
    route().unwrap_or_else(mode)
}

/// The usbmux port every Tetherly client connects to, from [`serving`].
pub fn port() -> u16 {
    port_for(serving())
}

/// 127.0.0.1:[`port`].
pub fn endpoint() -> std::net::SocketAddr {
    std::net::SocketAddr::from((LOOPBACK, port()))
}

/// 127.0.0.1:[`APPLE_PORT`], whatever [`port`] says: Apple's usbmux only. For callers that must
/// never go through csmuxd (installing the iPhone app: crate sideload).
pub fn apple_endpoint() -> std::net::SocketAddr {
    std::net::SocketAddr::from((LOOPBACK, APPLE_PORT))
}

pub fn next_tag() -> u32 {
    TAG.fetch_add(1, Ordering::Relaxed)
}

/// usbmux takes the port in network byte order inside a little-endian plist integer.
pub const fn wire_port(port: u16) -> u16 {
    port.swap_bytes()
}

/// {16 + len, version 1, message 8 (plist), tag}, little-endian.
pub fn encode_header(payload_len: u32, tag: u32) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[0..4].copy_from_slice(&(16 + payload_len).to_le_bytes());
    h[4..8].copy_from_slice(&1u32.to_le_bytes());
    h[8..12].copy_from_slice(&8u32.to_le_bytes());
    h[12..16].copy_from_slice(&tag.to_le_bytes());
    h
}

/// Header and body in one buffer.
pub fn encode_frame(body: &[u8], tag: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(HEADER_SIZE + body.len());
    m.extend_from_slice(&encode_header(body.len() as u32, tag));
    m.extend_from_slice(body);
    m
}

/// Where ClientVersionString and ProgName sit in a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOrder {
    /// MessageType, ClientVersionString, ProgName, [kLibUSBMuxVersion], the rest.
    TypeFirst,
    /// ClientVersionString, ProgName, MessageType, the rest (status app link).
    IdentityFirst,
    /// MessageType, the rest, ClientVersionString, ProgName (status lockdown path).
    IdentityLast,
    /// MessageType, ProgName, ClientVersionString, the rest (csmuxd client).
    TypeProgVersion,
}

/// How a feature introduces itself in requests.
#[derive(Clone, Copy, Debug)]
pub struct Ident {
    pub prog_name: &'static str,
    pub client_version: &'static str,
    pub order: KeyOrder,
    /// `kLibUSBMuxVersion` after ProgName (only with [`KeyOrder::TypeFirst`]).
    pub lib_version: Option<i64>,
    pub layout: Layout,
}

impl Ident {
    pub fn request_node(&self, message_type: &str, rest: &[(&str, Node)]) -> Node {
        let ty = ("MessageType", Node::from(message_type));
        let cv = ("ClientVersionString", Node::from(self.client_version));
        let pn = ("ProgName", Node::from(self.prog_name));
        let lib = self.lib_version.map(|v| ("kLibUSBMuxVersion", Node::Int(v)));
        let head: Vec<(&str, Node)> = match self.order {
            KeyOrder::TypeFirst => [Some(ty), Some(cv), Some(pn), lib].into_iter().flatten().collect(),
            KeyOrder::IdentityFirst => vec![cv, pn, ty],
            KeyOrder::IdentityLast => vec![ty],
            KeyOrder::TypeProgVersion => vec![ty, pn, cv],
        };
        let mut kv: Vec<(String, Node)> = head
            .into_iter()
            .chain(rest.iter().map(|(k, v)| (*k, v.clone())))
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        if self.order == KeyOrder::IdentityLast {
            kv.push(("ClientVersionString".into(), self.client_version.into()));
            kv.push(("ProgName".into(), self.prog_name.into()));
        }
        Node::Dict(kv)
    }

    pub fn request_with(&self, message_type: &str, rest: &[(&str, Node)]) -> String {
        plist::to_xml(&self.request_node(message_type, rest), self.layout)
    }

    pub fn request(&self, message_type: &str, ints: &[(&str, i64)]) -> String {
        let rest: Vec<(&str, Node)> = ints.iter().map(|(k, v)| (*k, Node::Int(*v))).collect();
        self.request_with(message_type, &rest)
    }
}

/// Where the usbmux daemon listens; the host is always 127.0.0.1.
#[derive(Clone, Copy, Debug)]
pub enum Port {
    Fixed(u16),
    /// [`port`] unless this environment variable holds a port (a test fake).
    Env(&'static str),
    /// A port the feature sets at run time (the microphone's `--usbmux-port`); 0 is [`port`].
    Shared(&'static AtomicU16),
}

impl Port {
    pub fn get(&self) -> u16 {
        match self {
            Port::Fixed(p) => *p,
            Port::Env(name) => std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(port()),
            Port::Shared(p) => match p.load(Ordering::SeqCst) {
                0 => port(),
                v => v,
            },
        }
    }
}

/// One feature's usbmux client settings.
#[derive(Clone, Copy, Debug)]
pub struct Client {
    pub port: Port,
    pub ident: Ident,
    /// The phone app's name in user-facing errors ("camerafy only uses the cable").
    pub app: &'static str,
    /// What ConnRefused means for this feature's phone app.
    pub conn_refused_hint: &'static str,
    /// The daemon's name in protocol errors ("connection closed by AMDS").
    pub daemon: &'static str,
    /// The message when nothing listens on the port.
    pub not_listening: fn(u16) -> String,
    /// Read and write timeout of control sockets (None: blocking).
    pub io_timeout: Option<Duration>,
    /// Largest frame accepted, header included.
    pub max_frame: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub device_id: u32,
    pub udid: String,
    pub connection_type: String,
    pub product_id: u32,
    pub location_id: u32,
}

impl Device {
    pub fn is_usb(&self) -> bool {
        self.connection_type == "USB"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// No control socket.
    Open,
    /// The request could not be sent or no reply came.
    Exchange,
    /// The reply had no Number.
    NoNumber,
    /// usbmux answered with a non-zero Number.
    Refused,
}

/// (message, usbmux result Number, where it failed).
#[derive(Clone, Debug)]
pub struct ConnectError(pub String, pub Option<i64>, pub Stage);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ConnectError> for String {
    fn from(e: ConnectError) -> String {
        e.0
    }
}

pub fn send_frame(s: &mut impl Write, xml: &str, tag: u32) -> bool {
    s.write_all(&encode_frame(xml.as_bytes(), tag)).is_ok()
}

/// One frame's body and tag; `max_frame` bounds the length field, header included.
pub fn recv_frame(s: &mut impl Read, max_frame: u32) -> Result<(Vec<u8>, u32), FrameError> {
    let mut h = [0u8; 16];
    s.read_exact(&mut h).map_err(FrameError::Closed)?;
    let w = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    let (len, ver, msg, tag) = (w(0), w(4), w(8), w(12));
    if !(16..=max_frame).contains(&len) {
        return Err(FrameError::Length(len));
    }
    if ver != 1 || msg != 8 {
        return Err(FrameError::Framing(ver, msg));
    }
    let mut body = vec![0u8; len as usize - 16];
    s.read_exact(&mut body).map_err(|_| FrameError::Short)?;
    Ok((body, tag))
}

#[derive(Debug)]
pub enum FrameError {
    Closed(std::io::Error),
    Length(u32),
    Framing(u32, u32),
    Short,
}

/// Complete frames out of a byte stream that may split them anywhere.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
}

impl FrameBuf {
    pub fn push(&mut self, p: &[u8]) {
        self.buf.extend_from_slice(p);
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Parsed bodies; an impossible length drops what is buffered (the reader reconnects on
    /// the next error).
    pub fn take(&mut self, max_frame: u32) -> Vec<Node> {
        let mut out = Vec::new();
        while self.buf.len() >= 16 {
            let len = u32::from_le_bytes(self.buf[0..4].try_into().unwrap()) as usize;
            if !(16..=max_frame as usize).contains(&len) {
                self.buf.clear();
                break;
            }
            if self.buf.len() < len {
                break;
            }
            if let Some(n) = plist::parse(&self.buf[16..len]) {
                out.push(n);
            }
            self.buf.drain(..len);
        }
        out
    }
}

/// An Attached entry (a ListDevices item or a Listen event).
pub fn parse_device(e: &Node) -> Option<Device> {
    let id = e.get_int("DeviceID")?;
    let mut d = Device {
        device_id: id as u32,
        ..Default::default()
    };
    if let Some(p) = e.get("Properties") {
        if let Some(s) = p.get_string("SerialNumber") {
            d.udid = s.into();
        }
        if let Some(s) = p.get_string("ConnectionType") {
            d.connection_type = s.into();
        }
        if let Some(v) = p.get_int("ProductID") {
            d.product_id = v as u32;
        }
        if let Some(v) = p.get_int("LocationID") {
            d.location_id = v as u32;
        }
        if d.device_id == 0 {
            if let Some(v) = p.get_int("DeviceID") {
                d.device_id = v as u32;
            }
        }
    }
    Some(d)
}

/// A Listen event: (attached, device); None for anything else.
pub fn parse_event(msg: &Node) -> Option<(bool, Device)> {
    match msg.get_string("MessageType")? {
        "Attached" => parse_device(msg).map(|d| (true, d)),
        "Detached" => Some((
            false,
            Device {
                device_id: msg.get_int("DeviceID")? as u32,
                ..Default::default()
            },
        )),
        _ => None,
    }
}

/// Serial numbers compared without dashes ("00008110-000E..." and "00008110000E...").
pub fn flat_serial(s: &str) -> String {
    s.chars().filter(|&c| c != '-').collect()
}

impl Client {
    pub fn port(&self) -> u16 {
        self.port.get()
    }

    pub fn request(&self, message_type: &str, ints: &[(&str, i64)]) -> String {
        self.ident.request(message_type, ints)
    }

    pub fn result_name(&self, n: i64) -> &'static str {
        match n {
            RESULT_OK => "OK",
            RESULT_BAD_COMMAND => "BadCommand",
            RESULT_BAD_DEVICE => "BadDevice (device not attached or DeviceID stale)",
            RESULT_CONN_REFUSED => self.conn_refused_hint,
            RESULT_BAD_VERSION => "BadVersion (usbmux protocol version rejected)",
            _ => "unknown result",
        }
    }

    /// The only place that opens a usbmux socket: 127.0.0.1 only, TCP_NODELAY.
    pub fn open(&self) -> Result<TcpStream, String> {
        let port = self.port();
        match TcpStream::connect(SocketAddrV4::new(LOOPBACK, port)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                if let Some(t) = self.io_timeout {
                    let _ = s.set_read_timeout(Some(t));
                    let _ = s.set_write_timeout(Some(t));
                }
                Ok(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                Err((self.not_listening)(port))
            }
            Err(e) => Err(format!(
                "connect(127.0.0.1:{port}) failed: WSA error {}",
                e.raw_os_error().unwrap_or(0)
            )),
        }
    }

    pub fn probe(&self) -> bool {
        self.open().is_ok()
    }

    pub fn recv(&self, s: &mut impl Read) -> Result<(Node, u32), String> {
        let (body, tag) = recv_frame(s, self.max_frame).map_err(|e| match e {
            FrameError::Closed(e) => format!(
                "connection closed by {} (WSA error {})",
                self.daemon,
                e.raw_os_error().unwrap_or(0)
            ),
            FrameError::Length(len) => format!("bad usbmux header length {len}"),
            FrameError::Framing(v, m) => {
                format!("unexpected usbmux framing: version {v}, message {m}")
            }
            FrameError::Short => "short usbmux payload".into(),
        })?;
        match plist::parse(&body) {
            Some(n) => Ok((n, tag)),
            None => Err(format!(
                "unparseable plist from {}: {}",
                self.daemon,
                String::from_utf8_lossy(&body[..body.len().min(200)])
            )),
        }
    }

    /// ListDevices on an open control socket.
    pub fn list_devices_on(&self, s: &mut TcpStream) -> Result<Vec<Device>, String> {
        if !send_frame(s, &self.request("ListDevices", &[]), next_tag()) {
            return Err(format!("connection closed by {}", self.daemon));
        }
        let (root, _) = self.recv(s)?;
        let Some(list) = root.get("DeviceList").and_then(Node::as_array) else {
            return Err(match root.get_int("Number") {
                Some(n) => format!("ListDevices failed: {}", self.result_name(n)),
                None => "ListDevices reply has no DeviceList".into(),
            });
        };
        Ok(list.iter().filter_map(parse_device).collect())
    }

    pub fn list_devices(&self) -> Result<Vec<Device>, String> {
        let mut s = self.open()?;
        self.list_devices_on(&mut s)
    }

    /// USB only, even when a network device is the only one; several USB devices need `udid`.
    pub fn choose_device(
        &self,
        devs: &[Device],
        udid: &str,
        ignored: Option<&mut Vec<String>>,
    ) -> Result<Device, String> {
        let mut usb = Vec::new();
        let mut ign = Vec::new();
        for d in devs {
            if d.is_usb() {
                usb.push(d.clone());
            } else if !udid.is_empty() && d.udid == udid {
                return Err(format!(
                    "device {} is attached via '{}', not USB. {} only uses the cable: connect it with a USB cable.",
                    d.udid, d.connection_type, self.app
                ));
            } else {
                ign.push(format!(
                    "{}-attached device {} ignored (USB only, by design)",
                    d.connection_type, d.udid
                ));
            }
        }
        if let Some(i) = ignored {
            i.extend(ign);
        }
        if !udid.is_empty() {
            return usb
                .into_iter()
                .find(|d| d.udid == udid)
                .ok_or_else(|| format!("no USB-attached device with UDID {udid}"));
        }
        match usb.len() {
            0 => Err(if devs.is_empty() {
                "no iPhone attached (connect it by USB cable, unlock it, and tap Trust)".into()
            } else {
                "no USB-attached iPhone; the only devices visible are network-attached, and those are refused".into()
            }),
            1 => Ok(usb.remove(0)),
            _ => {
                let mut e = String::from("more than one USB iPhone attached; pick one with --udid:");
                for d in &usb {
                    e += &format!("\n    {}", d.udid);
                }
                Err(e)
            }
        }
    }

    /// Connect on an open control socket; on Ok it is a byte pipe to `port` on the device.
    pub fn connect_on(&self, s: &mut TcpStream, device_id: u32, port: u16) -> Result<(), ConnectError> {
        let req = self.request(
            "Connect",
            &[
                ("DeviceID", device_id as i64),
                ("PortNumber", wire_port(port) as i64),
            ],
        );
        if !send_frame(s, &req, next_tag()) {
            return Err(ConnectError("Connect: send failed".into(), None, Stage::Exchange));
        }
        let (root, _) = self.recv(s).map_err(|e| ConnectError(e, None, Stage::Exchange))?;
        let Some(n) = root.get_int("Number") else {
            return Err(ConnectError(
                "Connect reply has no Result Number".into(),
                None,
                Stage::NoNumber,
            ));
        };
        if n != RESULT_OK {
            return Err(ConnectError(
                format!(
                    "usbmux Connect to device port {port} failed: {n} {}",
                    self.result_name(n)
                ),
                Some(n),
                Stage::Refused,
            ));
        }
        Ok(())
    }

    /// A new socket that becomes a byte pipe to `port` on the device.
    pub fn connect_device(&self, device_id: u32, port: u16) -> Result<TcpStream, ConnectError> {
        let mut s = self.open().map_err(|e| ConnectError(e, None, Stage::Open))?;
        self.connect_on(&mut s, device_id, port)?;
        Ok(s)
    }
}

/// usbmux Listen on its own thread.
#[derive(Default)]
pub struct Listener {
    sock: Option<TcpStream>,
    thread: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl Listener {
    /// Listen once: fails at once if the daemon refuses; the thread ends when the socket closes.
    /// `worker_guard` runs first on the listener thread and is held for its life.
    pub fn start<G: 'static>(
        &mut self,
        client: Client,
        worker_guard: fn() -> G,
        cb: impl Fn(bool, &Device) + Send + 'static,
    ) -> Result<(), String> {
        let mut s = client.open()?;
        if !send_frame(&mut s, &client.request("Listen", &[]), next_tag()) {
            return Err("Listen: send failed".into());
        }
        let (root, _) = client.recv(&mut s)?;
        let n = root.get_int("Number").unwrap_or(-1);
        if n != RESULT_OK {
            return Err(format!("Listen rejected: {}", client.result_name(n)));
        }
        let mut rs = s.try_clone().map_err(|e| e.to_string())?;
        self.sock = Some(s);
        self.stop.store(false, Ordering::SeqCst);
        let stop = self.stop.clone();
        self.thread = Some(
            std::thread::Builder::new()
                .name("usbmux-listen".into())
                .spawn(move || {
                    let _w = worker_guard();
                    while !stop.load(Ordering::SeqCst) {
                        let Ok((msg, _)) = client.recv(&mut rs) else {
                            break;
                        };
                        if let Some((attached, d)) = parse_event(&msg) {
                            cb(attached, &d);
                        }
                    }
                })
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    /// Listen for as long as the listener lives: reconnects `retry` after the daemon goes away,
    /// polls the stop flag every `poll`. Never fails.
    pub fn start_retrying(
        client: Client,
        poll: Duration,
        retry: Duration,
        cb: impl Fn(bool, &Device) + Send + 'static,
    ) -> Listener {
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let thread = std::thread::Builder::new()
            .name("usbmux-listen".into())
            .spawn(move || {
                while !st.load(Ordering::SeqCst) {
                    if let Ok(mut s) = client.open() {
                        if send_frame(&mut s, &client.request("Listen", &[]), next_tag()) {
                            let _ = s.set_read_timeout(Some(poll));
                            let mut frames = FrameBuf::default();
                            let mut chunk = [0u8; 8192];
                            while !st.load(Ordering::SeqCst) {
                                match s.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        frames.push(&chunk[..n]);
                                        for f in frames.take(client.max_frame) {
                                            if let Some((attached, d)) = parse_event(&f) {
                                                cb(attached, &d);
                                            }
                                        }
                                    }
                                    Err(e)
                                        if matches!(
                                            e.kind(),
                                            std::io::ErrorKind::TimedOut
                                                | std::io::ErrorKind::WouldBlock
                                        ) => {}
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                    let slices = (retry.as_millis() / poll.as_millis().max(1)).max(1);
                    for _ in 0..slices {
                        if st.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(poll);
                    }
                }
            })
            .ok();
        Listener {
            sock: None,
            thread,
            stop,
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(s) = self.sock.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: Client = Client {
        port: Port::Fixed(CSMUXD_PORT),
        ident: Ident {
            prog_name: "tetherfs",
            client_version: "tetherfs-1.0",
            order: KeyOrder::TypeFirst,
            lib_version: Some(3),
            layout: Layout::Compact,
        },
        app: "TetherFS",
        conn_refused_hint: "ConnRefused",
        daemon: "usbmuxd",
        not_listening: |p| format!("nothing on {p}"),
        io_timeout: None,
        max_frame: 16 << 20,
    };

    fn frame(xml: &str) -> Vec<u8> {
        encode_frame(xml.as_bytes(), 0)
    }

    #[test]
    fn the_mode_picks_the_port() {
        assert_eq!(port_for(Mode::Apple), 27015);
        assert_eq!(port_for(Mode::Csmuxd), 27016);
        assert_eq!(parse_mode("own-driver\r\n"), Mode::Csmuxd);
        assert_eq!(parse_mode(""), Mode::Apple);
        assert_eq!(parse_mode("apple"), Mode::Apple);
        let before = mode();
        set_mode(Mode::Csmuxd, false).unwrap();
        assert_eq!((port(), endpoint().port()), (CSMUXD_PORT, CSMUXD_PORT));
        static SHARED: AtomicU16 = AtomicU16::new(0);
        assert_eq!(Port::Shared(&SHARED).get(), CSMUXD_PORT);
        set_mode(Mode::Apple, false).unwrap();
        assert_eq!(port(), APPLE_PORT);
        assert_eq!(Port::Shared(&SHARED).get(), APPLE_PORT);
        SHARED.store(4000, Ordering::SeqCst);
        assert_eq!(Port::Shared(&SHARED).get(), 4000);
        SHARED.store(0, Ordering::SeqCst);
        // the phone on libusb0 with Apple's mode kept: csmuxd serves
        assert!(set_route(Some(Mode::Csmuxd)));
        assert!(!set_route(Some(Mode::Csmuxd)));
        assert_eq!((mode(), serving(), port()), (Mode::Apple, Mode::Csmuxd, CSMUXD_PORT));
        // Apple's endpoint never follows the route
        assert_eq!(apple_endpoint(), std::net::SocketAddr::from(([127, 0, 0, 1], 27015)));
        assert_eq!(Port::Shared(&SHARED).get(), CSMUXD_PORT);
        // own driver chosen but the phone still on Apple's driver: Apple's usbmux serves
        set_mode(Mode::Csmuxd, false).unwrap();
        assert!(set_route(Some(Mode::Apple)));
        assert_eq!(port(), APPLE_PORT);
        assert!(set_route(None));
        assert_eq!(port(), CSMUXD_PORT);
        set_mode(Mode::Apple, false).unwrap();
        assert_eq!(port(), APPLE_PORT);
        set_mode(before, false).unwrap();
    }

    #[test]
    fn header_and_ports() {
        assert_eq!(encode_header(100, 2), [116, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(wire_port(7200), 0x201C);
        assert_eq!(wire_port(62078), 0x7EF2);
        assert_eq!(wire_port(7310), 36380);
        assert_eq!(flat_serial("00008110-0000000000000001"), "000081100000000000000001");
    }

    #[test]
    fn connect_request_shape() {
        let s = TEST.request("Connect", &[("DeviceID", 5), ("PortNumber", wire_port(7200) as i64)]);
        assert!(s.contains("<key>MessageType</key><string>Connect</string><key>ClientVersionString</key><string>tetherfs-1.0</string><key>ProgName</key><string>tetherfs</string><key>kLibUSBMuxVersion</key><integer>3</integer><key>DeviceID</key><integer>5</integer><key>PortNumber</key><integer>8220</integer>"));
    }

    #[test]
    fn key_orders() {
        let id = |order| Ident {
            prog_name: "statusmirror",
            client_version: "statusmirror",
            order,
            lib_version: None,
            layout: Layout::Compact,
        };
        let x = id(KeyOrder::IdentityLast).request_with("ListDevices", &[]);
        assert!(x.contains("<dict><key>MessageType</key><string>ListDevices</string><key>ClientVersionString</key><string>statusmirror</string><key>ProgName</key><string>statusmirror</string></dict>"));
        let x = id(KeyOrder::IdentityFirst).request_with("ListDevices", &[]);
        assert!(x.contains("<dict><key>ClientVersionString</key><string>statusmirror</string><key>ProgName</key><string>statusmirror</string><key>MessageType</key><string>ListDevices</string></dict>"));
        let x = id(KeyOrder::TypeProgVersion).request("Connect", &[("DeviceID", 1)]);
        assert!(x.contains("<dict><key>MessageType</key><string>Connect</string><key>ProgName</key><string>statusmirror</string><key>ClientVersionString</key><string>statusmirror</string><key>DeviceID</key><integer>1</integer></dict>"));
    }

    #[test]
    fn frame_round_trip() {
        let x = TEST.request("ListDevices", &[]);
        let mut buf = Vec::new();
        assert!(send_frame(&mut buf, &x, 5));
        assert_eq!(&buf[4..12], &[1, 0, 0, 0, 8, 0, 0, 0]);
        let (n, tag) = TEST.recv(&mut &buf[..]).unwrap();
        assert_eq!((n.get_string("MessageType"), tag), (Some("ListDevices"), 5));
        let mut bad = buf.clone();
        bad[8] = 7;
        assert!(TEST.recv(&mut &bad[..]).unwrap_err().contains("framing"));
        assert!(recv_frame(&mut &buf[..], 20).is_err());
    }

    #[test]
    fn listen_events_split_across_reads() {
        let head = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>"#;
        let tail = "</dict></plist>";
        let result = format!("{head}<key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer>{tail}");
        let attached = format!(
            "{head}<key>DeviceID</key><integer>7</integer><key>MessageType</key><string>Attached</string><key>Properties</key><dict><key>ConnectionType</key><string>USB</string><key>DeviceID</key><integer>7</integer><key>SerialNumber</key><string>abc</string></dict>{tail}"
        );
        let detached = format!("{head}<key>DeviceID</key><integer>7</integer><key>MessageType</key><string>Detached</string>{tail}");
        let mut all = frame(&result);
        all.extend(frame(&attached));
        all.extend(frame(&detached));
        let mut fb = FrameBuf::default();
        let mut events = Vec::new();
        for piece in all.chunks(37) {
            fb.push(piece);
            events.extend(fb.take(16 << 20).iter().filter_map(parse_event));
        }
        assert!(fb.is_empty());
        assert_eq!(events.len(), 2);
        assert!(events[0].0 && events[0].1.device_id == 7 && events[0].1.udid == "abc" && events[0].1.is_usb());
        assert!(!events[1].0 && events[1].1.device_id == 7);
    }

    #[test]
    fn device_choice() {
        let d = |id, u: &str, t: &str| Device {
            device_id: id,
            udid: u.into(),
            connection_type: t.into(),
            ..Default::default()
        };
        let devs = vec![d(1, "a", "USB"), d(2, "b", "Network")];
        let mut ign = Vec::new();
        assert_eq!(TEST.choose_device(&devs, "", Some(&mut ign)).unwrap().device_id, 1);
        assert_eq!(ign.len(), 1);
        let e = TEST.choose_device(&devs, "b", None).unwrap_err();
        assert!(e.contains("TetherFS only uses the cable"), "{e}");
        assert!(TEST.choose_device(&[d(1, "a", "USB"), d(3, "c", "USB")], "", None).is_err());
        assert_eq!(
            TEST.choose_device(&[d(1, "a", "USB"), d(3, "c", "USB")], "c", None).unwrap().device_id,
            3
        );
        assert!(TEST.choose_device(&[], "", None).is_err());
    }
}
