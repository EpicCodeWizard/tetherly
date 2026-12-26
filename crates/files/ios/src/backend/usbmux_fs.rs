//! The TetherFS protocol client over any Transport: one request at a time per
//! connection, re-dial and resend after a drop for up to 2 minutes, and file data
//! paced behind live streams on a pipe that says it is wired (`usb::cable`; the data link
//! channel is not: the link schedules its own priorities).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{DeviceInfo, Entry, FsBackend, TreeChunkFn};
use crate::error::{FsError, StatusCodes as _};
use crate::logf;
use crate::proto::{self, MsgType, Status};
use crate::transport::{AbortSlot, DEFAULT_RECV_TIMEOUT_MS, Transport};

const MAX_PAYLOAD: u32 = 64 << 20;

/// An event-driven pipe still re-dials this often while a request waits: the phone's app
/// coming back (busy, timeout) sends no link event.
const REDIAL_EVERY: Duration = Duration::from_secs(5);

/// Large requests moving data at once while paced (0 = no limit). Six open windows
/// queued a stream packet 6 ms, against 2 ms with two.
static PACED_LANES: AtomicUsize = AtomicUsize::new(2);
static PACED_BUSY: Mutex<usize> = Mutex::new(0);
static PACED_CV: Condvar = Condvar::new();

pub fn set_paced_lanes(n: u32) {
    PACED_LANES.store(n as usize, Ordering::SeqCst);
}

struct PacedPermit;

impl Drop for PacedPermit {
    fn drop(&mut self) {
        *PACED_BUSY.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        PACED_CV.notify_one();
    }
}

/// Gives up waiting the moment the cap lifts.
fn paced_permit(paced: bool, bytes: usize) -> Option<PacedPermit> {
    let bulk = usb::cable::bulk();
    let lanes = PACED_LANES.load(Ordering::Relaxed);
    if !paced || lanes == 0 || bytes <= 2 * bulk.piece(usize::MAX) {
        return None;
    }
    let mut busy = PACED_BUSY.lock().unwrap_or_else(|e| e.into_inner());
    while *busy >= lanes && bulk.limited() {
        busy = PACED_CV.wait_timeout(busy, Duration::from_millis(2)).unwrap_or_else(|e| e.into_inner()).0;
    }
    *busy += 1;
    Some(PacedPermit)
}

struct Inner {
    transport: Box<dyn Transport>,
    last_dial_failed: bool,
    request_timeout_ms: u32,
    last_dial_at: Option<Instant>,
    /// A link change since this lifts the 2 s re-dial back-off.
    dial_epoch: u64,
    paced: bool,
}

impl Inner {
    /// Keeps the socket's receive window in step. One atomic load when no stream is live.
    fn pace_now(&mut self) -> bool {
        let on = usb::cable::bulk().limited() && self.transport.wired();
        if on != self.paced {
            self.transport.set_paced(on);
            self.paced = on;
        }
        on
    }
}

const MOVED_WINDOW: Duration = Duration::from_secs(15);
const MOVED_MIN: u64 = 4 << 20;

pub struct UsbmuxFsBackend {
    inner: Mutex<Inner>,
    connected: AtomicBool,
    /// The last request was resent after the link dropped.
    retried: AtomicBool,
    /// File bytes moved lately (window start, bytes): only a real copy gets the "transfer
    /// stopped" notice, not a listing or Explorer's background reads.
    moved: Mutex<(Instant, u64)>,
    device_name: String,
    /// True: the host is stopping, do not resend.
    cancel: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    abort: AbortSlot,
    /// Fails a pipe the slot cannot reach (a data link channel).
    abort_hook: Option<Box<dyn Fn() + Send + Sync>>,
    /// The first dial is not logged as a re-dial.
    ever_connected: AtomicBool,
    last_failure: Mutex<String>,
    writing: AtomicBool,
}

struct Writing<'a>(&'a AtomicBool);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn status_err(s: Status) -> Result<(), FsError> {
    match FsError::from_status(s) {
        FsError::Ok => Ok(()),
        e => Err(e),
    }
}

impl UsbmuxFsBackend {
    pub fn new(mut transport: Box<dyn Transport>, device_name: impl Into<String>) -> Self {
        let abort = AbortSlot::default();
        transport.set_abort(abort.clone());
        let abort_hook = transport.abort_hook();
        Self {
            inner: Mutex::new(Inner {
                transport,
                last_dial_failed: false,
                request_timeout_ms: DEFAULT_RECV_TIMEOUT_MS,
                last_dial_at: None,
                dial_epoch: 0,
                paced: false,
            }),
            connected: AtomicBool::new(false),
            retried: AtomicBool::new(false),
            moved: Mutex::new((Instant::now(), 0)),
            device_name: device_name.into(),
            cancel: None,
            abort,
            abort_hook,
            ever_connected: AtomicBool::new(false),
            last_failure: Mutex::new(String::new()),
            writing: AtomicBool::new(false),
        }
    }

    fn mark_writing(&self) -> Writing<'_> {
        self.writing.store(true, Ordering::SeqCst);
        Writing(&self.writing)
    }

    /// No resend (instead of waiting up to 2 minutes for a path) once `cancelled()` is true.
    pub fn with_cancel(mut self, cancelled: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.cancel = Some(cancelled);
        self
    }

    fn cancelled(&self) -> bool {
        self.abort.aborted() || self.cancel.as_ref().is_some_and(|c| c())
    }

    /// From any thread, without the connection's lock; nothing is dialled again.
    pub fn abort(&self) {
        self.abort.abort();
        if let Some(h) = &self.abort_hook {
            h();
        }
        // a resend or the watch waiting for a link event must see the stop
        crate::transport::link_changed();
    }

    /// Why the last dial or call failed, for the user.
    pub fn failure(&self) -> &'static str {
        self.inner.lock().unwrap().transport.failure()
    }

    pub fn connect(&self) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        let r = if self.abort.aborted() { Err(FsError::NotConnected) } else { g.transport.connect() };
        g.paced = false;
        self.connected.store(r.is_ok(), Ordering::SeqCst);
        if r.is_ok() {
            self.ever_connected.store(true, Ordering::SeqCst);
        }
        r
    }

    /// Marks the connection down.
    fn note_failure(&self, g: &Inner, req: &str, got: usize, of: usize) {
        let why = if self.abort.aborted() {
            "stopped"
        } else {
            match g.transport.failure() {
                "" => "failed",
                w => w,
            }
        };
        let progress = if of > 0 { format!(", {got} of {of} reply bytes in") } else { String::new() };
        *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = format!("{why} during {req}{progress}");
        self.set_connected(false);
    }

    pub fn disconnect(&self) {
        self.inner.lock().unwrap().transport.close();
        self.connected.store(false, Ordering::SeqCst);
    }

    fn set_connected(&self, v: bool) {
        self.connected.store(v, Ordering::SeqCst);
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Call under the lock.
    fn ensure_connected(&self, g: &mut Inner) -> bool {
        if self.abort.aborted() {
            self.set_connected(false);
            return false;
        }
        if self.is_connected() && g.transport.wants_switch() {
            g.transport.close();
            self.set_connected(false);
            g.last_dial_failed = false;
            g.paced = false;
            let epoch = crate::transport::link_epoch();
            if g.transport.connect().is_ok() {
                self.set_connected(true);
                if g.request_timeout_ms != DEFAULT_RECV_TIMEOUT_MS {
                    let ms = g.request_timeout_ms;
                    g.transport.set_recv_timeout_ms(ms);
                }
                logf!("backend: switched to the {}", g.transport.link_name());
                return true;
            }
            // the back-off below applies, not a second dial right away
            g.last_dial_failed = true;
            g.last_dial_at = Some(Instant::now());
            g.dial_epoch = epoch;
            return false;
        }
        if self.is_connected() {
            return true;
        }
        // so a suspended app does not get its usbmux port hammered by every Explorer request
        let now = Instant::now();
        let epoch = crate::transport::link_epoch();
        if g.last_dial_failed && epoch == g.dial_epoch && g.last_dial_at.is_some_and(|t| now - t < Duration::from_secs(2)) {
            return false;
        }
        g.last_dial_at = Some(now);
        g.dial_epoch = epoch;
        g.transport.close();
        g.paced = false;
        if self.abort.aborted() {
            return false;
        }
        let ok = g.transport.connect().is_ok();
        self.set_connected(ok);
        if ok && g.request_timeout_ms != DEFAULT_RECV_TIMEOUT_MS {
            let ms = g.request_timeout_ms;
            g.transport.set_recv_timeout_ms(ms); // a dial resets it
        }
        let first = !self.ever_connected.load(Ordering::SeqCst);
        if ok {
            self.ever_connected.store(true, Ordering::SeqCst);
        }
        if !first && (ok || !g.last_dial_failed) {
            logf!(
                "backend: pipe was down, re-dial {}",
                if ok { "ok" } else { "failed (is the app open and in front on the phone?)" }
            );
        }
        g.last_dial_failed = !ok;
        ok
    }

    /// On a connection failure (not a phone reply): retry at once, then wait for a
    /// path, up to 2 minutes after a failure mid-request.
    fn note_moved(&self, n: usize) {
        let mut m = self.moved.lock().unwrap_or_else(|e| e.into_inner());
        if m.0.elapsed() > MOVED_WINDOW {
            *m = (Instant::now(), 0);
        }
        m.1 += n as u64;
    }

    fn copying(&self) -> bool {
        let m = self.moved.lock().unwrap_or_else(|e| e.into_inner());
        m.0.elapsed() <= MOVED_WINDOW && m.1 >= MOVED_MIN
    }

    fn lost_mid_copy(&self) {
        if self.copying() {
            crate::transfer_lost();
        }
    }

    fn retrying<T>(&self, mut once: impl FnMut() -> Result<T, FsError>) -> Result<T, FsError> {
        let start = Instant::now();
        let mut mid_flight = false;
        let mut epoch = crate::transport::link_epoch();
        let (alternatives, event_driven) = {
            let g = self.inner.lock().unwrap();
            (!g.transport.link_name().is_empty(), g.transport.event_driven())
        };
        self.retried.store(false, Ordering::SeqCst);
        let mut attempts = 0u32;
        loop {
            let was_up = self.is_connected();
            let r = once();
            attempts += 1;
            if self.is_connected() {
                if self.retried.load(Ordering::SeqCst) {
                    logf!(
                        "backend: the request went through on a new connection after {} ms",
                        start.elapsed().as_millis()
                    );
                }
                return r; // the phone answered, whatever it said
            }
            mid_flight = mid_flight || was_up;
            let limit = if mid_flight {
                Duration::from_secs(120)
            } else if alternatives {
                Duration::from_secs(6)
            } else {
                Duration::ZERO
            };
            if self.cancelled() {
                return match r {
                    Ok(_) => Err(FsError::NotConnected),
                    e => e,
                };
            }
            if self.inner.lock().unwrap().transport.hopeless() {
                if mid_flight {
                    logf!("backend: nothing reaches the phone; failing the request now");
                    self.lost_mid_copy();
                }
                return Err(FsError::NotConnected);
            }
            let retried = self.retried.load(Ordering::SeqCst);
            if mid_flight && !retried {
                let what = std::mem::take(&mut *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()));
                logf!("backend: connection {}; re-dialling", if what.is_empty() { "lost".to_string() } else { what });
            } else if mid_flight && attempts == 2 {
                logf!("backend: no new connection to the phone; waiting for the link");
            }
            if start.elapsed() >= limit {
                if mid_flight {
                    logf!("backend: no path to the phone for 2 minutes; giving up on this request");
                    self.lost_mid_copy();
                }
                return match r {
                    Ok(_) => Err(FsError::NotConnected),
                    e => e,
                };
            }
            if mid_flight && !retried {
                self.retried.store(true, Ordering::SeqCst);
                // one connection failing is not the link going away: dial again now
                if crate::transport::link_epoch() == epoch {
                    continue;
                }
            }
            // an event-driven pipe re-dials only when the link reports a change
            let nap = if event_driven { limit.saturating_sub(start.elapsed()).min(REDIAL_EVERY) } else { Duration::from_millis(400) };
            epoch = crate::transport::wait_link_change(epoch, nap);
        }
    }

    fn recv_frame(&self, g: &mut Inner) -> Result<Vec<u8>, FsError> {
        let mut header = [0u8; proto::HEADER_SIZE];
        g.transport.recv_all(&mut header)?;
        let len = proto::payload_len(&header);
        if len > MAX_PAYLOAD {
            return Err(FsError::Io);
        }
        let mut frame = vec![0u8; proto::HEADER_SIZE + len as usize];
        frame[..proto::HEADER_SIZE].copy_from_slice(&header);
        if len > 0 {
            g.transport.recv_all(&mut frame[proto::HEADER_SIZE..])?;
            if g.paced {
                // listings and tree chunks are bulk too: charged, not split
                usb::cable::bulk().pace(len as usize);
            }
        }
        Ok(frame)
    }

    fn exchange(&self, head: &[u8], body: &[u8]) -> Result<Vec<u8>, FsError> {
        let mut g = self.inner.lock().unwrap();
        if !self.ensure_connected(&mut g) {
            return Err(FsError::NotConnected);
        }
        let paced = g.pace_now();
        let _permit = paced_permit(paced, body.len());
        let mut r = g.transport.send_all(head);
        if r.is_ok() && !body.is_empty() {
            r = if paced { send_paced(&mut g, body) } else { g.transport.send_all(body) };
        }
        if let Err(e) = r {
            self.note_failure(&g, &format!("the {} request", req_name(head)), 0, 0);
            return Err(e);
        }
        let f = self.recv_frame(&mut g);
        if f.is_err() {
            self.note_failure(&g, &format!("the {} reply", req_name(head)), 0, 0);
        }
        f
    }

    /// Never resent: an app that predates ReqWatch closes the connection.
    pub fn watch(&self, flags: u32, wait_ms: u32, paths: &[String]) -> Result<proto::WatchResponse, FsError> {
        let resp = self.exchange(&proto::encode_watch_request(flags, wait_ms, paths), &[])?;
        let (ty, p) = proto::parse_header(&resp).ok_or(FsError::Io)?;
        if ty != MsgType::RespWatch as u16 {
            return Err(FsError::Io);
        }
        proto::decode_watch_response(p).ok_or(FsError::Io)
    }

    fn request(&self, frame: &[u8]) -> Result<Vec<u8>, FsError> {
        self.retrying(|| self.exchange(frame, &[]))
    }

    /// The caller's bytes go out uncopied after `head`.
    fn request_gather(&self, head: &[u8], body: &[u8]) -> Result<Vec<u8>, FsError> {
        let r = self.retrying(|| self.exchange(head, body));
        if r.is_ok() {
            self.note_moved(body.len());
        }
        r
    }

    fn write_op(&self, frame: &[u8]) -> Result<u64, FsError> {
        let _w = self.mark_writing();
        let resp = self.request(frame)?;
        let (ty, p) = proto::parse_header(&resp).ok_or(FsError::Io)?;
        if ty != MsgType::RespWrite as u16 {
            return Err(FsError::Io);
        }
        let (s, v) = proto::decode_write_response(p).ok_or(FsError::Io)?;
        status_err(s)?;
        Ok(v)
    }

    fn read_range_once(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        let length = out.len() as u32;
        let response;
        {
            let mut g = self.inner.lock().unwrap();
            if !self.ensure_connected(&mut g) {
                return Err(FsError::NotConnected);
            }
            let what = || format!("READ {path} at {offset} ({length} bytes)");
            let fail = |s: &Self, g: &Inner, e, got: usize, of: usize| {
                s.note_failure(g, &what(), got, of);
                Err(e)
            };
            let paced = g.pace_now();
            let _permit = paced_permit(paced, length as usize);
            let req = proto::encode_read_request(path, offset, length);
            if let Err(e) = g.transport.send_all(&req) {
                return fail(self, &g, e, 0, 0);
            }
            let mut head = [0u8; proto::HEADER_SIZE + 8];
            if let Err(e) = g.transport.recv_all(&mut head[..proto::HEADER_SIZE]) {
                return fail(self, &g, e, 0, 0);
            }
            let ty = proto::msg_type(&head);
            let payload_len = proto::payload_len(&head);
            if payload_len > MAX_PAYLOAD || head[..4] != proto::MAGIC {
                logf!("backend: a reply out of step during {} (type {ty:#x}, {payload_len} bytes)", what());
                return fail(self, &g, FsError::Io, proto::HEADER_SIZE, 0);
            }
            // the data lands straight in the caller's buffer
            if ty == MsgType::RespRead as u16 && payload_len >= 8 {
                let of = proto::HEADER_SIZE + payload_len as usize;
                if let Err(e) = g.transport.recv_all(&mut head[proto::HEADER_SIZE..]) {
                    return fail(self, &g, e, proto::HEADER_SIZE, of);
                }
                let status = u32::from_le_bytes(head[16..20].try_into().unwrap());
                let n = u32::from_le_bytes(head[20..24].try_into().unwrap());
                if n != payload_len - 8 {
                    logf!("backend: a reply out of step during {} (count {n}, payload {payload_len})", what());
                    return fail(self, &g, FsError::Io, proto::HEADER_SIZE + 8, of);
                }
                let keep = n.min(length) as usize;
                // report what has arrived at once, so a waiting reader gets its bytes
                // early; behind a live stream, one cable piece per read
                let bulk = usb::cable::bulk();
                let mut filled = 0;
                while filled < keep {
                    let ask = if paced { bulk.piece(keep - filled) } else { keep - filled };
                    match g.transport.recv_some(&mut out[filled..filled + ask]) {
                        Ok(k) => {
                            filled += k;
                            progress(filled);
                            if paced {
                                bulk.pace(k);
                            }
                        }
                        Err(e) => return fail(self, &g, e, proto::HEADER_SIZE + 8 + filled, of),
                    }
                }
                if n as usize > keep {
                    let mut extra = vec![0u8; n as usize - keep];
                    if let Err(e) = g.transport.recv_all(&mut extra) {
                        return fail(self, &g, e, proto::HEADER_SIZE + 8 + keep, of);
                    }
                    if paced {
                        bulk.pace(extra.len());
                    }
                }
                status_err(Status::from_u32(status))?;
                return Ok(keep);
            }
            // an error frame: read it whole so the lane stays in step
            let mut r = head[..proto::HEADER_SIZE].to_vec();
            r.resize(proto::HEADER_SIZE + payload_len as usize, 0);
            if payload_len > 0
                && let Err(e) = g.transport.recv_all(&mut r[proto::HEADER_SIZE..])
            {
                return fail(self, &g, e, proto::HEADER_SIZE, r.len());
            }
            response = r;
        }
        let (ty, p) = proto::parse_header(&response).ok_or(FsError::Io)?;
        if ty != MsgType::RespRead as u16 {
            return Err(FsError::Io);
        }
        let (s, data) = proto::decode_read_response(p).ok_or(FsError::Io)?;
        status_err(s)?;
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        if n > 0 {
            progress(n);
        }
        Ok(n)
    }
}

/// "Enumerate /DCIM", for the log.
fn req_name(head: &[u8]) -> String {
    if head.len() < proto::HEADER_SIZE {
        return "unknown".into();
    }
    let ty = proto::msg_type(head);
    let name = MsgType::from_u16(ty).map(|t| format!("{t:?}")).unwrap_or_else(|| format!("type {ty:#x}"));
    let name = name.strip_prefix("Req").unwrap_or(&name).to_string();
    match proto::decode_path(&head[proto::HEADER_SIZE..]) {
        Some(p) if !p.is_empty() && p.len() < 300 && p.starts_with('/') => format!("{name} {p}"),
        _ => name,
    }
}

fn send_paced(g: &mut Inner, body: &[u8]) -> crate::transport::IoResult {
    let bulk = usb::cable::bulk();
    let mut sent = 0;
    while sent < body.len() {
        let n = bulk.take(body.len() - sent);
        g.transport.send_all(&body[sent..sent + n])?;
        sent += n;
    }
    Ok(())
}

impl Drop for UsbmuxFsBackend {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl FsBackend for UsbmuxFsBackend {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        let resp = self.request(&proto::encode_enumerate_request(path))?;
        let (ty, p) = proto::parse_header(&resp).ok_or(FsError::Io)?;
        if ty != MsgType::RespEnumerate as u16 {
            return Err(FsError::Io);
        }
        let (s, entries) = proto::decode_enumerate_response(p).ok_or(FsError::Io)?;
        status_err(s)?;
        Ok(entries)
    }

    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        let resp = self.request(&proto::encode_stat_request(path))?;
        let (ty, p) = proto::parse_header(&resp).ok_or(FsError::Io)?;
        if ty != MsgType::RespStat as u16 {
            return Err(FsError::Io);
        }
        let (s, e) = proto::decode_stat_response(p).ok_or(FsError::Io)?;
        status_err(s)?;
        Ok(e)
    }

    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        let r = self.retrying(|| self.read_range_once(path, offset, out, &mut |_| {}));
        if let Ok(n) = r {
            self.note_moved(n);
        }
        r
    }

    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        let r = self.retrying(|| self.read_range_once(path, offset, out, &mut *progress));
        if let Ok(n) = r {
            self.note_moved(n);
        }
        r
    }

    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        if !self.ensure_connected(&mut g) {
            return Err(FsError::NotConnected);
        }
        // the first chunk gets the normal bound (a suspended app fails fast), later
        // ones 120 s: one huge folder may take the phone a while
        g.pace_now();
        let restore = g.request_timeout_ms;
        let mut raised = false;
        let result = (|| {
            let req = proto::encode_enumerate_tree_request(root);
            if let Err(e) = g.transport.send_all(&req) {
                self.set_connected(false);
                return Err(e);
            }
            loop {
                let frame = match self.recv_frame(&mut g) {
                    Ok(f) => f,
                    Err(e) => {
                        self.set_connected(false);
                        return Err(e);
                    }
                };
                let (ty, p) = proto::parse_header(&frame).ok_or(FsError::Io)?;
                if ty == MsgType::RespTreeChunk as u16 {
                    if !raised {
                        g.transport.set_recv_timeout_ms(120000);
                        raised = true;
                    }
                    let (dir, flags, entries) = proto::decode_tree_chunk(p).ok_or(FsError::Io)?;
                    if !on_chunk(&dir, &entries, flags & proto::CHUNK_FLAG_PARTIAL != 0) {
                        return Ok(());
                    }
                } else if ty == MsgType::RespTreeEnd as u16 {
                    let (s, _) = proto::decode_tree_end(p).ok_or(FsError::Io)?;
                    return status_err(s);
                } else {
                    return Err(FsError::Io);
                }
            }
        })();
        if raised {
            g.transport.set_recv_timeout_ms(restore);
        }
        result
    }

    // the app's answer is the only source now (no lockdownd round); without this the trait
    // default left devinfo, the phone test and the volume's own query empty
    fn device_info(&self) -> Option<DeviceInfo> {
        self.app_device_info()
    }

    fn app_device_info(&self) -> Option<DeviceInfo> {
        let resp = self.request(&proto::encode_device_info_request()).ok()?;
        let (ty, p) = proto::parse_header(&resp)?;
        if ty != MsgType::RespDeviceInfo as u16 {
            return None;
        }
        match proto::decode_device_info_response(p)? {
            (Status::Ok, name, total, free) => Some(DeviceInfo { name, total_capacity: total, free_capacity: free }),
            _ => None,
        }
    }

    fn abort(&self) {
        UsbmuxFsBackend::abort(self);
    }

    fn writing(&self) -> bool {
        self.writing.load(Ordering::SeqCst)
    }

    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        let r = self.write_op(&proto::encode_create_request(path, directory)).map(|_| ());
        if r.is_err() && self.retried.load(Ordering::SeqCst) {
            // resent after a drop: the first try may have landed
            if let Ok(st) = self.stat(path)
                && st.is_dir == directory
            {
                return Ok(());
            }
        }
        r
    }

    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        let head = proto::encode_write_request_prefix(path, offset, data.len() as u32);
        let _w = self.mark_writing();
        let resp = self.request_gather(&head, data)?;
        let (ty, p) = proto::parse_header(&resp).ok_or(FsError::Io)?;
        if ty != MsgType::RespWrite as u16 {
            return Err(FsError::Io);
        }
        let (s, v) = proto::decode_write_response(p).ok_or(FsError::Io)?;
        status_err(s)?;
        Ok(v)
    }

    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        self.write_op(&proto::encode_truncate_request(path, size)).map(|_| ())
    }

    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        match self.write_op(&proto::encode_delete_request(path)) {
            Err(FsError::NotFound) if self.retried.load(Ordering::SeqCst) => Ok(()), // the first try deleted it
            r => r.map(|_| ()),
        }
    }

    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        match self.write_op(&proto::encode_rename_request(from, to)) {
            Err(FsError::NotFound) if self.retried.load(Ordering::SeqCst) => {
                if self.stat(to).is_ok() { Ok(()) } else { Err(FsError::NotFound) }
            }
            r => r.map(|_| ()),
        }
    }

    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        self.write_op(&proto::encode_set_attr_request(path, modified, flags)).map(|_| ())
    }

    fn set_request_timeout_ms(&self, ms: u32) {
        let mut g = self.inner.lock().unwrap();
        g.request_timeout_ms = ms;
        g.transport.set_recv_timeout_ms(ms);
    }

    fn display_name(&self) -> String {
        self.device_name.clone()
    }

    fn connected(&self) -> bool {
        self.is_connected()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::transport::IoResult;

    /// A link channel stand-in: `up` is whether an open finds a transport.
    #[derive(Default)]
    struct Fake {
        up: bool,
        unreachable: bool,
        connected: bool,
        moved: bool,
        last_dial_failed: bool,
        /// The next reply read ends the channel and takes the link down with it.
        drop_next: bool,
        dials: u32,
        reply: VecDeque<u8>,
    }

    struct FakeTransport(Arc<Mutex<Fake>>);

    impl Transport for FakeTransport {
        fn connect(&mut self) -> IoResult {
            let mut f = self.0.lock().unwrap();
            f.dials += 1;
            f.connected = f.up;
            f.moved = false;
            f.reply.clear();
            f.last_dial_failed = !f.up;
            if f.up { Ok(()) } else { Err(FsError::NotConnected) }
        }
        fn send_all(&mut self, _data: &[u8]) -> IoResult {
            let mut f = self.0.lock().unwrap();
            if !f.connected {
                return Err(FsError::Io);
            }
            let e = Entry { name: "a".into(), size: 7, ..Default::default() };
            f.reply.extend(proto::encode_stat_response(Status::Ok, &e));
            Ok(())
        }
        fn recv_all(&mut self, out: &mut [u8]) -> IoResult {
            let mut f = self.0.lock().unwrap();
            if f.drop_next {
                f.drop_next = false;
                f.connected = false;
                f.up = false;
                return Err(FsError::Io);
            }
            if !f.connected || f.reply.len() < out.len() {
                return Err(FsError::Io);
            }
            for b in out.iter_mut() {
                *b = f.reply.pop_front().unwrap();
            }
            Ok(())
        }
        fn close(&mut self) {
            self.0.lock().unwrap().connected = false;
        }
        fn connected(&self) -> bool {
            self.0.lock().unwrap().connected
        }
        fn wants_switch(&self) -> bool {
            let f = self.0.lock().unwrap();
            f.connected && f.moved
        }
        fn link_name(&self) -> &'static str {
            if self.0.lock().unwrap().connected { "cable" } else { "" }
        }
        fn event_driven(&self) -> bool {
            true
        }
        fn hopeless(&self) -> bool {
            let f = self.0.lock().unwrap();
            f.unreachable && f.last_dial_failed
        }
    }

    fn lane(up: bool) -> (UsbmuxFsBackend, Arc<Mutex<Fake>>) {
        let s = Arc::new(Mutex::new(Fake { up, ..Default::default() }));
        let b = UsbmuxFsBackend::new(Box::new(FakeTransport(s.clone())), "test");
        if up {
            b.connect().unwrap();
        }
        (b, s)
    }

    #[test]
    fn a_move_mid_reply_resends_on_the_new_channel() {
        let (b, s) = lane(true);
        {
            let mut f = s.lock().unwrap();
            f.drop_next = true;
        }
        // the next transport is already up: the drop above took `up` down, bring it back
        let s2 = s.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s2.lock().unwrap().up = true;
            crate::transport::link_changed();
        });
        let t0 = Instant::now();
        let e = b.stat("/a").unwrap();
        t.join().unwrap();
        assert_eq!(e.size, 7);
        assert!(t0.elapsed() < Duration::from_secs(4), "woke on the link event, not a timer");
        assert!(b.connected());
    }

    #[test]
    fn nothing_reaches_the_phone_fails_fast() {
        let (b, s) = lane(true);
        {
            let mut f = s.lock().unwrap();
            f.drop_next = true;
            f.unreachable = true;
        }
        let t0 = Instant::now();
        assert_eq!(b.stat("/a").unwrap_err(), FsError::NotConnected);
        assert!(t0.elapsed() < Duration::from_secs(1));
        // one immediate re-dial after the drop, then no more
        assert_eq!(s.lock().unwrap().dials, 2);
    }

    #[test]
    fn a_lane_that_was_never_up_fails_fast_then_recovers() {
        let (b, s) = lane(false);
        let t0 = Instant::now();
        assert_eq!(b.stat("/a").unwrap_err(), FsError::NotConnected);
        assert!(t0.elapsed() < Duration::from_secs(1));
        s.lock().unwrap().up = true;
        crate::transport::link_changed();
        assert_eq!(b.stat("/a").unwrap().size, 7);
    }

    #[test]
    fn a_failed_switch_dials_once() {
        let (b, s) = lane(true);
        {
            let mut f = s.lock().unwrap();
            f.moved = true;
            f.up = false;
            f.unreachable = true;
        }
        assert_eq!(b.stat("/a").unwrap_err(), FsError::NotConnected);
        assert_eq!(s.lock().unwrap().dials, 2, "the mount's dial and one switch attempt");
    }

    #[test]
    fn a_switch_reopens_before_the_request() {
        let (b, s) = lane(true);
        s.lock().unwrap().moved = true;
        assert_eq!(b.stat("/a").unwrap().size, 7);
        assert_eq!(s.lock().unwrap().dials, 2);
    }

    #[test]
    fn a_waiting_request_redials_without_an_event() {
        let (b, s) = lane(true);
        s.lock().unwrap().drop_next = true;
        let s2 = s.clone();
        // the phone's app comes back with no link event: the 5 s re-dial finds it
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            s2.lock().unwrap().up = true;
        });
        let t0 = Instant::now();
        assert_eq!(b.stat("/a").unwrap().size, 7);
        t.join().unwrap();
        assert!(t0.elapsed() < REDIAL_EVERY + Duration::from_secs(3));
    }
}
