//! A fake phone for host-only tests (feature `test-harness`). It speaks the phone side of the wire
//! format over in-process duplex pipes: the preamble, `hello`/`hello_ack`, keepalive, `open`, the
//! multiplexed channels with credits, channels with their own stream, `services` whenever
//! [`FakePhone::serve`] or [`FakePhone::unserve`] changes the list, and the PC's `link` figures. The PC side is the real
//! [`Link::global`], so a feature under test opens its service exactly as it does in the app.
//!
//! The default transport is `wifi:loopback`. More fake links of any kind can be made reachable
//! ([`FakePhone::reachable`]), brought up ([`FakePhone::plug_as`]) and dropped
//! ([`FakePhone::unplug_id`]): the workflows find the reachable ones through [`FakeDetect`], which
//! the fake phone installs in place of usbmux, Bluetooth and the saved profiles, and a dropped one
//! that is still reachable is what the link's repair brings back. Nothing touches the OS, and
//! `datalink.json` goes to a temp file. The speed test reports the figure set per link
//! ([`FakePhone::set_speed`], after [`FakePhone::set_speed_delay`]); without one it fails, which
//! only shows in `Status::errors`. [`FakePhone::send_net`] sends frame `net` as the phone would.
//! The probe is faked too: [`FakePhone::set_methods`] names the wifi methods of "this network"
//! ([`FakePhone::set_network`] its identity), each a fake link `wifi:<method>` that works when it
//! has a speed; the probe and speed test calls are counted ([`FakePhone::probe_calls`],
//! [`FakePhone::probe_vias`], [`FakePhone::speed_calls`]). A probe over a Wi-Fi link opens the
//! real `_probe` channel and needs a test that serves it (one line in, the same line back).
//! usbmux is faked as well once a test turns it on ([`FakePhone::usbmux_on`]): its `Listen`
//! sessions report the fake `wired` link while it is reachable (the iPhone on USB), and
//! [`FakePhone::usbmux_stop`] / [`FakePhone::usbmux_start`] end every session and refuse new ones
//! as Apple's service does while it restarts.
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
use crate::detect::{BluetoothSeen, Candidate, Detect, NetScope, ProbeDone, ProbeRequest, UsbEvent, UsbEvents, Via};
use crate::link::Link;
use crate::session::Session;
use crate::speed::SpeedResult;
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

/// One fake link to the phone.
struct FakeLink {
    /// Cancelled when the link is dropped; a fresh one for the next bring-up.
    gone: CancellationToken,
    /// The re-check finds it.
    reachable: bool,
    /// What its speed test reports, Mbit/s.
    mbps: Option<f64>,
    /// Up but silent: pings go unanswered and a new connection is refused.
    muted: bool,
    /// PC to phone at this many bytes a second through a small buffer (a Bluetooth-like link).
    rate: Option<u64>,
}

/// The phone end of the loopback transports. Process-wide, like [`Link::global`].
pub struct FakePhone {
    services: Mutex<HashMap<String, mpsc::UnboundedSender<Accepted>>>,
    /// Stream channels the phone said `open_ok` to, waiting for their stream preamble.
    pending: Mutex<HashMap<(u64, u32), Accepted>>,
    links: Mutex<HashMap<TransportId, FakeLink>>,
    /// Held across a plug: a second plug of the same link waits for the first to come up.
    plugging: Mutex<()>,
    /// How long [`FakeDetect::candidates`] takes (a slow re-check, for coalescing tests).
    detect_delay: Mutex<Duration>,
    serial: Mutex<()>,
    /// Live control sessions' outgoing frames, for `services`.
    controls: Mutex<Vec<mpsc::UnboundedSender<Vec<u8>>>>,
    /// The last `link` frame the PC sent.
    link: Mutex<Option<wire::LinkFigure>>,
    /// The wifi methods of the fake network (None: nothing to probe).
    methods: Mutex<Option<Vec<String>>>,
    probe_calls: Mutex<Vec<Vec<String>>>,
    speed_calls: Mutex<Vec<TransportId>>,
    probe_delay: Mutex<Duration>,
    /// The probe cannot run (as with the phone app closed): nothing is cached.
    probe_fails: Mutex<bool>,
    /// What the coordination of every probe ran over.
    probe_vias: Mutex<Vec<Kind>>,
    /// The fake network's identity (None: no network).
    net: Mutex<Option<String>>,
    speed_delay: Mutex<HashMap<TransportId, Duration>>,
    /// What the PC's Bluetooth stack knows of the phone (the Bluetooth candidate needs it).
    bt_seen: Mutex<BluetoothSeen>,
    /// A probe that never ends (only the link's bound stops it).
    probe_hangs: Mutex<bool>,
    /// The next this many probe runs lose their coordination carrier mid-run.
    probe_drops: Mutex<usize>,
    /// The next this many probe runs find the phone app not ready (no connection details).
    probe_unready: Mutex<usize>,
    /// The probe reports each working method mid-run, this long after the last (None: all at
    /// its end only), as the real probe's `usable` steps do.
    probe_each: Mutex<Option<Duration>>,
    /// The probe tests every method through the testing queue (as the real one): at most
    /// [`linkprobe::TEST_SLOTS`] at once, first in first out, each taking its time here (none:
    /// at once); each working one is offered the moment its test passes. None: the modes above.
    probe_queue: Mutex<Option<HashMap<String, Duration>>>,
    /// The testing queue of the last queued probe run.
    probe_slots: Mutex<Option<Arc<linkprobe::engine::Slots>>>,
    /// What the queued probe and the speed tests did, in order ([`FakePhone::timeline`]).
    timeline: Mutex<Vec<String>>,
    /// Speed tests running now, and the most that ever ran at once since [`FakePhone::clear_calls`].
    speed_running: Arc<Mutex<(usize, usize)>>,
    /// The profile job lock a probe holds while it runs.
    job: tokio::sync::Mutex<()>,
    usbmux: Mutex<FakeUsbmux>,
}

/// The fake usbmux.
#[derive(Default)]
struct FakeUsbmux {
    /// The link has usbmux (else its detector says there is none).
    on: bool,
    /// It takes `Listen` (false: stopped or restarting).
    running: bool,
    /// The open `Listen` sessions.
    sessions: Vec<tokio::sync::mpsc::UnboundedSender<UsbEvent>>,
    /// `Listen` requests so far.
    listens: usize,
}

/// The fake iPhone's usbmux device id.
pub const USB_DEVICE: i64 = 7;

/// The fake network's profile id.
pub const PROFILE: &str = "fake-net";
/// The fake network's identity, unless [`FakePhone::set_network`] changed it.
pub const NETWORK: &str = "fake-net-identity";

static PHONE: OnceLock<FakePhone> = OnceLock::new();

impl FakePhone {
    pub fn global() -> &'static FakePhone {
        PHONE.get_or_init(|| {
            crate::store::set_path(std::env::temp_dir().join(format!("tetherly-datalink-test-{}.json", std::process::id())));
            Link::global().set_detect(Arc::new(FakeDetect));
            // the tests that want the background retry or the echo window turn them on
            Link::global().set_echo(Duration::ZERO);
            {
                let _g = Link::global().runtime().enter();
                Link::global().set_retry(None);
            }
            FakePhone {
            services: Mutex::default(),
            pending: Mutex::default(),
            links: Mutex::default(),
            plugging: Mutex::default(),
            detect_delay: Mutex::default(),
            serial: Mutex::new(()),
            controls: Mutex::default(),
            link: Mutex::default(),
            methods: Mutex::default(),
            probe_calls: Mutex::default(),
            speed_calls: Mutex::default(),
            probe_delay: Mutex::default(),
            probe_fails: Mutex::default(),
            probe_vias: Mutex::default(),
            net: Mutex::new(Some(NETWORK.into())),
            speed_delay: Mutex::default(),
            bt_seen: Mutex::new(BluetoothSeen { radio_on: true, paired: true, heard: false }),
            probe_hangs: Mutex::default(),
            probe_drops: Mutex::default(),
            probe_unready: Mutex::default(),
            probe_each: Mutex::default(),
            probe_queue: Mutex::default(),
            probe_slots: Mutex::default(),
            timeline: Mutex::default(),
            speed_running: Arc::default(),
            job: tokio::sync::Mutex::new(()),
            usbmux: Mutex::default(),
            }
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
        Self::is_up_id(&Self::transport_id())
    }

    pub fn is_up_id(id: &TransportId) -> bool {
        Link::global().status().transports.iter().any(|t| t.transport.as_ref() == Some(id))
    }

    /// Brings the loopback transport up (no-op when it is up). Blocking.
    pub fn plug(&'static self) -> Result<(), String> {
        self.plug_as(Self::transport_id())
    }

    /// Makes `id` reachable and brings it up now, as a setup call or an OS event would (no-op
    /// when it is up). Blocking.
    pub fn plug_as(&'static self, id: TransportId) -> Result<(), String> {
        let _g = lock(&self.plugging);
        if Self::is_up_id(&id) {
            self.reachable(id, true);
            return Ok(());
        }
        let t = self.transport(&id, true);
        block_on(Link::global().attach(t))?;
        // a re-check may have found it first and still be bringing it up
        let until = Instant::now() + Duration::from_secs(5);
        while !Self::is_up_id(&id) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        if Self::is_up_id(&id) {
            Ok(())
        } else {
            Err(format!("{id} did not come up"))
        }
    }

    /// Whether the link's next re-check finds `id` (it brings it up then).
    pub fn reachable(&self, id: TransportId, on: bool) {
        lock(&self.links).entry(id).or_insert_with(FakeLink::new).reachable = on;
    }

    /// What the speed test of `id` reports (None: the test fails).
    pub fn set_speed(&self, id: TransportId, mbps: Option<f64>) {
        lock(&self.links).entry(id).or_insert_with(FakeLink::new).mbps = mbps;
    }

    /// Carries `id`'s bytes from the PC at `bytes_per_sec` through a 1 KB buffer from its next
    /// bring-up on (None: as fast as memory), as a Bluetooth link does.
    pub fn set_rate(&self, id: TransportId, bytes_per_sec: Option<u64>) {
        lock(&self.links).entry(id).or_insert_with(FakeLink::new).rate = bytes_per_sec;
    }

    /// How long a re-check's look for links takes.
    pub fn set_detect_delay(&self, d: Duration) {
        *lock(&self.detect_delay) = d;
    }

    /// The wifi methods the fake network has (None: the probe step has nothing to do). Method `m`
    /// is the fake link `wifi:m`; it works when it has a speed ([`FakePhone::set_speed`]).
    pub fn set_methods(&self, m: Option<&[&str]>) {
        *lock(&self.methods) = m.map(|m| m.iter().map(|x| x.to_string()).collect());
    }

    /// The methods of every probe run so far.
    pub fn probe_calls(&self) -> Vec<Vec<String>> {
        lock(&self.probe_calls).clone()
    }

    /// What each probe run's coordination went over.
    pub fn probe_vias(&self) -> Vec<Kind> {
        lock(&self.probe_vias).clone()
    }

    /// The identity of the network the PC is on (None: no network). Two identities are two
    /// networks whatever they are called.
    pub fn set_network(&self, id: Option<&str>) {
        *lock(&self.net) = id.map(Into::into);
    }

    /// How long the speed test of `id` takes.
    pub fn set_speed_delay(&self, id: TransportId, d: Duration) {
        lock(&self.speed_delay).insert(id, d);
    }

    /// The transports of every speed test so far.
    pub fn speed_calls(&self) -> Vec<TransportId> {
        lock(&self.speed_calls).clone()
    }

    pub fn clear_calls(&self) {
        lock(&self.timeline).clear();
        lock(&self.probe_calls).clear();
        lock(&self.probe_vias).clear();
        lock(&self.speed_calls).clear();
        let mut r = lock(&self.speed_running);
        r.1 = r.0;
    }

    /// The most speed tests that ran at the same time since [`FakePhone::clear_calls`].
    pub fn speed_peak(&self) -> usize {
        lock(&self.speed_running).1
    }

    /// How long a probe run takes, and whether it fails.
    pub fn set_probe(&self, delay: Duration, fails: bool) {
        *lock(&self.probe_delay) = delay;
        *lock(&self.probe_fails) = fails;
    }

    /// The probe never returns by itself (a phone that stops answering mid-probe).
    pub fn set_probe_hangs(&self, on: bool) {
        *lock(&self.probe_hangs) = on;
    }

    /// The next `n` probe runs lose the carrier their coordination goes over mid-run, after
    /// seeing the first of their methods that works: the carrier drops (the link's repair brings
    /// it back while it stays reachable) and the run ends with "broken pipe".
    pub fn set_probe_drops(&self, n: usize) {
        *lock(&self.probe_drops) = n;
    }

    /// The next `n` probe runs end as with a phone app just back in the foreground: its probe
    /// host sends no connection details.
    pub fn set_probe_unready(&self, n: usize) {
        *lock(&self.probe_unready) = n;
    }

    /// The probe reports each working method mid-run, `gap` after the last one, with its speed as
    /// the probe's figure; it joins the list then ([`Link::offer_probed`]). None: the methods come
    /// only with the probe's end.
    pub fn set_probe_each(&self, gap: Option<Duration>) {
        *lock(&self.probe_each) = gap;
    }

    /// The probe runs as the real one does: every method's availability test goes through the
    /// testing queue (at most [`linkprobe::TEST_SLOTS`] at once, the rest in order), method `m`'s
    /// test taking `tests[m]` (unlisted: no time); each one that works (it has a speed) is offered
    /// the moment its test passes ([`Link::offer_probed`]), with no figure. None: as before.
    pub fn set_probe_queue(&self, tests: Option<&[(&str, Duration)]>) {
        *lock(&self.probe_queue) = tests.map(|t| t.iter().map(|(m, d)| (m.to_string(), *d)).collect());
    }

    /// The most availability tests the last queued probe ran at once.
    pub fn probe_peak(&self) -> usize {
        lock(&self.probe_slots).as_ref().map_or(0, |s| s.peak())
    }

    /// In order: `test m` (its availability test started), `works m` / `fails m` (it ended),
    /// `probe end` (the queued probe returned), `speed <transport>` (a speed test started).
    pub fn timeline(&self) -> Vec<String> {
        lock(&self.timeline).clone()
    }

    fn note(&self, s: String) {
        lock(&self.timeline).push(s);
    }

    /// What the PC's Bluetooth stack knows of the phone: the Bluetooth candidate is offered only
    /// when the link finds it worth a try ([`Link::bluetooth_worth_trying`]). Default: the radio
    /// on and the phone paired.
    pub fn set_bluetooth_seen(&self, s: BluetoothSeen) {
        *lock(&self.bt_seen) = s;
    }

    /// A step of a Bluetooth pairing, as the real transport's connect reports it.
    pub fn pairing_note(&self, n: bluetooth::bond::PairNote) {
        crate::link::Link::global().pairing_note(n);
    }

    /// `id` stays up but stops answering: pings go unanswered, a new connection is refused.
    pub fn mute(&self, id: TransportId, on: bool) {
        lock(&self.links).entry(id).or_insert_with(FakeLink::new).muted = on;
    }

    /// Gives the link a usbmux that takes `Listen` and starts its listener; off: no usbmux (every
    /// session ends and the listener stops).
    pub fn usbmux_on(&self, on: bool) {
        {
            let mut u = lock(&self.usbmux);
            u.on = on;
            u.running = on;
            u.sessions.clear();
        }
        if on {
            Link::global().ensure_usb_listen();
        }
    }

    /// Apple's service stops: every `Listen` session ends (EOF) and new ones are refused.
    pub fn usbmux_stop(&self) {
        let mut u = lock(&self.usbmux);
        u.running = false;
        u.sessions.clear();
    }

    /// Apple's service is back: `Listen` is taken again.
    pub fn usbmux_start(&self) {
        lock(&self.usbmux).running = true;
    }

    /// `Listen` requests so far (refused ones included).
    pub fn usbmux_listens(&self) -> usize {
        lock(&self.usbmux).listens
    }

    /// The iPhone is plugged in (or out): the fake `wired` link reachable, and `Attached` (or
    /// `Detached`) on every open `Listen` session.
    pub fn usb_attach(&self, on: bool) {
        self.reachable(TransportId::of(Kind::Wired), on);
        let e = if on { UsbEvent::Attached { device: USB_DEVICE, usb: true } } else { UsbEvent::Detached(USB_DEVICE) };
        lock(&self.usbmux).sessions.retain(|s| s.send(e).is_ok());
    }

    /// No probe holds the profile job lock.
    pub fn job_free(&self) -> bool {
        self.job.try_lock().is_ok()
    }

    fn muted(&self, id: &TransportId) -> bool {
        lock(&self.links).get(id).is_some_and(|l| l.muted)
    }

    /// The transport for `id` with its current down token (a fresh one after a drop).
    fn transport(&'static self, id: &TransportId, reachable: bool) -> Arc<Loopback> {
        let mut g = lock(&self.links);
        let l = g.entry(id.clone()).or_insert_with(FakeLink::new);
        if reachable {
            l.reachable = true;
        }
        if l.gone.is_cancelled() {
            l.gone = CancellationToken::new();
        }
        Arc::new(Loopback { phone: self, id: id.clone(), gone: l.gone.clone() })
    }

    fn is_reachable(&self, id: &TransportId) -> bool {
        lock(&self.links).get(id).is_some_and(|l| l.reachable)
    }

    /// Takes the loopback transport down as a pulled cable would: open channels end `moved`.
    /// Returns once the link has seen it.
    pub fn unplug(&self) {
        self.unplug_id(&Self::transport_id())
    }

    /// Takes `id` down and keeps it unreachable. Returns once the link has seen it.
    pub fn unplug_id(&self, id: &TransportId) {
        {
            let mut g = lock(&self.links);
            let l = g.entry(id.clone()).or_insert_with(FakeLink::new);
            l.reachable = false;
            l.gone.cancel();
        }
        let until = Instant::now() + Duration::from_secs(5);
        while Self::is_up_id(id) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Drops `id` as a lost connection would while the phone stays reachable on it: what the
    /// link's repair brings back.
    pub fn drop_link(&self, id: &TransportId) {
        if let Some(l) = lock(&self.links).get(id) {
            l.gone.cancel();
        }
    }

    /// Frame `net` on every live control session, as the phone sends on a change of its own
    /// interfaces.
    pub fn send_net(&self, n: wire::PhoneNet) {
        let f = wire::encode_json(ty::NET, 0, &n);
        lock(&self.controls).retain(|c| c.send(f.clone()).is_ok());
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

    async fn conn(&'static self, id: TransportId, mut io: DuplexStream) {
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
                    self.control(id, io).await;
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

    async fn control(&'static self, id: TransportId, io: DuplexStream) {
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
                    if !self.muted(&id) {
                        let _ = out.send(wire::encode(ty::PONG, 0, &f.payload));
                    }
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

impl FakeLink {
    fn new() -> FakeLink {
        FakeLink { gone: CancellationToken::new(), reachable: false, mbps: None, muted: false, rate: None }
    }
}

/// What the workflows try in the tests: the fake links marked reachable, the fake network and its
/// methods. The speed test reports their set figure.
pub struct FakeDetect;

impl Detect for FakeDetect {
    fn candidates(&self, _link: &'static Link, kinds: &'static [Kind]) -> BoxFut<Vec<Candidate>> {
        Box::pin(async move {
            let p = FakePhone::global();
            let d = *lock(&p.detect_delay);
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            let bt_ok = _link.bluetooth_worth_trying(*lock(&p.bt_seen));
            let ids: Vec<TransportId> = lock(&p.links)
                .iter()
                .filter(|(id, l)| l.reachable && kinds.contains(&id.kind) && (id.kind != Kind::Bluetooth || bt_ok))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().map(|id| Candidate::Other(p.transport(&id, false))).collect()
        })
    }

    fn network(&self, _link: &'static Link) -> BoxFut<Option<NetScope>> {
        let p = FakePhone::global();
        let (net, m) = (lock(&p.net).clone(), lock(&p.methods).clone());
        Box::pin(async move { net.map(|id| NetScope { id, profile: Some(PROFILE.into()), methods: m.unwrap_or_default() }) })
    }

    fn discover(&self, _link: &'static Link, req: ProbeRequest) -> BoxFut<ProbeDone> {
        Box::pin(async move {
            let p = FakePhone::global();
            lock(&p.probe_calls).push(req.methods.clone());
            lock(&p.probe_vias).push(req.via.kind());
            let (delay, fails) = (*lock(&p.probe_delay), *lock(&p.probe_fails));
            if let Via::Link(s) = &req.via {
                // the coordination over the data link: the real `_probe` channel, one line each way
                if let Err(e) = coordinate(s).await {
                    return ProbeDone { message: e, ..Default::default() };
                }
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if *lock(&p.probe_hangs) {
                // as a real probe does at its bound: cancelled, the job lock released
                let _job = p.job.lock().await;
                tokio::time::sleep(req.limit).await;
                return ProbeDone { message: format!("the probe took longer than {} ms", req.limit.as_millis()), ..Default::default() };
            }
            if fails {
                return ProbeDone { message: "the fake phone app is closed".into(), ..Default::default() };
            }
            let unready = {
                let mut n = lock(&p.probe_unready);
                let u = *n > 0;
                *n = n.saturating_sub(1);
                u
            };
            if unready {
                return ProbeDone { message: "the phone sent no connection details".into(), outcome: Some(linkprobe::Outcome::Failed), ..Default::default() };
            }
            let drop_now = {
                let mut n = lock(&p.probe_drops);
                let d = *n > 0;
                *n = n.saturating_sub(1);
                d
            };
            if drop_now {
                let carrier = match &req.via {
                    Via::Wired => TransportId::of(Kind::Wired),
                    Via::Bluetooth => TransportId::of(Kind::Bluetooth),
                    Via::Link(s) => s.tid.clone(),
                };
                let first = req.methods.iter().find(|m| lock(&p.links).get(&TransportId { kind: Kind::Wifi, name: (*m).clone() }).is_some_and(|l| l.mbps.is_some())).cloned();
                p.drop_link(&carrier);
                let found = first.iter().map(|m| Candidate::Other(p.transport(&TransportId { kind: Kind::Wifi, name: m.clone() }, true))).collect();
                return ProbeDone { message: "broken pipe".into(), outcome: Some(linkprobe::Outcome::Failed), found, confirmed: first.into_iter().collect(), carrier_lost: true, ..Default::default() };
            }
            let queue = lock(&p.probe_queue).clone();
            if let Some(times) = queue {
                return queued_probe(_link, p, &req.methods, times).await;
            }
            let each = *lock(&p.probe_each);
            let mut results = Vec::new();
            let mut found = Vec::new();
            for m in &req.methods {
                let id = TransportId { kind: Kind::Wifi, name: m.clone() };
                let mbps = lock(&p.links).get(&id).and_then(|l| l.mbps);
                results.push((m.clone(), mbps.is_some()));
                if mbps.is_some() {
                    if let Some(gap) = each {
                        tokio::time::sleep(gap).await;
                        crate::probe::beat();
                        _link.offer_probed(Candidate::Other(p.transport(&id, true)), mbps);
                    }
                    found.push(Candidate::Other(p.transport(&id, true)));
                }
            }
            ProbeDone { profile: Some(PROFILE.into()), results, outcome: Some(linkprobe::Outcome::LinkChosen), message: "fake probe".into(), found, ..Default::default() }
        })
    }

    fn bluetooth_seen(&self, _link: &'static Link) -> BoxFut<BluetoothSeen> {
        let s = *lock(&FakePhone::global().bt_seen);
        Box::pin(async move { s })
    }

    fn fingerprint(&self, _link: &'static Link) -> BoxFut<String> {
        let p = FakePhone::global();
        let fp = format!("{:?}|{:?}", lock(&p.net), lock(&p.methods));
        Box::pin(async move { fp })
    }

    fn usb_listen(&self) -> BoxFut<Option<Result<UsbEvents, String>>> {
        let p = FakePhone::global();
        let r = {
            let mut u = lock(&p.usbmux);
            if !u.on {
                None
            } else {
                u.listens += 1;
                if !u.running {
                    Some(Err("usbmux refused the connection".to_string()))
                } else {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    // a new session reports the devices attached now first
                    if p.is_reachable(&TransportId::of(Kind::Wired)) {
                        let _ = tx.send(UsbEvent::Attached { device: USB_DEVICE, usb: true });
                    }
                    u.sessions.push(tx);
                    Some(Ok(rx))
                }
            }
        };
        Box::pin(async move { r })
    }

    fn speed(&self, s: Arc<Session>) -> BoxFut<Result<SpeedResult, String>> {
        let p = FakePhone::global();
        lock(&p.speed_calls).push(s.tid.clone());
        let m = lock(&p.links).get(&s.tid).and_then(|l| l.mbps);
        let d = lock(&p.speed_delay).get(&s.tid).copied().unwrap_or_default();
        let running = p.speed_running.clone();
        let tid = s.tid.clone();
        Box::pin(async move {
            struct Running(Arc<Mutex<(usize, usize)>>);
            impl Drop for Running {
                fn drop(&mut self) {
                    lock(&self.0).0 -= 1;
                }
            }
            let _r = {
                let mut r = lock(&running);
                r.0 += 1;
                r.1 = r.1.max(r.0);
                Running(running.clone())
            };
            p.note(format!("speed {}", tid));
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            let m = m.ok_or("the fake phone serves no _speed")?;
            Ok(SpeedResult { up_mbps: m, down_mbps: m, mbps: m })
        })
    }
}

/// The probe as the real one runs it: a dispatcher hands each method in order to the testing queue
/// (it waits for a free slot, then the test runs on its own); a method that works is offered at
/// once, mid-run, while the others are still tested.
async fn queued_probe(link: &'static Link, p: &'static FakePhone, methods: &[String], times: HashMap<String, Duration>) -> ProbeDone {
    let slots = Arc::new(linkprobe::engine::Slots::new(linkprobe::TEST_SLOTS));
    *lock(&p.probe_slots) = Some(slots.clone());
    let mut tests = Vec::new();
    for m in methods {
        let slot = slots.take().await;
        let (m, d) = (m.clone(), times.get(m).copied().unwrap_or_default());
        // its test starts the moment it has a slot
        p.note(format!("test {m}"));
        crate::probe::beat();
        tests.push(tokio::spawn(async move {
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
            let id = TransportId { kind: Kind::Wifi, name: m.clone() };
            let works = lock(&p.links).get(&id).and_then(|l| l.mbps).is_some();
            p.note(format!("{} {m}", if works { "works" } else { "fails" }));
            drop(slot);
            crate::probe::beat();
            if works {
                link.offer_probed(Candidate::Other(p.transport(&id, true)), None);
            }
            (m, works)
        }));
    }
    let mut results = Vec::new();
    let mut found = Vec::new();
    for t in tests {
        let Ok((m, works)) = t.await else { continue };
        if works {
            found.push(Candidate::Other(p.transport(&TransportId { kind: Kind::Wifi, name: m.clone() }, true)));
        }
        results.push((m, works));
    }
    p.note("probe end".into());
    ProbeDone { profile: Some(PROFILE.into()), results, outcome: Some(linkprobe::Outcome::LinkChosen), message: "fake probe".into(), found, ..Default::default() }
}

/// One line out on a `_probe` channel of `s` and the same line back.
async fn coordinate(s: &Arc<Session>) -> Result<(), String> {
    let (mut ch, _) = s.open(wire::PROBE_SERVICE, Priority::Interactive, false).await.map_err(|e| format!("no probe channel: {e}"))?;
    let hello = b"{\"t\":\"hello\",\"v\":1,\"role\":\"pc\"}\n";
    ch.write_all(hello).await.map_err(|e| e.to_string())?;
    let mut got = Vec::new();
    let read = async {
        let mut b = [0u8; 1];
        while got.last() != Some(&b'\n') {
            if ch.read(&mut b).await.map_err(|e| e.to_string())? == 0 {
                return Err("the probe channel ended".to_string());
            }
            got.push(b[0]);
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), read).await.map_err(|_| "the phone did not answer on the probe channel".to_string())??;
    if got != hello {
        return Err("the probe channel garbled the line".into());
    }
    Ok(())
}

/// The PC end of a loopback link: every carrier and stream is a fresh duplex pipe whose other end
/// the fake phone serves.
struct Loopback {
    phone: &'static FakePhone,
    id: TransportId,
    gone: CancellationToken,
}

impl Loopback {
    fn dial(&self) -> BoxFut<io::Result<Carrier>> {
        let phone = self.phone;
        let gone = self.gone.clone();
        let id = self.id.clone();
        Box::pin(async move {
            if gone.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "the fake phone is unplugged"));
            }
            if phone.muted(&id) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the fake phone does not answer"));
            }
            let rate = lock(&phone.links).get(&id).and_then(|l| l.rate);
            let (pc, ph) = match rate {
                None => tokio::io::duplex(PIPE),
                Some(r) => throttled(r),
            };
            tokio::spawn(async move {
                tokio::select! {
                    _ = phone.conn(id, ph) => {}
                    _ = gone.cancelled() => {}
                }
            });
            Ok(Box::new(pc) as Carrier)
        })
    }
}

/// A carrier pair whose PC-to-phone direction runs at `rate` bytes a second through a 1 KB buffer.
fn throttled(rate: u64) -> (DuplexStream, DuplexStream) {
    let (pc, mid) = tokio::io::duplex(1024);
    let (mid2, ph) = tokio::io::duplex(PIPE);
    let (mut from_pc, mut to_pc) = tokio::io::split(mid);
    let (mut from_ph, mut to_ph) = tokio::io::split(mid2);
    tokio::spawn(async move {
        let mut b = [0u8; 256];
        loop {
            let n = match from_pc.read(&mut b).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            tokio::time::sleep(Duration::from_micros(n as u64 * 1_000_000 / rate.max(1))).await;
            if to_ph.write_all(&b[..n]).await.is_err() {
                break;
            }
        }
        let _ = to_ph.shutdown().await;
    });
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_ph, &mut to_pc).await;
        let _ = to_pc.shutdown().await;
    });
    (pc, ph)
}

impl Transport for Loopback {
    fn id(&self) -> TransportId {
        self.id.clone()
    }
    fn open_carrier(&self) -> BoxFut<io::Result<Carrier>> {
        self.dial()
    }
    fn supports_streams(&self) -> bool {
        // as the real Bluetooth carrier: everything on the one GATT pair
        self.id.kind != Kind::Bluetooth
    }
    fn open_stream(&self) -> BoxFut<io::Result<Carrier>> {
        self.dial()
    }
    fn gone(&self) -> CancellationToken {
        self.gone.clone()
    }
    fn fresh(&self) -> Option<Arc<dyn Transport>> {
        // the repair finds it again only while the fake phone still reaches it
        self.phone.is_reachable(&self.id).then(|| self.phone.transport(&self.id, false) as Arc<dyn Transport>)
    }
}
