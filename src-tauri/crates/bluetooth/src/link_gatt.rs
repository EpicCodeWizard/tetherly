//! The PC's link service: the Bluetooth carrier of the data link and of the link probe's
//! coordination channel. The PC is the peripheral and the iPhone app the central, on the same
//! LE bond setup made with the app as central (`setup_gatt`). The PC never connects to the phone
//! as a central: iOS took that connection for a new device and asked to pair a second time.
//!
//! Service 0xFFF1 (16-bit: Windows aborts every discoverable advertisement with a 128-bit UUID,
//! see `setup_gatt`), connectable and discoverable for the life of the app, so the phone always
//! has the PC on air to reconnect to by its stored identifier. Two pairs, every characteristic
//! encryption required (only the bonded phone gets in, and iOS encrypts with the existing keys,
//! no prompt):
//!   coordination  `...5A31` PC to phone (notify), `...5A32` phone to PC (write with response)
//!   data          `...5A33` PC to phone (notify), `...5A34` phone to PC (write with response)
//!
//! One carrier per pair at a time. The phone opens one with an empty write after subscribing
//! (and again whenever its side ends); the PC ends one with an empty notification. Everything
//! else is raw bytes in chunks of the notification size or ATT MTU - 3, in order (writes with
//! response, one at a time). The phone keeps its connection up by itself: it reconnects after a
//! drop, a radio toggle or a return to the foreground.

pub const SERVICE_UUID: &str = "0000FFF1-0000-1000-8000-00805F9B34FB";
pub const COORD_TO_PHONE_UUID: &str = "8B1F5A31-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const COORD_TO_PC_UUID: &str = "8B1F5A32-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const DATA_TO_PHONE_UUID: &str = "8B1F5A33-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const DATA_TO_PC_UUID: &str = "8B1F5A34-6C2D-4E37-9A41-7D5E0C3B2F10";
/// The phone's link log, written by the phone (UTF-8 lines): its connect, drop and stall lines
/// land in the PC's connectivity.log, so a drop is seen from both sides.
pub const PHONE_LOG_UUID: &str = "8B1F5A35-6C2D-4E37-9A41-7D5E0C3B2F10";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pair {
    Coord,
    Data,
}

impl Pair {
    pub fn name(self) -> &'static str {
        match self {
            Pair::Coord => "coordination",
            Pair::Data => "data",
        }
    }

    fn index(self) -> usize {
        match self {
            Pair::Coord => 0,
            Pair::Data => 1,
        }
    }
}

/// One pair's carrier bookkeeping, platform free.
#[derive(Debug, Default)]
pub struct Slot {
    gen: u64,
    device: Option<String>,
    taken: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    None,
    Ended(u64),
    Opened { ended: Option<u64>, gen: u64 },
}

impl Slot {
    /// The phone's empty write: the carrier it had (if any) ended, a new one is open.
    pub fn open(&mut self, device: &str) -> Change {
        let ended = self.device.take().map(|_| self.gen);
        self.gen += 1;
        self.device = Some(device.to_string());
        Change::Opened { ended, gen: self.gen }
    }

    /// The devices subscribed to the notify side now: a carrier whose phone left it ends.
    pub fn subscribers(&mut self, devices: &[String]) -> Change {
        match &self.device {
            Some(d) if !devices.iter().any(|x| x.eq_ignore_ascii_case(d)) => self.end(),
            _ => Change::None,
        }
    }

    /// The LE link to `device` closed.
    pub fn lost(&mut self, device: &str) -> Change {
        match &self.device {
            Some(d) if d.eq_ignore_ascii_case(device) => self.end(),
            _ => Change::None,
        }
    }

    fn end(&mut self) -> Change {
        self.device = None;
        Change::Ended(self.gen)
    }

    /// The open carrier went to a PC user that never let it go (a hung probe): ended, so the
    /// phone opens a fresh one for the next user. Nothing when no taken carrier is open.
    pub fn preempt(&mut self) -> Change {
        if self.device.is_some() && self.taken == Some(self.gen) {
            self.end()
        } else {
            Change::None
        }
    }

    /// The open carrier for one PC user: each carrier is taken once.
    pub fn take(&mut self) -> Option<(u64, String)> {
        let d = self.device.clone()?;
        if self.taken == Some(self.gen) {
            return None;
        }
        self.taken = Some(self.gen);
        Some((self.gen, d))
    }

    pub fn live(&self, gen: u64) -> bool {
        self.device.is_some() && self.gen == gen
    }

    pub fn is_open(&self) -> bool {
        self.device.is_some()
    }

    /// Bytes from `device` belong to the open carrier.
    pub fn from_current(&self, device: &str) -> bool {
        self.device.as_deref().is_some_and(|d| d.eq_ignore_ascii_case(device))
    }
}

/// The least time between two advertising restarts.
pub const READVERTISE_GAP: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether to start the advertisement again: only when it is off the air and no phone is
/// connected (Stop/Start with a central connected drops it), at most once per [`READVERTISE_GAP`].
pub fn may_readvertise(on_air: bool, phone_connected: bool, last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    !on_air && !phone_connected && last.is_none_or(|l| now.duration_since(l) >= READVERTISE_GAP)
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::*;
    use crate::btlog;
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use windows::core::{Ref, GUID, HSTRING};
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristicProperties, GattCommunicationStatus, GattLocalCharacteristic, GattLocalCharacteristicParameters, GattProtectionLevel, GattServiceProvider,
        GattServiceProviderAdvertisementStatus, GattServiceProviderAdvertisementStatusChangedEventArgs, GattServiceProviderAdvertisingParameters, GattSession, GattSessionStatus, GattSessionStatusChangedEventArgs,
        GattSubscribedClient, GattWriteOption, GattWriteRequestedEventArgs,
    };
    use windows::Devices::Bluetooth::{BluetoothError, BluetoothLEDevice};
    use windows::Foundation::TypedEventHandler;

    fn guid(s: &str) -> GUID {
        GUID::from_u128(u128::from_str_radix(&s.replace('-', ""), 16).expect("constant UUID"))
    }

    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    type Callback = Arc<dyn Fn() + Send + Sync>;

    struct PairRt {
        pair: Pair,
        notify: GattLocalCharacteristic,
        st: Mutex<PairSt>,
        cv: Condvar,
    }

    #[derive(Default)]
    struct PairSt {
        slot: Slot,
        /// the open carrier's byte channel; the receiver waits here until a PC user takes it
        tx: Option<mpsc::Sender<Vec<u8>>>,
        rx: Option<mpsc::Receiver<Vec<u8>>>,
        /// end callbacks of the taken carrier, by generation
        ends: Vec<(u64, Callback)>,
        /// the open carrier's session watch
        session: Option<(GattSession, i64)>,
    }

    struct Server {
        provider: GattServiceProvider,
        pairs: [Arc<PairRt>; 2],
        _phone_log: GattLocalCharacteristic,
        last_restart: Mutex<Option<Instant>>,
        restarts: std::sync::atomic::AtomicU32,
    }

    static SERVER: Mutex<Option<Arc<Server>>> = Mutex::new(None);
    static LISTENERS: Mutex<Vec<(u64, Callback)>> = Mutex::new(Vec::new());
    static NEXT_LISTENER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    static LAST_ADDR: Mutex<Option<u64>> = Mutex::new(None);

    /// Calls `f` whenever a carrier opens or ends. Removed by [`unlisten`].
    pub fn listen(f: impl Fn() + Send + Sync + 'static) -> u64 {
        let id = NEXT_LISTENER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        lock(&LISTENERS).push((id, Arc::new(f)));
        id
    }

    pub fn unlisten(id: u64) {
        lock(&LISTENERS).retain(|(i, _)| *i != id);
    }

    fn changed() {
        // a carrier opens only on an encrypted link (the service is EncryptionRequired): the
        // bond works on both sides
        if phone_open() {
            crate::stale::note(crate::stale::Event::Session);
        }
        let ls: Vec<Callback> = lock(&LISTENERS).iter().map(|(_, f)| f.clone()).collect();
        for f in ls {
            f();
        }
    }

    /// The clean re-pair: the phone's last LE address is forgotten and every open carrier ends
    /// (the phone opens new ones on the new bond). The service stays published.
    pub fn forget() {
        *lock(&LAST_ADDR) = None;
        let Some(s) = lock(&SERVER).clone() else { return };
        let mut out = Vec::new();
        for p in &s.pairs {
            let mut st = lock(&p.st);
            if let Some(d) = st.slot.device.clone() {
                let c = st.slot.lost(&d);
                apply(p, &mut st, &c, "the iPhone's Bluetooth pairing was cleared", &mut out);
            }
        }
        run(out);
    }

    /// The phone has a carrier open on either pair (its app is connected).
    pub fn phone_open() -> bool {
        lock(&SERVER).as_ref().is_some_and(|s| s.pairs.iter().any(|p| lock(&p.st).slot.is_open()))
    }

    /// The Bluetooth address of the phone that last opened a carrier.
    pub fn last_address() -> Option<u64> {
        *lock(&LAST_ADDR)
    }

    fn device_of(session: windows::core::Result<GattSession>) -> String {
        session.and_then(|s| s.DeviceId()).and_then(|d| d.Id()).map(|h| h.to_string_lossy()).unwrap_or_default()
    }

    /// Applies a slot change: an ended carrier's receiver ends and its users hear it; an opened
    /// one gets a fresh channel. Callbacks run after the lock is released.
    fn apply(p: &PairRt, st: &mut PairSt, c: &Change, why: &str, out: &mut Vec<Callback>) {
        let ended = match c {
            Change::None => return,
            Change::Ended(g) => Some(*g),
            Change::Opened { ended, .. } => *ended,
        };
        if let Some(g) = ended {
            st.tx = None;
            st.rx = None;
            if let Some((s, t)) = st.session.take() {
                let _ = s.RemoveSessionStatusChanged(t);
            }
            let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut st.ends).into_iter().partition(|(eg, _)| *eg == g);
            st.ends = rest;
            out.extend(mine.into_iter().map(|(_, f)| f));
            btlog::log(serde_json::json!({ "link_gatt": p.pair.name(), "carrier": "ended", "gen": g, "why": why }));
        }
        if let Change::Opened { gen, .. } = c {
            let (tx, rx) = mpsc::channel();
            st.tx = Some(tx);
            st.rx = Some(rx);
            btlog::log(serde_json::json!({ "link_gatt": p.pair.name(), "carrier": "opened by the phone", "gen": gen }));
        }
        p.cv.notify_all();
    }

    fn run(out: Vec<Callback>) {
        for f in out {
            f();
        }
        changed();
    }

    fn opened(p: &Arc<PairRt>, device: String, session: Option<GattSession>) {
        let mut out = Vec::new();
        {
            let mut st = lock(&p.st);
            let c = st.slot.open(&device);
            apply(p, &mut st, &c, "the phone opened a new one", &mut out);
            // the LE link closing ends the carrier even when Windows keeps the subscription
            if let Some(s) = session {
                let weak = Arc::downgrade(p);
                let dev = device.clone();
                let h = TypedEventHandler::<GattSession, GattSessionStatusChangedEventArgs>::new(move |_, a: Ref<GattSessionStatusChangedEventArgs>| {
                    let closed = a.as_ref().is_some_and(|a| a.Status().is_ok_and(|s| s == GattSessionStatus::Closed));
                    if let (true, Some(p)) = (closed, weak.upgrade()) {
                        let err = a.as_ref().and_then(|a| a.Error().ok()).map(|e| format!("{e:?}")).unwrap_or_default();
                        let mut out = Vec::new();
                        {
                            let mut st = lock(&p.st);
                            let c = st.slot.lost(&dev);
                            apply(&p, &mut st, &c, &format!("the LE link to the phone closed ({err})"), &mut out);
                        }
                        let dev = dev.clone();
                        std::thread::spawn(move || {
                            crate::com::ensure_mta();
                            run(out);
                            link_closed(&dev);
                        });
                    }
                    Ok(())
                });
                if let Ok(t) = s.SessionStatusChanged(&h) {
                    st.session = Some((s, t));
                }
            }
        }
        // after the slot changed and before the write's response, nothing else: an end callback
        // or a device lookup there held the phone's one write in flight
        std::thread::spawn(move || {
            crate::com::ensure_mta();
            if let Some(a) = BluetoothLEDevice::FromIdAsync(&HSTRING::from(device.as_str())).and_then(|op| op.join()).and_then(|d| d.BluetoothAddress()).ok() {
                *lock(&LAST_ADDR) = Some(a);
            }
            run(out);
        });
        // the phone's app reached the PC over the bond: every waiting service tries now
        crate::retry::kick(crate::retry::Source::Watcher, "the phone opened a carrier");
    }

    /// The LE link closed: why, as far as Windows says, and the advertisement back on the air at
    /// once so the phone's pending connect lands (event driven; the 5 s check is the backup).
    fn link_closed(device: &str) {
        let le = BluetoothLEDevice::FromIdAsync(&HSTRING::from(device)).and_then(|op| op.join()).ok();
        let status = le.as_ref().and_then(|d| d.ConnectionStatus().ok()).map(|s| if s.0 == 1 { "connected" } else { "disconnected" });
        let params = le.as_ref().and_then(crate::link::current);
        btlog::log(serde_json::json!({
            "link_gatt": "link closed", "le_status": status,
            "interval_ms": params.map(|p| p.interval_ms), "timeout_ms": params.map(|p| p.timeout_ms),
        }));
        std::thread::sleep(Duration::from_millis(300));
        if let Some(s) = lock(&SERVER).clone() {
            readvertise(&s, "the phone's link closed");
        }
    }

    fn make_pair(svc: &windows::Devices::Bluetooth::GenericAttributeProfile::GattLocalService, pair: Pair, to_phone: &str, to_pc: &str) -> Result<Arc<PairRt>, String> {
        let e = |w: windows::core::Error| format!("Bluetooth link service: {w}");
        let np = GattLocalCharacteristicParameters::new().map_err(e)?;
        np.SetCharacteristicProperties(GattCharacteristicProperties::Notify).map_err(e)?;
        np.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired).map_err(e)?;
        np.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired).map_err(e)?;
        let notify = svc.CreateCharacteristicAsync(guid(to_phone), &np).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let wp = GattLocalCharacteristicParameters::new().map_err(e)?;
        wp.SetCharacteristicProperties(GattCharacteristicProperties::Write).map_err(e)?;
        wp.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired).map_err(e)?;
        let write = svc.CreateCharacteristicAsync(guid(to_pc), &wp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let p = Arc::new(PairRt { pair, notify: notify.clone(), st: Mutex::new(PairSt::default()), cv: Condvar::new() });

        let weak = Arc::downgrade(&p);
        notify
            .SubscribedClientsChanged(&TypedEventHandler::new(move |c: Ref<'_, GattLocalCharacteristic>, _: Ref<'_, windows::core::IInspectable>| {
                let devices: Vec<String> = c
                    .as_ref()
                    .and_then(|c| c.SubscribedClients().ok())
                    .map(|v| v.into_iter().map(|cl| device_of(cl.Session())).collect())
                    .unwrap_or_default();
                if let Some(p) = weak.upgrade() {
                    let mut out = Vec::new();
                    {
                        let mut st = lock(&p.st);
                        let c = st.slot.subscribers(&devices);
                        apply(&p, &mut st, &c, "the phone unsubscribed", &mut out);
                    }
                    btlog::log(serde_json::json!({ "link_gatt": p.pair.name(), "subscribers": devices.len() }));
                    std::thread::spawn(move || run(out));
                }
                Ok(())
            }))
            .map_err(e)?;

        let weak = Arc::downgrade(&p);
        write
            .WriteRequested(&TypedEventHandler::new(move |_: Ref<'_, GattLocalCharacteristic>, a: Ref<'_, GattWriteRequestedEventArgs>| {
                let (Some(a), Some(p)) = (a.as_ref(), weak.upgrade()) else { return Ok(()) };
                let deferral = a.GetDeferral();
                let session = a.Session().ok();
                let device = device_of(a.Session());
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    let bytes = req.Value().and_then(|b| crate::com::bytes_from_buffer(&b)).unwrap_or_default();
                    // handled before the response, so the phone's next write comes after it
                    if bytes.is_empty() {
                        opened(&p, device, session);
                    } else {
                        let st = lock(&p.st);
                        if st.slot.from_current(&device) {
                            if let Some(tx) = &st.tx {
                                let _ = tx.send(bytes);
                            }
                        }
                    }
                    if req.Option().is_ok_and(|o| o == GattWriteOption::WriteWithResponse) {
                        let _ = req.Respond();
                    }
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
                Ok(())
            }))
            .map_err(e)?;
        Ok(p)
    }

    fn publish() -> Result<Server, String> {
        let e = |w: windows::core::Error| format!("Bluetooth link service: {w}");
        let r = GattServiceProvider::CreateAsync(guid(SERVICE_UUID)).and_then(|op| op.join()).map_err(e)?;
        let err = r.Error().map_err(e)?;
        if err != BluetoothError::Success {
            return Err(format!("Bluetooth link service: {err:?}"));
        }
        let provider = r.ServiceProvider().map_err(e)?;
        let svc = provider.Service().map_err(e)?;
        let coord = make_pair(&svc, Pair::Coord, COORD_TO_PHONE_UUID, COORD_TO_PC_UUID)?;
        let data = make_pair(&svc, Pair::Data, DATA_TO_PHONE_UUID, DATA_TO_PC_UUID)?;
        let lp = GattLocalCharacteristicParameters::new().map_err(e)?;
        lp.SetCharacteristicProperties(GattCharacteristicProperties::Write | GattCharacteristicProperties::WriteWithoutResponse).map_err(e)?;
        lp.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired).map_err(e)?;
        let phone_log = svc.CreateCharacteristicAsync(guid(PHONE_LOG_UUID), &lp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        phone_log
            .WriteRequested(&TypedEventHandler::new(move |_: Ref<'_, GattLocalCharacteristic>, a: Ref<'_, GattWriteRequestedEventArgs>| {
                let Some(a) = a.as_ref() else { return Ok(()) };
                let deferral = a.GetDeferral();
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    let bytes = req.Value().and_then(|b| crate::com::bytes_from_buffer(&b)).unwrap_or_default();
                    if req.Option().is_ok_and(|o| o == GattWriteOption::WriteWithResponse) {
                        let _ = req.Respond();
                    }
                    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
                        btlog::log(serde_json::json!({ "phone": line.chars().take(400).collect::<String>() }));
                    }
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
                Ok(())
            }))
            .map_err(e)?;
        // every status change, so connectivity.log shows whether the PC is on air
        let last = Arc::new(Mutex::new(None::<i32>));
        provider
            .AdvertisementStatusChanged(&TypedEventHandler::new(move |_: Ref<'_, GattServiceProvider>, a: Ref<'_, GattServiceProviderAdvertisementStatusChangedEventArgs>| {
                if let Some(a) = a.as_ref() {
                    let st = a.Status().map(|x| x.0).unwrap_or(-1);
                    let mut l = lock(&last);
                    if *l != Some(st) {
                        *l = Some(st);
                        drop(l);
                        btlog::log(serde_json::json!({ "link_gatt": "advertising", "status": status_name(st), "error": a.Error().map(|x| format!("{x:?}")).unwrap_or_default() }));
                    }
                }
                Ok(())
            }))
            .map_err(e)?;
        advertise(&provider, "start");
        Ok(Server { provider, pairs: [coord, data], _phone_log: phone_log, last_restart: Mutex::new(None), restarts: Default::default() })
    }

    fn status_name(s: i32) -> &'static str {
        match s {
            0 => "Created",
            1 => "Stopped",
            2 => "Started",
            3 => "Aborted",
            4 => "StartedWithoutAllAdvertisementData",
            _ => "Unknown",
        }
    }

    fn on_air(provider: &GattServiceProvider) -> bool {
        provider.AdvertisementStatus().is_ok_and(|s| s == GattServiceProviderAdvertisementStatus::Started || s == GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData)
    }

    /// Connectable and discoverable (only a discoverable advertisement reaches Started, measured
    /// on this PC), then waits at most 2 s for the stack to settle: an early Aborted is normal.
    fn advertise(provider: &GattServiceProvider, why: &str) {
        let r = GattServiceProviderAdvertisingParameters::new().and_then(|ap| {
            ap.SetIsConnectable(true)?;
            ap.SetIsDiscoverable(true)?;
            provider.StartAdvertisingWithParameters(&ap)
        });
        for _ in 0..40 {
            if r.is_err() || on_air(provider) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let st = provider.AdvertisementStatus().map(|s| s.0).unwrap_or(-1);
        btlog::log(serde_json::json!({ "link_gatt": "advertise", "why": why, "error": r.err().map(|e| e.to_string()), "status": status_name(st) }));
    }

    /// A phone is on the link: a carrier is open, a client is subscribed, or Windows has the LE
    /// connection up. Advertising is never restarted then: Stop/Start with a central connected
    /// drops it, and Windows aborts a connectable advertisement while the phone is connected
    /// anyway (the Aborted/Started churn in connectivity.log).
    fn phone_connected(s: &Server) -> bool {
        if s.pairs.iter().any(|p| lock(&p.st).slot.is_open()) {
            return true;
        }
        if s.pairs.iter().any(|p| p.notify.SubscribedClients().is_ok_and(|c| c.Size().unwrap_or(0) > 0)) {
            return true;
        }
        lock(&LAST_ADDR).and_then(|a| BluetoothLEDevice::FromBluetoothAddressAsync(a).and_then(|op| op.join()).ok()).is_some_and(|d| crate::devices::le_connected(&d))
    }

    /// Starts the advertisement again when [`may_readvertise`] allows, with the reason logged.
    fn readvertise(s: &Server, why: &str) {
        if !matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) {
            return;
        }
        let air = on_air(&s.provider);
        let connected = !air && phone_connected(s);
        let mut last = lock(&s.last_restart);
        if !may_readvertise(air, connected, *last, Instant::now()) {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        let n = s.restarts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let was = s.provider.AdvertisementStatus().map(|x| x.0).unwrap_or(-1);
        let _ = s.provider.StopAdvertising();
        std::thread::sleep(Duration::from_millis(300));
        advertise(&s.provider, &format!("restart {n}: {why}, was {}, no phone connected", status_name(was)));
    }

    /// The 5 s background retry: the advertisement back on the air when it dropped off with no
    /// phone connected (the radio toggled, the stack aborted it). Runs for the life of the app.
    fn supervise() {
        let _ = std::thread::Builder::new().name("bt-link-adv".into()).spawn(|| {
            crate::com::ensure_mta();
            loop {
                std::thread::sleep(READVERTISE_GAP);
                if let Some(s) = lock(&SERVER).clone() {
                    readvertise(&s, "off the air");
                }
            }
        });
    }

    /// Publishes the service once; afterwards only puts the advertisement back when no phone is
    /// connected. Cheap when it runs.
    pub fn ensure() -> Result<(), String> {
        crate::com::ensure_mta();
        let mut g = lock(&SERVER);
        if let Some(s) = g.clone() {
            drop(g);
            readvertise(&s, "ensure");
            return Ok(());
        }
        let s = publish()?;
        btlog::log(serde_json::json!({ "link_gatt": "service", "published": SERVICE_UUID }));
        *g = Some(Arc::new(s));
        supervise();
        Ok(())
    }

    /// The text when the phone has no carrier open.
    pub const NOT_CONNECTED: &str = "the iPhone app is not connected over Bluetooth: open Tetherly on the iPhone";

    /// Takes the phone's open carrier on `pair`, waiting at most `wait` for the phone to open one.
    /// Never pairs and never connects to the phone: the phone connects to the PC.
    pub fn connect(pair: Pair, wait: Duration) -> Result<(Link, mpsc::Receiver<Vec<u8>>), String> {
        if let Err(e) = crate::gate::check() {
            btlog::log(serde_json::json!({ "link_gatt": pair.name(), "connect": "held", "why": e }));
            return Err(e);
        }
        ensure()?;
        let p = lock(&SERVER).as_ref().map(|s| s.pairs[pair.index()].clone()).ok_or("Bluetooth link service is not running")?;
        // passive: only waits for the phone's carrier (no paging), so it never backs off
        let mut deadline = Instant::now() + wait;
        let mut preempted = wait.is_zero();
        let mut st = lock(&p.st);
        let (gen, device) = loop {
            if let Some(t) = st.slot.take() {
                break t;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // the phone's carrier is still held by an earlier user that never let it go (a
                // hung probe kept the coordination pair for good): end it, the phone opens the next
                let stale = st.slot.device.clone();
                let mut out = Vec::new();
                let c = if preempted { Change::None } else { st.slot.preempt() };
                if let (Change::Ended(g), Some(dev)) = (&c, stale) {
                    let g = *g;
                    apply(&p, &mut st, &c, "preempted: its PC user stopped using it", &mut out);
                    drop(st);
                    run(out);
                    let ok = find_client(&p.notify, &dev).is_some_and(|cl| notify_to(&p.notify, &cl, &[]).is_ok());
                    btlog::log(serde_json::json!({ "link_gatt": pair.name(), "carrier": "preempted", "gen": g, "ok": ok }));
                    preempted = true;
                    deadline = Instant::now() + wait;
                    st = lock(&p.st);
                    continue;
                }
                drop(st);
                if !wait.is_zero() {
                    btlog::log(serde_json::json!({ "link_gatt": pair.name(), "connect": "no carrier", "waited_ms": wait.as_millis() as u64 }));
                }
                return Err(NOT_CONNECTED.into());
            }
            st = p.cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        let rx = st.rx.take().unwrap_or_else(|| mpsc::channel().1);
        drop(st);
        let client = find_client(&p.notify, &device);
        let name = BluetoothLEDevice::FromIdAsync(&HSTRING::from(device.as_str())).and_then(|op| op.join()).and_then(|d| d.Name()).map(|n| n.to_string_lossy()).unwrap_or_default();
        btlog::log(serde_json::json!({ "link_gatt": pair.name(), "connect": "took the phone's carrier", "gen": gen, "subscribed": client.is_some() }));
        Ok((Link { p, gen, device, client: Mutex::new(client), name }, rx))
    }

    /// A notification that hangs is an error after this, not a wedge: a blocked notify held the
    /// carrier (and the probe that used it) for good.
    const NOTIFY_LIMIT: Duration = Duration::from_secs(5);

    fn notify_to(c: &GattLocalCharacteristic, client: &GattSubscribedClient, chunk: &[u8]) -> Result<(), String> {
        let buf = crate::com::buffer_from_bytes(chunk).map_err(|e| e.to_string())?;
        let op = c.NotifyValueForSubscribedClientAsync(&buf, client).map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        op.SetCompleted(&windows_future::AsyncOperationCompletedHandler::new(move |_, _| {
            let _ = tx.try_send(());
            Ok(())
        }))
        .map_err(|e| e.to_string())?;
        if rx.recv_timeout(NOTIFY_LIMIT).is_err() {
            let _ = op.Cancel();
            return Err(format!("Bluetooth notify did not complete in {} s", NOTIFY_LIMIT.as_secs()));
        }
        let r = op.GetResults().map_err(|e| e.to_string())?;
        match r.Status().map_err(|e| e.to_string())? {
            GattCommunicationStatus::Success => Ok(()),
            s => Err(format!("Bluetooth notify failed ({s:?})")),
        }
    }

    fn find_client(notify: &GattLocalCharacteristic, device: &str) -> Option<GattSubscribedClient> {
        notify.SubscribedClients().ok()?.into_iter().find(|c| device_of(c.Session()).eq_ignore_ascii_case(device))
    }

    /// One carrier the PC took. Dropping it ends the carrier (the phone opens the next one).
    pub struct Link {
        p: Arc<PairRt>,
        gen: u64,
        device: String,
        client: Mutex<Option<GattSubscribedClient>>,
        name: String,
    }

    impl Link {
        fn client(&self) -> Option<GattSubscribedClient> {
            let mut c = lock(&self.client);
            if c.is_none() {
                *c = find_client(&self.p.notify, &self.device);
            }
            c.clone()
        }

        /// The payload of one notification plus 3 (the ATT MTU this carrier stands for).
        pub fn mtu(&self) -> usize {
            let c = self.client();
            let n = c.as_ref().and_then(|c| c.MaxNotificationSize().ok()).map(|n| n as usize + 3);
            let pdu = c.and_then(|c| c.Session().ok()).and_then(|s| s.MaxPduSize().ok()).map(|m| m as usize);
            n.or(pdu).unwrap_or(23).clamp(23, 517)
        }

        pub fn device_name(&self) -> &str {
            &self.name
        }

        /// The PC never pairs here.
        pub fn paired_now(&self) -> bool {
            false
        }

        pub fn live(&self) -> bool {
            lock(&self.p.st).slot.live(self.gen)
        }

        /// One chunk to the phone as a notification; returns once Windows sent it.
        pub fn write(&self, chunk: &[u8]) -> Result<(), String> {
            if chunk.is_empty() {
                return Ok(());
            }
            if !self.live() {
                return Err("the phone ended the Bluetooth link".into());
            }
            self.notify(chunk)
        }

        fn notify(&self, chunk: &[u8]) -> Result<(), String> {
            let client = self.client().ok_or("the phone is not subscribed to the Bluetooth link")?;
            notify_to(&self.p.notify, &client, chunk).inspect_err(|e| {
                *lock(&self.client) = None;
                btlog::log(serde_json::json!({ "link_gatt": self.p.pair.name(), "notify": "failed", "gen": self.gen, "why": e }));
            })
        }

        /// Calls `f` once when the carrier ends (the phone left, the link dropped).
        pub fn on_disconnect(&self, f: impl Fn() + Send + Sync + 'static) -> Result<(), String> {
            let f: Callback = Arc::new(f);
            let mut st = lock(&self.p.st);
            if !st.slot.live(self.gen) {
                drop(st);
                f();
                return Ok(());
            }
            st.ends.retain(|(g, _)| *g != self.gen);
            st.ends.push((self.gen, f));
            Ok(())
        }
    }

    impl Drop for Link {
        fn drop(&mut self) {
            let live = {
                let mut st = lock(&self.p.st);
                st.ends.retain(|(g, _)| *g != self.gen);
                let live = st.slot.live(self.gen);
                if live {
                    // the receiver ends with the link, as it did with the old central
                    st.tx = None;
                }
                live
            };
            if live {
                // the empty notification ends the carrier on the phone, which opens the next
                let r = self.notify(&[]);
                btlog::log(serde_json::json!({ "link_gatt": self.p.pair.name(), "carrier": "closed by the PC", "gen": self.gen, "ok": r.is_ok() }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_carrier_the_phone_opens_is_taken_once() {
        let mut s = Slot::default();
        assert_eq!(s.take(), None);
        assert_eq!(s.open("dev"), Change::Opened { ended: None, gen: 1 });
        assert_eq!(s.take(), Some((1, "dev".into())));
        assert_eq!(s.take(), None, "a second PC user must not share the carrier");
        assert!(s.live(1));
        // the PC dropped it: the phone opens the next one
        assert_eq!(s.open("dev"), Change::Opened { ended: Some(1), gen: 2 });
        assert!(!s.live(1));
        assert_eq!(s.take(), Some((2, "dev".into())));
    }

    #[test]
    fn a_carrier_ends_when_the_phone_leaves_or_the_link_drops() {
        let mut s = Slot::default();
        s.open("BluetoothLE#a-b");
        assert_eq!(s.subscribers(&["BluetoothLE#A-B".into()]), Change::None);
        assert_eq!(s.subscribers(&[]), Change::Ended(1));
        assert!(!s.is_open());
        assert_eq!(s.take(), None);
        s.open("x");
        assert_eq!(s.lost("y"), Change::None);
        assert!(s.from_current("x") && !s.from_current("y"));
        assert_eq!(s.lost("x"), Change::Ended(2));
        assert_eq!(s.lost("x"), Change::None);
        assert!(!s.from_current("x"));
    }

    #[test]
    fn only_a_taken_carrier_is_preempted() {
        let mut s = Slot::default();
        assert_eq!(s.preempt(), Change::None);
        s.open("dev");
        assert_eq!(s.preempt(), Change::None, "an untaken carrier waits for its user");
        assert_eq!(s.take(), Some((1, "dev".into())));
        assert_eq!(s.preempt(), Change::Ended(1));
        assert!(!s.live(1) && !s.is_open());
        assert_eq!(s.open("dev"), Change::Opened { ended: None, gen: 2 });
        assert_eq!(s.take(), Some((2, "dev".into())));
    }

    #[test]
    fn advertising_restarts_only_off_the_air_with_no_phone() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        assert!(!may_readvertise(true, false, None, t), "on the air");
        assert!(!may_readvertise(false, true, None, t), "a phone is connected: a restart drops it");
        assert!(may_readvertise(false, false, None, t));
        assert!(!may_readvertise(false, false, Some(t), t + Duration::from_secs(1)), "at most once per 5 s");
        assert!(may_readvertise(false, false, Some(t), t + READVERTISE_GAP));
    }

    #[test]
    fn uuids_are_the_link_service_and_not_the_setup_one() {
        for u in [COORD_TO_PHONE_UUID, COORD_TO_PC_UUID, DATA_TO_PHONE_UUID, DATA_TO_PC_UUID, PHONE_LOG_UUID] {
            assert!(u.starts_with("8B1F5A3") && u.ends_with("-6C2D-4E37-9A41-7D5E0C3B2F10"), "{u}");
        }
        // 16-bit, so Windows puts it on air discoverably; not the setup service's
        assert!(SERVICE_UUID.starts_with("0000") && SERVICE_UUID.ends_with("-0000-1000-8000-00805F9B34FB"));
        assert_ne!(SERVICE_UUID, crate::setup_gatt::SERVICE_UUID);
    }
}
