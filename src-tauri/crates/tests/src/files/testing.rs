//! A fake TetherFS phone on 127.0.0.1 that serves any FsBackend, so the whole client
//! pipeline runs with no phone. Loopback only.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use files_windows::backend::FsBackend;
use files_windows::error::{FsError, StatusCodes as _};
use files_windows::proto::{self, MsgType, Status};

fn status(r: FsError) -> Status {
    r.to_status()
}

fn err_status<T>(r: &Result<T, FsError>) -> Status {
    match r {
        Ok(_) => Status::Ok,
        Err(e) => status(*e),
    }
}

type Clients = Arc<Mutex<Vec<(TcpStream, JoinHandle<()>)>>>;

pub struct FakeServer {
    port: u16,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    clients: Clients,
    pub tree_chunk_delay_ms: Arc<AtomicU32>,
    pub requests: Arc<AtomicU32>,
    /// Read replies start this many microseconds late and flow at this many KB/s (0 = no shaping).
    pub reply_delay_us: Arc<AtomicU32>,
    pub read_kbps: Arc<AtomicU32>,
    /// false: like an app that predates ReqWatch, drop the connection.
    pub watch: Arc<AtomicBool>,
    pub watch_polls: Arc<AtomicU32>,
    /// A re-dial shows up here.
    pub connections: Arc<AtomicU32>,
    /// Half-open link while true.
    pub stall: Arc<AtomicBool>,
    pub device_info_delay_ms: Arc<AtomicU32>,
    pub enumerate_delay_ms: Arc<AtomicU32>,
    /// Like the phone's pread path: header and first 64 KB in one write, then 128 KB pieces.
    pub phone_like_reads: Arc<AtomicBool>,
    /// The next N read replies stop halfway and the connection closes (a file shrank).
    pub cut_reads: Arc<AtomicU32>,
}

struct Knobs {
    delay: Arc<AtomicU32>,
    requests: Arc<AtomicU32>,
    reply_delay_us: Arc<AtomicU32>,
    read_kbps: Arc<AtomicU32>,
    watch: Arc<AtomicBool>,
    watch_polls: Arc<AtomicU32>,
    stall: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    device_info_delay_ms: Arc<AtomicU32>,
    enumerate_delay_ms: Arc<AtomicU32>,
    phone_like_reads: Arc<AtomicBool>,
    cut_reads: Arc<AtomicU32>,
}

impl Knobs {
    /// Returns early once the server stops.
    fn hold(&self, ms: u32) {
        let t = std::time::Instant::now();
        while !self.stop.load(Ordering::SeqCst)
            && (t.elapsed() < Duration::from_millis(ms as u64) || self.stall.load(Ordering::SeqCst))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

pub struct ServerOptions {
    /// (flags, port, secret, addresses)
    pub link_info: Option<(u8, u16, Vec<u8>, Vec<String>)>,
}

impl FakeServer {
    pub fn start(backend: Arc<dyn FsBackend>) -> std::io::Result<Self> {
        Self::start_with(backend, ServerOptions { link_info: None })
    }

    pub fn start_with(backend: Arc<dyn FsBackend>, opts: ServerOptions) -> std::io::Result<Self> {
        let ls = TcpListener::bind("127.0.0.1:0")?;
        let port = ls.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let clients: Clients = Arc::default();
        let delay = Arc::new(AtomicU32::new(0));
        let requests = Arc::new(AtomicU32::new(0));
        let reply_delay_us = Arc::new(AtomicU32::new(0));
        let read_kbps = Arc::new(AtomicU32::new(0));
        let watch = Arc::new(AtomicBool::new(true));
        let watch_polls = Arc::new(AtomicU32::new(0));
        let connections = Arc::new(AtomicU32::new(0));
        let stall = Arc::new(AtomicBool::new(false));
        let device_info_delay_ms = Arc::new(AtomicU32::new(0));
        let enumerate_delay_ms = Arc::new(AtomicU32::new(0));
        let phone_like_reads = Arc::new(AtomicBool::new(false));
        let cut_reads = Arc::new(AtomicU32::new(0));
        let opts = Arc::new(opts);
        let knobs = Arc::new(Knobs {
            delay: delay.clone(),
            requests: requests.clone(),
            reply_delay_us: reply_delay_us.clone(),
            read_kbps: read_kbps.clone(),
            watch: watch.clone(),
            watch_polls: watch_polls.clone(),
            stall: stall.clone(),
            stop: stop.clone(),
            device_info_delay_ms: device_info_delay_ms.clone(),
            enumerate_delay_ms: enumerate_delay_ms.clone(),
            phone_like_reads: phone_like_reads.clone(),
            cut_reads: cut_reads.clone(),
        });
        let accept = {
            let (stop, clients, knobs, conns) = (stop.clone(), clients.clone(), knobs.clone(), connections.clone());
            std::thread::spawn(move || {
                for c in ls.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(c) = c else { break };
                    conns.fetch_add(1, Ordering::SeqCst);
                    let _ = c.set_nodelay(true);
                    let Ok(c2) = c.try_clone() else { continue };
                    // a shutdown does not wake a blocked recv on Windows, so poll the stop flag
                    let _ = c2.set_read_timeout(Some(Duration::from_millis(200)));
                    let c2 = StopRead { tcp: c2, stop: stop.clone() };
                    let (b, k, o) = (backend.clone(), knobs.clone(), opts.clone());
                    let Ok(c3) = c.try_clone() else { continue };
                    let h = std::thread::spawn(move || {
                        serve(c2, &*b, &k, &o);
                        let _ = c3.shutdown(Shutdown::Both);
                    });
                    clients.lock().unwrap().push((c, h));
                }
            })
        };
        Ok(Self {
            port,
            stop,
            accept: Some(accept),
            clients,
            tree_chunk_delay_ms: delay,
            requests,
            reply_delay_us,
            read_kbps,
            watch,
            watch_polls,
            connections,
            stall,
            device_info_delay_ms,
            enumerate_delay_ms,
            phone_like_reads,
            cut_reads,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// A cable pull; keeps listening.
    pub fn drop_connections(&self) {
        for (c, _) in self.clients.lock().unwrap().iter() {
            let _ = c.shutdown(Shutdown::Both);
        }
    }

    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_secs(1));
        if let Some(a) = self.accept.take() {
            let _ = a.join();
        }
        for (c, h) in self.clients.lock().unwrap().drain(..) {
            let _ = c.shutdown(Shutdown::Both);
            let _ = h.join();
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub const FAKE_DEVICE_NAME: &str = "iPhone-Sim";
pub const FAKE_TOTAL: u64 = 0x2000000000;
pub const FAKE_FREE: u64 = 0x1000000000;

/// The phone's pread path: header with the first 64 KB in one send, then 128 KB pieces.
fn write_like_phone<S: Write>(c: &mut S, reply: &[u8]) -> bool {
    let first = reply.len().min(proto::HEADER_SIZE + 8 + (64 << 10));
    if c.write_all(&reply[..first]).is_err() {
        return false;
    }
    reply[first..].chunks(128 << 10).all(|p| c.write_all(p).is_ok())
}

/// The first bytes at once, the rest in 16 KB pieces on schedule.
fn write_paced<S: Write>(c: &mut S, reply: &[u8], kbps: u32) -> bool {
    if kbps == 0 {
        return c.write_all(reply).is_ok();
    }
    let t0 = std::time::Instant::now();
    let mut sent = 0usize;
    while sent < reply.len() {
        let n = (reply.len() - sent).min(16 << 10);
        if c.write_all(&reply[sent..sent + n]).is_err() {
            return false;
        }
        sent += n;
        let due = Duration::from_secs_f64(sent as f64 / (kbps as f64 * 1024.0));
        if let Some(wait) = due.checked_sub(t0.elapsed()) {
            std::thread::sleep(wait);
        }
    }
    true
}

/// A folder's entries or a file's size and time; None when gone.
type Signature = Option<(bool, Vec<(String, bool, u64, u64)>)>;

fn signature(b: &dyn FsBackend, path: &str) -> Signature {
    let e = b.stat(path).ok()?;
    if e.is_dir {
        let mut v: Vec<_> = b.enumerate(path).ok()?.into_iter().map(|e| (e.name, e.is_dir, e.size, e.modified)).collect();
        v.sort();
        Some((true, v))
    } else {
        Some((false, vec![(String::new(), false, e.size, e.modified)]))
    }
}

/// Answers once a watched path differs from what this connection last reported.
fn answer_watch(b: &dyn FsBackend, base: &mut HashMap<String, Signature>, p: &[u8]) -> Option<Vec<u8>> {
    let (_flags, wait, paths) = proto::decode_watch_request(p)?;
    base.retain(|k, _| paths.contains(k));
    for path in &paths {
        if !base.contains_key(path) {
            base.insert(path.clone(), signature(b, path));
        }
    }
    let wait = Duration::from_millis(wait.min(proto::WATCH_MAX_WAIT_MS) as u64);
    let t0 = std::time::Instant::now();
    let mut changes = Vec::new();
    loop {
        for (path, sig) in base.iter_mut() {
            let now = signature(b, path);
            if now != *sig {
                let kind = match &now {
                    None => 2,
                    Some((true, _)) => 0,
                    Some((false, _)) => 1,
                };
                changes.push(proto::WatchChange { kind, path: path.clone() });
                *sig = now;
            }
        }
        if !changes.is_empty() || t0.elapsed() >= wait {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(proto::encode_watch_response(Status::Ok, proto::WATCH_CAP_PUSH, 0, &changes))
}

fn serve<S: Read + Write>(mut c: S, b: &dyn FsBackend, k: &Knobs, opts: &ServerOptions) {
    let (delay, requests) = (&*k.delay, &*k.requests);
    let mut watched: HashMap<String, Signature> = HashMap::new();
    loop {
        let mut header = [0u8; proto::HEADER_SIZE];
        if c.read_exact(&mut header).is_err() || header[..4] != proto::MAGIC {
            break;
        }
        let mut payload = vec![0u8; proto::payload_len(&header) as usize];
        if c.read_exact(&mut payload).is_err() {
            break;
        }
        requests.fetch_add(1, Ordering::SeqCst);
        if k.stall.load(Ordering::SeqCst) {
            k.hold(0);
            if k.stop.load(Ordering::SeqCst) {
                break;
            }
        }
        let p = &payload[..];
        let io = || proto::encode_error_response(Status::Io);
        let reply = match MsgType::from_u16(proto::msg_type(&header)) {
            Some(MsgType::ReqEnumerate) => match proto::decode_path(p) {
                Some(path) => {
                    k.hold(k.enumerate_delay_ms.load(Ordering::SeqCst));
                    let r = b.enumerate(&path);
                    proto::encode_enumerate_response(err_status(&r), r.as_deref().unwrap_or(&[]))
                }
                None => io(),
            },
            Some(MsgType::ReqStat) => match proto::decode_path(p) {
                Some(path) => {
                    let r = b.stat(&path);
                    proto::encode_stat_response(err_status(&r), &r.clone().unwrap_or_default())
                }
                None => io(),
            },
            Some(MsgType::ReqRead) => match proto::decode_read_request(p) {
                Some((path, off, len)) => {
                    let mut buf = vec![0u8; len as usize];
                    let r = match b.read_range(&path, off, &mut buf) {
                        Ok(n) => proto::encode_read_response(Status::Ok, &buf[..n]),
                        Err(e) => proto::encode_read_response(status(e), &[]),
                    };
                    let d = k.reply_delay_us.load(Ordering::SeqCst);
                    if d > 0 {
                        std::thread::sleep(Duration::from_micros(d as u64));
                    }
                    if k.cut_reads.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                        let _ = c.write_all(&r[..r.len() / 2]);
                        break;
                    }
                    let sent = if k.phone_like_reads.load(Ordering::SeqCst) {
                        write_like_phone(&mut c, &r)
                    } else {
                        write_paced(&mut c, &r, k.read_kbps.load(Ordering::SeqCst))
                    };
                    if !sent {
                        break;
                    }
                    continue;
                }
                None => io(),
            },
            Some(MsgType::ReqEnumerateTree) => {
                let mut ok = true;
                if let Some(root) = proto::decode_path(p) {
                    let _ = b.enumerate_tree(&root, &mut |dir, entries, partial| {
                        let d = delay.load(Ordering::SeqCst);
                        if d > 0 {
                            std::thread::sleep(Duration::from_millis(d as u64));
                        }
                        let f = proto::encode_tree_chunk(dir, entries, if partial { proto::CHUNK_FLAG_PARTIAL } else { 0 });
                        ok = c.write_all(&f).is_ok();
                        ok
                    });
                }
                if !ok || c.write_all(&proto::encode_tree_end(Status::Ok, 0)).is_err() {
                    break;
                }
                continue;
            }
            Some(MsgType::ReqDeviceInfo) => {
                k.hold(k.device_info_delay_ms.load(Ordering::SeqCst));
                proto::encode_device_info_response(Status::Ok, FAKE_DEVICE_NAME, FAKE_TOTAL, FAKE_FREE)
            }
            Some(MsgType::ReqCreate) => match proto::decode_create_request(p) {
                Some((path, dir)) => proto::encode_write_response(err_status(&b.create_node(&path, dir)), 0),
                None => io(),
            },
            Some(MsgType::ReqWrite) => match proto::decode_write_request(p) {
                Some((path, off, data)) => match b.write_range(&path, off, data) {
                    Ok(n) => proto::encode_write_response(Status::Ok, n),
                    Err(e) => proto::encode_write_response(status(e), 0),
                },
                None => io(),
            },
            Some(MsgType::ReqTruncate) => match proto::decode_truncate_request(p) {
                Some((path, size)) => proto::encode_write_response(err_status(&b.truncate(&path, size)), size),
                None => io(),
            },
            Some(MsgType::ReqDelete) => match proto::decode_path(p) {
                Some(path) => proto::encode_write_response(err_status(&b.remove_node(&path)), 0),
                None => io(),
            },
            Some(MsgType::ReqRename) => match proto::decode_rename_request(p) {
                Some((a, z)) => proto::encode_write_response(err_status(&b.rename_node(&a, &z)), 0),
                None => io(),
            },
            Some(MsgType::ReqSetAttr) => match proto::decode_set_attr_request(p) {
                Some((path, m, f)) => proto::encode_write_response(err_status(&b.set_attr(&path, m, f)), 0),
                None => io(),
            },
            Some(MsgType::ReqWatch) => {
                if !k.watch.load(Ordering::SeqCst) {
                    break; // an app without ReqWatch drops the connection
                }
                k.watch_polls.fetch_add(1, Ordering::SeqCst);
                answer_watch(b, &mut watched, p).unwrap_or_else(io)
            }
            Some(MsgType::ReqLinkInfo) => match &opts.link_info {
                Some((flags, port, secret, addrs)) => {
                    proto::encode_link_info_response(Status::Ok, *flags, *port, secret, addrs)
                }
                None => io(),
            },
            _ => io(),
        };
        if c.write_all(&reply).is_err() {
            break;
        }
    }
}

struct StopRead {
    tcp: TcpStream,
    stop: Arc<AtomicBool>,
}

impl Read for StopRead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.tcp.read(out) {
                Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                    if self.stop.load(Ordering::SeqCst) {
                        return Err(e);
                    }
                }
                r => return r,
            }
        }
    }
}

impl Write for StopRead {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.tcp.write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
