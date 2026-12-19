//! Pairing and unpairing via `DeviceInformationCustomPairing`. Each ceremony prompt goes to a
//! caller closure, which runs on a WinRT threadpool thread during `PairAsync`.

use crate::a2dp::engine::error::{Error, Result};
use crate::a2dp::engine::winrt::Ctx;
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationCustomPairing, DevicePairingKinds,
    DevicePairingRequestedEventArgs, DevicePairingResultStatus, DeviceUnpairingResultStatus,
};
use windows::Foundation::TypedEventHandler;
use windows_core::{Ref, HSTRING};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    ConfirmOnly,
    /// Confirm that a displayed PIN matches on both sides.
    ConfirmPinMatch,
    /// Enter a PIN shown on the remote device.
    ProvidePin,
    /// The OS displays a PIN we generated.
    DisplayPin,
    /// Unsupported; rejected.
    Other,
}

#[derive(Clone, Debug)]
pub struct PairingPrompt {
    pub kind: PromptKind,
    pub device_name: String,
    /// PIN to confirm/display, if the ceremony provides one.
    pub pin: Option<String>,
}

#[derive(Clone, Debug)]
pub enum PairingDecision {
    Accept,
    AcceptWithPin(String),
    Reject,
}

fn map_kind(k: DevicePairingKinds) -> PromptKind {
    match k.0 {
        x if x == DevicePairingKinds::ConfirmOnly.0 => PromptKind::ConfirmOnly,
        x if x == DevicePairingKinds::ConfirmPinMatch.0 => PromptKind::ConfirmPinMatch,
        x if x == DevicePairingKinds::ProvidePin.0 => PromptKind::ProvidePin,
        x if x == DevicePairingKinds::DisplayPin.0 => PromptKind::DisplayPin,
        _ => PromptKind::Other,
    }
}

fn supported_kinds() -> DevicePairingKinds {
    DevicePairingKinds(
        DevicePairingKinds::ConfirmOnly.0
            | DevicePairingKinds::ConfirmPinMatch.0
            | DevicePairingKinds::ProvidePin.0
            | DevicePairingKinds::DisplayPin.0,
    )
}

pub fn pairing_status_name(s: DevicePairingResultStatus) -> String {
    let name = match s.0 {
        0 => "Paired",
        1 => "NotReadyToPair",
        2 => "NotPaired",
        3 => "AlreadyPaired",
        4 => "ConnectionRejected",
        5 => "TooManyConnections",
        6 => "HardwareFailure",
        7 => "AuthenticationTimeout",
        8 => "AuthenticationNotAllowed",
        9 => "AuthenticationFailure",
        10 => "NoSupportedProfiles",
        11 => "ProtectionLevelCouldNotBeMet",
        12 => "AccessDenied",
        13 => "InvalidCeremonyData",
        14 => "PairingCanceled",
        15 => "OperationAlreadyInProgress",
        16 => "RequiredHandlerNotRegistered",
        17 => "RejectedByHandler",
        18 => "RemoteDeviceHasAssociation",
        19 => "Failed",
        _ => "Unknown",
    };
    name.to_string()
}

fn unpair_status_name(s: DeviceUnpairingResultStatus) -> String {
    let name = match s.0 {
        0 => "Unpaired",
        1 => "AlreadyUnpaired",
        2 => "OperationAlreadyInProgress",
        3 => "AccessDenied",
        4 => "Failed",
        _ => "Unknown",
    };
    name.to_string()
}

/// `Ok` on `Paired` or `AlreadyPaired`, else [`Error::PairingFailed`].
pub fn pair_device<F>(di: &DeviceInformation, decide: F) -> Result<()>
where
    F: Fn(PairingPrompt) -> PairingDecision + Send + 'static,
{
    // pairing happens once, in setup; never from the speaker
    if crate::bond::may_pair().is_err() {
        return Err(Error::PairingFailed("pairing only happens in setup".into()));
    }
    let custom = di
        .Pairing()
        .ctx("DeviceInformation::Pairing")?
        .Custom()
        .ctx("DeviceInformationPairing::Custom")?;
    let name = di.Name().map(|h| h.to_string()).unwrap_or_default();
    // this pairing's own handler answers, not the auth guard
    let _aside = crate::authguard::step_aside();

    let handler = TypedEventHandler::<
        DeviceInformationCustomPairing,
        DevicePairingRequestedEventArgs,
    >::new(move |_sender, args: Ref<DevicePairingRequestedEventArgs>| {
        if let Some(args) = args.as_ref() {
            let kind = args
                .PairingKind()
                .unwrap_or(DevicePairingKinds::ConfirmOnly);
            let pin = args
                .Pin()
                .ok()
                .map(|h| h.to_string())
                .filter(|s| !s.is_empty());
            let prompt = PairingPrompt {
                kind: map_kind(kind),
                device_name: name.clone(),
                pin,
            };
            match decide(prompt) {
                PairingDecision::Accept => {
                    let _ = args.Accept();
                }
                PairingDecision::AcceptWithPin(p) => {
                    let _ = args.AcceptWithPin(&HSTRING::from(p));
                }
                PairingDecision::Reject => { /* leave unaccepted -> rejected */ }
            }
        }
        Ok(())
    });

    custom
        .PairingRequested(&handler)
        .ctx("DeviceInformationCustomPairing::PairingRequested")?;

    let result = custom
        .PairAsync(supported_kinds())
        .and_then(|op| op.join())
        .ctx("DeviceInformationCustomPairing::PairAsync")?;
    let status = result.Status().ctx("DevicePairingResult::Status")?;
    match status.0 {
        x if x == DevicePairingResultStatus::Paired.0
            || x == DevicePairingResultStatus::AlreadyPaired.0 =>
        {
            Ok(())
        }
        _ => Err(Error::PairingFailed(pairing_status_name(status))),
    }
}

pub fn unpair_device(di: &DeviceInformation) -> Result<()> {
    let status =
        crate::devices::unpair_info(di, false).ctx("DeviceInformationPairing::UnpairAsync")?;
    match status.0 {
        x if x == DeviceUnpairingResultStatus::Unpaired.0
            || x == DeviceUnpairingResultStatus::AlreadyUnpaired.0 =>
        {
            Ok(())
        }
        _ => Err(Error::PairingFailed(unpair_status_name(status))),
    }
}
