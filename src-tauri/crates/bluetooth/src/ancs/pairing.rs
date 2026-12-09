//! Find the bonded iPhone, run the numeric-comparison pairing ceremony, unpair,
//! and recognise security errors.

use super::error::{AppError, AppResult};
use crate::devices;
use windows::core::{Ref, GUID, HSTRING};
use windows::Devices::Bluetooth::BluetoothLEDevice;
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
}

pub fn enumerate_ble_devices() -> AppResult<Vec<Candidate>> {
    let mut out = Vec::new();
    for info in devices::find_le()? {
        let id = info.Id()?;
        let name = info.Name()?.to_string_lossy();
        let is_paired = info.Pairing().and_then(|p| p.IsPaired()).unwrap_or(false);
        out.push(Candidate {
            id,
            name,
            is_paired,
        });
    }
    Ok(out)
}

/// The first BLE device whose ANCS service resolves. Not gated on `IsPaired`:
/// the phone's BLE record sits at an RPA and reads unpaired even when bonded.
pub fn find_bonded() -> AppResult<Option<Candidate>> {
    let ancs = GUID::from_u128(super::ancs_ids::uuid::ANCS_SERVICE);
    for c in enumerate_ble_devices()? {
        let dev = match open_device(&c.id) {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(name = %c.name, "open device failed while probing for ANCS: {e}");
                continue;
            }
        };
        match dev
            .GetGattServicesForUuidAsync(ancs)
            .and_then(|op| op.join())
        {
            Ok(result) => {
                let ok = result.Status() == Ok(GattCommunicationStatus::Success)
                    && result.Services().and_then(|s| s.Size()).unwrap_or(0) > 0;
                if ok {
                    tracing::debug!(name = %c.name, "found bonded iPhone via ANCS-service probe");
                    return Ok(Some(c));
                }
            }
            Err(e) => tracing::debug!(name = %c.name, "ANCS probe error: {e}"),
        }
    }
    Ok(None)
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
