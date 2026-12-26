//! The phone app's side of the data link on one connection to its port 47140, as
//! `DataLinkCore` in tetherly-ios: the preamble and its answer byte, `hello`/`hello_ack`, pongs,
//! `net`, `open` with `open_ok`/`open_err`, multiplexed channels with credit, channels on their
//! own stream, `services` when the list changes, and the PC's `link` and `speed` frames.

use crate::stats::Stats;
use datalink::wire::{self, ty, Priority};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

const PIPE: usize = 512 * 1024;

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}
pub type BoxStream = Box<dyn Stream>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One channel the PC opened, as a service sees it.
pub struct Accepted {
    pub service: String,
    pub priority: Priority,
    /// The channel came on its own stream (a separate usbmux connection).
    pub own_stream: bool,
    pub channel: u32,
    pub io: BoxStream,
    ctl: mpsc::UnboundedSender<Vec<u8>>,
}

impl Accepted {
    /// The channel's bytes, and what sends `speed` frames for it.
    pub fn into_parts(self) -> (BoxStream, SpeedReport) {
        (self.io, SpeedReport { ctl: self.ctl, channel: self.channel })
    }
}

pub struct SpeedReport {
    ctl: mpsc::UnboundedSender<Vec<u8>>,
    channel: u32,
}

impl SpeedReport {
    /// A `speed` frame for the channel (the `_speed` service's upload report).
    pub fn up(&self, bytes: u64, ms: u64) {
        let _ = self.ctl.send(wire::encode_json(ty::SPEED, self.channel, &wire::Speed { dir: wire::SpeedDir::Up, bytes, ms }));
    }
}

pub type Handler = Arc<dyn Fn(Accepted) + Send + Sync>;

/// The phone's services and its live control sessions.
pub struct Phone {
    services: Mutex<HashMap<String, Handler>>,
    /// Stream channels that got `open_ok`, waiting for their stream's preamble.
    pending: Mutex<HashMap<(u64, u32), Accepted>>,
    controls: Mutex<Vec<mpsc::UnboundedSender<Vec<u8>>>>,
    pub stats: Arc<Stats>,
    /// The phone's own interfaces, sent as `net` at each session start.
    pub net: Mutex<wire::PhoneNet>,
    /// The PC's last `link` figure.
    pub link_figure: Mutex<Option<wire::LinkFigure>>,
    /// Pings go unanswered while set (a phone that froze).
    pub mute: std::sync::atomic::AtomicBool,
    pub phone_id: String,
}

impl Phone {
    pub fn new(stats: Arc<Stats>, phone_id: &str) -> Arc<Phone> {
        Arc::new(Phone {
            services: Mutex::default(),
            pending: Mutex::default(),
            controls: Mutex::default(),
            stats,
            // cellular only: no Wi-Fi or Bluetooth for the PC to go looking for
            net: Mutex::new(wire::PhoneNet { cellular: true, foreground: Some(true), listening: Some(true), ble: Some("off".into()), ..Default::default() }),
            link_figure: Mutex::default(),
            mute: Default::default(),
            phone_id: phone_id.into(),
        })
    }

    /// Offers `name`: every channel the PC opens to it goes to `h`. Live sessions hear `services`.
    pub fn serve(&self, name: &str, h: Handler) {
        let new = lock(&self.services).insert(name.into(), h).is_none();
        if new {
            self.announce();
        }
    }

    pub fn unserve(&self, name: &str) {
        if lock(&self.services).remove(name).is_some() {
            self.announce();
        }
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.services).keys().cloned().collect();
        v.sort();
        v
    }

    fn announce(&self) {
        let f = wire::encode_json(ty::SERVICES, 0, &wire::Services { services: self.names() });
        lock(&self.controls).retain(|c| c.send(f.clone()).is_ok());
    }

    /// `net` on every live session (the phone's interfaces changed).
    pub fn send_net(&self, n: wire::PhoneNet) {
        *lock(&self.net) = n.clone();
        let f = wire::encode_json(ty::NET, 0, &n);
        lock(&self.controls).retain(|c| c.send(f.clone()).is_ok());
    }

    /// Control sessions up now.
    pub fn sessions(&self) -> usize {
        let mut c = lock(&self.controls);
        c.retain(|s| !s.is_closed());
        c.len()
    }

    fn deliver(&self, a: Accepted) {
        self.stats.opened(&a.service);
        let h = lock(&self.services).get(&a.service).cloned();
        if let Some(h) = h {
            h(a);
        }
    }

    /// Serves one connection to the app's port (a control carrier or a channel's stream).
    pub async fn serve_conn<S>(self: Arc<Self>, io: S)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let mut io: BoxStream = Box::new(io);
        let mut p = [0u8; wire::PREAMBLE_LEN];
        if io.read_exact(&mut p).await.is_err() || p[..4] != wire::MAGIC {
            return;
        }
        let session = u64::from_be_bytes(p[37..45].try_into().unwrap_or_default());
        let channel = u32::from_be_bytes(p[45..49].try_into().unwrap_or_default());
        match p[4] {
            wire::KIND_CONTROL => {
                if io.write_all(&[0]).await.is_ok() {
                    self.stats.add(&self.stats.carriers, 1);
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
                self.stats.add(&self.stats.streams, 1);
                a.io = io;
                self.deliver(a);
            }
            _ => {}
        }
    }

    async fn control(self: Arc<Self>, io: BoxStream) {
        let (mut rd, mut wr) = tokio::io::split(io);
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        // pings are answered before the hello lands, as the phone does
        let hello = loop {
            let Ok(f) = wire::read_frame(&mut rd).await else { return };
            match f.ty {
                ty::PING => {
                    if wr.write_all(&wire::encode(ty::PONG, 0, &f.payload)).await.is_err() {
                        return;
                    }
                }
                ty::HELLO => match serde_json::from_slice::<wire::Hello>(&f.payload) {
                    Ok(h) => break h,
                    Err(_) => return,
                },
                _ => {}
            }
        };
        let services = {
            let mut c = lock(&self.controls);
            c.push(out.clone());
            self.names()
        };
        self.stats.note(format!("session {} up over {} from {}", hello.session, hello.transport, hello.pc_id));
        let ack = wire::HelloAck { v: wire::VERSION, phone_id: self.phone_id.clone(), services };
        let net = lock(&self.net).clone();
        let mut first = wire::encode_json(ty::HELLO_ACK, 0, &ack);
        first.extend(wire::encode_json(ty::NET, 0, &net));
        if wr.write_all(&first).await.is_err() {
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
        let _end = EndAll(chans.clone());
        while let Ok(f) = wire::read_frame(&mut rd).await {
            let ch = f.channel;
            match f.ty {
                ty::PING => {
                    self.stats.add(&self.stats.pings, 1);
                    if !self.mute.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = out.send(wire::encode(ty::PONG, 0, &f.payload));
                    }
                }
                ty::OPEN => {
                    let Ok(o) = serde_json::from_slice::<wire::Open>(&f.payload) else { continue };
                    if ch & 1 != 1 {
                        let _ = out.send(wire::encode_json(ty::OPEN_ERR, ch, &wire::OpenErr { code: "refused".into(), msg: "channel ids from the PC are odd".into() }));
                        continue;
                    }
                    if !lock(&self.services).contains_key(&o.service) {
                        let e = wire::OpenErr { code: "unknown".into(), msg: format!("no service {}", o.service) };
                        let _ = out.send(wire::encode_json(ty::OPEN_ERR, ch, &e));
                        continue;
                    }
                    // same rule as the phone: a stream of its own only when asked and not interactive
                    let own = o.stream && o.priority != Priority::Interactive;
                    let (svc, mine) = tokio::io::duplex(PIPE);
                    let a = Accepted { service: o.service, priority: o.priority, own_stream: own, channel: ch, io: Box::new(svc), ctl: out.clone() };
                    if own {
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
                    self.deliver(a);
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
                        *lock(&self.link_figure) = Some(l);
                    }
                }
                ty::SPEED => {
                    if let Ok(s) = serde_json::from_slice::<wire::Speed>(&f.payload) {
                        self.stats.note(format!("speed report from the PC: {:?} {} bytes in {} ms", s.dir, s.bytes, s.ms));
                    }
                }
                ty::PAIR_BT => {
                    // no Bluetooth on the mock: say so, as a phone with it off would after asking
                    if let Ok(r) = serde_json::from_slice::<wire::PairBluetooth>(&f.payload) {
                        let s = wire::PairBluetoothState { seq: r.seq, state: wire::PairBluetoothStep::Failed, reason: Some("the mock phone has no Bluetooth".into()) };
                        let _ = out.send(wire::encode_json(ty::PAIR_BT_STATE, 0, &s));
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
        self.stats.note(format!("session {} ended", hello.session));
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

    fn end(&self) {
        lock(&self.inbound).take();
        self.kill.cancel();
    }
}

/// PC to service: each `data` payload into the pipe, then credit for it.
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

/// Service to PC: `data` frames within the PC's credit; the service closing its end closes the
/// channel.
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
