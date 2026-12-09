//! `tetherly.exe --tool ...` children use the app's link instead of an empty one of their own.
//!
//! The process that owns a link serves it on named pipes (no network listener): the app on
//! `\\.\pipe\Tetherly.DataLink.v1.<user SID>`, and every owner also on `<that>.<pid>`, which it
//! puts in `TETHERLY_DATALINK_PIPE` so the children it starts inherit it. Each pipe is owned by
//! the user and only the user may open it (`O:<sid>D:P(A;;GA;;;<sid>)`), remote clients are
//! rejected, and a child only talks to a pipe whose owner is its own user.
//!
//! A child (`share::child()` before anything uses the link) decides on first use: the pipe from
//! the environment, then the app's; when neither answers it brings its own link up with
//! `setup::connect_wired()` and then `connect_bluetooth()`. `Link::global().open` works the same
//! either way.
//!
//! Wire: frames `type u8, length u32 LE, payload`. A connection starts with one `req` (JSON).
//! - `watch`: the owner sends `update` frames (`{v, event?, status}`): the status at once, then
//!   one per link event. The child re-emits the events and answers `status()` from the last one.
//! - `open {service, priority}`: the owner opens the channel on its link and sends `reply`
//!   (`{v, result}`); then `data` both ways, `status` (one byte: 0 open, 1 moved, 2 closed) from
//!   the owner, `link` (JSON `LinkSpeed`) when the transport's speed figure changes, and `eof`
//!   for a closed write side (named pipes have no half close). The owner
//!   sends the channel's last status before its `eof`; a pipe that breaks without one means the
//!   app went away, and the child's channel ends `moved`.

use crate::channel::{Channel, ChannelStatus, LinkSpeed};
use crate::link::{Event, Link, Status};
use crate::session::both;
use crate::transport::TransportId;
use crate::wire::{self, Priority};
use crate::OpenError;
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

/// The pipe of the link owner that started this process.
pub const ENV: &str = "TETHERLY_DATALINK_PIPE";
const PREFIX: &str = r"\\.\pipe\Tetherly.DataLink.v1.";
const V: u32 = 1;
const CHUNK: usize = 64 * 1024;
const MAX_FRAME: u32 = 8 << 20;
const HELLO_WAIT: Duration = Duration::from_secs(3);
/// Above the session's own 10 s open timeout.
const OPEN_WAIT: Duration = Duration::from_secs(15);

mod fr {
    pub const REQ: u8 = 1;
    pub const REPLY: u8 = 2;
    pub const DATA: u8 = 3;
    pub const STATUS: u8 = 4;
    pub const EOF: u8 = 5;
    pub const UPDATE: u8 = 6;
    pub const LINK: u8 = 7;
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Req {
    Watch { v: u32 },
    Open { v: u32, service: String, priority: Priority },
}

#[derive(Serialize, Deserialize)]
struct Update {
    v: u32,
    #[serde(default)]
    event: Option<Event>,
    status: Status,
}

#[derive(Serialize, Deserialize)]
struct Opened {
    v: u32,
    result: Result<(TransportId, u32), OpenError>,
    /// The channel's link figure at open; absent from an older app.
    #[serde(default)]
    link: Option<LinkSpeed>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn json<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

fn code(s: ChannelStatus) -> u8 {
    match s {
        ChannelStatus::Open => 0,
        ChannelStatus::Moved => 1,
        ChannelStatus::Closed => 2,
    }
}

fn status_of(b: &[u8]) -> ChannelStatus {
    match b.first() {
        Some(0) => ChannelStatus::Open,
        Some(2) => ChannelStatus::Closed,
        _ => ChannelStatus::Moved,
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, ty: u8, p: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(5 + p.len());
    b.push(ty);
    b.extend_from_slice(&(p.len() as u32).to_le_bytes());
    b.extend_from_slice(p);
    w.write_all(&b).await?;
    w.flush().await
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h).await?;
    let len = u32::from_le_bytes([h[1], h[2], h[3], h[4]]);
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "link pipe frame too large"));
    }
    let mut b = vec![0u8; len as usize];
    r.read_exact(&mut b).await?;
    Ok((h[0], b))
}

fn app_pipe() -> Option<String> {
    sec::user().map(|u| format!("{PREFIX}{}", u.sid_text))
}

fn own_pipe() -> Option<String> {
    app_pipe().map(|b| format!("{b}.{}", std::process::id()))
}

// ---------------------------------------------------------------------- owner side

static SERVING_APP: OnceLock<()> = OnceLock::new();
static SERVING_OWN: OnceLock<()> = OnceLock::new();

/// Serves this process's link to its children. `app`: also on the app's well-known pipe (the
/// app calls this at launch). Setup functions call it with `false` when they first run.
pub fn serve(app: bool) {
    let link = Link::global();
    if app && SERVING_APP.set(()).is_ok() {
        if let Some(n) = app_pipe() {
            link.runtime().spawn(listen(link, n));
        }
    }
    if SERVING_OWN.set(()).is_ok() {
        if let Some(n) = own_pipe() {
            // inherited by every child started from now on
            std::env::set_var(ENV, &n);
            link.runtime().spawn(listen(link, n));
        }
    }
}

fn create(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let sa = sec::attrs().ok_or_else(|| io::Error::other("no security descriptor for the link pipe"))?;
    // SAFETY: `sa` points at a SECURITY_ATTRIBUTES that lives for the whole process
    unsafe { ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create_with_security_attributes_raw(name, sa) }
}

async fn listen(link: &'static Link, name: String) {
    // first instance: a pipe of that name made by anyone else (another app instance) wins
    let mut next = create(&name, true);
    loop {
        let Ok(server) = next else { return };
        let ok = server.connect().await.is_ok();
        // the next instance before the hand-off, so a second client finds one waiting
        next = create(&name, false);
        if ok {
            link.runtime().spawn(handle(link, server));
        }
    }
}

async fn handle(link: &'static Link, mut p: NamedPipeServer) {
    let req = match tokio::time::timeout(HELLO_WAIT, read_frame(&mut p)).await {
        Ok(Ok((fr::REQ, b))) => serde_json::from_slice::<Req>(&b).ok(),
        _ => None,
    };
    match req {
        Some(Req::Watch { v: V }) => watch_for(link, p).await,
        Some(Req::Open { v: V, service, priority }) => open_for(link, p, &service, priority).await,
        // another version or junk: closing tells the child there is no usable parent
        _ => {}
    }
}

async fn watch_for(link: &'static Link, p: NamedPipeServer) {
    let mut rx = link.events();
    let (mut rd, mut wr) = tokio::io::split(p);
    let mut event = None;
    let mut probe = [0u8; 1];
    loop {
        let u = Update { v: V, event: event.take(), status: link.status() };
        if write_frame(&mut wr, fr::UPDATE, &json(&u)).await.is_err() {
            return;
        }
        event = tokio::select! {
            e = rx.recv() => match e {
                Ok(e) => Some(e),
                Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => return,
            },
            // the child never writes here: a read ending means it is gone
            _ = rd.read(&mut probe) => return,
        };
    }
}

async fn open_for(link: &'static Link, mut p: NamedPipeServer, service: &str, priority: Priority) {
    let r = link.open_async(service, priority).await;
    let reply = Opened { v: V, result: r.as_ref().map(|c| (c.transport.clone(), c.id)).map_err(Clone::clone), link: r.as_ref().ok().map(Channel::link) };
    if write_frame(&mut p, fr::REPLY, &json(&reply)).await.is_err() {
        return;
    }
    let Ok(ch) = r else { return };
    let mut status = ch.status_watch();
    let mut link = ch.link_watch();
    link.borrow_and_update();
    let (mut crd, mut cwr) = tokio::io::split(ch);
    let (mut prd, mut pwr) = tokio::io::split(p);
    let to_child = async {
        let mut buf = vec![0u8; CHUNK];
        let mut watching = true;
        let mut linking = true;
        loop {
            tokio::select! {
                r = crd.read(&mut buf) => {
                    let n = r.unwrap_or(0);
                    if n == 0 {
                        let s = *status.borrow();
                        write_frame(&mut pwr, fr::STATUS, &[code(s)]).await?;
                        return write_frame(&mut pwr, fr::EOF, &[]).await;
                    }
                    write_frame(&mut pwr, fr::DATA, &buf[..n]).await?;
                }
                c = status.changed(), if watching => match c {
                    Ok(()) => {
                        let s = *status.borrow_and_update();
                        write_frame(&mut pwr, fr::STATUS, &[code(s)]).await?;
                    }
                    Err(_) => watching = false,
                },
                c = link.changed(), if linking => match c {
                    Ok(()) => {
                        let l = *link.borrow_and_update();
                        write_frame(&mut pwr, fr::LINK, &json(&l)).await?;
                    }
                    Err(_) => linking = false,
                },
            }
        }
    };
    let from_child = async {
        loop {
            match read_frame(&mut prd).await? {
                (fr::DATA, b) => cwr.write_all(&b).await?,
                (fr::EOF, _) => return cwr.shutdown().await,
                _ => {}
            }
        }
    };
    both(to_child, from_child).await;
}

// ---------------------------------------------------------------------- child side

static CHILD: AtomicBool = AtomicBool::new(false);

/// Marks this process a `--tool` child: its link is the app's when one answers. Call before
/// anything uses the link.
pub fn child() {
    CHILD.store(true, Ordering::SeqCst);
    if let Some(l) = Link::get() {
        let fresh = l.status().transports.is_empty();
        let mut m = lock(&l.child.mode);
        if fresh && matches!(*m, Mode::No) {
            *m = Mode::Undecided;
        }
    }
}

#[derive(Clone)]
enum Mode {
    /// Not a child: the link is this process's own.
    No,
    Undecided,
    Remote(Arc<Remote>),
    /// No parent answered: this process's own link.
    Own,
}

/// Per link: whether it is the app's (over a pipe) or this process's own.
pub(crate) struct ChildState {
    mode: Mutex<Mode>,
    deciding: tokio::sync::Mutex<()>,
    /// The own link's first bring-up finished (child without a parent).
    booted: watch::Sender<bool>,
}

impl ChildState {
    pub(crate) fn new() -> ChildState {
        let mode = if CHILD.load(Ordering::SeqCst) { Mode::Undecided } else { Mode::No };
        ChildState { mode: Mutex::new(mode), deciding: tokio::sync::Mutex::new(()), booted: watch::channel(false).0 }
    }

    /// The parent's link when this child uses it right now (never attaches).
    pub(crate) fn remote_now(&self) -> Option<Arc<Remote>> {
        match &*lock(&self.mode) {
            Mode::Remote(r) if r.alive() => Some(r.clone()),
            _ => None,
        }
    }

    fn undecided(&self) -> bool {
        match &*lock(&self.mode) {
            Mode::Undecided => true,
            Mode::Remote(r) => !r.alive(),
            Mode::No | Mode::Own => false,
        }
    }
}

/// Starts the decision in the background, for the sync calls (`status`, `events`).
pub(crate) fn kick() {
    let Some(link) = Link::get() else { return };
    if link.child.undecided() {
        link.runtime().spawn(async move {
            decide(link, true).await;
        });
    }
}

/// The parent's link if one answers; else this process's own, brought up here when `boot`
/// (the setup functions pass false: they bring it up themselves).
pub(crate) async fn decide(link: &'static Link, boot: bool) -> Option<Arc<Remote>> {
    if !link.child.undecided() {
        return link.child.remote_now();
    }
    let _g = link.child.deciding.lock().await;
    if !link.child.undecided() {
        return link.child.remote_now();
    }
    if let Some(r) = Remote::attach(link).await {
        *lock(&link.child.mode) = Mode::Remote(r.clone());
        return Some(r);
    }
    *lock(&link.child.mode) = Mode::Own;
    if boot {
        link.runtime().spawn(bring_up(link));
    } else {
        link.child.booted.send_replace(true);
    }
    None
}

// boxed: the setup functions it calls ask `decide` again
fn bring_up(link: &'static Link) -> crate::BoxFut<()> {
    Box::pin(async move {
        let _ = crate::setup::connect_wired().await;
        let _ = crate::setup::connect_bluetooth().await;
        link.child.booted.send_replace(true);
    })
}

/// For `open`: the parent's link, or None to use this process's own (in a child without a parent,
/// once its first bring-up had its chance: a transport is active or every attempt ended).
pub(crate) async fn route(link: &'static Link) -> Option<Arc<Remote>> {
    if matches!(*lock(&link.child.mode), Mode::No) {
        return None;
    }
    if let Some(r) = decide(link, true).await {
        return Some(r);
    }
    let mut ev = link.events();
    let mut booted = link.child.booted.subscribe();
    while !*booted.borrow_and_update() && link.active().is_none() {
        tokio::select! {
            r = booted.changed() => if r.is_err() { break },
            e = ev.recv() => if matches!(e, Err(RecvError::Closed)) { break },
        }
    }
    None
}

/// The app's link as this child sees it.
pub(crate) struct Remote {
    pipe: String,
    status: Mutex<Status>,
    alive: AtomicBool,
}

impl Remote {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub(crate) fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    async fn attach(link: &'static Link) -> Option<Arc<Remote>> {
        let own = own_pipe();
        let mut names: Vec<String> = std::env::var(ENV).ok().filter(|e| e.starts_with(PREFIX) && Some(e) != own.as_ref()).into_iter().collect();
        names.extend(app_pipe().filter(|a| !names.contains(a)));
        for name in names {
            let Ok(mut p) = connect(name.clone()).await else { continue };
            let first = async {
                write_frame(&mut p, fr::REQ, &json(&Req::Watch { v: V })).await?;
                read_frame(&mut p).await
            };
            let Ok(Ok((fr::UPDATE, b))) = tokio::time::timeout(HELLO_WAIT, first).await else { continue };
            let Ok(u) = serde_json::from_slice::<Update>(&b) else { continue };
            if u.v != V {
                continue;
            }
            let r = Arc::new(Remote { pipe: name, status: Mutex::new(u.status), alive: AtomicBool::new(true) });
            link.runtime().spawn(r.clone().follow(link, p));
            return Some(r);
        }
        None
    }

    async fn follow(self: Arc<Self>, link: &'static Link, mut p: NamedPipeClient) {
        while let Ok((fr::UPDATE, b)) = read_frame(&mut p).await {
            let Ok(u) = serde_json::from_slice::<Update>(&b) else { break };
            *lock(&self.status) = u.status;
            if let Some(e) = u.event {
                link.emit(e);
            }
        }
        self.alive.store(false, Ordering::SeqCst);
        *lock(&self.status) = Status::default();
        // features reopen on these; the next open finds the app again or brings up this
        // process's own link
        link.emit(Event::Active { transport: None });
        link.emit(Event::Availability { allowed: vec![], refused: vec![] });
    }

    pub(crate) async fn open(&self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        let mut p = connect(self.pipe.clone()).await.map_err(|_| OpenError::NoTransport)?;
        let req = Req::Open { v: V, service: service.into(), priority };
        let fut = async {
            write_frame(&mut p, fr::REQ, &json(&req)).await?;
            read_frame(&mut p).await
        };
        let (t, b) = tokio::time::timeout(OPEN_WAIT, fut).await.map_err(|_| OpenError::Timeout)?.map_err(|e| OpenError::Io(e.to_string()))?;
        if t != fr::REPLY {
            return Err(OpenError::Io("the app answered the open out of turn".into()));
        }
        let o: Opened = serde_json::from_slice(&b).map_err(|e| OpenError::Io(e.to_string()))?;
        let (tid, id) = o.result?;
        let l = o.link.unwrap_or(LinkSpeed { bytes_per_sec: crate::session::class_guess(tid.kind), class: tid.kind.class(), measured: false });
        let (app, mine) = tokio::io::duplex(wire::INITIAL_WINDOW as usize);
        let (tx, rx) = watch::channel(ChannelStatus::Open);
        let (ltx, lrx) = watch::channel(l);
        tokio::spawn(bridge(mine, p, tx, ltx));
        Ok(Channel::new(app, rx, lrx, service.into(), priority, tid, id))
    }
}

async fn bridge(mine: DuplexStream, p: NamedPipeClient, status: watch::Sender<ChannelStatus>, link: watch::Sender<LinkSpeed>) {
    let (mut mrd, mut mwr) = tokio::io::split(mine);
    let (mut prd, mut pwr) = tokio::io::split(p);
    let to_parent = async {
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = mrd.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                return write_frame(&mut pwr, fr::EOF, &[]).await;
            }
            write_frame(&mut pwr, fr::DATA, &buf[..n]).await?;
        }
    };
    let from_parent = async {
        loop {
            match read_frame(&mut prd).await {
                Ok((fr::DATA, b)) => mwr.write_all(&b).await?,
                Ok((fr::STATUS, b)) => {
                    status.send_replace(status_of(&b));
                }
                Ok((fr::LINK, b)) => {
                    if let Ok(l) = serde_json::from_slice::<LinkSpeed>(&b) {
                        link.send_replace(l);
                    }
                }
                Ok((fr::EOF, _)) => return mwr.shutdown().await,
                Ok(_) => {}
                Err(e) => {
                    // no last word from the app: it went away, so the channel moves
                    if *status.borrow() == ChannelStatus::Open {
                        status.send_replace(ChannelStatus::Moved);
                    }
                    let _ = mwr.shutdown().await;
                    return Err(e);
                }
            }
        }
    };
    both(to_parent, from_parent).await;
}

async fn connect(name: String) -> io::Result<NamedPipeClient> {
    // blocking only while every instance is busy (a kernel wait, not a poll)
    tokio::task::spawn_blocking(move || sec::connect(&name)).await.map_err(io::Error::other)?
}

mod sec {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_BUSY, ERROR_SUCCESS, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT};
    use windows::Win32::Security::{EqualSid, GetLengthSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Pipes::WaitNamedPipeW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub struct User {
        pub sid_text: String,
        sid: Vec<u8>,
    }

    pub fn user() -> Option<&'static User> {
        static U: OnceLock<Option<User>> = OnceLock::new();
        U.get_or_init(load).as_ref()
    }

    fn load() -> Option<User> {
        unsafe {
            let mut tok = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).ok()?;
            let mut len = 0u32;
            let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut len);
            // u64s: TOKEN_USER holds a pointer
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let r = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len);
            let _ = CloseHandle(tok);
            r.ok()?;
            let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
            let sid_bytes = std::slice::from_raw_parts(sid.0 as *const u8, GetLengthSid(sid) as usize).to_vec();
            let mut s = PWSTR::null();
            ConvertSidToStringSidW(sid, &mut s).ok()?;
            let text = s.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(s.0.cast())));
            Some(User { sid_text: text?, sid: sid_bytes })
        }
    }

    struct Sa(SECURITY_ATTRIBUTES);
    // SAFETY: the descriptor is never freed or changed after it is made
    unsafe impl Send for Sa {}
    unsafe impl Sync for Sa {}

    /// Owner and only grantee: this user. The owner is set too because an elevated process
    /// would otherwise make Administrators the owner, and children check it.
    pub fn attrs() -> Option<*mut c_void> {
        static SA: OnceLock<Option<Sa>> = OnceLock::new();
        SA.get_or_init(|| {
            let u = user()?;
            let sddl = HSTRING::from(format!("O:{0}D:P(A;;GA;;;{0})", u.sid_text));
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None) }.ok()?;
            Some(Sa(SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() }))
        })
        .as_ref()
        .map(|s| &s.0 as *const SECURITY_ATTRIBUTES as *mut c_void)
    }

    /// Another user could have made a pipe of this name first; only talk to one this user owns.
    fn owned_by_me(h: HANDLE) -> bool {
        let Some(u) = user() else { return false };
        unsafe {
            let mut owner = PSID::default();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            if GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut sd)) != ERROR_SUCCESS {
                return false;
            }
            let ok = EqualSid(owner, PSID(u.sid.as_ptr() as *mut c_void)).is_ok();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            ok
        }
    }

    pub fn connect(name: &str) -> io::Result<NamedPipeClient> {
        for _ in 0..4 {
            match ClientOptions::new().open(name) {
                Ok(c) if owned_by_me(HANDLE(c.as_raw_handle())) => return Ok(c),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the link pipe belongs to another user")),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => unsafe {
                    let _ = WaitNamedPipeW(&HSTRING::from(name), 500);
                },
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "the link pipe stayed busy"))
    }
}
