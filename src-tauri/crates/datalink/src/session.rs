//! One control session per up transport: the handshake, the keepalive, and the channel mux with
//! credits and the priority scheduler. Channels with their own stream are opened here too.

use crate::channel::{Channel, ChannelStatus, LinkSpeed};
use crate::pace::{self, Pacer, Realtime};
use crate::transport::{Carrier, Transport, TransportId};
use crate::wire::{self, ty, Frame, Priority};
use crate::OpenError;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio_util::sync::CancellationToken;

pub const PING_EVERY: Duration = Duration::from_secs(2);
pub const MISSED_PONGS: u32 = 3;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL: usize = 0;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A waiting lane goes next after this many frames of higher lanes passed it: interactive gets at
/// least a quarter of the frames however busy realtime is, bulk never stalls completely.
const SKIPS_ALLOWED: [u32; 4] = [0, 0, 3, 15];

#[derive(Default)]
struct Lanes {
    q: [VecDeque<Vec<u8>>; 4],
    skipped: [u32; 4],
}

/// Lane 0 control, then realtime, interactive, bulk, with the starvation guard above.
#[derive(Default)]
struct Sched {
    q: Mutex<Lanes>,
    ready: Notify,
}

impl Sched {
    fn push(&self, lane: usize, frame: Vec<u8>) {
        lock(&self.q).q[lane].push_back(frame);
        self.ready.notify_one();
    }

    #[cfg(test)]
    fn pop(&self) -> Option<Vec<u8>> {
        lock(&self.q).pop()
    }

    /// Appends frames in scheduler order until `out` reaches `max` bytes: one carrier write for
    /// a burst instead of one per frame.
    fn pop_into(&self, out: &mut Vec<u8>, max: usize) {
        let mut l = lock(&self.q);
        while out.len() < max {
            let Some(f) = l.pop() else { break };
            out.extend_from_slice(&f);
        }
    }
}

impl Lanes {
    fn pop(&mut self) -> Option<Vec<u8>> {
        let l = self;
        if let Some(f) = l.q[CONTROL].pop_front() {
            return Some(f);
        }
        let lane = (2..4)
            .find(|&i| !l.q[i].is_empty() && l.skipped[i] >= SKIPS_ALLOWED[i])
            .or_else(|| (1..4).find(|&i| !l.q[i].is_empty()))?;
        l.skipped[lane] = 0;
        for i in lane + 1..4 {
            if !l.q[i].is_empty() {
                l.skipped[i] += 1;
            }
        }
        l.q[lane].pop_front()
    }
}

struct Chan {
    lane: usize,
    tx: Mutex<Tx>,
    rx: Mutex<Inbox>,
    speed: Option<mpsc::UnboundedSender<wire::Speed>>,
    /// Ends the channel's I/O (moved, session down).
    kill: CancellationToken,
    status: watch::Sender<ChannelStatus>,
    /// The pacer registration of a realtime channel, given up when the channel ends.
    rt: Mutex<Option<Arc<Realtime>>>,
}

/// Send side of a multiplexed channel: the phone's credit and the writer waiting on it. An own
/// stream only parks its writer here, so a kill wakes it.
#[derive(Default)]
struct Tx {
    credit: u64,
    waker: Option<Waker>,
    /// The phone closed the channel: it drops whatever still comes.
    peer_closed: bool,
}

/// Receive side: `data` payloads the reader task handed over, read by the feature in place (no
/// task or pipe in between). Credit goes back as payloads fit in the first `INITIAL_WINDOW`
/// bytes held here, the same budget the old in-memory pipe gave, and the rest as they are read.
#[derive(Default)]
struct Inbox {
    q: VecDeque<Vec<u8>>,
    off: usize,
    buffered: u64,
    /// Bytes of `buffered` already credited; always `min(buffered, INITIAL_WINDOW)` after settle.
    held: u64,
    /// EOF once `q` is drained.
    ended: bool,
    /// No more credit: the channel is closed.
    no_credit: bool,
    waker: Option<Waker>,
}

impl Inbox {
    /// Credit owed now.
    fn settle(&mut self) -> u64 {
        let target = self.buffered.min(wire::INITIAL_WINDOW as u64);
        let add = target.saturating_sub(self.held);
        self.held = self.held.max(target);
        add
    }

    /// Copies queued bytes into `buf`; returns the credit owed for them.
    fn read_into(&mut self, buf: &mut ReadBuf<'_>) -> u64 {
        let mut k = 0usize;
        while buf.remaining() > 0 {
            let Some(f) = self.q.front() else { break };
            let t = (f.len() - self.off).min(buf.remaining());
            buf.put_slice(&f[self.off..self.off + t]);
            self.off += t;
            k += t;
            if self.off == f.len() {
                self.q.pop_front();
                self.off = 0;
            }
        }
        let k = k as u64;
        self.buffered -= k;
        let from_held = k.min(self.held);
        self.held -= from_held;
        let owed = (k - from_held) + self.settle();
        if self.no_credit { 0 } else { owed }
    }
}

fn wake(w: Option<Waker>) {
    if let Some(w) = w {
        w.wake();
    }
}

fn park(slot: &mut Option<Waker>, cx: &Context<'_>) {
    match slot {
        Some(w) if w.will_wake(cx.waker()) => {}
        _ => *slot = Some(cx.waker().clone()),
    }
}

impl Chan {
    /// The session ended the channel (moved, session down): reads drain then end, writes fail.
    fn end(&self, status: ChannelStatus) {
        let _ = self.status.send(status);
        self.kill.cancel();
        let r = {
            let mut ib = lock(&self.rx);
            ib.ended = true;
            ib.no_credit = true;
            ib.waker.take()
        };
        wake(r);
        wake(lock(&self.tx).waker.take());
        if let Some(rt) = lock(&self.rt).take() {
            rt.close();
        }
    }
}

enum Reply {
    Ok,
    Err(wire::OpenErr),
}

pub struct Session {
    pub tid: TransportId,
    pub id: u64,
    pub transport: Arc<dyn Transport>,
    pub phone_id: String,
    /// From `hello_ack`, then each `services` frame.
    services: watch::Sender<Vec<String>>,
    /// The transport's speed figure; channels and the phone (frame `link`) follow it.
    link: watch::Sender<LinkSpeed>,
    sched: Sched,
    chans: Mutex<HashMap<u32, Arc<Chan>>>,
    pending: Mutex<HashMap<u32, oneshot::Sender<Reply>>>,
    next_ch: AtomicU32,
    last_pong: AtomicU64,
    pub down: CancellationToken,
    reason: Mutex<Option<String>>,
    /// Shares this transport between realtime and the rest; the link sets its speed.
    pub pacer: Arc<Pacer>,
}

impl Session {
    /// Opens the carrier, says hello and starts the reader, writer and keepalive tasks.
    pub async fn start(transport: Arc<dyn Transport>, pc_id: &str, phone_id: Option<String>) -> io::Result<Arc<Session>> {
        let mut c = transport.open_carrier().await?;
        let token = transport.token();
        let id = loop {
            let r: u64 = rand::random();
            if r != 0 {
                break r;
            }
        };
        let tid = transport.id();
        let fut = async {
            wire::handshake(&mut c, wire::KIND_CONTROL, &token, 0, 0).await?;
            let hello = wire::Hello { v: wire::VERSION, pc_id: pc_id.into(), phone_id, transport: tid.kind.as_str().into(), session: id };
            c.write_all(&wire::encode_json(ty::HELLO, 0, &hello)).await?;
            c.flush().await?;
            loop {
                let f = wire::read_frame(&mut c).await?;
                match f.ty {
                    ty::HELLO_ACK => return Ok::<_, io::Error>(serde_json::from_slice::<wire::HelloAck>(&f.payload).unwrap_or_default()),
                    ty::BYE => return Err(io::Error::new(io::ErrorKind::ConnectionRefused, bye_reason(&f.payload))),
                    _ => {}
                }
            }
        };
        let ack = tokio::time::timeout(HELLO_TIMEOUT, fut).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the phone did not answer hello"))??;
        let guess = class_guess(tid.kind);
        let pacer = Arc::new(Pacer::new(guess));
        let link = watch::channel(LinkSpeed { bytes_per_sec: guess, class: tid.kind.class(), measured: false }).0;
        let s = Arc::new(Session {
            tid,
            id,
            transport,
            phone_id: ack.phone_id,
            services: watch::channel(ack.services).0,
            link,
            sched: Sched::default(),
            chans: Mutex::default(),
            pending: Mutex::default(),
            next_ch: AtomicU32::new(1),
            last_pong: AtomicU64::new(0),
            down: CancellationToken::new(),
            reason: Mutex::new(None),
            pacer,
        });
        s.send_link();
        let (rd, wr) = tokio::io::split(c);
        tokio::spawn(s.clone().writer(wr));
        tokio::spawn(s.clone().reader(rd));
        tokio::spawn(s.clone().keepalive());
        Ok(s)
    }

    pub fn services(&self) -> Vec<String> {
        self.services.borrow().clone()
    }

    /// Changes on every `services` frame that alters the list.
    pub fn services_watch(&self) -> watch::Receiver<Vec<String>> {
        self.services.subscribe()
    }

    pub fn link_speed(&self) -> LinkSpeed {
        *self.link.borrow()
    }

    /// New speed figure for this transport: paces by it, tells open channels and the phone.
    /// Returns whether it changed.
    pub fn set_speed(&self, bytes_per_sec: u64, measured: bool) -> bool {
        let bytes_per_sec = bytes_per_sec.max(1);
        self.pacer.set_bus(bytes_per_sec);
        let changed = self.link.send_if_modified(|l| {
            let old = *l;
            l.bytes_per_sec = bytes_per_sec;
            l.measured = measured;
            *l != old
        });
        if changed {
            self.send_link();
        }
        changed
    }

    fn send_link(&self) {
        let l = self.link_speed();
        self.sched.push(CONTROL, wire::encode_json(ty::LINK, 0, &wire::LinkFigure { bytes_per_sec: l.bytes_per_sec, measured: l.measured }));
    }

    pub fn reason(&self) -> String {
        lock(&self.reason).clone().unwrap_or_else(|| "closed".into())
    }

    /// Marks the session down once; every channel ends with `status`.
    pub fn set_down(&self, why: impl Into<String>, status: ChannelStatus) {
        {
            let mut r = lock(&self.reason);
            if r.is_some() {
                return;
            }
            *r = Some(why.into());
        }
        self.end_channels(status);
        lock(&self.pending).clear();
        self.down.cancel();
    }

    /// Ends every open channel: `moved` when another transport took over.
    pub fn end_channels(&self, status: ChannelStatus) {
        let chans: Vec<(u32, Arc<Chan>)> = lock(&self.chans).drain().collect();
        for (id, c) in chans {
            c.end(status);
            if !self.down.is_cancelled() {
                self.sched.push(CONTROL, wire::encode(ty::CLOSE, id, &[]));
            }
        }
    }

    /// Clean shutdown: `bye`, then the carrier closes once the writer has sent it.
    pub fn bye(self: &Arc<Self>, reason: &str) {
        self.sched.push(CONTROL, wire::encode_json(ty::BYE, 0, &wire::Bye { reason: reason.into() }));
        let s = self.clone();
        let reason = reason.to_string();
        tokio::spawn(async move {
            // the writer drains the queue first; a short grace covers the flush
            tokio::time::sleep(Duration::from_millis(200)).await;
            s.set_down(reason, ChannelStatus::Closed);
        });
    }

    async fn writer(self: Arc<Self>, mut wr: WriteHalf<Carrier>) {
        let mut out = Vec::with_capacity(WRITE_BATCH + wire::MAX_FRAME_HIGH + 9);
        loop {
            loop {
                out.clear();
                self.sched.pop_into(&mut out, WRITE_BATCH);
                if out.is_empty() {
                    break;
                }
                if let Err(e) = wr.write_all(&out).await {
                    self.set_down(format!("write failed: {e}"), ChannelStatus::Moved);
                    return;
                }
            }
            if wr.flush().await.is_err() {
                self.set_down("write failed", ChannelStatus::Moved);
                return;
            }
            tokio::select! {
                _ = self.sched.ready.notified() => {}
                _ = self.down.cancelled() => break,
            }
        }
        loop {
            out.clear();
            self.sched.pop_into(&mut out, WRITE_BATCH);
            if out.is_empty() || wr.write_all(&out).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    }

    async fn reader(self: Arc<Self>, rd: ReadHalf<Carrier>) {
        // one carrier read for many frames rather than two per frame
        let mut rd = BufReader::with_capacity(READ_BUF, rd);
        loop {
            let f = tokio::select! {
                f = wire::read_frame(&mut rd) => f,
                _ = self.down.cancelled() => return,
            };
            match f {
                Ok(f) => self.dispatch(f),
                Err(e) => {
                    let why = if e.kind() == io::ErrorKind::UnexpectedEof { "the phone closed the link".to_string() } else { format!("read failed: {e}") };
                    self.set_down(why, ChannelStatus::Moved);
                    return;
                }
            }
        }
    }

    fn dispatch(&self, f: Frame) {
        let ch = f.channel;
        match f.ty {
            ty::PING => self.sched.push(CONTROL, wire::encode(ty::PONG, 0, &f.payload)),
            ty::PONG => {
                if let Ok(b) = <[u8; 8]>::try_from(f.payload.as_slice()) {
                    self.last_pong.store(u64::from_be_bytes(b), Ordering::SeqCst);
                }
            }
            ty::BYE => self.set_down(format!("the phone said bye ({})", bye_reason(&f.payload)), ChannelStatus::Moved),
            // the PC opens channels; a phone-side open has nothing to land on here
            ty::OPEN => self.sched.push(CONTROL, wire::encode_json(ty::OPEN_ERR, ch, &wire::OpenErr { code: "unknown".into(), msg: "the PC accepts no channels".into() })),
            ty::OPEN_OK => {
                if let Some(tx) = lock(&self.pending).remove(&ch) {
                    let _ = tx.send(Reply::Ok);
                }
            }
            ty::OPEN_ERR => {
                if let Some(tx) = lock(&self.pending).remove(&ch) {
                    let e = serde_json::from_slice(&f.payload).unwrap_or(wire::OpenErr { code: "refused".into(), msg: String::new() });
                    let _ = tx.send(Reply::Err(e));
                }
            }
            ty::DATA => {
                let c = lock(&self.chans).get(&ch).cloned();
                if let Some(c) = c {
                    self.deliver(ch, &c, f.payload);
                }
            }
            ty::CLOSE => {
                let c = lock(&self.chans).remove(&ch);
                if let Some(c) = c {
                    let _ = c.status.send(ChannelStatus::Closed);
                    // the feature reads what is queued, then the end
                    let r = {
                        let mut ib = lock(&c.rx);
                        ib.ended = true;
                        ib.no_credit = true;
                        ib.waker.take()
                    };
                    wake(r);
                    let w = {
                        let mut tx = lock(&c.tx);
                        tx.peer_closed = true;
                        tx.waker.take()
                    };
                    wake(w);
                }
            }
            ty::CREDIT => {
                if let (Some(c), Ok(b)) = (lock(&self.chans).get(&ch).cloned(), <[u8; 4]>::try_from(f.payload.as_slice())) {
                    let w = {
                        let mut tx = lock(&c.tx);
                        tx.credit += u32::from_be_bytes(b) as u64;
                        tx.waker.take()
                    };
                    wake(w);
                }
            }
            ty::SERVICES => {
                if let Ok(v) = serde_json::from_slice::<wire::Services>(&f.payload) {
                    self.services.send_if_modified(|cur| {
                        let same = *cur == v.services;
                        *cur = v.services;
                        !same
                    });
                }
            }
            ty::SPEED => {
                if let (Some(c), Ok(s)) = (lock(&self.chans).get(&ch).cloned(), serde_json::from_slice::<wire::Speed>(&f.payload)) {
                    if let Some(tx) = &c.speed {
                        let _ = tx.send(s);
                    }
                }
            }
            _ => {}
        }
    }

    async fn keepalive(self: Arc<Self>) {
        let mut tick = tokio::time::interval(PING_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut nonce: u64 = rand::random::<u64>() | 1;
        let mut sent: Option<u64> = None;
        let mut missed = 0u32;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = self.down.cancelled() => return,
            }
            if let Some(n) = sent {
                if self.last_pong.load(Ordering::SeqCst) == n {
                    missed = 0;
                } else {
                    missed += 1;
                    if missed >= MISSED_PONGS {
                        self.set_down("no answer to three pings", ChannelStatus::Moved);
                        return;
                    }
                }
            }
            nonce = nonce.wrapping_add(1);
            sent = Some(nonce);
            self.sched.push(CONTROL, wire::encode(ty::PING, 0, &nonce.to_be_bytes()));
        }
    }

    pub fn send_speed(&self, channel: u32, s: wire::Speed) {
        self.sched.push(CONTROL, wire::encode_json(ty::SPEED, channel, &s));
    }

    /// Phone to feature: one `data` payload into the channel's inbox, credit for it while it fits
    /// the window, and the reader woken directly.
    fn deliver(&self, id: u32, c: &Chan, p: Vec<u8>) {
        let n = p.len() as u64;
        if n == 0 {
            return;
        }
        let (grant, w) = {
            let mut ib = lock(&c.rx);
            if ib.ended {
                return;
            }
            ib.q.push_back(p);
            ib.buffered += n;
            (ib.settle(), ib.waker.take())
        };
        wake(w);
        if let Some(r) = lock(&c.rt).as_ref() {
            r.count(n as usize);
        }
        if grant > 0 {
            self.sched.push(CONTROL, wire::encode(ty::CREDIT, id, &(grant as u32).to_be_bytes()));
        }
    }

    /// Opens a channel to `service`. `speed`: also hand back the channel's `speed` frames.
    pub async fn open(self: &Arc<Self>, service: &str, priority: Priority, speed: bool) -> Result<(Channel, Option<mpsc::UnboundedReceiver<wire::Speed>>), OpenError> {
        if self.down.is_cancelled() {
            return Err(OpenError::NoTransport);
        }
        let id = self.next_ch.fetch_add(2, Ordering::SeqCst);
        let stream = self.transport.supports_streams() && matches!(priority, Priority::Realtime | Priority::Bulk);
        let (status, status_rx) = watch::channel(ChannelStatus::Open);
        let (speed_tx, speed_rx) = if speed { let (a, b) = mpsc::unbounded_channel(); (Some(a), Some(b)) } else { (None, None) };
        let kill = CancellationToken::new();
        let chan = Arc::new(Chan {
            lane: priority.lane(),
            tx: Mutex::new(Tx { credit: if stream { 0 } else { wire::INITIAL_WINDOW as u64 }, ..Tx::default() }),
            rx: Mutex::default(),
            speed: speed_tx,
            kill: kill.clone(),
            status,
            rt: Mutex::new(None),
        });
        // registered before `open` goes out: the phone may send data (or `speed`, `close`) right
        // behind its `open_ok`, and the reader dispatches it before this task wakes
        lock(&self.chans).insert(id, chan.clone());
        let unregister = || {
            lock(&self.chans).remove(&id);
        };
        // the stream's connection (usbmux connect, TCP handshake) runs during the open's round
        // trip; its preamble only goes out after `open_ok`, so the phone knows the channel by then
        let pre = stream.then(|| tokio::spawn(self.transport.open_stream()));
        let abort = |pre: &Option<tokio::task::JoinHandle<io::Result<Carrier>>>| {
            if let Some(p) = pre {
                p.abort();
            }
        };
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        self.sched.push(CONTROL, wire::encode_json(ty::OPEN, id, &wire::Open { service: service.into(), priority, stream }));
        let reply = tokio::select! {
            r = tokio::time::timeout(OPEN_TIMEOUT, rx) => r,
            _ = self.down.cancelled() => { unregister(); abort(&pre); return Err(OpenError::NoTransport) }
        };
        match reply {
            Ok(Ok(Reply::Ok)) => {}
            Ok(Ok(Reply::Err(e))) => {
                unregister();
                abort(&pre);
                return Err(OpenError::from_phone(&e.code, e.msg));
            }
            Ok(Err(_)) => {
                unregister();
                abort(&pre);
                return Err(OpenError::NoTransport);
            }
            Err(_) => {
                lock(&self.pending).remove(&id);
                unregister();
                abort(&pre);
                return Err(OpenError::Timeout);
            }
        }
        // the session's channels ended (moved) while the open was in flight
        if kill.is_cancelled() {
            abort(&pre);
            return Err(OpenError::NoTransport);
        }
        let rt = (priority == Priority::Realtime).then(|| self.pacer.realtime(service));
        *lock(&chan.rt) = rt.clone();
        let io: Box<dyn crate::channel::Io> = if let Some(pre) = pre {
            let s = match self.open_stream(id, pre).await {
                Ok(s) => s,
                Err(e) => {
                    unregister();
                    if let Some(r) = lock(&chan.rt).take() {
                        r.close();
                    }
                    self.sched.push(CONTROL, wire::encode(ty::CLOSE, id, &[]));
                    return Err(OpenError::Io(e.to_string()));
                }
            };
            let share = match (priority, rt) {
                (_, Some(r)) => Share::Realtime(r),
                // the speed test measures the whole path
                _ if speed => Share::Free,
                (Priority::Bulk, _) => Share::Paced(pace::Class::Bulk),
                _ => Share::Paced(pace::Class::Interactive),
            };
            Box::new(StreamIo {
                s: self.clone(),
                c: chan,
                id,
                io: Some(s),
                share,
                handle: tokio::runtime::Handle::current(),
                rd_wait: None,
                wr_wait: None,
                wr_grant: 0,
            })
        } else {
            // multiplexed realtime is only counted: the lane order already puts it first
            Box::new(MuxIo { s: self.clone(), c: chan, id, max: self.transport.max_frame(), rt, done: false })
        };
        Ok((Channel::new(io, status_rx, self.link.subscribe(), service.into(), priority, self.tid.clone(), id), speed_rx))
    }

    async fn open_stream(&self, id: u32, pre: tokio::task::JoinHandle<io::Result<Carrier>>) -> io::Result<Carrier> {
        let mut s = pre.await.map_err(io::Error::other)??;
        let token = self.transport.token();
        tokio::time::timeout(OPEN_TIMEOUT, wire::handshake(&mut s, wire::KIND_STREAM, &token, self.id, id))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the phone did not answer the stream preamble"))??;
        Ok(s)
    }
}

/// Bytes per second a transport counts as before a saved figure or its speed test.
pub fn class_guess(kind: crate::Kind) -> u64 {
    match kind {
        crate::Kind::Wired => pace::WIRED_GUESS,
        crate::Kind::Wifi => pace::WIFI_GUESS,
        crate::Kind::Bluetooth => pace::BLUETOOTH_GUESS,
    }
}

/// The writer gathers queued frames up to this much per carrier write.
const WRITE_BATCH: usize = 64 * 1024;
const READ_BUF: usize = 64 * 1024;

fn broken() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the channel ended")
}

/// A multiplexed channel as the feature sees it: writes become `data` frames on the scheduler
/// within the phone's credit, reads take from the inbox the session's reader fills.
struct MuxIo {
    s: Arc<Session>,
    c: Arc<Chan>,
    id: u32,
    max: usize,
    rt: Option<Arc<Realtime>>,
    done: bool,
}

impl MuxIo {
    /// The feature ended its side: `close` rides the channel's own lane, behind its queued data
    /// (on the control lane it would overtake them and the phone would drop the tail).
    fn close_local(&mut self) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        if lock(&self.s.chans).remove(&self.id).is_some() {
            let _ = self.c.status.send(ChannelStatus::Closed);
            self.s.sched.push(self.c.lane, wire::encode(ty::CLOSE, self.id, &[]));
        }
        let r = {
            let mut ib = lock(&self.c.rx);
            ib.ended = true;
            ib.no_credit = true;
            ib.waker.take()
        };
        wake(r);
        if let Some(r) = self.rt.take() {
            r.close();
        }
    }
}

impl Drop for MuxIo {
    fn drop(&mut self) {
        self.close_local();
    }
}

impl AsyncRead for MuxIo {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let grant = {
            let mut ib = lock(&me.c.rx);
            if ib.q.is_empty() {
                if ib.ended {
                    return Poll::Ready(Ok(()));
                }
                park(&mut ib.waker, cx);
                return Poll::Pending;
            }
            ib.read_into(buf)
        };
        if grant > 0 {
            me.s.sched.push(CONTROL, wire::encode(ty::CREDIT, me.id, &(grant as u32).to_be_bytes()));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MuxIo {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if me.done {
            return Poll::Ready(Err(broken()));
        }
        let take = {
            let mut tx = lock(&me.c.tx);
            if me.c.kill.is_cancelled() {
                return Poll::Ready(Err(broken()));
            }
            if tx.peer_closed {
                return Poll::Ready(Ok(buf.len()));
            }
            if tx.credit == 0 {
                park(&mut tx.waker, cx);
                return Poll::Pending;
            }
            let t = (tx.credit as usize).min(buf.len()).min(me.max);
            tx.credit -= t as u64;
            t
        };
        me.s.sched.push(me.c.lane, wire::encode(ty::DATA, me.id, &buf[..take]));
        if let Some(r) = &me.rt {
            r.count(take);
        }
        Poll::Ready(Ok(take))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().close_local();
        Poll::Ready(Ok(()))
    }
}

/// How an own stream shares the transport.
enum Share {
    /// Counted for the pacer, never delayed.
    Realtime(Arc<Realtime>),
    Paced(pace::Class),
    Free,
}

type Wait = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A channel with its own stream as the feature sees it: reads and writes go straight to the
/// stream from the feature's thread or task. Paced classes move one piece at a time, each after
/// its turn (writes wait before the piece, reads before the next one).
struct StreamIo {
    s: Arc<Session>,
    c: Arc<Chan>,
    id: u32,
    io: Option<Carrier>,
    share: Share,
    /// The link's runtime: the pacer's timer and the close after drop live there.
    handle: tokio::runtime::Handle,
    rd_wait: Option<Wait>,
    wr_wait: Option<(Wait, usize)>,
    /// Bytes the pacer let through that are not written yet.
    wr_grant: usize,
}

// Only ever used through `&mut` (the poll methods and drop), so sharing `&StreamIo` between
// threads exposes nothing.
unsafe impl Sync for StreamIo {}

impl StreamIo {
    fn pacer(&self) -> &Arc<Pacer> {
        &self.s.pacer
    }

    fn pace(&self, class: pace::Class, n: usize) -> Wait {
        let p = self.pacer().clone();
        Box::pin(async move { p.pace(class, n).await })
    }

    fn poll_wait(handle: &tokio::runtime::Handle, w: &mut Wait, cx: &mut Context<'_>) -> Poll<()> {
        // the timer needs the runtime's context; the caller may be a plain thread
        let _g = handle.enter();
        w.as_mut().poll(cx)
    }
}

impl AsyncRead for StreamIo {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        {
            let mut ib = lock(&me.c.rx);
            if ib.ended {
                return Poll::Ready(Ok(()));
            }
            park(&mut ib.waker, cx);
        }
        if let Some(w) = &mut me.rd_wait {
            if Self::poll_wait(&me.handle, w, cx).is_pending() {
                return Poll::Pending;
            }
            me.rd_wait = None;
        }
        let Some(io) = me.io.as_mut() else { return Poll::Ready(Ok(())) };
        let paced = match me.share {
            Share::Paced(c) if me.s.pacer.limited() => Some(c),
            _ => None,
        };
        let before = buf.filled().len();
        match paced {
            None => {
                if let Err(e) = std::task::ready!(Pin::new(io).poll_read(cx, buf)) {
                    return Poll::Ready(Err(e));
                }
            }
            Some(_) => {
                let want = me.s.pacer.piece(buf.remaining());
                let mut sub = ReadBuf::new(buf.initialize_unfilled_to(want));
                if let Err(e) = std::task::ready!(Pin::new(io).poll_read(cx, &mut sub)) {
                    return Poll::Ready(Err(e));
                }
                let n = sub.filled().len();
                buf.advance(n);
            }
        }
        let n = buf.filled().len() - before;
        match (&me.share, paced) {
            (Share::Realtime(r), _) => r.count(n),
            (_, Some(c)) if n > 0 => me.rd_wait = Some(me.pace(c, n)),
            _ => {}
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for StreamIo {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        {
            let mut tx = lock(&me.c.tx);
            if me.c.kill.is_cancelled() {
                return Poll::Ready(Err(broken()));
            }
            park(&mut tx.waker, cx);
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut len = buf.len();
        if let Share::Paced(c) = me.share {
            if me.s.pacer.limited() || me.wr_wait.is_some() {
                if me.wr_grant == 0 {
                    if me.wr_wait.is_none() {
                        let n = me.s.pacer.piece(len);
                        me.wr_wait = Some((me.pace(c, n), n));
                    }
                    let (w, n) = me.wr_wait.as_mut().expect("set above");
                    if Self::poll_wait(&me.handle, w, cx).is_pending() {
                        return Poll::Pending;
                    }
                    me.wr_grant = *n;
                    me.wr_wait = None;
                }
                len = len.min(me.wr_grant);
            }
        }
        let Some(io) = me.io.as_mut() else { return Poll::Ready(Err(broken())) };
        let n = match std::task::ready!(Pin::new(io).poll_write(cx, &buf[..len])) {
            Ok(n) => n,
            Err(e) => return Poll::Ready(Err(e)),
        };
        me.wr_grant = me.wr_grant.saturating_sub(n);
        if let Share::Realtime(r) = &me.share {
            r.count(n);
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().io.as_mut() {
            Some(io) => Pin::new(io).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().io.as_mut() {
            Some(io) => Pin::new(io).poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

impl Drop for StreamIo {
    /// The stream's end is the close: shut the write side, then wait for the phone's end (or a
    /// kill) as the stream's last reader, so unread bytes never turn the close into a reset.
    fn drop(&mut self) {
        let (s, c, id) = (self.s.clone(), self.c.clone(), self.id);
        let io = self.io.take();
        let share = std::mem::replace(&mut self.share, Share::Free);
        self.handle.spawn(async move {
            if let Some(mut io) = io {
                if !c.kill.is_cancelled() {
                    let drain = async {
                        let _ = io.shutdown().await;
                        let mut b = vec![0u8; 16 * 1024];
                        while matches!(io.read(&mut b).await, Ok(n) if n > 0) {}
                    };
                    tokio::select! {
                        _ = drain => {}
                        _ = c.kill.cancelled() => {}
                    }
                }
            }
            // the map entry only served speed frames
            lock(&s.chans).remove(&id);
            if let Share::Realtime(r) = share {
                r.close();
            }
        });
    }
}

/// Runs both directions of a bridge; returns when both finished or either failed.
pub(crate) async fn both(a: impl Future<Output = io::Result<()>>, b: impl Future<Output = io::Result<()>>) {
    tokio::pin!(a, b);
    let (mut da, mut db) = (false, false);
    while !(da && db) {
        tokio::select! {
            r = &mut a, if !da => { if r.is_err() { return } da = true }
            r = &mut b, if !db => { if r.is_err() { return } db = true }
        }
    }
}

fn bye_reason(p: &[u8]) -> String {
    serde_json::from_slice::<wire::Bye>(p).map(|b| b.reason).unwrap_or_else(|_| "no reason".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_and_bulk_are_not_starved() {
        let s = Sched::default();
        for _ in 0..40 {
            s.push(1, vec![1]);
        }
        s.push(2, vec![2]);
        s.push(3, vec![3]);
        s.push(CONTROL, vec![0]);
        let order: Vec<u8> = std::iter::from_fn(|| s.pop()).map(|f| f[0]).collect();
        assert_eq!(order[0], 0, "control first");
        let at = |x: u8| order.iter().position(|&v| v == x).unwrap();
        assert_eq!(at(2), 4, "interactive after three realtime frames");
        assert!(at(3) <= 17, "bulk after fifteen: at {}", at(3));
        assert_eq!(order.len(), 43);
    }

    /// pump_out's close rides the channel's lane: control still goes first, the close only after
    /// that channel's data.
    #[test]
    fn close_follows_the_channels_data() {
        let s = Sched::default();
        let lane = Priority::Interactive.lane();
        for i in 0..5u8 {
            s.push(lane, wire::encode(ty::DATA, 7, &[i]));
        }
        s.push(lane, wire::encode(ty::CLOSE, 7, &[]));
        s.push(CONTROL, wire::encode(ty::CREDIT, 9, &1u32.to_be_bytes()));
        let order: Vec<(u8, u32)> = std::iter::from_fn(|| s.pop()).map(|f| (f[0], u32::from_be_bytes(f[1..5].try_into().unwrap()))).collect();
        assert_eq!(order[0], (ty::CREDIT, 9), "control first");
        assert_eq!(order.iter().filter(|f| f.0 == ty::DATA).count(), 5);
        assert_eq!(*order.last().unwrap(), (ty::CLOSE, 7), "close after every data frame");
    }
}
