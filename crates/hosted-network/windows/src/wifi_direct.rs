//! The Wi-Fi Direct legacy AP: `WiFiDirectAdvertisementPublisher` as an autonomous group owner
//! with legacy settings on, which any phone sees as an ordinary WPA2 network. No band control.
//! Unpackaged, no elevation. The advertisement lasts as long as the publisher object.

use std::sync::mpsc::Sender;
use std::time::Duration;

use windows::Devices::WiFiDirect::{
    WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatus,
    WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Connectivity::{ConnectionProfile, NetworkInformation};
use windows::Networking::NetworkOperators::{NetworkOperatorTetheringManager, TetheringOperationalState};
use windows::Security::Credentials::PasswordCredential;
use windows::core::{HSTRING, Result};

use crate::Log;

/// Constructive Wi-Fi Direct probe: the type exists on every Windows 10 build, so build a
/// publisher and read its legacy settings, which is what actually fails on machines without one.
pub fn available(log: &Log) -> bool {
    let probe = || -> Result<()> {
        let publisher = WiFiDirectAdvertisementPublisher::new()?;
        publisher.Advertisement()?.LegacySettings()?;
        Ok(())
    };
    match probe() {
        Ok(()) => true,
        Err(e) => {
            log(&format!("[hosted-network] Wi-Fi Direct unavailable: {e}"));
            false
        }
    }
}

/// Any connection profile reaches the tethering manager: `CreateFromConnectionProfile` succeeds
/// on an Ethernet or a saved-but-not-connected Wi-Fi profile, and a hosted network may have no
/// internet at all.
fn any_connection_profile() -> Option<ConnectionProfile> {
    if let Ok(profile) = NetworkInformation::GetInternetConnectionProfile() {
        return Some(profile);
    }
    let profiles = NetworkInformation::GetConnectionProfiles().ok()?;
    profiles.into_iter().next()
}

/// Read only: Tetherly never reconfigures the Mobile Hotspot, it only steps aside for it.
fn tethering_manager() -> Option<NetworkOperatorTetheringManager> {
    let profile = any_connection_profile()?;
    NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile).ok()
}

/// Whether the user's Mobile Hotspot is on. It and Wi-Fi Direct cannot run at once, and the
/// Mobile Hotspot wins. A missing tethering manager (no internet, no profile) must not block this
/// tier: it needs no profile.
pub fn user_hotspot_on() -> bool {
    let Some(manager) = tethering_manager() else {
        return false;
    };
    // a hotspot being switched can read in transition for a moment: only one that is really on
    // blocks this tier
    let mut state = manager.TetheringOperationalState();
    for _ in 0..10 {
        if state.as_ref().is_ok_and(|s| *s != TetheringOperationalState::InTransition) {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        state = manager.TetheringOperationalState();
    }
    state.is_ok_and(|s| s == TetheringOperationalState::On)
}

/// Starts the publisher; `success_tx` gets `true` on Started and `false` on Aborted or Stopped.
pub fn start(name: &str, password: &str, success_tx: Sender<bool>, log: Log) -> Result<WiFiDirectAdvertisementPublisher> {
    let publisher = WiFiDirectAdvertisementPublisher::new()?;

    let ssid = HSTRING::from(name);
    let password_credential = PasswordCredential::new()?;
    password_credential.SetPassword(&HSTRING::from(password))?;

    let callback = TypedEventHandler::<WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatusChangedEventArgs>::new(
        move |_sender, args| {
            if let Some(args) = args.as_ref() {
                match args.Status()? {
                    WiFiDirectAdvertisementPublisherStatus::Started => {
                        let _ = success_tx.send(true);
                    }
                    WiFiDirectAdvertisementPublisherStatus::Aborted | WiFiDirectAdvertisementPublisherStatus::Stopped => {
                        let _ = success_tx.send(false);
                    }
                    other => log(&format!("[hosted-network] Wi-Fi Direct publisher status: {other:?}")),
                }
            }
            Ok(())
        },
    );
    publisher.StatusChanged(&callback)?;

    let advertisement = publisher.Advertisement()?;
    advertisement.SetIsAutonomousGroupOwnerEnabled(true)?;

    let legacy_settings = advertisement.LegacySettings()?;
    legacy_settings.SetIsEnabled(true)?;
    legacy_settings.SetSsid(&ssid)?;
    legacy_settings.SetPassphrase(&password_credential)?;

    publisher.Start()?;
    Ok(publisher)
}

pub fn stop(publisher: &WiFiDirectAdvertisementPublisher) {
    if let Ok(status) = publisher.Status()
        && status == WiFiDirectAdvertisementPublisherStatus::Started
    {
        let _ = publisher.Stop();
    }
}

pub fn started(publisher: &WiFiDirectAdvertisementPublisher) -> bool {
    publisher.Status().is_ok_and(|s| s == WiFiDirectAdvertisementPublisherStatus::Started)
}
