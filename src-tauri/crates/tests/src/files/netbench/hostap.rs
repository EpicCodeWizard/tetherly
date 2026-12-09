//! Hosting a network the phone can join: a Wi-Fi Direct legacy AP (SSID and password
//! from this PC) or the Windows Mobile hotspot with its current name and password.

use windows_mic as windows;

use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::Duration;

use windows::Devices::WiFiDirect::{
    WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatus,
    WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Connectivity::NetworkInformation;
use windows::Networking::NetworkOperators::{
    NetworkOperatorTetheringManager, TetheringOperationStatus, TetheringOperationalState,
};
use windows::Security::Credentials::PasswordCredential;
use windows::core::HSTRING;

struct HostAp {
    publisher: Option<WiFiDirectAdvertisementPublisher>,
    ssid: Option<String>,
    pass: Option<String>,
}

static HOST_AP: Mutex<HostAp> = Mutex::new(HostAp { publisher: None, ssid: None, pass: None });
static HOTSPOT_STARTED_BY_US: Mutex<bool> = Mutex::new(false);

pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}

/// Chosen before it starts, so the phone can be told them over a link the switch drops.
pub fn prepare() -> (String, String) {
    let mut g = HOST_AP.lock().unwrap();
    let ssid = g
        .ssid
        .get_or_insert_with(|| format!("Tether-{}", machine_name().chars().filter(|c| c.is_alphanumeric()).take(12).collect::<String>()))
        .clone();
    let pass = g
        .pass
        .get_or_insert_with(|| {
            let mut b = [0u8; 5];
            let _ = getrandom::fill(&mut b);
            b.iter().map(|x| format!("{x:02x}")).collect()
        })
        .clone();
    (ssid, pass)
}

fn publisher_started() -> bool {
    HOST_AP
        .lock()
        .unwrap()
        .publisher
        .as_ref()
        .and_then(|p| p.Status().ok())
        .is_some_and(|s| s == WiFiDirectAdvertisementPublisherStatus::Started)
}

/// Ok((ssid, password)).
pub fn start_host_ap() -> Result<(String, String), String> {
    let (ssid, pass) = prepare();
    if publisher_started() {
        return Ok((ssid, pass));
    }
    let r = (|| -> windows::core::Result<std::sync::mpsc::Receiver<String>> {
        let p = WiFiDirectAdvertisementPublisher::new()?;
        let ad = p.Advertisement()?;
        ad.SetIsAutonomousGroupOwnerEnabled(true)?;
        let legacy = ad.LegacySettings()?;
        legacy.SetIsEnabled(true)?;
        legacy.SetSsid(&HSTRING::from(ssid.as_str()))?;
        let cred = PasswordCredential::new()?;
        cred.SetPassword(&HSTRING::from(pass.as_str()))?;
        legacy.SetPassphrase(&cred)?;
        let (tx, rx) = channel::<String>();
        p.StatusChanged(&TypedEventHandler::<
            WiFiDirectAdvertisementPublisher,
            WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
        >::new(move |_, args| {
            if let Some(a) = args.as_ref() {
                match a.Status()? {
                    WiFiDirectAdvertisementPublisherStatus::Started => {
                        let _ = tx.send(String::new());
                    }
                    WiFiDirectAdvertisementPublisherStatus::Aborted => {
                        let _ = tx.send(format!("Wi-Fi Direct stopped: {:?}", a.Error()?));
                    }
                    _ => {}
                }
            }
            Ok(())
        }))?;
        p.Start()?;
        HOST_AP.lock().unwrap().publisher = Some(p);
        Ok(rx)
    })();
    let why = match r {
        Ok(rx) => rx
            .recv_timeout(Duration::from_secs(8))
            .unwrap_or_else(|_| "Wi-Fi Direct did not start (is Wi-Fi on, and does this adapter support it?)".into()),
        Err(e) => e.message().to_string(),
    };
    if why.is_empty() {
        Ok((ssid, pass))
    } else {
        stop_host_ap();
        Err(why)
    }
}

pub fn stop_host_ap() {
    if let Some(p) = HOST_AP.lock().unwrap().publisher.take() {
        let _ = p.Stop();
    }
}

fn tethering_manager() -> Result<NetworkOperatorTetheringManager, String> {
    let profile = NetworkInformation::GetInternetConnectionProfile()
        .map_err(|_| "the PC has no internet connection to share (Mobile hotspot needs one)".to_string())?;
    NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile).map_err(|e| e.message().to_string())
}

/// Keeps Windows' current name and password.
pub fn start_mobile_hotspot() -> Result<(String, String), String> {
    let mgr = tethering_manager()?;
    let r = (|| -> windows::core::Result<Result<(String, String), String>> {
        let cfg = mgr.GetCurrentAccessPointConfiguration()?;
        if mgr.TetheringOperationalState()? != TetheringOperationalState::On {
            let res = mgr.StartTetheringAsync()?.join()?;
            let st = res.Status()?;
            if st != TetheringOperationStatus::Success {
                let more = res.AdditionalErrorMessage().unwrap_or_default();
                return Ok(Err(format!("Windows could not start it ({st:?} {more})").trim().to_string()));
            }
            *HOTSPOT_STARTED_BY_US.lock().unwrap() = true;
        }
        Ok(Ok((cfg.Ssid()?.to_string(), cfg.Passphrase()?.to_string())))
    })();
    r.map_err(|e| e.message().to_string())?
}

/// Only if this process started it, unless `even_if_user_started` (a switch to the Wi-Fi Direct AP).
pub fn stop_mobile_hotspot(even_if_user_started: bool) {
    let mut by_us = HOTSPOT_STARTED_BY_US.lock().unwrap();
    if *by_us || even_if_user_started {
        if let Ok(mgr) = tethering_manager() {
            if mgr.TetheringOperationalState().ok() == Some(TetheringOperationalState::On) {
                if let Ok(op) = mgr.StopTetheringAsync() {
                    let _ = op.join();
                }
            }
        }
    }
    *by_us = false;
}

#[cfg(test)]
mod tests {
    #[test]
    fn prepared_names_are_stable() {
        let (s1, p1) = super::prepare();
        let (s2, p2) = super::prepare();
        assert_eq!((s1.clone(), p1.clone()), (s2, p2));
        assert!(s1.starts_with("Tether-") && s1.len() <= 19);
        assert_eq!(p1.len(), 10);
    }
}
