//! Find the bonded iPhone, run the numeric-comparison pairing ceremony, unpair,
//! and recognise security errors.

use super::error::{AppError, AppResult};
use crate::devices;
use windows::core::{Ref, GUID, HSTRING};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Devices::Bluetooth::GenericAttributeProfile::GattCommunicationStatus;
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationCustomPairing, DevicePairingKinds,
    DevicePairingProtectionLevel, DevicePairingRequestedEventArgs, DevicePairingResultStatus,
    DeviceUnpairingResultStatus,
};
use windows::Foundation::TypedEventHandler;

#[derive(Clone)]
pub struct Candidate {
    pub id: HSTRING,
    pub name: String,
    pub is_paired: bool,
    /// Connected now (AEP IsConnected at enumeration).
    pub connected: bool,
}

const AEP_CONNECTED: &str = "System.Devices.Aep.IsConnected";

fn candidates(selector: &HSTRING) -> AppResult<Vec<Candidate>> {
    use windows::core::Interface;
    use windows::Foundation::IPropertyValue;
    let key = HSTRING::from(AEP_CONNECTED);
    let mut out = Vec::new();
    for info in devices::find_all_with_properties(selector, &[AEP_CONNECTED])? {
        let id = info.Id()?;
        let name = info.Name()?.to_string_lossy();
        let is_paired = info.Pairing().and_then(|p| p.IsPaired()).unwrap_or(false);
        let connected = info
            .Properties()
            .ok()
            .filter(|p| p.HasKey(&key).unwrap_or(false))
            .and_then(|p| p.Lookup(&key).ok())
            .and_then(|v| v.cast::<IPropertyValue>().ok()?.GetBoolean().ok())
            .unwrap_or(false);
        out.push(Candidate {
            id,
            name,
            is_paired,
            connected,
        });
    }
    Ok(out)
}

pub fn enumerate_ble_devices() -> AppResult<Vec<Candidate>> {
    candidates(&BluetoothLEDevice::GetDeviceSelector()?)
}

/// Connected devices first (they answer a probe at once; a device that is away costs a
/// connection timeout), then paired ones; otherwise Windows' order.
fn probe_order(list: &mut [Candidate]) {
    list.sort_by_key(|c| (!c.connected, !c.is_paired));
}

/// ANCS among the device's services. `Cached` answers from Windows' cache without air traffic
/// when the services were seen before; `Uncached` asks the phone.
fn has_ancs(dev: &BluetoothLEDevice, mode: Option<BluetoothCacheMode>) -> bool {
    let ancs = GUID::from_u128(super::ancs_ids::uuid::ANCS_SERVICE);
    let op = match mode {
        Some(m) => dev.GetGattServicesForUuidWithCacheModeAsync(ancs, m),
        None => dev.GetGattServicesForUuidAsync(ancs),
    };
    match op.and_then(|op| op.join()) {
        Ok(result) => {
            result.Status() == Ok(GattCommunicationStatus::Success)
                && result.Services().and_then(|s| s.Size()).unwrap_or(0) > 0
        }
        Err(e) => {
            tracing::debug!("ANCS probe error: {e}");
            false
        }
    }
}

/// Probes one enumerated device: cache first, then the air only when it is connected (a
/// disconnected one is asked the old way, which may wait for it).
fn probe(c: &Candidate) -> bool {
    let dev = match open_device(&c.id) {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(name = %c.name, "open device failed while probing for ANCS: {e}");
            return false;
        }
    };
    let connected = c.connected || devices::le_connected(&dev);
    if has_ancs(&dev, Some(BluetoothCacheMode::Cached)) && (connected || c.is_paired) {
        return true;
    }
    if connected {
        return has_ancs(&dev, Some(BluetoothCacheMode::Uncached));
    }
    has_ancs(&dev, None)
}

/// The bonded iPhone. In order: the phone setup just bonded (or the one ANCS last ran on),
/// opened directly with no search; then paired LE devices; then every LE device. Within each,
/// connected devices are probed first. Not gated on `IsPaired` in the last pass: the phone's
/// BLE record can sit at an RPA and read unpaired even when bonded.
pub fn find_bonded() -> AppResult<Option<Candidate>> {
    if let Some(h) = hint() {
        if let Some(c) = check_hint(&h) {
            super::timing::mark("phone from hint");
            return Ok(Some(c));
        }
        tracing::debug!(trusted = h.trusted, "phone hint not usable; searching");
    }
    let mut tried: Vec<HSTRING> = Vec::new();
    let mut paired = candidates(&BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)?)?;
    probe_order(&mut paired);
    for c in paired {
        if probe(&c) {
            super::timing::mark("phone from paired devices");
            tracing::debug!(name = %c.name, "found bonded iPhone via ANCS-service probe");
            return Ok(Some(c));
        }
        tried.push(c.id);
    }
    super::timing::mark("paired devices probed");
    let mut all = enumerate_ble_devices()?;
    all.retain(|c| !tried.contains(&c.id));
    probe_order(&mut all);
    for c in all {
        if probe(&c) {
            super::timing::mark("phone from all LE devices");
            tracing::debug!(name = %c.name, "found bonded iPhone via ANCS-service probe");
            return Ok(Some(c));
        }
    }
    super::timing::mark("no phone found");
    Ok(None)
}

// ---- the bonded phone's device id, so the next start opens it with no search ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    pub id: String,
    /// Set this process by setup's bond (or an explicit option): used as is.
    pub trusted: bool,
}

static HINT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn hint_tx() -> &'static tokio::sync::watch::Sender<u64> {
    static TX: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> = std::sync::OnceLock::new();
    TX.get_or_init(|| tokio::sync::watch::channel(0).0)
}

fn hint_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(base).join("Tetherly").join("ancs-phone.txt"))
}

/// A device id read back from the file: a BLE device id or nothing.
fn parse_hint(text: &str) -> Option<String> {
    let id = text.trim();
    (id.starts_with("BluetoothLE#") && id.len() < 256 && !id.contains(['\r', '\n'])).then(|| id.to_string())
}

fn write_hint_file(id: Option<&str>) {
    let Some(path) = hint_file() else { return };
    match id {
        Some(id) => {
            if std::fs::read_to_string(&path).ok().as_deref().and_then(parse_hint).as_deref() == Some(id) {
                return;
            }
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, id);
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The phone setup just bonded (`BluetoothLE#BluetoothLE<pc>-<phone>`): a running or next
/// notifications start opens it directly. Wakes a run waiting in its pairing loop.
pub fn set_bonded_phone(id: &str) {
    let Some(id) = parse_hint(id) else { return };
    *HINT.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
    write_hint_file(Some(&id));
    hint_tx().send_modify(|n| *n += 1);
}

/// ANCS subscribed on this device: the next app start opens it directly.
pub fn remember(id: &HSTRING) {
    write_hint_file(Some(&id.to_string_lossy()));
}

/// The bond is gone.
pub fn forget_hint() {
    *HINT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    write_hint_file(None);
    hint_tx().send_modify(|n| *n += 1);
}

/// Setup's bond this process, else the device ANCS last ran on.
pub fn hint() -> Option<Hint> {
    if let Some(id) = HINT.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(Hint { id, trusted: true });
    }
    let id = std::fs::read_to_string(hint_file()?).ok().as_deref().and_then(parse_hint)?;
    Some(Hint { id, trusted: false })
}

/// Changes when setup bonds a phone (or the bond is forgotten).
pub fn hint_changes() -> tokio::sync::watch::Receiver<u64> {
    hint_tx().subscribe()
}

/// A trusted hint only has to open; a remembered one must still be paired or list ANCS in
/// Windows' cache (no air traffic either way).
fn check_hint(h: &Hint) -> Option<Candidate> {
    let id = HSTRING::from(h.id.as_str());
    let dev = open_device(&id)
        .inspect_err(|e| tracing::debug!("hinted phone did not open: {e}"))
        .ok()?;
    let is_paired = devices::le_paired(&dev) == Some(true);
    if !h.trusted && !is_paired && !has_ancs(&dev, Some(BluetoothCacheMode::Cached)) {
        return None;
    }
    Some(Candidate {
        id,
        name: dev.Name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        is_paired,
        connected: devices::le_connected(&dev),
    })
}

pub fn open_device(id: &HSTRING) -> AppResult<BluetoothLEDevice> {
    Ok(devices::open_le(id)?)
}

#[derive(Debug)]
pub enum PairOutcome {
    Paired,
    AlreadyPaired,
    Declined,
    Failed(String),
}

/// Given the 6-digit code, return true to accept. Runs on a WinRT thread-pool thread.
pub type ConfirmFn = Box<dyn Fn(&str) -> bool + Send + Sync>;

pub fn pair_with_confirmation(id: &HSTRING, confirm: ConfirmFn) -> AppResult<PairOutcome> {
    // only setup's run makes pairings
    crate::gate::check().map_err(AppError::Bluetooth)?;
    crate::bond::may_pair().map_err(AppError::Bluetooth)?;
    let info = DeviceInformation::CreateFromIdAsync(id)?.join()?;
    let custom = info.Pairing()?.Custom()?;

    let confirm = std::sync::Arc::new(confirm);
    let handler_confirm = confirm.clone();
    let handler = TypedEventHandler::<
        DeviceInformationCustomPairing,
        DevicePairingRequestedEventArgs,
    >::new(move |_sender, args: Ref<DevicePairingRequestedEventArgs>| {
        let args = match args.ok() {
            Ok(a) => a,
            Err(e) => return Err(e),
        };
        let kind = args.PairingKind()?;
        if kind == DevicePairingKinds::ConfirmPinMatch {
            // deferral: the y/n prompt blocks, the handler is expected to return quickly
            let deferral = args.GetDeferral()?;
            let pin = args.Pin()?.to_string_lossy();
            if handler_confirm(&pin) {
                args.Accept()?;
            }
            // completing without Accept() is a rejection
            deferral.Complete()?;
        } else if kind == DevicePairingKinds::ConfirmOnly {
            args.Accept()?;
        } else {
            tracing::warn!(?kind, "unexpected pairing kind");
        }
        Ok(())
    });

    let token = custom.PairingRequested(&handler)?;

    let kinds = DevicePairingKinds::ConfirmPinMatch | DevicePairingKinds::ConfirmOnly;
    let op =
        custom.PairWithProtectionLevelAsync(kinds, DevicePairingProtectionLevel::Encryption)?;
    let result = op.join();

    let _ = custom.RemovePairingRequested(token);

    let result = result?;
    let status = result.Status()?;
    Ok(match status {
        DevicePairingResultStatus::Paired => PairOutcome::Paired,
        DevicePairingResultStatus::AlreadyPaired => PairOutcome::AlreadyPaired,
        DevicePairingResultStatus::PairingCanceled
        | DevicePairingResultStatus::RejectedByHandler => PairOutcome::Declined,
        other => PairOutcome::Failed(format!("{other:?}")),
    })
}

pub fn unpair(id: &HSTRING) -> AppResult<()> {
    match devices::unpair(id, true)? {
        DeviceUnpairingResultStatus::Unpaired | DeviceUnpairingResultStatus::AlreadyUnpaired => {
            Ok(())
        }
        other => Err(AppError::Bluetooth(format!("unpair failed: {other:?}"))),
    }
}

pub fn unpair_all_bonded() -> AppResult<usize> {
    let mut count = 0;
    for c in enumerate_ble_devices()? {
        if c.is_paired {
            unpair(&c.id)?;
            count += 1;
        }
    }
    forget_hint();
    Ok(count)
}

/// Security/authentication failures get recovery steps instead of a retry.
pub fn is_security_error_msg(err: &AppError) -> bool {
    let s = format!("{err}").to_lowercase();
    s.contains("security error")
        || s.contains("access denied")
        || s.contains("insufficient authentication")
        || s.contains("insufficient encryption")
}

pub fn security_recovery_text() -> &'static str {
    "The bond looks stale or notification sharing was declined.\n\
     Recovery:\n\
       1. On the iPhone: Settings > Bluetooth > (i) next to \"ancs-bridge\" > Forget This Device.\n\
       2. Run:  ancs-bridge --unpair\n\
       3. Launch ancs-bridge again and pair when prompted, allowing notification sharing."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(name: &str, is_paired: bool, connected: bool) -> Candidate {
        Candidate { id: HSTRING::from(name), name: name.into(), is_paired, connected }
    }

    #[test]
    fn connected_then_paired_first() {
        let mut v = vec![cand("away", false, false), cand("paired-away", true, false), cand("near", false, true), cand("phone", true, true)];
        probe_order(&mut v);
        let names: Vec<_> = v.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["phone", "near", "paired-away", "away"]);
    }

    #[test]
    fn hint_file_parses_only_device_ids() {
        let id = "BluetoothLE#BluetoothLE84:00:00:00:00:03-5f:00:00:00:00:0a";
        assert_eq!(parse_hint(&format!("{id}\r\n")).as_deref(), Some(id));
        assert_eq!(parse_hint(""), None);
        assert_eq!(parse_hint("garbage"), None);
        assert_eq!(parse_hint(&format!("{id}\nmore")), None);
    }
}
