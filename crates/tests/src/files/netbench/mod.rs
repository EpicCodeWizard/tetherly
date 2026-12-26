//! The wireless speed test server the app's "Wireless speed test" talks to:
//! TCP control 47100, TCP data 47101, UDP 47102, Bonjour and the hotspot beacon.

use windows_mic as windows;

pub mod hostap;
pub mod net;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const CONTROL_PORT: u16 = 47100;
pub const TCP_PORT: u16 = 47101;
pub const UDP_PORT: u16 = 47102;
pub const SERVICE: &str = "_tetherbench._tcp";

#[derive(Default)]
pub struct Run {
    bytes: AtomicI64,
    first: Mutex<Option<(Instant, Instant)>>,
    udp_packets: AtomicI64,
    udp_sent: AtomicI64,
    open: AtomicI32,
    opened: AtomicI32,
}

impl Run {
    fn count(&self, n: usize) {
        let now = Instant::now();
        let mut g = self.first.lock().unwrap();
        *g = Some(match *g {
            None => (now, now),
            Some((f, _)) => (f, now),
        });
        self.bytes.fetch_add(n as i64, Ordering::SeqCst);
    }
    fn micros(&self) -> i64 {
        self.first.lock().unwrap().map_or(0, |(f, l)| (l - f).as_micros() as i64)
    }
}

pub type Out = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Server {
    runs: Mutex<HashMap<String, Arc<Run>>>,
    allowed: Mutex<Vec<IpAddr>>,
    pub stop: AtomicBool,
    out: Out,
    /// Joined by `Running::shutdown`.
    workers: Mutex<Vec<JoinHandle<()>>>,
}

/// Reads retry on a short timeout until the server stops, so handlers end promptly.
struct StopStream {
    tcp: TcpStream,
    server: Arc<Server>,
}

impl Read for StopStream {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.tcp.read(out) {
                Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                    if self.server.stop.load(Ordering::SeqCst) {
                        return Err(e);
                    }
                }
                r => return r,
            }
        }
    }
}

impl Write for StopStream {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.tcp.write(data) {
                Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                    if self.server.stop.load(Ordering::SeqCst) {
                        return Err(e);
                    }
                }
                r => return r,
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

static LOG_PATH: OnceLock<String> = OnceLock::new();

fn log_to(out: &Out, s: &str) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!("{:02}:{:02}:{:02}.{:03} {s}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    out(&line);
    let p = LOG_PATH.get_or_init(|| files_windows::path_util::windows_join(&files_windows::folders::tether_root(), "netbench.log"));
    if let Some(dir) = std::path::Path::new(p).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{line}");
    }
}

fn normalize(a: IpAddr) -> IpAddr {
    match a {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(a),
        v4 => v4,
    }
}

/// Private, loopback, link-local and carrier-grade NAT ranges count as local.
pub fn is_public(a: IpAddr) -> bool {
    match normalize(a) {
        IpAddr::V4(v) => {
            let b = v.octets();
            !(v.is_loopback()
                || b[0] == 10
                || (b[0] == 172 && (16..=31).contains(&b[1]))
                || (b[0] == 192 && b[1] == 168)
                || (b[0] == 169 && b[1] == 254)
                || (b[0] == 100 && (64..=127).contains(&b[1])))
        }
        IpAddr::V6(v) => {
            let s = v.segments()[0];
            !(v.is_loopback() || (s & 0xffc0) == 0xfe80 || (s & 0xffc0) == 0xfec0 || (s & 0xfe00) == 0xfc00)
        }
    }
}

fn read_line(s: &mut impl Read) -> Option<String> {
    let mut out = Vec::new();
    let mut one = [0u8; 1];
    while out.len() < 65536 {
        match s.read(&mut one) {
            Ok(1) => {
                if one[0] == b'\n' {
                    return Some(String::from_utf8_lossy(&out).into_owned());
                }
                out.push(one[0]);
            }
            _ => return (!out.is_empty()).then(|| String::from_utf8_lossy(&out).into_owned()),
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

impl Server {
    pub fn new(out: Out) -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::default(),
            allowed: Mutex::default(),
            stop: AtomicBool::new(false),
            out,
            workers: Mutex::default(),
        })
    }

    fn log(&self, s: &str) {
        log_to(&self.out, s);
    }

    fn spawn(&self, f: impl FnOnce() + Send + 'static) {
        let mut w = self.workers.lock().unwrap();
        w.retain(|h| !h.is_finished());
        w.push(std::thread::spawn(f));
    }

    pub fn run_for(&self, id: &str) -> Arc<Run> {
        self.runs.lock().unwrap().entry(id.to_string()).or_default().clone()
    }

    fn allowed(&self, a: IpAddr) -> bool {
        !is_public(a) || self.allowed.lock().unwrap().contains(&normalize(a))
    }

    fn handle_control(&self, mut s: StopStream, from: IpAddr) {
        let mut peer = "?".to_string();
        let mut ok = !is_public(from); // internet peers only after HELLO with the token
        while let Some(line) = read_line(&mut s) {
            let (cmd, arg) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            if !ok && cmd != "HELLO" {
                return;
            }
            let reply = match cmd {
                "HELLO" => {
                    // no token is ever issued (no UPnP), so an internet peer is refused
                    let mut h = arg.splitn(2, ' ');
                    let _token = h.next();
                    peer = h.next().unwrap_or("phone").to_string();
                    if is_public(from) {
                        self.log(&format!("refused {from}: wrong token"));
                        return;
                    }
                    ok = true;
                    self.allowed.lock().unwrap().push(normalize(from));
                    self.log(&format!("{peer} connected from {from}"));
                    format!("OK {}", hostap::machine_name())
                }
                "PUBLIC" => {
                    self.log("no internet test: UPnP is not part of this build");
                    "PUBLIC none UPnP is not part of this build".into()
                }
                "UNPUBLIC" => "OK".into(),
                "HOSTAP" => match hostap::start_host_ap() {
                    Ok((ssid, pass)) => {
                        self.log(&format!("hosting Wi-Fi \"{ssid}\" password {pass}"));
                        format!("HOSTAP {ssid} {pass}")
                    }
                    Err(why) => {
                        self.log(&format!("cannot host a network: {why}"));
                        format!("HOSTAP none {why}")
                    }
                },
                "MOBILEHOTSPOT" => match hostap::start_mobile_hotspot() {
                    Ok((ssid, pass)) => {
                        self.log(&format!("Mobile hotspot on: \"{ssid}\" password {pass}"));
                        format!("MOBILEHOTSPOT {ssid}\t{pass}")
                    }
                    Err(why) => {
                        self.log(&format!("cannot start Mobile hotspot: {why}"));
                        format!("MOBILEHOTSPOT none {why}")
                    }
                },
                "MOBILEHOTSPOTSTOP" => {
                    hostap::stop_mobile_hotspot(false);
                    "OK".into()
                }
                "RTCOFFER" => "RTCANSWER none".into(),
                "SWITCHTOHOSTAP" => {
                    // tell the phone the next network first; the switch drops the link
                    let (ssid, pass) = hostap::prepare();
                    let out = self.out.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(1500));
                        hostap::stop_mobile_hotspot(true); // one hosted network at a time
                        match hostap::start_host_ap() {
                            Ok((s, p)) => log_to(&out, &format!("hosting Wi-Fi \"{s}\" password {p}")),
                            Err(why) => log_to(&out, &format!("cannot host a network: {why}")),
                        }
                    });
                    format!("HOSTAP {ssid} {pass}")
                }
                "HOSTAPSTOP" => {
                    hostap::stop_host_ap();
                    self.log("stopped hosting Wi-Fi");
                    "OK".into()
                }
                "PING" => format!("PONG {arg}"),
                "STAT" => {
                    let r = self.run_for(arg);
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_millis(3000)
                        && (r.open.load(Ordering::SeqCst) > 0
                            || (r.opened.load(Ordering::SeqCst) == 0 && r.udp_packets.load(Ordering::SeqCst) == 0))
                    {
                        std::thread::sleep(Duration::from_millis(20));
                        if r.opened.load(Ordering::SeqCst) == 0 && t.elapsed() > Duration::from_millis(600) {
                            break; // UDP-only run
                        }
                    }
                    format!(
                        "STAT {} {} {} {}",
                        r.bytes.load(Ordering::SeqCst),
                        r.micros(),
                        r.udp_packets.load(Ordering::SeqCst),
                        r.udp_sent.load(Ordering::SeqCst)
                    )
                }
                "REPORT" => {
                    let mut lines = Vec::new();
                    while let Some(l) = read_line(&mut s) {
                        if l == "END" {
                            break;
                        }
                        lines.push(l);
                    }
                    self.log(&format!("results from {peer}:"));
                    for l in lines {
                        self.log(&format!("  {l}"));
                    }
                    "OK".into()
                }
                _ => "ERR".into(),
            };
            if s.write_all(format!("{reply}\n").as_bytes()).is_err() {
                return;
            }
        }
    }

    fn handle_data(&self, mut s: StopStream) {
        let Some(line) = read_line(&mut s) else { return };
        let p: Vec<&str> = line.split(' ').collect();
        match p[0] {
            "UP" if p.len() > 1 => {
                let r = self.run_for(p[1]);
                r.opened.fetch_add(1, Ordering::SeqCst);
                r.open.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 1 << 20];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    r.count(n);
                }
                r.open.fetch_sub(1, Ordering::SeqCst);
                let _ = s.write_all(b"K"); // the phone waits for this before stopping its clock
            }
            "DOWN" if p.len() > 2 => {
                let ms = p[2].parse::<i64>().unwrap_or(0).clamp(0, 10000) as u64;
                let mut buf = vec![0u8; 1 << 20];
                let _ = getrandom::fill(&mut buf);
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(ms) && !self.stop.load(Ordering::SeqCst) {
                    if s.write_all(&buf).is_err() {
                        break;
                    }
                }
            }
            "ECHO" => {
                let mut b = [0u8; 8];
                while s.read_exact(&mut b).is_ok() {
                    if s.write_all(&b).is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    fn serve_udp(self: &Arc<Self>, sock: UdpSocket) {
        let sock = Arc::new(sock);
        let mut buf = vec![0u8; 65536];
        while !self.stop.load(Ordering::SeqCst) {
            let Ok((n, from)) = sock.recv_from(&mut buf) else { continue }; // ICMP from an old peer
            if n < 1 || !self.allowed(from.ip()) {
                continue;
            }
            match buf[0] {
                b'U' if n >= 9 => {
                    let id = u32::from_le_bytes(buf[1..5].try_into().unwrap());
                    let r = self.run_for(&id.to_string());
                    r.count(n);
                    r.udp_packets.fetch_add(1, Ordering::SeqCst);
                }
                b'P' => {
                    let _ = sock.send_to(&buf[..n], from);
                }
                b'D' if n >= 11 => {
                    let id = u32::from_le_bytes(buf[1..5].try_into().unwrap());
                    let ms = u32::from_le_bytes(buf[5..9].try_into().unwrap()).min(10000);
                    let size = (u16::from_le_bytes([buf[9], buf[10]]) as usize).clamp(64, 1472);
                    let (r, sock, me) = (self.run_for(&id.to_string()), sock.clone(), self.clone());
                    self.spawn(move || blast_udp(&sock, from, id, ms, size, &r, &me.stop));
                }
                _ => {}
            }
        }
    }
}

fn blast_udp(sock: &UdpSocket, to: SocketAddr, id: u32, ms: u32, size: usize, r: &Run, stop: &AtomicBool) {
    let mut pkt = vec![0u8; size];
    pkt[0] = b'd';
    pkt[1..5].copy_from_slice(&id.to_le_bytes());
    let t = Instant::now();
    let mut seq: u32 = 0;
    while t.elapsed() < Duration::from_millis(ms as u64) && !stop.load(Ordering::SeqCst) {
        pkt[5..9].copy_from_slice(&seq.to_le_bytes());
        seq = seq.wrapping_add(1);
        if sock.send_to(&pkt, to).is_err() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // a few times in case one is lost
    pkt[0] = b'e';
    for _ in 0..5 {
        let _ = sock.send_to(&pkt[..9], to);
        std::thread::sleep(Duration::from_millis(5));
    }
    r.udp_sent.store(seq as i64, Ordering::SeqCst);
}

pub struct Ports {
    pub bind: IpAddr,
    pub control: u16,
    pub tcp: u16,
    pub udp: u16,
}

impl Ports {
    /// Every interface, dual stack.
    pub fn product() -> Self {
        Self { bind: IpAddr::V6(Ipv6Addr::UNSPECIFIED), control: CONTROL_PORT, tcp: TCP_PORT, udp: UDP_PORT }
    }
    /// Loopback only, any free ports (tests).
    pub fn loopback_ephemeral() -> Self {
        Self { bind: IpAddr::V4(Ipv4Addr::LOCALHOST), control: 0, tcp: 0, udp: 0 }
    }
}

fn bind_tcp(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let s = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::STREAM, None)?;
    if addr.is_ipv6() {
        s.set_only_v6(false)?;
    }
    s.bind(&addr.into())?;
    s.listen(64)?;
    Ok(s.into())
}

fn bind_udp(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let s = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, None)?;
    if addr.is_ipv6() {
        s.set_only_v6(false)?;
    }
    let _ = s.set_recv_buffer_size(8 << 20);
    let _ = s.set_send_buffer_size(8 << 20);
    s.bind(&addr.into())?;
    let u: UdpSocket = s.into();
    u.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(u)
}

pub struct Running {
    pub server: Arc<Server>,
    pub control: u16,
    pub tcp: u16,
    pub udp: u16,
    listeners: Vec<JoinHandle<()>>,
}

impl Running {
    /// Joins every thread; the ports are free again when this returns.
    pub fn shutdown(mut self) {
        self.server.stop.store(true, Ordering::SeqCst);
        for p in [self.control, self.tcp] {
            let _ = TcpStream::connect_timeout(&SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p), Duration::from_millis(500));
        }
        for h in self.listeners.drain(..) {
            let _ = h.join();
        }
        loop {
            let batch: Vec<JoinHandle<()>> = std::mem::take(&mut *self.server.workers.lock().unwrap());
            if batch.is_empty() {
                break;
            }
            for h in batch {
                let _ = h.join();
            }
        }
    }
}

fn accept_loop(server: Arc<Server>, l: TcpListener, control: bool) {
    for c in l.incoming() {
        if server.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(c) = c else { continue };
        let _ = c.set_nodelay(true);
        let _ = c.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = c.set_write_timeout(Some(Duration::from_millis(500)));
        let sr = socket2::SockRef::from(&c);
        let _ = sr.set_recv_buffer_size(4 << 20);
        let _ = sr.set_send_buffer_size(4 << 20);
        let s2 = server.clone();
        server.spawn(move || {
            let peer = c.peer_addr().map(|a| a.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            let stream = StopStream { tcp: c, server: s2.clone() };
            if control {
                s2.handle_control(stream, peer);
            } else if s2.allowed(peer) {
                s2.handle_data(stream);
            }
        });
    }
}

pub fn start(ports: &Ports, out: Out) -> std::io::Result<Running> {
    let server = Server::new(out);
    let lc = bind_tcp(SocketAddr::new(ports.bind, ports.control))?;
    let lt = bind_tcp(SocketAddr::new(ports.bind, ports.tcp))?;
    let u = bind_udp(SocketAddr::new(ports.bind, ports.udp))?;
    let (control, tcp, udp) = (lc.local_addr()?.port(), lt.local_addr()?.port(), u.local_addr()?.port());
    let s1 = server.clone();
    let s2 = server.clone();
    let s3 = server.clone();
    let listeners = vec![
        std::thread::spawn(move || accept_loop(s1, lc, true)),
        std::thread::spawn(move || accept_loop(s2, lt, false)),
        std::thread::spawn(move || s3.serve_udp(u)),
    ];
    Ok(Running { server, control, tcp, udp, listeners })
}

/// Serves until `ctx.stop`. `loopback`: 127.0.0.1 on free ports (tests).
pub fn serve(mobile_hotspot: bool, loopback: bool, ctx: &tetherly_windows::Ctx) -> i32 {
    let c2 = ctx.clone();
    let out: Out = Arc::new(move |l: &str| c2.out(l));
    let ports = if loopback { Ports::loopback_ephemeral() } else { Ports::product() };
    let r = match start(&ports, out.clone()) {
        Ok(r) => r,
        Err(e) => {
            log_to(&out, &format!("could not open the test ports: {e}"));
            return 1;
        }
    };
    let name = hostap::machine_name();
    let mut bonjour = net::Bonjour::default();
    let reg = !loopback && bonjour.register(&name, CONTROL_PORT);
    r.server.log(&format!("netbench ready on {name}: TCP {}/{}, UDP {}", r.control, r.tcp, r.udp));
    r.server.log(if reg {
        "advertised as _tetherbench._tcp (the phone finds this PC by itself)"
    } else {
        "could not advertise on the network; type an address below into the phone"
    });
    for a in net::local_addresses() {
        r.server.log(&format!("  address: {a}"));
    }
    if mobile_hotspot {
        match hostap::start_mobile_hotspot() {
            Ok((s, p)) => r.server.log(&format!("Mobile hotspot on: name \"{s}\", password {p}")),
            Err(why) => r.server.log(&format!("could not start Mobile hotspot: {why}")),
        }
    }
    r.server.log("open Tether Files on the phone: ... menu > Wireless speed test. Ctrl+C to stop.");
    ctx.ready(&if loopback { format!("127.0.0.1 {} {} {}", r.control, r.tcp, r.udp) } else { String::new() });
    let mut last_addr = net::bonjour_address();
    let mut tick = 0u32;
    while !ctx.stop.wait(Duration::from_millis(200)) {
        tick += 1;
        if !loopback && tick.is_multiple_of(5) {
            net::hotspot_beacon(&name);
            // re-advertise when the PC changes networks
            let a = net::bonjour_address();
            if a != last_addr {
                last_addr = a;
                bonjour.deregister();
                let ok = bonjour.register(&name, CONTROL_PORT);
                ctx.out(if ok { "network changed: advertised again" } else { "network changed: could not advertise" });
            }
        }
    }
    r.shutdown();
    bonjour.deregister();
    hostap::stop_host_ap();
    if mobile_hotspot {
        hostap::stop_mobile_hotspot(false);
    }
    0
}

/// The phone's tests as a client.
pub fn selftest_against(host: IpAddr, control: u16, tcp: u16, udp: u16, out: &dyn Fn(&str)) -> i32 {
    let mut failures = 0;
    let Ok(mut ctl) = TcpStream::connect((host, control)) else {
        out("selftest: control port not reachable");
        return 1;
    };
    let mut cmd = |c: &str| -> String {
        let _ = ctl.write_all(format!("{c}\n").as_bytes());
        read_line(&mut ctl).unwrap_or_default()
    };
    out(&cmd("HELLO - selftest"));
    let t = Instant::now();
    for i in 0..20 {
        cmd(&format!("PING {i}"));
    }
    out(&format!("control ping avg {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 20.0));
    let mbps = |st: &str| {
        let p: Vec<f64> = st.split(' ').skip(1).map(|x| x.parse().unwrap_or(0.0)).collect();
        if p.len() > 1 && p[1] > 0.0 { format!("{:.1} MB/s", p[0] / p[1] * 1e6 / 1048576.0) } else { "n/a".into() }
    };
    let field = |st: &str, i: usize| st.split(' ').nth(i).unwrap_or("0").to_string();

    let mut id: u32 = {
        let mut b = [0u8; 4];
        let _ = getrandom::fill(&mut b);
        (u32::from_le_bytes(b) % (i32::MAX as u32 - 16)).max(1)
    };
    let ups: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                let Ok(mut c) = TcpStream::connect((host, tcp)) else { return };
                let _ = c.write_all(format!("UP {id}\n").as_bytes());
                let buf = vec![0u8; 1 << 20];
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(1500) {
                    if c.write_all(&buf).is_err() {
                        break;
                    }
                }
                let _ = c.shutdown(std::net::Shutdown::Write);
                let _ = c.read(&mut [0u8; 1]);
            })
        })
        .collect();
    ups.into_iter().for_each(|h| h.join().unwrap());
    let st = cmd(&format!("STAT {id}"));
    out(&format!("tcp up: {}  ({st})", mbps(&st)));
    failures += (field(&st, 1) == "0") as i32;

    id += 1;
    let down = Arc::new(AtomicI64::new(0));
    let t = Instant::now();
    let downs: Vec<_> = (0..4)
        .map(|_| {
            let down = down.clone();
            std::thread::spawn(move || {
                let Ok(mut c) = TcpStream::connect((host, tcp)) else { return };
                let _ = c.write_all(format!("DOWN {id} 1500\n").as_bytes());
                let mut buf = vec![0u8; 1 << 20];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    down.fetch_add(n as i64, Ordering::SeqCst);
                }
            })
        })
        .collect();
    downs.into_iter().for_each(|h| h.join().unwrap());
    let d = down.load(Ordering::SeqCst);
    out(&format!("tcp down: {:.1} MB/s", d as f64 / t.elapsed().as_secs_f64() / 1048576.0));
    failures += (d == 0) as i32;

    let u = UdpSocket::bind(SocketAddr::new(host, 0)).unwrap();
    u.connect((host, udp)).unwrap();
    id += 1;
    let mut pkt = vec![0u8; 1400];
    pkt[0] = b'U';
    pkt[1..5].copy_from_slice(&id.to_le_bytes());
    let t = Instant::now();
    let mut seq: u32 = 0;
    while t.elapsed() < Duration::from_millis(1000) {
        pkt[5..9].copy_from_slice(&seq.to_le_bytes());
        seq += 1;
        let _ = u.send(&pkt);
    }
    let st = cmd(&format!("STAT {id}"));
    out(&format!("udp up: sent {seq}, {st}"));
    failures += (field(&st, 3) == "0") as i32;

    id += 1;
    let mut req = [0u8; 11];
    req[0] = b'D';
    req[1..5].copy_from_slice(&id.to_le_bytes());
    req[5..9].copy_from_slice(&1000u32.to_le_bytes());
    req[9..11].copy_from_slice(&1400u16.to_le_bytes());
    let _ = u.send(&req);
    let _ = u.set_read_timeout(Some(Duration::from_millis(1000)));
    let (mut got, mut got_bytes) = (0u64, 0u64);
    let t = Instant::now();
    let mut buf = vec![0u8; 65536];
    while let Ok(n) = u.recv(&mut buf) {
        if buf[0] == b'e' {
            break;
        }
        got += 1;
        got_bytes += n as u64;
    }
    out(&format!("udp down: received {got} packets, {:.1} MB/s", got_bytes as f64 / t.elapsed().as_secs_f64() / 1048576.0));
    failures += (got == 0) as i32;

    if let Ok(mut es) = TcpStream::connect((host, tcp)) {
        let _ = es.set_nodelay(true);
        let _ = es.write_all(b"ECHO\n");
        let mut b = [0u8; 8];
        let t = Instant::now();
        let mut ok = true;
        for _ in 0..20 {
            ok &= es.write_all(&b).is_ok() && es.read_exact(&mut b).is_ok();
        }
        out(&format!("tcp ping avg {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 20.0));
        failures += (!ok) as i32;
    }

    out("skipped (not built in): quic, http, webrtc, reliable udp");
    out(&cmd("REPORT\nselftest run\nEND"));
    out(&if failures == 0 { "selftest passed".to_string() } else { format!("selftest: {failures} failure(s)") });
    if failures == 0 { 0 } else { 1 }
}

/// A loopback-only server, then every basic test against it.
pub fn selftest(out: Out) -> i32 {
    let r = match start(&Ports::loopback_ephemeral(), out.clone()) {
        Ok(r) => r,
        Err(e) => {
            out(&format!("selftest: could not start the server: {e}"));
            return 1;
        }
    };
    std::thread::sleep(Duration::from_millis(200));
    let rc = selftest_against(IpAddr::V4(Ipv4Addr::LOCALHOST), r.control, r.tcp, r.udp, &*out);
    r.shutdown();
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ranges() {
        for a in ["10.1.2.3", "172.20.10.2", "192.168.137.5", "169.254.1.1", "100.64.0.1", "127.0.0.1", "::1", "fe80::1"] {
            assert!(!is_public(a.parse().unwrap()), "{a}");
        }
        for a in ["8.8.8.8", "172.32.0.1", "2001:4860::1"] {
            assert!(is_public(a.parse().unwrap()), "{a}");
        }
        assert!(!is_public("::ffff:192.168.1.2".parse().unwrap()));
    }

    #[test]
    fn netbench_selftest_over_loopback() {
        assert_eq!(selftest(Arc::new(|l: &str| println!("{l}"))), 0);
    }
}
