//! csmuxd: usbmuxd on 127.0.0.1:[`PORT`] (its own port, never Apple's 27015) for a phone on the
//! libusb0 driver; every Tetherly usbmux client connects here. Apple's service is never stopped
//! or touched: it keeps its port, and sees no phone that is on libusb0. Device thread, OUT
//! writer, accept loop and one thread per client; data is ACKed only after it reached the
//! client's socket.

pub mod client;

pub use client::MuxdChannel;

use crate::amds::listener_pid;
use crate::apple_device::*;
use crate::libusb0::{self, Handle, TIMED_OUT};
use crate::plist::{self, Layout, Node};
use crate::usbmux::{
    self, RESULT_BAD_COMMAND, RESULT_BAD_DEVICE, RESULT_CONN_REFUSED, RESULT_OK, send_frame,
};
use tetherly_windows::cpu::Role;
use tetherly_windows::process::{self, Shared};
use tetherly_windows::thread::HotThread;
use crate::link::{
    ACK, FIN, PROTO_CONTROL, PROTO_SETUP, PROTO_TCP, PROTO_VERSION, RST, SYN, be16, be32, rbe16,
    rbe32,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::System::Threading::*;

const MAX_SEGMENT: usize = 32768;
/// csmuxd's own loopback port, beside Apple's service.
pub const PORT: u16 = usbmux::CSMUXD_PORT;
/// Largest client request taken (header included).
const MAX_REQUEST: u32 = 1 << 20;

/// The device and OUT writer threads: MMCSS Pro Audio, general CPUs.
pub fn hot_muxd() -> HotThread {
    HotThread::pro_audio().role(Role::General)
}

/// What csmuxd holds while it runs.
pub struct ProcessTuning {
    _guards: Vec<Shared>,
}

/// HIGH priority class (with `high`) and power throttling off; never REALTIME, the power plan
/// untouched.
pub fn acquire_muxd(high: bool) -> ProcessTuning {
    let mut guards = Vec::new();
    if high {
        guards.push(process::priority_class_guard().0);
    }
    guards.push(process::throttling_guard().0);
    ProcessTuning { _guards: guards }
}

/// One client request, None when the client went away. An unreadable plist reads as a request
/// without a MessageType (answered BadCommand).
fn recv_request(s: &mut impl Read) -> Option<(Node, u32)> {
    let (body, tag) = usbmux::recv_frame(s, MAX_REQUEST).ok()?;
    Some((plist::parse(&body).unwrap_or_default(), tag))
}

fn doc(kv: Vec<(String, Node)>) -> String {
    plist::to_xml(&Node::Dict(kv), Layout::DictLines)
}

fn kv(k: &str, v: impl Into<Node>) -> (String, Node) {
    (k.to_string(), v.into())
}

fn env_u(n: &str, d: u32) -> u32 {
    std::env::var(n)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(d)
}

#[derive(Clone, Debug)]
pub struct MuxdArgs {
    pub serial: String,
    pub verbose: bool,
    /// HIGH priority class and raised device/writer threads (--priority normal: neither).
    pub high: bool,
}

impl Default for MuxdArgs {
    fn default() -> Self {
        MuxdArgs {
            serial: String::new(),
            verbose: false,
            high: true,
        }
    }
}

#[derive(clap::Parser)]
#[command(
    name = "csmuxd",
    about = "usbmuxd on 127.0.0.1:27016 for a phone on ContinuityScreen's libusb0 driver",
    disable_version_flag = true
)]
pub struct MuxdCli {
    /// Phone to serve (dashes optional; default: first Apple device)
    #[arg(long, value_name = "UDID")]
    serial: Option<String>,
    #[arg(short = 'v', long)]
    verbose: bool,
    /// high (default) or normal
    #[arg(long, value_name = "high|normal", default_value = "high")]
    priority: String,
}

impl MuxdArgs {
    pub fn from_args(args: &[String]) -> Result<MuxdArgs, String> {
        use clap::Parser;
        let c = MuxdCli::try_parse_from(
            std::iter::once("csmuxd".to_string()).chain(args.iter().cloned()),
        )
        .map_err(|e| e.to_string())?;
        Ok(c.into())
    }
}

impl From<MuxdCli> for MuxdArgs {
    fn from(c: MuxdCli) -> Self {
        MuxdArgs {
            serial: c.serial.map(|s| usbmux::flat_serial(&s)).unwrap_or_default(),
            verbose: c.verbose,
            high: c.priority != "normal",
        }
    }
}

const ST_SYN_SENT: u8 = 0;
const ST_OPEN: u8 = 1;
const ST_CLOSED: u8 = 2;

struct Conn {
    sport: u16,
    dport: u16,
    s: TcpStream,
    /// Next device byte we expect (what we ACK).
    ack: AtomicU32,
    /// Our next byte to queue (assigned under the OUT queue lock).
    seq: AtomicU32,
    /// Our next byte actually sent (writer thread only).
    snd_nxt: AtomicU32,
    send_mu: Mutex<()>,
    st: AtomicU8,
    ack_queued: AtomicBool,
    syn_done: (Mutex<bool>, Condvar),
    syn_ok: AtomicBool,
    generation: u64,
    /// The device's latest ACK of our bytes and its receive window (bytes, header value << 8).
    /// Sending past it overruns the phone's mux: the link stalls, then the phone drops off USB.
    peer_acked: AtomicU32,
    peer_win: AtomicU32,
    win_cv: (Mutex<()>, Condvar),
}

impl Conn {
    fn signal_syn(&self) {
        *self.syn_done.0.lock().unwrap() = true;
        self.syn_done.1.notify_all();
    }

    fn on_peer_ack(&self, ack: u32, win: u32) {
        self.peer_acked.store(ack, Ordering::Release);
        self.peer_win.store(win, Ordering::Release);
        let _g = self.win_cv.0.lock().unwrap();
        self.win_cv.1.notify_all();
    }

    /// Bytes the device's window takes now (queued bytes it has not ACKed count as sent).
    fn sendable(&self) -> usize {
        let in_flight = self.seq.load(Ordering::Relaxed).wrapping_sub(self.peer_acked.load(Ordering::Acquire));
        self.peer_win.load(Ordering::Acquire).saturating_sub(in_flight) as usize
    }

    /// Waits until the device's window takes at least one byte; None once the connection closed.
    fn wait_window(&self) -> Option<usize> {
        let mut g = self.win_cv.0.lock().unwrap();
        loop {
            if self.st.load(Ordering::Acquire) != ST_OPEN {
                return None;
            }
            let n = self.sendable();
            if n > 0 {
                return Some(n);
            }
            g = self.win_cv.1.wait_timeout(g, std::time::Duration::from_millis(100)).unwrap().0;
        }
    }
}

#[derive(Default)]
struct DevInfo {
    serial: String,
    udid: String,
    pid: u16,
    location: u32,
}

struct DevHandle {
    h: Handle,
    ep_in: u8,
    ep_out: u8,
    iface: u8,
    tx_seq: u16,
}

unsafe impl Send for DevHandle {}

struct OutItem {
    c: Arc<Conn>,
    flags: u8,
    seq: u32,
    data: Vec<u8>,
    generation: u64,
}

struct Muxd {
    args: MuxdArgs,
    reads: u32,
    read_size: u32,
    /// Receive window advertised to the device (bytes; the header carries it >> 8).
    window: u32,
    attached: AtomicBool,
    generation: AtomicU64,
    dev_id: u32,
    info: Mutex<DevInfo>,
    conns: Mutex<(HashMap<u16, Arc<Conn>>, u16)>,
    listeners: Mutex<Vec<(u64, TcpStream)>>,
    next_client: AtomicU64,
    clients: Mutex<HashMap<u64, TcpStream>>,
    out: Mutex<VecDeque<OutItem>>,
    out_cv: Condvar,
    rx_seq: AtomicU16,
    /// Guards the handle against detach while the writer uses it.
    dev: Mutex<DevHandle>,
    cfg_mutex: HANDLE,
}

unsafe impl Send for Muxd {}
unsafe impl Sync for Muxd {}

impl Muxd {
    fn write_mux(&self, d: &mut DevHandle, proto: u32, payload: &[u8]) -> bool {
        // caller holds the dev lock
        let len = 16 + payload.len();
        let mut buf = vec![0u8; len];
        be32(&mut buf, proto);
        be32(&mut buf[4..], len as u32);
        be32(&mut buf[8..], 0xFEED_FACE);
        be16(&mut buf[12..], d.tx_seq);
        d.tx_seq = d.tx_seq.wrapping_add(1);
        be16(&mut buf[14..], self.rx_seq.load(Ordering::Relaxed));
        buf[16..].copy_from_slice(payload);
        !d.h.is_null()
            && unsafe {
                (libusb0::api().usb_bulk_write)(
                    d.h,
                    d.ep_out as i32,
                    buf.as_mut_ptr() as *mut _,
                    len as i32,
                    2000,
                )
            } == len as i32
    }

    fn send_tcp_locked(&self, d: &mut DevHandle, c: &Conn, flags: u8, seq: u32, data: &[u8]) {
        let mut t = vec![0u8; 20 + data.len()];
        be16(&mut t, c.sport);
        be16(&mut t[2..], c.dport);
        be32(&mut t[4..], seq);
        be32(&mut t[8..], c.ack.load(Ordering::Acquire));
        t[12] = 5 << 4;
        t[13] = flags;
        be16(&mut t[14..], (self.window >> 8).min(0xFFFF) as u16);
        t[20..].copy_from_slice(data);
        if !self.write_mux(d, PROTO_TCP, &t) {
            logging::verbose!(logging::console::mirror(); "usb write failed ({})", libusb0::api().last_error());
        }
    }

    /// Splits data so no bulk OUT transfer is a multiple of 512 (it would need a ZLP).
    fn queue_tcp(&self, c: &Arc<Conn>, flags: u8, d: &[u8]) {
        let mut q = self.out.lock().unwrap();
        let mut off = 0usize;
        loop {
            let mut k = (d.len() - off).min(MAX_SEGMENT);
            if k != 0 && (36 + k).is_multiple_of(512) {
                k -= 1;
            }
            let seq = c.seq.load(Ordering::Relaxed);
            q.push_back(OutItem {
                c: c.clone(),
                flags,
                seq,
                data: d[off..off + k].to_vec(),
                generation: c.generation,
            });
            c.seq.store(
                seq.wrapping_add(k as u32 + if flags & SYN != 0 { 1 } else { 0 }),
                Ordering::Relaxed,
            ); // SYN takes one sequence number
            off += k;
            if off >= d.len() {
                break;
            }
        }
        self.out_cv.notify_one();
    }

    fn queue_ack(&self, c: &Arc<Conn>) {
        if c.ack_queued.swap(true, Ordering::AcqRel) {
            return; // one pending ACK carries the latest value
        }
        let mut q = self.out.lock().unwrap();
        q.push_back(OutItem {
            c: c.clone(),
            flags: ACK,
            seq: 0,
            data: Vec::new(),
            generation: c.generation,
        });
        self.out_cv.notify_one();
    }

    fn writer(&self) {
        logging::console::MUXD.enter();
        let _hot = self
            .args
            .high
            .then(|| tetherly_windows::thread::hot(&hot_muxd()));
        loop {
            let mut it = {
                let mut q = self.out.lock().unwrap();
                while q.is_empty() {
                    if logging::console::mirror().quit() {
                        return;
                    }
                    q = self
                        .out_cv
                        .wait_timeout(q, std::time::Duration::from_millis(100))
                        .unwrap()
                        .0;
                }
                let it = q.pop_front().unwrap();
                if it.flags == ACK && it.data.is_empty() {
                    it.c.ack_queued.store(false, Ordering::Release);
                }
                it
            };
            let c = it.c.clone();
            if it.flags == ACK && it.data.is_empty() {
                it.seq = c.snd_nxt.load(Ordering::Relaxed); // a pure ACK: no new data
            } else {
                c.snd_nxt.store(
                    it.seq.wrapping_add(
                        it.data.len() as u32 + if it.flags & SYN != 0 { 1 } else { 0 },
                    ),
                    Ordering::Relaxed,
                );
            }
            let mut d = self.dev.lock().unwrap();
            if d.h.is_null() || it.generation != self.generation.load(Ordering::SeqCst) {
                continue; // the device went away
            }
            self.send_tcp_locked(&mut d, &c, it.flags, it.seq, &it.data);
        }
    }

    fn props(&self) -> Node {
        let i = self.info.lock().unwrap();
        Node::Dict(vec![
            kv("ConnectionSpeed", 480_000_000i64),
            kv("ConnectionType", "USB"),
            kv("DeviceID", self.dev_id as i64),
            kv("LocationID", i.location as i64),
            kv("ProductID", i.pid as i64),
            kv("SerialNumber", i.udid.as_str()),
            kv("USBSerialNumber", i.serial.as_str()),
        ])
    }

    fn attached_msg(&self) -> Vec<(String, Node)> {
        vec![
            kv("DeviceID", self.dev_id as i64),
            kv("MessageType", "Attached"),
            ("Properties".into(), self.props()),
        ]
    }

    fn result(n: i64) -> String {
        doc(vec![kv("MessageType", "Result"), kv("Number", n)])
    }

    fn notify_listeners(&self, attached: bool) {
        let x = doc(if attached {
            self.attached_msg()
        } else {
            vec![kv("DeviceID", self.dev_id as i64), kv("MessageType", "Detached")]
        });
        let mut l = self.listeners.lock().unwrap();
        for (_, s) in l.iter_mut() {
            send_frame(s, &x, 0);
        }
    }

    fn close_conn(&self, c: &Arc<Conn>, send_rst: bool) {
        if c.st.swap(ST_CLOSED, Ordering::AcqRel) == ST_CLOSED {
            return;
        }
        if send_rst {
            self.queue_tcp(c, RST, &[]);
        }
        {
            let mut cs = self.conns.lock().unwrap();
            if cs.0.get(&c.sport).is_some_and(|x| Arc::ptr_eq(x, c)) {
                cs.0.remove(&c.sport);
            }
        }
        c.signal_syn();
        c.on_peer_ack(c.peer_acked.load(Ordering::Acquire), c.peer_win.load(Ordering::Acquire)); // wakes a pump waiting on the window
        let _ = c.s.shutdown(Shutdown::Both); // wakes the client thread
    }

    fn pump(&self, c: &Arc<Conn>) {
        let mut b = vec![0u8; 65536];
        let mut s = c.s.try_clone().expect("socket clone");
        loop {
            let r = s.read(&mut b).unwrap_or(0);
            if r == 0 || c.st.load(Ordering::Acquire) != ST_OPEN {
                break;
            }
            // never past the device's window (as usbmuxd): the socket backs up to the client instead
            let mut off = 0;
            while off < r {
                let Some(n) = c.wait_window() else { break };
                let k = n.min(r - off);
                self.queue_tcp(c, ACK, &b[off..off + k]); // the device rejects PSH
                off += k;
            }
            if off < r {
                break;
            }
        }
        self.close_conn(c, true);
        let _g = c.send_mu.lock().unwrap(); // no forward in flight once the caller closes the socket
    }

    fn handle_connect(&self, s: &mut TcpStream, req: &Node, tag: u32) {
        let id: i64 = req.get_int("DeviceID").unwrap_or(-1);
        let wire: u16 = req
            .get_int("PortNumber")
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(0);
        let port = wire.swap_bytes();
        if !self.attached.load(Ordering::SeqCst) || id != self.dev_id as i64 {
            send_frame(s, &Self::result(RESULT_BAD_DEVICE), tag);
            return;
        }
        let Ok(sc) = s.try_clone() else { return };
        let sport = {
            let mut cs = self.conns.lock().unwrap();
            let mut port_pick = 0;
            for _ in 0..65535 {
                let p = cs.1;
                cs.1 = cs.1.wrapping_add(1);
                if cs.1 == 0 {
                    cs.1 = 1;
                }
                if p != 0 && !cs.0.contains_key(&p) {
                    port_pick = p;
                    break;
                }
            }
            port_pick
        };
        let c = Arc::new(Conn {
            sport,
            dport: port,
            s: sc,
            ack: AtomicU32::new(0),
            seq: AtomicU32::new(0),
            snd_nxt: AtomicU32::new(0),
            send_mu: Mutex::new(()),
            st: AtomicU8::new(ST_SYN_SENT),
            ack_queued: AtomicBool::new(false),
            syn_done: (Mutex::new(false), Condvar::new()),
            syn_ok: AtomicBool::new(false),
            generation: self.generation.load(Ordering::SeqCst),
            peer_acked: AtomicU32::new(0),
            peer_win: AtomicU32::new(0),
            win_cv: (Mutex::new(()), Condvar::new()),
        });
        self.conns.lock().unwrap().0.insert(sport, c.clone());
        // held until the Result is on the socket: the phone may talk right after its SYN-ACK
        let sk = c.send_mu.lock().unwrap();
        self.queue_tcp(&c, SYN, &[]);
        {
            let g = c.syn_done.0.lock().unwrap();
            let _ = c
                .syn_done
                .1
                .wait_timeout_while(g, std::time::Duration::from_secs(5), |done| !*done);
        }
        if !c.syn_ok.load(Ordering::Acquire) || c.st.load(Ordering::Acquire) != ST_OPEN {
            logging::verbose!(logging::console::mirror(); "connect to device port {port} refused");
            if c.st.load(Ordering::Acquire) != ST_CLOSED {
                c.st.store(ST_CLOSED, Ordering::Release);
                self.conns.lock().unwrap().0.remove(&c.sport);
            }
            send_frame(s, &Self::result(RESULT_CONN_REFUSED), tag);
            return;
        }
        logging::verbose!(logging::console::mirror();
            "client connected to device port {port} (local port {})",
            c.sport
        );
        if !send_frame(s, &Self::result(RESULT_OK), tag) {
            drop(sk);
            self.close_conn(&c, true);
            return;
        }
        drop(sk);
        self.pump(&c);
    }

    fn client(&self, mut s: TcpStream) {
        logging::console::MUXD.enter();
        let _ = s.set_nodelay(true);
        let _ = socket2::SockRef::from(&s).set_send_buffer_size(4 << 20);
        let mut listening = None;
        while let Some((req, tag)) = recv_request(&mut s) {
            let ty = req.get_string("MessageType").unwrap_or_default().to_string();
            match ty.as_str() {
                "ListDevices" => {
                    let list = if self.attached.load(Ordering::SeqCst) {
                        vec![Node::Dict(self.attached_msg())]
                    } else {
                        Vec::new()
                    };
                    if !send_frame(&mut s, &doc(vec![kv("DeviceList", Node::Array(list))]), tag) {
                        break;
                    }
                }
                "Listen" => {
                    let mut l = self.listeners.lock().unwrap();
                    send_frame(&mut s, &Self::result(RESULT_OK), tag);
                    if self.attached.load(Ordering::SeqCst) {
                        send_frame(&mut s, &doc(self.attached_msg()), 0);
                    }
                    if let Ok(c) = s.try_clone() {
                        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
                        l.push((id, c));
                        listening = Some(id);
                    }
                }
                "Connect" => {
                    self.handle_connect(&mut s, &req, tag);
                    break; // the socket was a pipe (or the connect failed): done
                }
                _ => {
                    logging::verbose!(logging::console::mirror(); "unsupported request '{ty}'");
                    if !send_frame(&mut s, &Self::result(RESULT_BAD_COMMAND), tag) {
                        break;
                    }
                }
            }
        }
        if let Some(id) = listening {
            self.listeners.lock().unwrap().retain(|(i, _)| *i != id);
        }
        let _ = s.shutdown(Shutdown::Both);
    }

    fn on_tcp(&self, t: &[u8]) {
        if t.len() < 20 {
            return;
        }
        let our_port = rbe16(&t[2..]);
        let seq = rbe32(&t[4..]);
        let flags = t[13];
        let off = (t[12] >> 4) as usize * 4;
        let Some(c) = self.conns.lock().unwrap().0.get(&our_port).cloned() else {
            return;
        };
        if flags & ACK != 0 {
            c.on_peer_ack(rbe32(&t[8..]), (rbe16(&t[14..]) as u32) << 8);
        }
        if flags & RST != 0 {
            if c.st.load(Ordering::Acquire) == ST_SYN_SENT {
                logging::verbose!(logging::console::mirror(); "device refused port {}", c.dport);
            }
            self.close_conn(&c, false);
            return;
        }
        if c.st.load(Ordering::Acquire) == ST_SYN_SENT {
            if flags & (SYN | ACK) == (SYN | ACK) {
                c.ack.store(seq.wrapping_add(1), Ordering::Release);
                c.syn_ok.store(true, Ordering::Release);
                c.st.store(ST_OPEN, Ordering::Release);
                self.queue_ack(&c);
                c.signal_syn();
            }
            return;
        }
        if t.len() > off && c.st.load(Ordering::Acquire) == ST_OPEN {
            let sent = {
                let _g = c.send_mu.lock().unwrap();
                c.st.load(Ordering::Acquire) == ST_OPEN && (&c.s).write_all(&t[off..]).is_ok()
            };
            if !sent {
                self.close_conn(&c, true);
                return;
            }
            c.ack.fetch_add((t.len() - off) as u32, Ordering::Release);
            self.queue_ack(&c);
        }
        if flags & FIN != 0 {
            self.close_conn(&c, true);
        }
    }

    fn demux(&self, buf: &mut Vec<u8>, p: &[u8]) -> bool {
        buf.extend_from_slice(p);
        let mut pos = 0usize;
        while buf.len() - pos >= 16 {
            let h = &buf[pos..];
            let len = rbe32(&h[4..]) as usize;
            if !(16..=(1 << 20)).contains(&len) {
                return false;
            }
            if buf.len() - pos < len {
                break;
            }
            let proto = rbe32(h);
            self.rx_seq.store(rbe16(&h[12..]), Ordering::Relaxed);
            if proto == PROTO_TCP {
                let seg = h[16..len].to_vec();
                self.on_tcp(&seg);
            } else if proto == PROTO_CONTROL && len > 17 {
                logging::warn!(logging::console::mirror();
                    "device control message: {}",
                    String::from_utf8_lossy(&h[17..len])
                );
            }
            pos += len;
        }
        buf.drain(..pos);
        true
    }

    fn attach(&self) -> Result<(), String> {
        let a = libusb0::api();
        let lock = UsbConfigLock::default();
        if !lock.held() {
            return Err("configuration lock busy".into());
        }
        let d = open_apple(&self.args.serial)?;
        let close = |e: String| {
            unsafe { (a.usb_close)(d.h) };
            Err(e)
        };
        let active = active_configuration(d.h);
        let mut m = MuxLayout::default();
        for c in &d.configs {
            let x = find_mux(c);
            if x.found && x.config_value as i32 == active {
                m = x;
            }
        }
        if !m.found {
            if qt_of(&d).found {
                // QuickTime mode without the usbmux interface: the mirror is mid-switch (or crashed)
                return close(format!(
                    "phone in screen capture mode, configuration {active} has no usbmux interface"
                ));
            }
            for c in &d.configs {
                let x = find_mux(c);
                if x.found && !x.has_qt && (!m.found || x.config_value < m.config_value) {
                    m = x;
                }
            }
            if !m.found {
                return close("no configuration with a usbmux interface".into());
            }
            let r = unsafe { (a.usb_set_configuration)(d.h, m.config_value as i32) };
            logging::info!(logging::console::mirror();
                "phone in configuration {active}; set configuration {} (usbmux): {r}",
                m.config_value
            );
            if r < 0 {
                return close(format!("set configuration failed: {}", a.last_error()));
            }
        }
        if unsafe { (a.usb_claim_interface)(d.h, m.iface as i32) } < 0 {
            return close(format!(
                "usbmux interface {} is in use (ContinuityScreen started before csmuxd holds it)",
                m.iface
            ));
        }
        let mut v = [0u8; 20];
        be32(&mut v, PROTO_VERSION);
        be32(&mut v[4..], 20);
        be32(&mut v[8..], 2);
        let mut inb = vec![0u8; self.read_size as usize];
        let r =
            unsafe { (a.usb_bulk_write)(d.h, m.ep_out as i32, v.as_mut_ptr() as *mut _, 20, 1000) };
        let got = if r == 20 {
            unsafe {
                (a.usb_bulk_read)(
                    d.h,
                    m.ep_in as i32,
                    inb.as_mut_ptr() as *mut _,
                    inb.len() as i32,
                    2000,
                )
            }
        } else {
            -1
        };
        if got < 16 || rbe32(&inb) != PROTO_VERSION || rbe32(&inb[8..]) < 2 {
            unsafe { (a.usb_release_interface)(d.h, m.iface as i32) };
            return close(format!(
                "usbmux VERSION exchange failed (write {r}, read {got})"
            ));
        }
        let mut dh = self.dev.lock().unwrap();
        *dh = DevHandle {
            h: d.h,
            ep_in: m.ep_in,
            ep_out: m.ep_out,
            iface: m.iface,
            tx_seq: 0,
        };
        self.rx_seq.store(0xFFFF, Ordering::Relaxed);
        if !self.write_mux(&mut dh, PROTO_SETUP, &[0x07]) {
            unsafe {
                (a.usb_release_interface)(d.h, m.iface as i32);
                (a.usb_close)(d.h);
            }
            dh.h = std::ptr::null_mut();
            return Err("usbmux SETUP failed".into());
        }
        {
            let mut i = self.info.lock().unwrap();
            i.serial = d.serial.clone();
            i.udid = if d.serial.len() == 24 {
                format!("{}-{}", &d.serial[..8], &d.serial[8..])
            } else {
                d.serial.clone()
            };
            i.pid = d.product_id();
            i.location = d.bus_location();
            self.generation.fetch_add(1, Ordering::SeqCst);
            logging::info!(logging::console::mirror();
                "phone {} attached: configuration {}, usbmux interface {} (IN 0x{:02X}, OUT 0x{:02X})",
                i.udid,
                m.config_value,
                m.iface,
                m.ep_in,
                m.ep_out
            );
        }
        Ok(())
    }

    fn detach(&self) {
        self.attached.store(false, Ordering::SeqCst);
        let all: Vec<Arc<Conn>> = self.conns.lock().unwrap().0.values().cloned().collect();
        for c in &all {
            self.close_conn(c, false);
        }
        self.notify_listeners(false);
        let mut d = self.dev.lock().unwrap();
        if !d.h.is_null() {
            unsafe {
                (libusb0::api().usb_release_interface)(d.h, d.iface as i32);
                (libusb0::api().usb_close)(d.h);
            }
        }
        d.h = std::ptr::null_mut();
    }

    /// The attached phone is shared with WSL now: the read loop ends and [`Self::detach`] closes
    /// the handle, so usbipd can restart the device for its attach.
    fn wsl_release(&self) -> bool {
        if !WSL_HOLD_ANY.load(Ordering::Relaxed) {
            return false;
        }
        let serial = self.info.lock().unwrap().serial.clone();
        let held = wsl_hold();
        if !keeps_off(held.as_deref(), &serial) {
            return false;
        }
        logging::info!(logging::console::mirror();
            "phone {serial} is shared with WSL (usbipd): releasing it (handle closed)"
        );
        true
    }

    /// The mirror holds the config lock while switching modes; reads on a deselected config hang.
    fn config_change_pending(&self) -> bool {
        let w = unsafe { WaitForSingleObject(self.cfg_mutex, 0) };
        if w == WAIT_TIMEOUT {
            return true;
        }
        if w == WAIT_OBJECT_0 || w == WAIT_ABANDONED {
            unsafe {
                let _ = ReleaseMutex(self.cfg_mutex);
            }
        }
        false
    }

    fn read_loop(&self) {
        let a = libusb0::api();
        let n = self.reads as usize;
        let mut ctx: Vec<*mut c_void> = vec![std::ptr::null_mut(); n];
        let mut bufs: Vec<Vec<u8>> = (0..n).map(|_| vec![0u8; self.read_size as usize]).collect();
        let (h, ep_in) = {
            let d = self.dev.lock().unwrap();
            (d.h, d.ep_in)
        };
        let mut ok = true;
        for i in 0..n {
            if !ok {
                break;
            }
            ok = unsafe {
                (a.usb_bulk_setup_async)(h, &mut ctx[i], ep_in) >= 0
                    && (a.usb_submit_async)(
                        ctx[i],
                        bufs[i].as_mut_ptr() as *mut _,
                        self.read_size as i32,
                    ) >= 0
            };
        }
        let mut dm = Vec::new();
        self.attached.store(true, Ordering::SeqCst);
        self.notify_listeners(true);
        let mut i = 0usize;
        while ok && !logging::console::mirror().quit() {
            if self.wsl_release() {
                break;
            }
            let mut r;
            let mut yielded = false;
            let mut released = false;
            loop {
                r = unsafe { (a.usb_reap_async_nocancel)(ctx[i], 100) };
                if r != TIMED_OUT || logging::console::mirror().quit() {
                    break;
                }
                if self.config_change_pending() {
                    yielded = true;
                    break;
                }
                if self.wsl_release() {
                    released = true;
                    break;
                }
            }
            if released {
                break;
            }
            if yielded {
                logging::info!(logging::console::mirror();
                    "ContinuityScreen is reconfiguring the phone; detaching until it is done"
                );
                break;
            }
            if r < 0 {
                if r != TIMED_OUT {
                    logging::info!(logging::console::mirror(); "phone lost (read {r}: {})", a.last_error());
                }
                break;
            }
            let data = bufs[i][..r as usize].to_vec();
            if !self.demux(&mut dm, &data) {
                logging::warn!(logging::console::mirror(); "usbmux stream out of sync; reattaching");
                break;
            }
            if unsafe {
                (a.usb_submit_async)(
                    ctx[i],
                    bufs[i].as_mut_ptr() as *mut _,
                    self.read_size as i32,
                )
            } < 0
            {
                break;
            }
            i = (i + 1) % n;
        }
        for c in ctx.iter_mut() {
            if !c.is_null() {
                unsafe {
                    (a.usb_cancel_async)(*c);
                    (a.usb_reap_async)(*c, 200); // the IRP must be finished before its OVERLAPPED is freed
                    (a.usb_free_async)(c);
                }
            }
        }
        bufs.clear();
    }

    fn device_thread(&self) {
        set_attach_error("");
        logging::console::MUXD.enter();
        let _hot = self
            .args
            .high
            .then(|| tetherly_windows::thread::hot(&hot_muxd()));
        let mut last_why = String::new();
        while !logging::console::mirror().quit() {
            if keeps_off(wsl_hold().as_deref(), &self.args.serial) {
                if last_why != WSL_HELD {
                    set_attach_error(WSL_HELD);
                    logging::info!(logging::console::mirror(); "{WSL_HELD}");
                    last_why = WSL_HELD.into();
                }
                // woken by [`set_wsl_hold`]; the timeout only re-checks quit
                let g = WSL_HOLD.lock().unwrap_or_else(|e| e.into_inner());
                if g.is_some() {
                    let _ = WSL_HOLD_CV.wait_timeout(g, std::time::Duration::from_millis(500));
                }
                continue;
            }
            if let Err(why) = self.attach() {
                if why != last_why {
                    set_attach_error(&why);
                    logging::info!(logging::console::mirror(); "waiting for the phone: {why}");
                }
                // an absent phone is a cheap scan; a busy interface is polled slowly
                let slow = why.contains("in use") || why.contains("capture mode");
                last_why = why;
                std::thread::sleep(std::time::Duration::from_millis(if slow {
                    1000
                } else {
                    100
                }));
                continue;
            }
            last_why.clear();
            set_attach_error("");
            self.read_loop();
            self.detach();
        }
    }
}

/// The phone usbipd-win shares with WSL (its flat serial, `*` for any Apple device): csmuxd lets
/// go of it and does not open it again until the app clears the hold ([`set_wsl_hold`]).
static WSL_HOLD: Mutex<Option<String>> = Mutex::new(None);
static WSL_HOLD_CV: Condvar = Condvar::new();
/// Fast check for the read loop: a hold is set.
static WSL_HOLD_ANY: AtomicBool = AtomicBool::new(false);

/// Sets (Some: the phone's serial, or `*`) or clears (None) the WSL hold. True when it changed.
/// An attached phone that matches is released within ~100 ms (handle closed, clients told it
/// detached, as on unplug); the attach loop then keeps off it and resumes once cleared.
pub fn set_wsl_hold(serial: Option<String>) -> bool {
    let mut g = WSL_HOLD.lock().unwrap_or_else(|e| e.into_inner());
    if *g == serial {
        return false;
    }
    WSL_HOLD_ANY.store(serial.is_some(), Ordering::SeqCst);
    *g = serial;
    WSL_HOLD_CV.notify_all();
    true
}

/// The current WSL hold (see [`set_wsl_hold`]).
pub fn wsl_hold() -> Option<String> {
    WSL_HOLD.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Pure: csmuxd keeps off the phone `serial` (empty: whichever Apple device it would open) while
/// `held` is set. Without a serial the phone cannot be told apart before opening it, and opening
/// it is what blocks usbipd's attach, so any hold keeps csmuxd off.
pub fn keeps_off(held: Option<&str>, serial: &str) -> bool {
    match held {
        None => false,
        Some(h) => {
            h == "*"
                || serial.is_empty()
                || usbmux::flat_serial(h).eq_ignore_ascii_case(&usbmux::flat_serial(serial))
        }
    }
}

const WSL_HELD: &str = "the phone is shared with WSL (usbipd): csmuxd keeps off it until it comes back";

static ATTACH_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn set_attach_error(why: &str) {
    *ATTACH_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = why.to_string();
}

/// Why csmuxd has no phone attached right now (empty: attached, or not running).
pub fn attach_error() -> String {
    ATTACH_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Apple device with libusb0 as function driver (the service alone may be left behind).
pub fn phone_on_libusb0() -> bool {
    use windows::Win32::System::Registry::*;
    use windows::core::{HSTRING, PCWSTR, w};
    unsafe {
        let mut usb = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Enum\\USB"),
            None,
            KEY_ENUMERATE_SUB_KEYS,
            &mut usb,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let enum_keys = |k: HKEY| {
            let mut out = Vec::new();
            for i in 0.. {
                let mut name = [0u16; 256];
                let mut n = 256u32;
                if RegEnumKeyExW(
                    k,
                    i,
                    Some(windows::core::PWSTR(name.as_mut_ptr())),
                    &mut n,
                    None,
                    None,
                    None,
                    None,
                ) != ERROR_SUCCESS
                {
                    break;
                }
                out.push(String::from_utf16_lossy(&name[..n as usize]));
            }
            out
        };
        let mut found = false;
        for dev in enum_keys(usb) {
            if !dev.to_ascii_uppercase().starts_with("VID_05AC&PID_") || dev.contains("&MI_") {
                continue;
            }
            let mut d = HKEY::default();
            if RegOpenKeyExW(
                usb,
                &HSTRING::from(dev.as_str()),
                None,
                KEY_ENUMERATE_SUB_KEYS,
                &mut d,
            ) != ERROR_SUCCESS
            {
                continue;
            }
            for inst in enum_keys(d) {
                let mut svc = [0u16; 64];
                let mut sz = std::mem::size_of_val(&svc) as u32;
                if RegGetValueW(
                    d,
                    &HSTRING::from(inst.as_str()),
                    w!("Service"),
                    RRF_RT_REG_SZ,
                    None,
                    Some(svc.as_mut_ptr() as *mut c_void),
                    Some(&mut sz),
                ) == ERROR_SUCCESS
                    && String::from_utf16_lossy(&svc)
                        .trim_end_matches('\0')
                        .eq_ignore_ascii_case("libusb0")
                {
                    found = true;
                    break;
                }
            }
            let _ = RegCloseKey(d);
            if found {
                break;
            }
        }
        let _ = RegCloseKey(usb);
        let _ = PCWSTR::null();
        found
    }
}

fn process_name(pid: u32) -> String {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let mut n = String::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return n;
        };
        let mut pe = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut pe).is_ok();
        while ok {
            if pe.th32ProcessID == pid {
                n = String::from_utf16_lossy(&pe.szExeFile)
                    .trim_end_matches('\0')
                    .to_string();
            }
            ok = Process32NextW(snap, &mut pe).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    n
}

fn listen_socket() -> Option<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    use std::os::windows::io::AsRawSocket;
    let ls = Socket::new(Domain::IPV4, Type::STREAM, None).ok()?;
    unsafe {
        use windows::Win32::Networking::WinSock::*;
        let one: i32 = 1;
        setsockopt(
            SOCKET(ls.as_raw_socket() as usize),
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(std::slice::from_raw_parts(
                &one as *const i32 as *const u8,
                4,
            )),
        );
    }
    let addr = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, PORT);
    if ls.bind(&addr.into()).is_ok() && ls.listen(16).is_ok() {
        return Some(ls.into());
    }
    drop(ls);
    let pid = listener_pid(PORT, false);
    let name = if pid != 0 {
        process_name(pid)
    } else {
        "?".into()
    };
    logging::error!(logging::console::mirror(); "127.0.0.1:{} is in use by {name} (pid {pid})", PORT);
    None
}

/// EcoQoS execution speed off; the timer bit stays as the shared guard set it.
fn throttling_off() {
    process::set_throttling_mask(
        unsafe { GetCurrentProcess() },
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    );
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Runs until the muxd channel quits: 0 (also if another runs), 1 no DLL, 2 port, 3 worker.
pub fn run_muxd(args: MuxdArgs) -> i32 {
    logging::console::MUXD.enter();
    let single = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(tetherly_windows::instance::wide(MUXD_MUTEX).as_ptr())) };
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let _instance = single.ok().map(HandleGuard);
    if already {
        logging::info!(logging::console::mirror(); "csmuxd is already running");
        return 0;
    }
    // HIGH at most, never REALTIME: it relays every usbmux byte, like Apple's service
    let _tuning = acquire_muxd(args.high);
    if let Err(e) = libusb0::load() {
        logging::error!(logging::console::mirror(); "{e}");
        return 1;
    }
    let cfg_mutex = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(tetherly_windows::instance::wide(USB_CONFIG_MUTEX).as_ptr())) }.unwrap_or_default();
    let _cfg = HandleGuard(cfg_mutex);
    let Some(ls) = listen_socket() else {
        return 2;
    };
    let m = Arc::new(Muxd {
        reads: env_u("CSMUXD_READS", 4).clamp(1, 16),
        read_size: env_u("CSMUXD_READ_KB", 64).clamp(16, 1024) * 1024,
        window: env_u("CSMUXD_WINDOW_KB", 512).clamp(64, 8192) * 1024,
        args,
        attached: AtomicBool::new(false),
        generation: AtomicU64::new(0),
        dev_id: 1,
        info: Mutex::new(DevInfo::default()),
        conns: Mutex::new((HashMap::new(), 1)),
        listeners: Mutex::new(Vec::new()),
        next_client: AtomicU64::new(1),
        clients: Mutex::new(HashMap::new()),
        out: Mutex::new(VecDeque::new()),
        out_cv: Condvar::new(),
        rx_seq: AtomicU16::new(0xFFFF),
        dev: Mutex::new(DevHandle {
            h: std::ptr::null_mut(),
            ep_in: 0,
            ep_out: 0,
            iface: 0,
            tx_seq: 0,
        }),
        cfg_mutex,
    });
    logging::info!(logging::console::mirror();
        "csmuxd: usbmuxd on 127.0.0.1:{} (reads {} x {} KB, window {} KB)",
        PORT,
        m.reads,
        m.read_size / 1024,
        m.window / 1024
    );
    logging::console::mirror().ready("");
    let mut threads = Vec::new();
    let m1 = m.clone();
    threads.push(
        std::thread::Builder::new()
            .name("usb-writer".into())
            .spawn(move || m1.writer())
            .expect("writer"),
    );
    let high = m.args.high;
    threads.push(
        std::thread::Builder::new()
            .name("housekeeping".into())
            .spawn(move || {
                logging::console::MUXD.enter();
                // every 2 s: re-assert HIGH and power throttling off while this run holds them
                while !logging::console::mirror().quit() {
                    if high {
                        unsafe {
                            let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
                        }
                    }
                    throttling_off();
                    for _ in 0..20 {
                        if logging::console::mirror().quit() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
            })
            .expect("housekeeping"),
    );
    let m2 = m.clone();
    let dev = std::thread::Builder::new()
        .name("device".into())
        .spawn(move || m2.device_thread())
        .expect("device");
    let mut clients: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let _ = ls.set_nonblocking(true);
    while !logging::console::mirror().quit() {
        match ls.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                let id = m.next_client.fetch_add(1, Ordering::Relaxed);
                if let Ok(c) = s.try_clone() {
                    m.clients.lock().unwrap().insert(id, c);
                }
                let m3 = m.clone();
                if let Ok(t) = std::thread::Builder::new()
                    .name("client".into())
                    .spawn(move || {
                        m3.client(s);
                        m3.clients.lock().unwrap().remove(&id);
                    })
                {
                    clients.push(t);
                }
                clients.retain(|t| !t.is_finished());
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    drop(ls);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !dev.is_finished() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let dev_ok = dev.is_finished();
    for (_, s) in m.clients.lock().unwrap().drain() {
        let _ = s.shutdown(Shutdown::Both);
    }
    let mut panicked = false;
    if dev_ok {
        panicked |= dev.join().is_err();
    } else {
        logging::error!(logging::console::mirror(); "csmuxd device thread did not stop within 10 s");
        std::mem::forget(dev);
    }
    for t in threads.into_iter().chain(clients) {
        panicked |= t.join().is_err();
    }
    logging::info!(logging::console::mirror(); "csmuxd stopped");
    if panicked || !dev_ok { 3 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    fn test_muxd() -> Arc<Muxd> {
        Arc::new(Muxd {
            args: MuxdArgs {
                serial: String::new(),
                verbose: false,
                high: false,
            },
            reads: 4,
            read_size: 65536,
            window: 512 * 1024,
            attached: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            dev_id: 1,
            info: Mutex::new(DevInfo::default()),
            conns: Mutex::new((HashMap::new(), 1)),
            listeners: Mutex::new(Vec::new()),
            next_client: AtomicU64::new(1),
            clients: Mutex::new(HashMap::new()),
            out: Mutex::new(VecDeque::new()),
            out_cv: Condvar::new(),
            rx_seq: AtomicU16::new(0xFFFF),
            dev: Mutex::new(DevHandle {
                h: std::ptr::null_mut(),
                ep_in: 0,
                ep_out: 0,
                iface: 0,
                tx_seq: 0,
            }),
            cfg_mutex: HANDLE::default(),
        })
    }

    #[test]
    fn wsl_hold_keeps_csmuxd_off_the_shared_phone() {
        let sn = "000081100000000000000002";
        assert!(!keeps_off(None, sn));
        assert!(!keeps_off(None, ""));
        assert!(keeps_off(Some(sn), sn));
        // instance ids drop the '-' a USB serial string may carry; case does not matter
        assert!(keeps_off(Some(sn), "00008110-0000000000000002"));
        assert!(keeps_off(Some("*"), sn));
        // no serial to tell phones apart before opening one: any hold keeps csmuxd off
        assert!(keeps_off(Some(sn), ""));
        // another phone stays served
        assert!(!keeps_off(Some(sn), "00008030001122334455667E"));
        assert!(!WSL_HELD.contains('\u{2014}') && !WSL_HELD.contains('\u{2013}'));
    }

    #[test]
    fn wsl_hold_reports_changes_only() {
        assert!(set_wsl_hold(Some("ABC".into())));
        assert!(!set_wsl_hold(Some("ABC".into())));
        assert_eq!(wsl_hold().as_deref(), Some("ABC"));
        assert!(WSL_HOLD_ANY.load(Ordering::SeqCst));
        assert!(set_wsl_hold(None));
        assert!(!set_wsl_hold(None));
        assert!(!WSL_HOLD_ANY.load(Ordering::SeqCst));
    }

    fn req(ty: &str, ints: &[(&str, i64)]) -> String {
        let mut kv = vec![super::kv("MessageType", ty)];
        kv.extend(ints.iter().map(|(k, v)| super::kv(k, *v)));
        doc(kv)
    }

    fn reply(c: &mut TcpStream) -> (String, Node, u32) {
        let (body, tag) = usbmux::recv_frame(c, MAX_REQUEST).unwrap();
        let x = String::from_utf8(body).unwrap();
        let n = plist::parse(x.as_bytes()).unwrap();
        (x, n, tag)
    }

    #[test]
    fn client_protocol_without_device() {
        let m = test_muxd();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let m2 = m.clone();
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let (s, _) = l.accept().unwrap();
                m2.client(s);
            }
        });
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        assert!(send_frame(&mut c, &req("ListDevices", &[]), 7));
        let (x, _, tag) = reply(&mut c);
        assert_eq!(tag, 7);
        assert!(x.ends_with("<plist version=\"1.0\">\n<dict><key>DeviceList</key><array></array></dict>\n</plist>\n"));
        assert!(send_frame(&mut c, &req("ReadBUID", &[]), 8));
        assert_eq!(reply(&mut c).1.get_int("Number"), Some(1));
        assert!(send_frame(&mut c, &req("Listen", &[]), 9));
        assert_eq!(reply(&mut c).1.get_int("Number"), Some(0));
        assert_eq!(m.listeners.lock().unwrap().len(), 1);
        drop(c);
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let ex = [("DeviceID", 1), ("PortNumber", 62078u16.swap_bytes() as i64)];
        assert!(send_frame(&mut c, &req("Connect", &ex), 3));
        assert_eq!(reply(&mut c).1.get_int("Number"), Some(2)); // BadDevice: nothing attached
        srv.join().unwrap();
        assert_eq!(m.listeners.lock().unwrap().len(), 0);
    }

    #[test]
    fn segments_never_multiple_of_512() {
        let m = test_muxd();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let s = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let c = Arc::new(Conn {
            sport: 1,
            dport: 2,
            s,
            ack: AtomicU32::new(0),
            seq: AtomicU32::new(1),
            snd_nxt: AtomicU32::new(0),
            send_mu: Mutex::new(()),
            st: AtomicU8::new(ST_OPEN),
            ack_queued: AtomicBool::new(false),
            syn_done: (Mutex::new(false), Condvar::new()),
            syn_ok: AtomicBool::new(true),
            generation: 0,
            peer_acked: AtomicU32::new(0),
            peer_win: AtomicU32::new(0),
            win_cv: (Mutex::new(()), Condvar::new()),
        });
        let data = vec![0u8; 100_000];
        m.queue_tcp(&c, ACK, &data);
        let q = m.out.lock().unwrap();
        let total: usize = q.iter().map(|i| i.data.len()).sum();
        assert_eq!(total, data.len());
        assert!(
            q.iter()
                .all(|i| (36 + i.data.len()) % 512 != 0 && i.data.len() <= MAX_SEGMENT)
        );
        assert_eq!(c.seq.load(Ordering::Relaxed), 1 + data.len() as u32);
    }
}
