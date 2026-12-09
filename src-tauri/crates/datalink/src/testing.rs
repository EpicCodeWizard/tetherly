//! A fake phone for host-only tests (feature `test-harness`). It speaks the phone side of the wire
//! format over in-process duplex pipes: the preamble, `hello`/`hello_ack`, keepalive, `open`, the
//! multiplexed channels with credits, channels with their own stream, `services` whenever
//! [`FakePhone::serve`] or [`FakePhone::unserve`] changes the list, and the PC's `link` figures. The PC side is the real
//! [`Link::global`], so a feature under test opens its service exactly as it does in the app.
//!
//! The transport is `wifi:loopback`: a wifi kind starts no background probe (wired would, and the
//! probe touches usbmux and the network). `_speed` is not served, so the link records a failed
//! speed test for it; that only shows in `Status::errors`.
//!
//! ```ignore
//! let phone = FakePhone::start()?;              // the link is up on the loopback transport
//! let _g = phone.lock();                        // one test at a time per process
//! let mut svc = phone.serve("clipboard");
//! // ... start the feature; it calls Link::global().open("clipboard", ..)
//! let s = svc.accept(Duration::from_secs(5)).unwrap();
//! let tcp = s.into_tcp()?;                      // or s.io (async) or s.into_blocking()
//! ```

use crate::channel::block_on;
use crate::link::Link;
use crate::transport::{Carrier, Kind, Transport, TransportId};
use crate::wire::{self, ty, Priority};
use crate::BoxFut;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

pub const TRANSPORT_NAME: &str = "loopback";
pub const PHONE_ID: &str = "fake-phone";
const PIPE: usize = 256 * 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One channel the PC opened, from the phone's side.
pub struct Accepted {
    pub service: String,
    pub priority: Priority,
    /// True when the channel got its own stream (realtime and bulk), false when multiplexed.
    pub own_stream: bool,
    /// The channel's bytes. EOF when the PC closes the channel or the link goes down.
    pub io: DuplexStream,
}

impl Accepted {
    /// The channel as a loopback `TcpStream`, for fakes written against sockets (timeouts,
    /// `try_clone`, shutdown). A bridge task on the link's runtime copies both ways.
    pub fn into_tcp(self) -> io::Result<std::net::TcpStream> {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let c = std::net::TcpStream::connect(l.local_addr()?)?;
        let (s, _) = l.accept()?;
        let _ = c.set_nodelay(true);
        let _ = s.set_nodelay(true);
        s.set_nonblocking(true)?;
        let rt = Link::global().runtime();
        let s = {
            let _g = rt.enter();
            tokio::net::TcpStream::from_std(s)?
        };
        let mut io = self.io;
        rt.spawn(async move {
            let mut s = s;
            let _ = tokio::io::copy_bidirectional(&mut io, &mut s).await;
            let _ = s.shutdown().await;
        });
        Ok(c)
    }

    /// The channel as blocking `Read + Write` (no timeouts; use [`Accepted::into_tcp`] for those).
    pub fn into_blocking(self) -> BlockingStream {
        BlockingStream(self.io)
    }
}

pub struct BlockingStream(pub DuplexStream);

impl io::Read for BlockingStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        block_on(self.0.read(buf))
    }
}

impl io::Write for BlockingStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        block_on(self.0.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        block_on(self.0.flush())
    }
}

/// A service the fake phone offers; every channel the PC opens to it arrives here.
pub struct Service {
    pub name: String,
    rx: mpsc::UnboundedReceiver<Accepted>,
}

impl Service {
    /// Waits for the next channel. Blocking: call from a plain thread.
    pub fn accept(&mut self, timeout: Duration) -> Option<Accepted> {
        let sleep = {
            let _g = Link::global().runtime().enter();
            tokio::time::sleep(timeout)
        };
        let rx = &mut self.rx;
        block_on(async move {
            tokio::select! {
                a = rx.recv() => a,
                _ = sleep => None,
            }
        })
    }

    /// The next channel (None once the service was replaced or removed).
    pub async fn next(&mut self) -> Option<Accepted> {
        self.rx.recv().await
    }

    /// A channel already waiting, if any.
    pub fn try_accept(&mut self) -> Option<Accepted> {
        self.rx.try_recv().ok()
    }
}

/// The phone end of the loopback transport. Process-wide, like [`Link::global`].
pub struct FakePhone {
    services: Mutex<HashMap<String, mpsc::UnboundedSender<Accepted>>>,
    /// Stream channels the phone said `open_ok` to, waiting for their stream preamble.
    pending: Mutex<HashMap<(u64, u32), Accepted>>,
    gone: Mutex<CancellationToken>,
    serial: Mutex<()>,
    /// Live control sessions' outgoing frames, for `services`.
    controls: Mutex<Vec<mpsc::UnboundedSender<Vec<u8>>>>,
    /// The last `link` frame the PC sent.
    link: Mutex<Option<wire::LinkFigure>>,
}

static PHONE: OnceLock<FakePhone> = OnceLock::new();

impl FakePhone {
    pub fn global() -> &'static FakePhone {
        PHONE.get_or_init(|| FakePhone {
            services: Mutex::default(),
            pending: Mutex::default(),
            gone: Mutex::new(CancellationToken::new()),
            serial: Mutex::new(()),
            controls: Mutex::default(),
            link: Mutex::default(),
        })
    }

    /// The global fake phone with the link up on it.
    pub fn start() -> Result<&'static FakePhone, String> {
        let p = Self::global();
        p.plug()?;
        Ok(p)
    }

    pub fn transport_id() -> TransportId {
        TransportId { kind: Kind::Wifi, name: TRANSPORT_NAME.into() }
    }

    /// Serializes the tests of one process: they share the link and the service names.
    pub fn lock(&self) -> MutexGuard<'_, ()> {
        lock(&self.serial)
    }

    pub fn is_up() -> bool {
        Link::global().status().transports.iter().any(|t| t.transport.as_ref() == Some(&Self::transport_id()))
    }

    /// Brings the loopback transport up (no-op when it is up). Blocking.
    pub fn plug(&'static self) -> Result<(), String> {
        // held across the attach: a second plug would replace the token the first transport
        // holds, and unplug would then cancel a token nothing uses
        let mut g = lock(&self.gone);
        if Self::is_up() {
            return Ok(());
        }
        *g = CancellationToken::new();
        let gone = g.clone();
        block_on(Link::global().attach(Arc::new(Loopback { phone: self, gone })))?;
        if Self::is_up() {
            Ok(())
        } else {
            Err("the loopback transport did not come up".into())
        }
    }

    /// Takes the loopback transport down as a pulled cable would: open channels end `moved`.
    /// Returns once the link has seen it.
    pub fn unplug(&self) {
        let _g = {
            let g = lock(&self.gone);
            g.cancel();
            g
        };
        let until = Instant::now() + Duration::from_secs(5);
        while Self::is_up() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Offers `name`; replaces an earlier registration of the same name. A new name is announced
    /// with `services` on every live session, as the phone does after `register`.
    pub fn serve(&self, name: &str) -> Service {
        let (tx, rx) = mpsc::unbounded_channel();
        let new = lock(&self.services).insert(name.into(), tx).is_none();
        if new {
            self.announce();
        }
        Service { name: name.into(), rx }
    }

    /// Stops offering `name`: opens get `open_err unknown`, and live sessions get `services`.
    pub fn unserve(&self, name: &str) {
        if lock(&self.services).remove(name).is_some() {
            self.announce();
        }
    }

    /// The last speed figure the PC sent in a `link` frame.
    pub fn link_figure(&self) -> Option<wire::LinkFigure> {
        *lock(&self.link)
    }

    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.services).keys().cloned().collect();
        v.sort();
        v
    }

    fn announce(&self) {
        let f = wire::encode_json(ty::SERVICES, 0, &wire::Services { services: self.names() });
        lock(&self.controls).retain(|c| c.send(f.clone()).is_ok());
    }

    fn deliver(&self, a: Accepted) -> Result<(), Accepted> {
        let tx = lock(&self.services).get(&a.service).cloned();
        match tx {
            Some(tx) => tx.send(a).map_err(|e| e.0),
            None => Err(a),
        }
    }

    fn offers(&self, name: &str) -> bool {
        lock(&self.services).get(name).is_some_and(|t| !t.is_closed())
    }

    async fn conn(&'static self, mut io: DuplexStream) {
        let mut p = [0u8; wire::PREAMBLE_LEN];
        if io.read_exact(&mut p).await.is_err() {
            return;
        }
        if p[..4] != wire::MAGIC {
            return;
        }
        let session = u64::from_be_bytes(p[37..45].try_into().unwrap_or_default());
        let channel = u32::from_be_bytes(p[45..49].try_into().unwrap_or_default());
        match p[4] {
            wire::KIND_CONTROL => {
                if io.write_all(&[0]).await.is_ok() {
                    self.control(io).await;
                }
            }
            wire::KIND_STREAM => {
                let Some(mut a) = lock(&self.pending).remove(&(session, channel)) else {
                    let _ = io.write_all(&[2]).await;
                    return;
                };
                if io.write_all(&[0]).await.is_err() {
                    return;
                }
                a.io = io;
                let _ = self.deliver(a);
            }
            _ => {}
        }
    }

    async fn control(&'static self, io: DuplexStream) {
        let (mut rd, mut wr) = tokio::io::split(io);
        let Ok(f) = wire::read_frame(&mut rd).await else { return };
        let Ok(hello) = serde_json::from_slice::<wire::Hello>(&f.payload) else { return };
        if f.ty != ty::HELLO {
            return;
        }
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        // the list and the registration together: a serve in between is not lost
        let services = {
            let mut c = lock(&self.controls);
            c.push(out.clone());
            self.names()
        };
        let ack = wire::HelloAck { v: wire::VERSION, phone_id: PHONE_ID.into(), services };
        if wr.write_all(&wire::encode_json(ty::HELLO_ACK, 0, &ack)).await.is_err() {
            return;
        }
        let writer = tokio::spawn(async move {
            while let Some(f) = out_rx.recv().await {
                if wr.write_all(&f).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        let chans: Arc<Mutex<HashMap<u32, Chan>>> = Arc::default();
        // an unplug drops this future mid-read: the guard still ends every channel, so the
        // test's side of each sees EOF as it would when the link goes
        let _end = EndAll(chans.clone());
        while let Ok(f) = wire::read_frame(&mut rd).await {
            let ch = f.channel;
            match f.ty {
                ty::PING => {
                    let _ = out.send(wire::encode(ty::PONG, 0, &f.payload));
                }
                ty::OPEN => {
                    let Ok(o) = serde_json::from_slice::<wire::Open>(&f.payload) else { continue };
                    if !self.offers(&o.service) {
                        let e = wire::OpenErr { code: "unknown".into(), msg: format!("the fake phone does not serve {}", o.service) };
                        let _ = out.send(wire::encode_json(ty::OPEN_ERR, ch, &e));
                        continue;
                    }
                    let (test, mine) = tokio::io::duplex(PIPE);
                    let a = Accepted { service: o.service, priority: o.priority, own_stream: o.stream, io: test };
                    if o.stream {
                        // the stream replaces the placeholder pipe once its preamble arrives
                        lock(&self.pending).insert((hello.session, ch), a);
                        let _ = out.send(wire::encode(ty::OPEN_OK, ch, &[]));
                        continue;
                    }
                    let c = Chan::new();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    *lock(&c.inbound) = Some(in_tx);
                    lock(&chans).insert(ch, c.clone());
                    let _ = out.send(wire::encode(ty::OPEN_OK, ch, &[]));
                    let (r, w) = tokio::io::split(mine);
                    tokio::spawn(pump_in(ch, w, in_rx, out.clone()));
                    tokio::spawn(pump_out(ch, r, c, out.clone(), chans.clone()));
                    if self.deliver(a).is_err() {
                        if let Some(c) = lock(&chans).remove(&ch) {
                            c.end();
                        }
                        let _ = out.send(wire::encode(ty::CLOSE, ch, &[]));
                    }
                }
                ty::DATA => {
                    if let Some(c) = lock(&chans).get(&ch) {
                        if let Some(tx) = lock(&c.inbound).as_ref() {
                            let _ = tx.send(f.payload);
                        }
                    }
                }
                ty::CREDIT => {
                    if let (Some(c), Ok(b)) = (lock(&chans).get(&ch).cloned(), <[u8; 4]>::try_from(f.payload.as_slice())) {
                        *lock(&c.credit) += u32::from_be_bytes(b) as u64;
                        c.credit_ready.notify_one();
                    }
                }
                ty::CLOSE => {
                    if let Some(c) = lock(&chans).remove(&ch) {
                        c.end();
                    }
                }
                ty::LINK => {
                    if let Ok(l) = serde_json::from_slice::<wire::LinkFigure>(&f.payload) {
                        *lock(&self.link) = Some(l);
                    }
                }
                ty::BYE => break,
                _ => {}
            }
        }
        drop(_end);
        lock(&self.pending).retain(|(s, _), _| *s != hello.session);
        drop(out);
        let _ = writer.await;
    }
}

/// Ends every channel of a control session when dropped.
struct EndAll(Arc<Mutex<HashMap<u32, Chan>>>);

impl Drop for EndAll {
    fn drop(&mut self) {
        for (_, c) in lock(&self.0).drain() {
            c.end();
        }
    }
}

/// One multiplexed channel on the phone side.
#[derive(Clone)]
struct Chan(Arc<ChanInner>);

struct ChanInner {
    credit: Mutex<u64>,
    credit_ready: Notify,
    inbound: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    kill: CancellationToken,
}

impl std::ops::Deref for Chan {
    type Target = ChanInner;
    fn deref(&self) -> &ChanInner {
        &self.0
    }
}

impl Chan {
    fn new() -> Chan {
        Chan(Arc::new(ChanInner { credit: Mutex::new(wire::INITIAL_WINDOW as u64), credit_ready: Notify::new(), inbound: Mutex::new(None), kill: CancellationToken::new() }))
    }

    /// The test's read side ends after the queued data; the phone stops sending.
    fn end(&self) {
        lock(&self.inbound).take();
        self.kill.cancel();
    }
}

/// PC to test: each `data` payload into the pipe, then credit for it.
async fn pump_in(ch: u32, mut w: WriteHalf<DuplexStream>, mut rx: mpsc::UnboundedReceiver<Vec<u8>>, out: mpsc::UnboundedSender<Vec<u8>>) {
    while let Some(p) = rx.recv().await {
        if w.write_all(&p).await.is_err() {
            break;
        }
        if !p.is_empty() {
            let _ = out.send(wire::encode(ty::CREDIT, ch, &(p.len() as u32).to_be_bytes()));
        }
    }
    let _ = w.shutdown().await;
}

/// Test to PC: `data` frames within the PC's credit; the test closing its end closes the channel.
async fn pump_out(ch: u32, mut r: ReadHalf<DuplexStream>, c: Chan, out: mpsc::UnboundedSender<Vec<u8>>, chans: Arc<Mutex<HashMap<u32, Chan>>>) {
    let mut buf = vec![0u8; wire::MAX_FRAME_HIGH];
    loop {
        let n = tokio::select! {
            r = r.read(&mut buf) => r.unwrap_or(0),
            _ = c.kill.cancelled() => return,
        };
        if n == 0 {
            if lock(&chans).remove(&ch).is_some() {
                c.end();
                let _ = out.send(wire::encode(ty::CLOSE, ch, &[]));
            }
            return;
        }
        let mut off = 0;
        while off < n {
            let take = loop {
                {
                    let mut have = lock(&c.credit);
                    if *have > 0 {
                        let t = (*have as usize).min(n - off);
                        *have -= t as u64;
                        break t;
                    }
                }
                tokio::select! {
                    _ = c.credit_ready.notified() => {}
                    _ = c.kill.cancelled() => return,
                }
            };
            let _ = out.send(wire::encode(ty::DATA, ch, &buf[off..off + take]));
            off += take;
        }
    }
}

/// The PC end of the loopback: every carrier and stream is a fresh duplex pipe whose other end
/// the fake phone serves.
struct Loopback {
    phone: &'static FakePhone,
    gone: CancellationToken,
}

impl Loopback {
    fn dial(&self) -> BoxFut<io::Result<Carrier>> {
        let phone = self.phone;
        let gone = self.gone.clone();
        Box::pin(async move {
            if gone.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "the fake phone is unplugged"));
            }
            let (pc, ph) = tokio::io::duplex(PIPE);
            tokio::spawn(async move {
                tokio::select! {
                    _ = phone.conn(ph) => {}
                    _ = gone.cancelled() => {}
                }
            });
            Ok(Box::new(pc) as Carrier)
        })
    }
}

impl Transport for Loopback {
    fn id(&self) -> TransportId {
        FakePhone::transport_id()
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>> {
        self.dial()
    }
    fn supports_streams(&self) -> bool {
        true
    }
    fn open_stream(&self) -> BoxFut<io::Result<Carrier>> {
        self.dial()
    }
    fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }
}
