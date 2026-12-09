//! GATT central for the Tetherly link coordination channel: the PC side of the Bluetooth LE
//! transport the iPhone app offers as a peripheral. The protocol on top (newline JSON, framing,
//! chunking) lives in the `linkprobe` crate; this module only finds the phone, opens its service
//! and moves chunks: write with response to the PC-to-phone characteristic, notifications from the
//! phone-to-PC characteristic.
//!
//! Service `8B1F5A00-6C2D-4E37-9A41-7D5E0C3B2F10`, PC to phone `...5A01...` (write, encryption
//! required), phone to PC `...5A02...` (notify, encryption required). The encryption requirement
//! is what makes Windows and iOS use the existing bond. The data link adds `...5A03...` and
//! `...5A04...` on the same service ([`crate::datalink`]).
//!
//! Finding the phone, in order: the already paired iPhone (the BLE records Windows holds, matched
//! by name, then asked for the service UUID: the same enumeration the notification bridge uses,
//! see `devices::find_le`); then a scan for the advertised service UUID. Blocking: call from an
//! MTA thread (`com::on_mta_thread` or a blocking pool thread).
//!
//! Minimum Windows: `BluetoothLEDevice.GetGattServicesForUuidAsync` and `GattSession` need
//! Windows 10 version 1703 (UniversalApiContract 4) and `BluetoothLEAdvertisementWatcher` 1507;
//! all are looked up through WinRT and fail with an error text, never at start-up, so the app
//! still runs on 1607 (below the 1809 baseline) with the cable only.

use crate::com::{buffer_from_bytes, bytes_from_buffer};
use crate::devices;
use std::sync::mpsc;
use std::time::Duration;
use windows::core::{Ref, GUID};
use windows::Devices::Bluetooth::Advertisement::{BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher, BluetoothLEScanningMode};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus, GattDeviceService, GattSession,
    GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;

pub const SERVICE_UUID: &str = "8B1F5A00-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const PC_TO_PHONE_UUID: &str = "8B1F5A01-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const PHONE_TO_PC_UUID: &str = "8B1F5A02-6C2D-4E37-9A41-7D5E0C3B2F10";

fn guid(s: &str) -> GUID {
    GUID::from_u128(u128::from_str_radix(&s.replace('-', ""), 16).expect("constant UUID"))
}

/// An open link. Dropping it unsubscribes and releases the session.
pub struct Central {
    write: GattCharacteristic,
    notify: GattCharacteristic,
    token: i64,
    _service: GattDeviceService,
    _session: Option<GattSession>,
    device: BluetoothLEDevice,
    status_token: std::sync::Mutex<Option<i64>>,
    device_name: String,
    mtu: usize,
    /// The PC-to-phone characteristic also takes write without response.
    write_command: bool,
    /// Fast connection parameters while the link is open (Windows 11; `None` before). The watch
    /// renews the request when the phone moves the link to a slower interval.
    _fast: Option<FastHold>,
}

/// Field order is drop order: the watch goes before the request it renews.
struct FastHold {
    _watch: Option<crate::link::ParamsWatch>,
    _request: std::sync::Arc<std::sync::Mutex<Option<crate::link::FastLink>>>,
}

/// ThroughputOptimized for this link: Windows is the central here, so it sets the interval
/// (15 ms against a 30 to 60 ms default), which bounds every chunk's round trip.
fn hold_fast(dev: &BluetoothLEDevice) -> Option<FastHold> {
    use std::sync::{Arc, Mutex};
    let request = Arc::new(Mutex::new(Some(crate::link::FastLink::request(dev).ok()?)));
    let (slot, device) = (request.clone(), dev.clone());
    let renewal = Mutex::new(crate::link::fast_renewal());
    let watch = crate::link::ParamsWatch::start(dev, move |p| {
        let Some(p) = p else { return };
        if renewal.lock().unwrap_or_else(|e| e.into_inner()).should_renew(&p, std::time::Instant::now()) {
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            let _ = crate::link::FastLink::renew(&device, &mut slot);
        }
    });
    Some(FastHold { _watch: watch, _request: request })
}

impl Drop for Central {
    fn drop(&mut self) {
        let _ = self.notify.RemoveValueChanged(self.token);
        if let Some(t) = self.status_token.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = self.device.RemoveConnectionStatusChanged(t);
        }
    }
}

impl Central {
    /// The ATT MTU (23 when the session cannot say); the payload of one write is `mtu - 3`.
    /// Read live, so a late MTU exchange still counts.
    pub fn mtu(&self) -> usize {
        self._session
            .as_ref()
            .and_then(|s| s.MaxPduSize().ok())
            .map(|m| (m as usize).clamp(23, 517))
            .unwrap_or(self.mtu)
            .max(self.mtu)
    }

    /// The phone's PC-to-phone characteristic accepts write without response (several per
    /// connection event, no response to wait for). Today the phone offers write with response
    /// only; this turns true once it adds the property.
    pub fn supports_write_without_response(&self) -> bool {
        self.write_command
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Calls `f` once when the LE link drops (WinRT `ConnectionStatusChanged`), so a caller gets
    /// the loss as an event instead of waiting for a failed write. One handler per link.
    pub fn on_disconnect(&self, f: impl Fn() + Send + Sync + 'static) -> Result<(), String> {
        let fired = std::sync::atomic::AtomicBool::new(false);
        let h = TypedEventHandler::<BluetoothLEDevice, windows::core::IInspectable>::new(move |d: Ref<BluetoothLEDevice>, _| {
            let gone = d.ok().map(|d| d.ConnectionStatus() == Ok(windows::Devices::Bluetooth::BluetoothConnectionStatus::Disconnected)).unwrap_or(true);
            if gone && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                f();
            }
            Ok(())
        });
        let t = self.device.ConnectionStatusChanged(&h).map_err(|e| e.to_string())?;
        if let Some(old) = self.status_token.lock().unwrap_or_else(|e| e.into_inner()).replace(t) {
            let _ = self.device.RemoveConnectionStatusChanged(old);
        }
        Ok(())
    }

    /// One chunk, write with response: returns when the phone has acknowledged it.
    pub fn write(&self, chunk: &[u8]) -> Result<(), String> {
        finish_write(self.start_write(chunk, GattWriteOption::WriteWithResponse)?)
    }

    fn start_write(&self, chunk: &[u8], opt: GattWriteOption) -> Result<WriteOp, String> {
        let buf = buffer_from_bytes(chunk).map_err(|e| e.to_string())?;
        self.write.WriteValueWithResultAndOptionAsync(&buf, opt).map_err(|e| e.to_string())
    }

    /// A writer that keeps up to `depth` writes queued in the Bluetooth stack, so the next
    /// request is already there when the phone's response arrives and can go out in the same
    /// connection event instead of after a round trip through this thread. Write without
    /// response is used when the phone offers it. `depth` 1 is [`Central::write`].
    pub fn pipeline(&self, depth: usize) -> Pipeline<'_> {
        let opt = if self.write_command { GattWriteOption::WriteWithoutResponse } else { GattWriteOption::WriteWithResponse };
        Pipeline { central: self, opt, depth: depth.max(1), ops: std::collections::VecDeque::new() }
    }
}

type WriteOp = windows_future::IAsyncOperation<windows::Devices::Bluetooth::GenericAttributeProfile::GattWriteResult>;

fn finish_write(op: WriteOp) -> Result<(), String> {
    let r = op.join().map_err(|e| e.to_string())?;
    match r.Status().map_err(|e| e.to_string())? {
        GattCommunicationStatus::Success => Ok(()),
        GattCommunicationStatus::AccessDenied => Err("Bluetooth refused the write: the phone has not bonded with this PC".into()),
        s => Err(format!("Bluetooth write failed ({s:?})")),
    }
}

/// Writes in order with up to `depth` in flight; see [`Central::pipeline`]. Relies on Windows
/// sending a device's queued GATT writes in submission order (ATT allows one request on the air
/// at a time); not yet confirmed with the phone, so the data link still uses [`Central::write`].
/// A failed write fails the call that collects it; drop the pipeline after an error.
pub struct Pipeline<'a> {
    central: &'a Central,
    opt: GattWriteOption,
    depth: usize,
    ops: std::collections::VecDeque<WriteOp>,
}

impl Pipeline<'_> {
    /// Queues one chunk; blocks only while `depth` writes are still unanswered.
    pub fn send(&mut self, chunk: &[u8]) -> Result<(), String> {
        while self.ops.len() >= self.depth {
            let op = self.ops.pop_front().expect("non-empty");
            finish_write(op)?;
        }
        let op = self.central.start_write(chunk, self.opt)?;
        self.ops.push_back(op);
        Ok(())
    }

    /// Waits for every queued write.
    pub fn flush(&mut self) -> Result<(), String> {
        while let Some(op) = self.ops.pop_front() {
            finish_write(op)?;
        }
        Ok(())
    }

    pub fn in_flight(&self) -> usize {
        self.ops.len()
    }
}

fn find_service(device: &BluetoothLEDevice, svc: GUID) -> Option<GattDeviceService> {
    find_service_why(device, svc).ok()
}

// Windows caches a paired iPhone's GATT table from before the app added its service, so ask the
// phone directly first (Uncached), then fall back to the cache. A few tries: iOS can take a moment
// to publish a freshly added service after the link comes up.
fn find_service_why(device: &BluetoothLEDevice, svc: GUID) -> Result<GattDeviceService, String> {
    let mut last = String::from("no answer");
    for attempt in 0..4 {
        for mode in [BluetoothCacheMode::Uncached, BluetoothCacheMode::Cached] {
            let r = match device.GetGattServicesForUuidWithCacheModeAsync(svc, mode).and_then(|op| op.join()) {
                Ok(r) => r,
                Err(e) => {
                    last = format!("{mode:?}: {e}");
                    continue;
                }
            };
            match r.Status() {
                Ok(GattCommunicationStatus::Success) => {
                    if let Ok(s) = r.Services() {
                        if s.Size().unwrap_or(0) > 0 {
                            if let Ok(s) = s.GetAt(0) {
                                return Ok(s);
                            }
                        }
                    }
                    last = format!("{mode:?}: service not in the phone's list");
                }
                Ok(st) => last = format!("{mode:?}: {st:?}"),
                Err(e) => last = format!("{mode:?}: {e}"),
            }
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(700));
        }
    }
    Err(last)
}

fn characteristic(service: &GattDeviceService, uuid: GUID) -> Result<GattCharacteristic, String> {
    let r = service.GetCharacteristicsForUuidAsync(uuid).and_then(|op| op.join()).map_err(|e| e.to_string())?;
    match r.Status().map_err(|e| e.to_string())? {
        GattCommunicationStatus::Success => {}
        GattCommunicationStatus::AccessDenied => return Err("Bluetooth refused access: the phone has not bonded with this PC".into()),
        s => return Err(format!("the phone's characteristics are not readable ({s:?})")),
    }
    let c = r.Characteristics().map_err(|e| e.to_string())?;
    if c.Size().unwrap_or(0) == 0 {
        return Err("the phone's service lacks a characteristic: update the Tetherly app".into());
    }
    c.GetAt(0).map_err(|e| e.to_string())
}

/// The paired iPhone first (by name), then a scan for the service UUID.
fn find_device(name_hint: &str, scan: Duration) -> Result<(BluetoothLEDevice, GattDeviceService), String> {
    let svc = guid(SERVICE_UUID);
    let hint = name_hint.to_ascii_lowercase();
    if let Ok(all) = devices::find_le() {
        for di in all {
            let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
            if !name.to_ascii_lowercase().contains(&hint) {
                continue;
            }
            let Ok(id) = di.Id() else { continue };
            let Ok(dev) = devices::open_le(&id) else { continue };
            if let Some(s) = find_service(&dev, svc) {
                return Ok((dev, s));
            }
        }
    }
    // scan for the advertised service: the app must be in the foreground on the phone
    let (tx, rx) = mpsc::channel::<u64>();
    let watcher = BluetoothLEAdvertisementWatcher::new().map_err(|e| e.to_string())?;
    watcher.SetScanningMode(BluetoothLEScanningMode::Active).map_err(|e| e.to_string())?;
    watcher
        .AdvertisementFilter()
        .and_then(|f| f.Advertisement())
        .and_then(|a| a.ServiceUuids())
        .and_then(|u| u.Append(svc))
        .map_err(|e| e.to_string())?;
    let handler = TypedEventHandler::<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>::new(move |_w, a: Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
        if let Ok(a) = a.ok() {
            if let Ok(addr) = a.BluetoothAddress() {
                let _ = tx.send(addr);
            }
        }
        Ok(())
    });
    let token = watcher.Received(&handler).map_err(|e| e.to_string())?;
    watcher.Start().map_err(|e| e.to_string())?;
    let found = rx.recv_timeout(scan).ok();
    let _ = watcher.Stop();
    let _ = watcher.RemoveReceived(token);
    let addr = found.ok_or("the phone's Tetherly app is not advertising: open it on the phone (it must be in the foreground)")?;
    let dev = BluetoothLEDevice::FromBluetoothAddressAsync(addr).and_then(|op| op.join()).map_err(|e| e.to_string())?;
    let s = find_service_why(&dev, svc).map_err(|why| format!("the phone did not offer the Tetherly service ({why})"))?;
    Ok((dev, s))
}

/// Opens the link and subscribes. `name_hint`: part of the paired phone's name ("iphone").
/// Notifications (the phone's chunks, in order) arrive on the returned receiver.
pub fn connect(name_hint: &str, scan: Duration) -> Result<(Central, mpsc::Receiver<Vec<u8>>), String> {
    connect_pair(name_hint, scan, PC_TO_PHONE_UUID, PHONE_TO_PC_UUID)
}

/// [`connect`] for any write/notify characteristic pair of the Tetherly service (the data link
/// uses its own pair, see `crate::datalink`).
pub(crate) fn connect_pair(name_hint: &str, scan: Duration, write_uuid: &str, notify_uuid: &str) -> Result<(Central, mpsc::Receiver<Vec<u8>>), String> {
    crate::com::ensure_mta();
    let (dev, service) = find_device(name_hint, scan)?;
    let device_name = dev.Name().map(|n| n.to_string()).unwrap_or_default();
    // holding the session is what opens and keeps the link; it also knows the MTU
    let session = devices::maintained_session(&dev, false).ok();
    let write = characteristic(&service, guid(write_uuid))?;
    let write_command = write
        .CharacteristicProperties()
        .map(|p| p.0 & windows::Devices::Bluetooth::GenericAttributeProfile::GattCharacteristicProperties::WriteWithoutResponse.0 != 0)
        .unwrap_or(false);
    let notify = characteristic(&service, guid(notify_uuid))?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    // the handler goes in before the CCCD write so no first notification is missed
    let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(move |_c, a: Ref<GattValueChangedEventArgs>| {
        if let Ok(a) = a.ok() {
            if let Ok(buf) = a.CharacteristicValue() {
                if let Ok(bytes) = bytes_from_buffer(&buf) {
                    let _ = tx.send(bytes);
                }
            }
        }
        Ok(())
    });
    let token = notify.ValueChanged(&handler).map_err(|e| e.to_string())?;
    let status = notify
        .WriteClientCharacteristicConfigurationDescriptorAsync(GattClientCharacteristicConfigurationDescriptorValue::Notify)
        .and_then(|op| op.join())
        .map_err(|e| e.to_string());
    match status {
        Ok(GattCommunicationStatus::Success) => {}
        Ok(GattCommunicationStatus::AccessDenied) => {
            let _ = notify.RemoveValueChanged(token);
            return Err("Bluetooth refused the subscription: bond the phone with this PC (Windows Bluetooth settings)".into());
        }
        Ok(s) => {
            let _ = notify.RemoveValueChanged(token);
            return Err(format!("the phone did not accept the subscription ({s:?})"));
        }
        Err(e) => {
            let _ = notify.RemoveValueChanged(token);
            return Err(e);
        }
    }
    // read last: the MTU exchange can still be running when the session opens, and a 23 read
    // then would cut every chunk to 20 bytes for the life of the link
    let mtu = session.as_ref().and_then(|s| s.MaxPduSize().ok()).map(|m| (m as usize).clamp(23, 517)).unwrap_or(23);
    let fast = hold_fast(&dev);
    Ok((Central { write, notify, token, _service: service, _session: session, device: dev, status_token: std::sync::Mutex::new(None), device_name, mtu, write_command, _fast: fast }, rx))
}

/// One reachability check for the connectivity watcher: the radio is on and the phone offers the
/// Tetherly service (the same path as [`connect`], dropped right after). Called only when an
/// evaluation runs, never on a timer.
pub fn reachable(name_hint: &str, scan: Duration) -> bool {
    if !matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) {
        return false;
    }
    // the phone's Tetherly advertisement heard just now: it answers, no connection needed
    if heard_within(AD_GAP) {
        return true;
    }
    connect(name_hint, scan).is_ok()
}

/// The instant form of [`reachable`] for status displays: no scan and no connection. True when
/// the radio is on and the phone's Tetherly advertisement was heard just now, or Windows has the
/// paired phone connected over LE or classic Bluetooth. Changes to either arrive as [`watch`]
/// events, so a caller re-checks on those.
pub fn reachable_now(name_hint: &str) -> bool {
    if !matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) {
        return false;
    }
    if heard_within(AD_GAP) {
        return true;
    }
    crate::com::ensure_mta();
    let hint = name_hint.to_ascii_lowercase();
    let named = |di: &windows::Devices::Enumeration::DeviceInformation| di.Name().map(|n| n.to_string().to_ascii_lowercase().contains(&hint)).unwrap_or(false);
    for di in devices::find_le_by_pairing(true).unwrap_or_default() {
        if !named(&di) {
            continue;
        }
        let Ok(id) = di.Id() else { continue };
        if let Ok(dev) = devices::open_le(&id) {
            if dev.ConnectionStatus() == Ok(windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected) {
                return true;
            }
        }
    }
    if let Ok(sel) = windows::Devices::Bluetooth::BluetoothDevice::GetDeviceSelectorFromPairingState(true) {
        for di in devices::find_all(&sel).unwrap_or_default() {
            if !named(&di) {
                continue;
            }
            let Ok(id) = di.Id() else { continue };
            if let Ok(dev) = devices::open_classic(&id) {
                if dev.ConnectionStatus() == Ok(windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected) {
                    return true;
                }
            }
        }
    }
    false
}

/// When the [`watch`] advertisement listener last heard the phone's Tetherly service.
static LAST_AD: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// The phone's Tetherly advertisement was heard within `d` (needs a running [`watch`]).
pub fn heard_within(d: Duration) -> bool {
    LAST_AD.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < d)
}

/// Bluetooth change events for the connectivity watcher: the radio turning on or off, the
/// connection status (LE and classic) of every paired device whose name contains `name_hint`, and
/// the phone's Tetherly advertisement reappearing after 15 s unheard. Dropping it
/// unsubscribes. Pairing a new phone is not an event here: it shows on the next app open or
/// network, cable or radio change.
pub struct Watch {
    radio: Option<(windows::Devices::Radios::Radio, i64)>,
    devices: Vec<(BluetoothLEDevice, i64)>,
    classic: Vec<(windows::Devices::Bluetooth::BluetoothDevice, i64)>,
    ads: Option<(BluetoothLEAdvertisementWatcher, i64)>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some((r, t)) = self.radio.take() {
            let _ = r.RemoveStateChanged(t);
        }
        for (d, t) in self.devices.drain(..) {
            let _ = d.RemoveConnectionStatusChanged(t);
        }
        for (d, t) in self.classic.drain(..) {
            let _ = d.RemoveConnectionStatusChanged(t);
        }
        if let Some((w, t)) = self.ads.take() {
            let _ = w.Stop();
            let _ = w.RemoveReceived(t);
        }
    }
}

/// The phone's advertisement counts as news when it was not heard for this long: the phone
/// appeared (app opened, Bluetooth turned on, came into range). Advertisements arrive many times
/// a second while it is around; only the first one after a gap fires.
const AD_GAP: Duration = Duration::from_secs(15);

pub fn watch(name_hint: &str, on_change: impl Fn() + Send + Sync + Clone + 'static) -> Result<Watch, String> {
    crate::com::ensure_mta();
    let cb = on_change.clone();
    let radio = crate::adapter::subscribe_radio_state(move |_| cb()).map_err(|e| e.to_string())?;
    let mut devices = Vec::new();
    let hint = name_hint.to_ascii_lowercase();
    for di in devices::find_le_by_pairing(true).map_err(|e| e.to_string())? {
        let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
        if !name.to_ascii_lowercase().contains(&hint) {
            continue;
        }
        let Ok(id) = di.Id() else { continue };
        let Ok(dev) = devices::open_le(&id) else { continue };
        let cb = on_change.clone();
        let h = TypedEventHandler::<BluetoothLEDevice, windows::core::IInspectable>::new(move |_, _| {
            cb();
            Ok(())
        });
        if let Ok(t) = dev.ConnectionStatusChanged(&h) {
            devices.push((dev, t));
        }
    }
    // the regular (classic) connection of the paired iPhone, what Windows Settings shows as
    // "Connected"
    let mut classic = Vec::new();
    if let Ok(sel) = windows::Devices::Bluetooth::BluetoothDevice::GetDeviceSelectorFromPairingState(true) {
        for di in devices::find_all(&sel).unwrap_or_default() {
            let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
            if !name.to_ascii_lowercase().contains(&hint) {
                continue;
            }
            let Ok(id) = di.Id() else { continue };
            let Ok(dev) = devices::open_classic(&id) else { continue };
            let cb = on_change.clone();
            let h = TypedEventHandler::<windows::Devices::Bluetooth::BluetoothDevice, windows::core::IInspectable>::new(move |_, _| {
                cb();
                Ok(())
            });
            if let Ok(t) = dev.ConnectionStatusChanged(&h) {
                classic.push((dev, t));
            }
        }
    }
    // the phone's Tetherly advertisement (the app in the foreground with Bluetooth on): passive
    // listening the radio does anyway, no connection and no data; fires on reappearance only
    let ads = (|| -> windows::core::Result<(BluetoothLEAdvertisementWatcher, i64)> {
        let w = BluetoothLEAdvertisementWatcher::new()?;
        w.SetScanningMode(BluetoothLEScanningMode::Active)?;
        w.AdvertisementFilter()?.Advertisement()?.ServiceUuids()?.Append(guid(SERVICE_UUID))?;
        let last: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>> = Default::default();
        let cb = on_change.clone();
        let h = TypedEventHandler::<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>::new(move |_, _| {
            let now = std::time::Instant::now();
            *LAST_AD.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
            let fire = {
                let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                let fire = l.is_none_or(|t| now.duration_since(t) > AD_GAP);
                *l = Some(now);
                fire
            };
            if fire {
                cb();
            }
            Ok(())
        });
        let t = w.Received(&h)?;
        w.Start()?;
        Ok((w, t))
    })()
    .ok();
    Ok(Watch { radio, devices, classic, ads })
}
