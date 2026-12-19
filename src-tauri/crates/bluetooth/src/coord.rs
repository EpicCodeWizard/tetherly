//! The phone's Bluetooth LE link for the link probe's coordination channel, and the watcher of
//! Bluetooth changes for connectivity. The carrier is the PC's own link service
//! ([`crate::link_gatt`]): the iPhone app connects to it as the central on the bond setup made,
//! so the PC never scans for the phone, never connects to it as a central and never pairs. The
//! protocol on top (newline JSON, framing, chunking) lives in the `linkprobe` crate. Blocking:
//! call from an MTA thread (`com::on_mta_thread` or a blocking pool thread).

use crate::devices;
use std::sync::mpsc;
use std::time::Duration;
use windows::core::Ref;
use windows::Devices::Bluetooth::BluetoothLEDevice;
use windows::Foundation::TypedEventHandler;

/// An open carrier of the link service (see [`crate::link_gatt::Link`]).
pub type Central = crate::link_gatt::Link;

/// A device name that is the phone's: it contains the hint ("iphone"), or it is the name the app
/// once advertised with (Windows can keep that for an LE record).
fn phone_name(name: &str, hint: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains(hint) || n == AD_NAME.to_ascii_lowercase()
}

/// The address of the phone that last opened a carrier (onboarding reads its LE identity).
pub fn last_address() -> Option<u64> {
    crate::link_gatt::last_address()
}

/// Windows holds an LE bond with the phone (live device records; blocking).
pub fn le_bonded_now(hint: &str) -> bool {
    crate::com::ensure_mta();
    let hint = hint.to_ascii_lowercase();
    devices::find_le_by_pairing(true).unwrap_or_default().iter().any(|di| di.Name().map(|n| phone_name(&n.to_string(), &hint)).unwrap_or(false))
        || last_address().and_then(|a| BluetoothLEDevice::FromBluetoothAddressAsync(a).and_then(|op| op.join()).ok()).is_some_and(|d| crate::bond::is_bonded(&d))
}

/// The local name older phone builds advertised with; only matched against names Windows already
/// has for a record (read only, never written).
pub const AD_NAME: &str = "Tetherly";

/// What Windows knows of the phone without a scan or a connection, for deciding whether a
/// Bluetooth bring-up is worth a try.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// The radio is on, or its state cannot be read (the bring-up then says why).
    pub radio_on: bool,
    /// A device whose name contains the hint is paired, classic or LE.
    pub paired: bool,
    /// The phone's Tetherly advertisement was heard just now (needs a running [`watch`]).
    pub heard: bool,
}

/// [`Seen`] now. Blocking (a device enumeration); call from a blocking pool thread.
pub fn seen(name_hint: &str) -> Seen {
    let radio_on = !matches!(crate::adapter::radio_state(), Ok(s) if s != crate::adapter::RadioState::On);
    if !radio_on {
        // the link wants it: switched on (rate limited); the radio event retries the bring-up
        crate::adapter::request_on("link");
        return Seen::default();
    }
    crate::com::ensure_mta();
    let hint = name_hint.to_ascii_lowercase();
    let named = |di: &windows::Devices::Enumeration::DeviceInformation| di.Name().map(|n| n.to_string().to_ascii_lowercase().contains(&hint)).unwrap_or(false);
    let le = devices::find_le_by_pairing(true).unwrap_or_default().iter().any(named);
    let classic = le
        || windows::Devices::Bluetooth::BluetoothDevice::GetDeviceSelectorFromPairingState(true)
            .ok()
            .is_some_and(|sel| devices::find_all(&sel).unwrap_or_default().iter().any(named));
    Seen { radio_on, paired: le || classic, heard: heard_within(AD_GAP) }
}

/// Takes the phone's coordination carrier, waiting at most `wait` for its app to open one.
/// Notifications (the phone's chunks, in order) arrive on the returned receiver. Never pairs.
pub fn connect(_name_hint: &str, wait: Duration) -> Result<(Central, mpsc::Receiver<Vec<u8>>), String> {
    crate::link_gatt::connect(crate::link_gatt::Pair::Coord, wait)
}

/// One reachability check for the connectivity watcher: the radio is on and the phone's app has
/// a carrier open on the PC's link service. Called only when an evaluation runs.
pub fn reachable(_name_hint: &str, _scan: Duration) -> bool {
    matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) && heard_within(AD_GAP)
}

/// The instant form of [`reachable`] for status displays: the radio is on and the phone's app is
/// connected to the link service, or Windows has the paired phone connected over LE or classic.
/// Changes to either arrive as [`watch`] events.
pub fn reachable_now(name_hint: &str) -> bool {
    if !matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) {
        return false;
    }
    if heard_within(AD_GAP) {
        return true;
    }
    connected_now(name_hint)
}

/// Two-way Bluetooth with the phone right now: a paired device whose name contains the hint has
/// an open LE or classic connection. A heard advertisement does not count (one way only).
pub fn connected_now(name_hint: &str) -> bool {
    if !matches!(crate::adapter::radio_state(), Ok(crate::adapter::RadioState::On)) {
        return false;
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

/// The phone's app has a carrier open on the PC's link service (it is connected and answers).
/// `_d` is kept for callers from when this was a heard advertisement.
pub fn heard_within(_d: Duration) -> bool {
    crate::link_gatt::phone_open()
}

/// Bluetooth change events for the connectivity watcher and the data link's Bluetooth workflow:
/// the radio turning on or off, the connection status (LE and classic) of every paired device
/// whose name contains `name_hint`, any paired device being added, removed, connecting or
/// disconnecting (a device watcher), and the phone's app opening or ending a carrier on the link
/// service. Dropping it unsubscribes.
pub struct Watch {
    radio: Option<(windows::Devices::Radios::Radio, i64)>,
    devices: Vec<(BluetoothLEDevice, i64)>,
    classic: Vec<(windows::Devices::Bluetooth::BluetoothDevice, i64)>,
    link: u64,
    /// Paired devices (classic and LE): pairing, unpairing, connecting and disconnecting.
    paired: Vec<(windows::Devices::Enumeration::DeviceWatcher, [i64; 4])>,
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
        crate::link_gatt::unlisten(self.link);
        for (w, [a, r, u, e]) in self.paired.drain(..) {
            let _ = w.Stop();
            let _ = w.RemoveAdded(a);
            let _ = w.RemoveRemoved(r);
            let _ = w.RemoveUpdated(u);
            let _ = w.RemoveEnumerationCompleted(e);
        }
    }
}

/// A device watcher over `selector` that calls `cb` when a device is added or removed (paired or
/// unpaired) or its connection or pairing changes, after the first enumeration.
fn paired_watcher(selector: &windows::core::HSTRING, cb: impl Fn() + Send + Sync + Clone + 'static) -> windows::core::Result<(windows::Devices::Enumeration::DeviceWatcher, [i64; 4])> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
    const CONNECTED: &str = "System.Devices.Aep.IsConnected";
    const PAIRED: &str = "System.Devices.Aep.IsPaired";
    let props: windows_collections::IIterable<windows::core::HSTRING> = vec![windows::core::HSTRING::from(CONNECTED), windows::core::HSTRING::from(PAIRED)].into();
    let w = DeviceInformation::CreateWatcherAqsFilterAndAdditionalProperties(selector, &props)?;
    let ready = Arc::new(AtomicBool::new(false));
    let (r, c) = (ready.clone(), cb.clone());
    let added = w.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(move |_, _| {
        if r.load(Ordering::SeqCst) {
            c();
        }
        Ok(())
    }))?;
    let (r, c) = (ready.clone(), cb.clone());
    let removed = w.Removed(&TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, _| {
        if r.load(Ordering::SeqCst) {
            c();
        }
        Ok(())
    }))?;
    let (r, c) = (ready.clone(), cb.clone());
    let updated = w.Updated(&TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, u: Ref<DeviceInformationUpdate>| {
        // only connection and pairing changes: other properties update often
        let relevant = u.ok().ok().and_then(|u| u.Properties().ok()).is_some_and(|p| p.HasKey(&windows::core::HSTRING::from(CONNECTED)).unwrap_or(false) || p.HasKey(&windows::core::HSTRING::from(PAIRED)).unwrap_or(false));
        if relevant && r.load(Ordering::SeqCst) {
            c();
        }
        Ok(())
    }))?;
    let r = ready.clone();
    let done = w.EnumerationCompleted(&TypedEventHandler::<DeviceWatcher, windows::core::IInspectable>::new(move |_, _| {
        r.store(true, Ordering::SeqCst);
        Ok(())
    }))?;
    w.Start()?;
    Ok((w, [added, removed, updated, done]))
}

const AD_GAP: Duration = Duration::from_secs(15);

/// Publishes the link service once setup is complete, off the caller's thread (a WinRT event).
fn ensure_service() {
    if crate::gate::open() {
        std::thread::spawn(|| {
            if let Err(e) = crate::link_gatt::ensure() {
                crate::btlog::log(serde_json::json!({ "link_gatt": "service", "error": e }));
            }
        });
    }
}

pub fn watch(name_hint: &str, on_change: impl Fn() + Send + Sync + Clone + 'static) -> Result<Watch, String> {
    crate::com::ensure_mta();
    ensure_service();
    let cb = on_change.clone();
    let radio = crate::adapter::subscribe_radio_state(move |_| {
        // the radio coming back drops the service's advertisement: start it again
        ensure_service();
        cb()
    })
    .map_err(|e| e.to_string())?;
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
    // the phone's app opening or ending a carrier on the link service
    let cb = on_change.clone();
    let link = crate::link_gatt::listen(move || cb());
    // every paired device, whatever its name: a phone renamed, a new pairing, an unpairing, any
    // device connecting or disconnecting
    let mut paired = Vec::new();
    let selectors = [BluetoothLEDevice::GetDeviceSelectorFromPairingState(true), windows::Devices::Bluetooth::BluetoothDevice::GetDeviceSelectorFromPairingState(true)];
    for sel in selectors.into_iter().flatten() {
        let cb = on_change.clone();
        if let Ok(w) = paired_watcher(&sel, move || {
            ensure_service();
            cb()
        }) {
            paired.push(w);
        }
    }
    Ok(Watch { radio, devices, classic, link, paired })
}
