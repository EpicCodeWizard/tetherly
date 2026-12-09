//! A2DP device records, hot-plug watching and selector resolution against live Windows devices.
//! Finding and opening devices is the shared [`crate::devices`].

use crate::a2dp::engine::error::Result;
use crate::a2dp::engine::selector::Selector;
use crate::a2dp::engine::winrt::Ctx;
use crate::a2dp::model::{BtAddr, DeviceRecord};
use crossbeam_channel::{unbounded, Sender};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use crate::devices;
use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Foundation::IPropertyValue;
use windows::Foundation::TypedEventHandler;
use windows::Media::Audio::AudioPlaybackConnection;
use windows::Media::Devices::{AudioDeviceRole, MediaDevice};
use windows_core::{IInspectable, Interface, Ref, HSTRING};

const KEY_ADDRESS: &str = "System.Devices.Aep.DeviceAddress";
const KEY_IS_CONNECTED: &str = "System.Devices.Aep.IsConnected";
/// The A2DP selector yields interface objects, which carry no AEP keys; this one they do carry
/// (12 bare hex digits).
const KEY_IF_ADDRESS: &str = "System.DeviceInterface.Bluetooth.DeviceAddress";

fn as_bool(v: &IInspectable) -> Option<bool> {
    v.cast::<IPropertyValue>().ok()?.GetBoolean().ok()
}
fn as_string(v: &IInspectable) -> Option<String> {
    Some(
        v.cast::<IPropertyValue>()
            .ok()?
            .GetString()
            .ok()?
            .to_string(),
    )
}

/// Blocks on `.join()`: never call it from a watcher callback.
fn enrich_bt(id: &str) -> Option<(Option<BtAddr>, bool)> {
    let dev = devices::open_classic(&HSTRING::from(id)).ok()?;
    let addr = dev.BluetoothAddress().ok().filter(|a| *a != 0).map(BtAddr);
    Some((addr, devices::classic_connected(&dev)))
}

/// Address and connection come from AEP properties requested up front: no per-device round trips.
fn device_record(di: &DeviceInformation, a2dp: bool) -> Result<DeviceRecord> {
    let id = di.Id().ctx("DeviceInformation::Id")?.to_string();
    let name = di.Name().ctx("DeviceInformation::Name")?.to_string();
    // an A2DP source interface only exists for a paired device, and Windows reports
    // IsPaired = false on interface objects, so trust the selector for those
    let paired = a2dp
        || di
            .Pairing()
            .ok()
            .and_then(|p| p.IsPaired().ok())
            .unwrap_or(false);

    let mut address = None;
    let mut connected = false;
    if let Ok(props) = di.Properties() {
        let k = HSTRING::from(KEY_ADDRESS);
        if props.HasKey(&k).unwrap_or(false) {
            if let Ok(v) = props.Lookup(&k) {
                address = as_string(&v).and_then(|s| BtAddr::parse(&s));
            }
        }
        let k = HSTRING::from(KEY_IF_ADDRESS);
        if address.is_none() && props.HasKey(&k).unwrap_or(false) {
            if let Ok(v) = props.Lookup(&k) {
                address = as_string(&v).and_then(|s| BtAddr::parse(&s));
            }
        }
        let k = HSTRING::from(KEY_IS_CONNECTED);
        if props.HasKey(&k).unwrap_or(false) {
            if let Ok(v) = props.Lookup(&k) {
                connected = as_bool(&v).unwrap_or(false);
            }
        }
    }

    Ok(DeviceRecord {
        id,
        name,
        address,
        paired,
        connected,
        a2dp,
    })
}

fn enumerate_selector(selector: &HSTRING, a2dp: bool) -> Result<Vec<DeviceRecord>> {
    devices::find_all_with_properties(selector, &[KEY_ADDRESS, KEY_IS_CONNECTED, KEY_IF_ADDRESS])
        .ctx("DeviceInformation::FindAllAsync")?
        .iter()
        .map(|di| device_record(di, a2dp))
        .collect()
}

/// The sink API's own AQS selector for A2DP-source-capable devices.
pub fn a2dp_selector() -> Result<HSTRING> {
    AudioPlaybackConnection::GetDeviceSelector().ctx("AudioPlaybackConnection::GetDeviceSelector")
}

pub fn enumerate_a2dp() -> Result<Vec<DeviceRecord>> {
    enumerate_selector(&a2dp_selector()?, true)
}

/// All Classic Bluetooth devices (pairing candidates, `--all`).
pub fn enumerate_all_classic() -> Result<Vec<DeviceRecord>> {
    let selector =
        BluetoothDevice::GetDeviceSelector().ctx("BluetoothDevice::GetDeviceSelector")?;
    enumerate_selector(&selector, false)
}

pub fn enumerate(include_all: bool) -> Result<Vec<DeviceRecord>> {
    let mut devs = enumerate_a2dp()?;
    if include_all {
        let seen: HashSet<String> = devs.iter().map(|d| d.id.to_ascii_lowercase()).collect();
        for d in enumerate_all_classic()? {
            if !seen.contains(&d.id.to_ascii_lowercase()) {
                devs.push(d);
            }
        }
    }
    Ok(devs)
}

pub fn resolve(sel: &Selector, include_all: bool) -> Result<DeviceRecord> {
    let devs = enumerate(include_all)?;
    sel.resolve(&devs).cloned()
}

/// Best effort; blocks on `FromIdAsync`.
pub fn is_connected(id: &str) -> bool {
    enrich_bt(id).map(|(_, c)| c).unwrap_or(false)
}

/// The Classic device behind an A2DP record. `FromIdAsync` wants the device's own id, not the
/// A2DP interface id the sink selector returns, so fall back to the address.
pub fn classic_device(rec: &DeviceRecord) -> Option<BluetoothDevice> {
    if let Ok(dev) = devices::open_classic(&HSTRING::from(rec.id.as_str())) {
        return Some(dev);
    }
    let addr = rec.address.or_else(|| {
        let props: windows_collections::IIterable<HSTRING> =
            vec![HSTRING::from(KEY_IF_ADDRESS)].into();
        let di = DeviceInformation::CreateFromIdAsyncAdditionalProperties(
            &HSTRING::from(rec.id.as_str()),
            &props,
        )
        .ok()?
        .join()
        .ok()?;
        device_record(&di, true).ok()?.address
    })?;
    BluetoothDevice::FromBluetoothAddressAsync(addr.0).ok()?.join().ok()
}

/// Posts `(device id, connected)` on every ACL change. Keep the returned device alive.
pub fn subscribe_connection(
    rec: &DeviceRecord,
    tx: Sender<(String, bool)>,
) -> Option<(BluetoothDevice, i64, bool)> {
    let dev = classic_device(rec)?;
    let id = rec.id.clone();
    let token = dev
        .ConnectionStatusChanged(&TypedEventHandler::<BluetoothDevice, IInspectable>::new(
            move |d: Ref<BluetoothDevice>, _| {
                if let Some(d) = d.as_ref() {
                    let _ = tx.try_send((id.clone(), devices::classic_connected(d)));
                }
                Ok(())
            },
        ))
        .ok()?;
    let connected = devices::classic_connected(&dev);
    Some((dev, token, connected))
}

pub fn device_info_for(id: &str) -> Result<DeviceInformation> {
    devices::device_info(&HSTRING::from(id)).ctx("DeviceInformation::CreateFromIdAsync")
}

/// Starting the watcher is what triggers Windows discovery; collects what appears in `secs`.
pub fn scan_unpaired(secs: u64) -> Result<Vec<DeviceRecord>> {
    let selector = BluetoothDevice::GetDeviceSelectorFromPairingState(false)
        .ctx("BluetoothDevice::GetDeviceSelectorFromPairingState")?;
    let watcher = DeviceInformation::CreateWatcherAqsFilter(&selector)
        .ctx("DeviceInformation::CreateWatcher(unpaired)")?;
    let (tx, rx) = unbounded();
    let _tokens = subscribe_watcher(&watcher, tx)?;
    watcher.Start().ctx("DeviceWatcher::Start")?;

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut found: HashMap<String, DeviceRecord> = HashMap::new();
    while Instant::now() < deadline {
        if let Ok(WatcherMsg::Added { id, name }) = rx.recv_timeout(Duration::from_millis(200)) {
            found.entry(id.clone()).or_insert(DeviceRecord {
                id,
                name,
                address: None,
                paired: false,
                connected: false,
                a2dp: false,
            });
        }
    }
    let _ = watcher.Stop();
    Ok(found.into_values().collect())
}

/// Known devices first, then a discovery scan of `scan_secs` if nothing matches yet.
pub fn find_for_pairing(sel: &Selector, scan_secs: u64) -> Result<DeviceInformation> {
    if let Ok(rec) = resolve(sel, true) {
        return device_info_for(&rec.id);
    }
    let _ = scan_unpaired(scan_secs)?;
    let rec = resolve(sel, true)?;
    device_info_for(&rec.id)
}

pub fn default_render_name() -> Option<String> {
    let id = MediaDevice::GetDefaultAudioRenderId(AudioDeviceRole::Default).ok()?;
    if id.is_empty() {
        return None;
    }
    match devices::device_info(&id) {
        Ok(di) => di.Name().ok().map(|h| h.to_string()),
        Err(_) => Some(id.to_string()),
    }
}

/// Posted from a watcher callback.
#[derive(Clone, Debug)]
pub enum WatcherMsg {
    Added { id: String, name: String },
    Updated { id: String },
    Removed { id: String },
    EnumCompleted,
}

pub fn create_a2dp_watcher() -> Result<DeviceWatcher> {
    DeviceInformation::CreateWatcherAqsFilter(&a2dp_selector()?)
        .ctx("DeviceInformation::CreateWatcher")
}

/// Kept so the handlers can be removed on shutdown.
pub struct WatcherTokens {
    pub added: i64,
    pub updated: i64,
    pub removed: i64,
    pub completed: i64,
}

/// The callbacks only `try_send`; they never block.
pub fn subscribe_watcher(watcher: &DeviceWatcher, tx: Sender<WatcherMsg>) -> Result<WatcherTokens> {
    let tx_a = tx.clone();
    let added = watcher
        .Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
            move |_w, di: Ref<DeviceInformation>| {
                if let Some(di) = di.as_ref() {
                    let id = di.Id().map(|h| h.to_string()).unwrap_or_default();
                    let name = di.Name().map(|h| h.to_string()).unwrap_or_default();
                    let _ = tx_a.try_send(WatcherMsg::Added { id, name });
                }
                Ok(())
            },
        ))
        .ctx("DeviceWatcher::Added")?;

    let tx_u = tx.clone();
    let updated = watcher
        .Updated(
            &TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(
                move |_w, upd: Ref<DeviceInformationUpdate>| {
                    if let Some(upd) = upd.as_ref() {
                        let id = upd.Id().map(|h| h.to_string()).unwrap_or_default();
                        let _ = tx_u.try_send(WatcherMsg::Updated { id });
                    }
                    Ok(())
                },
            ),
        )
        .ctx("DeviceWatcher::Updated")?;

    let tx_r = tx.clone();
    let removed = watcher
        .Removed(
            &TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(
                move |_w, upd: Ref<DeviceInformationUpdate>| {
                    if let Some(upd) = upd.as_ref() {
                        let id = upd.Id().map(|h| h.to_string()).unwrap_or_default();
                        let _ = tx_r.try_send(WatcherMsg::Removed { id });
                    }
                    Ok(())
                },
            ),
        )
        .ctx("DeviceWatcher::Removed")?;

    let tx_c = tx.clone();
    let completed = watcher
        .EnumerationCompleted(&TypedEventHandler::<DeviceWatcher, IInspectable>::new(
            move |_w, _a| {
                let _ = tx_c.try_send(WatcherMsg::EnumCompleted);
                Ok(())
            },
        ))
        .ctx("DeviceWatcher::EnumerationCompleted")?;

    Ok(WatcherTokens {
        added,
        updated,
        removed,
        completed,
    })
}
