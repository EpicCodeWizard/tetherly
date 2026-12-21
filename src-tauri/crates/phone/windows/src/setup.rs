//! Phone calls setup: the in-box
//! Windows Hands-Free driver (`BthHFEnum`) holds the iPhone's Hands-Free channel, so phone calls'
//! RFCOMM-AT engine cannot open it. Freeing the channel disables that device (Device Manager's
//! disable, kept across restarts); restoring enables it again. Needs the phone paired with
//! Windows first: the device only exists after pairing. Only the paired iPhone's devices (by
//! address) are ever changed; other Apple devices such as AirPods are left alone.
//!
//! The same setup turns Windows' in-box A2DP sink for the iPhone off (`crate::sink`): with it and
//! the Hands-Free device disabled, Windows cannot take the phone's audio or calls whether Tetherly
//! runs or not. Both are device disables, so they hold when Tetherly is killed; nothing undoes
//! them at exit.

use tetherly_windows::setup::pnp;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};

pub const HF_SERVICE: &str = "BthHFEnum";

pub const FREE_CHANNEL: Step = Step {
    id: "free-channel",
    title: "Free the iPhone's Hands-Free channel from the in-box Windows driver",
    admin: true,
};
pub const RESTORE_CHANNEL: Step = Step {
    id: "restore-channel",
    title: "Give the Hands-Free channel back to Windows",
    admin: true,
};

/// Service BthHFEnum on the paired iPhone's address ([`crate::sink::phone_addresses`]).
pub fn is_iphone_hands_free(d: &pnp::Device, phone: &[u64]) -> bool {
    d.service.eq_ignore_ascii_case(HF_SERVICE) && crate::sink::is_phone(d, phone)
}

/// The paired iPhone's Hands-Free devices; `present_only` as free (true) and restore (false) used.
pub fn hands_free_devices(present_only: bool) -> Result<Vec<pnp::Device>, String> {
    let phone = crate::sink::phone_addresses();
    if phone.is_empty() {
        return Ok(Vec::new());
    }
    Ok(pnp::devices(None, present_only)?
        .into_iter()
        .filter(|d| is_iphone_hands_free(d, &phone))
        .collect())
}

/// Read-only: free when no present iPhone Hands-Free device is enabled.
pub fn check_channel_free() -> (bool, String) {
    match hands_free_devices(true) {
        Err(e) => (false, e),
        Ok(v) => {
            let held: Vec<_> = v.iter().filter(|d| !d.disabled).collect();
            if held.is_empty() {
                (true, if v.is_empty() {
                    "no iPhone Hands-Free device (not paired, or already free)".into()
                } else {
                    "the in-box Hands-Free driver is disabled for the iPhone".into()
                })
            } else {
                (false, format!("held by {}", held.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")))
            }
        }
    }
}

pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    let (ok, d) = check_channel_free();
    r.push("hands-free-channel", "Hands-Free channel free for phone calls", ok, true, d);
    let (ok, d) = crate::sink::check_sink_off();
    r.push("a2dp-sink-off", "Windows cannot take the iPhone's audio", ok, true, d);
    r
}

/// Windows' audio profiles are off for the iPhone: Hands-Free and the A2DP sink.
pub fn check_protected() -> (bool, String) {
    let (hf, hf_d) = check_channel_free();
    let (a2dp, a2dp_d) = crate::sink::check_sink_off();
    (hf && a2dp, format!("{hf_d}; {a2dp_d}"))
}

pub fn needs_admin() -> bool {
    !check_channel_free().0 || crate::sink::needs_admin()
}

/// Disables every present, enabled iPhone Hands-Free device. Admin.
pub fn free_hands_free_channel(_o: &Opts, log: &Log) -> Outcome {
    let devs = match hands_free_devices(true) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(e),
    };
    if devs.is_empty() {
        return Outcome::AlreadyDone("no iPhone Hands-Free (BthHFEnum) device found; the channel may already be free".into());
    }
    let todo: Vec<_> = devs.iter().filter(|d| !d.disabled).collect();
    if todo.is_empty() {
        return Outcome::AlreadyDone("already free".into());
    }
    for d in todo {
        log.line(format!("disabling: {}  [{}]", d.name, d.instance_id));
        if let Err(e) = pnp::disable(&d.instance_id) {
            return Outcome::Failed(format!("cannot disable {}: {e}", d.name));
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    if let Ok(v) = hands_free_devices(true) {
        for d in v {
            log.line(format!("{}  {}", if d.disabled { "disabled" } else { "enabled" }, d.name));
        }
    }
    Outcome::Done("channel freed; start Phone calls to connect".into())
}

/// Enables every iPhone Hands-Free device, present or not. Admin.
pub fn restore_hands_free_channel(_o: &Opts, log: &Log) -> Outcome {
    let devs = match hands_free_devices(false) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(e),
    };
    let todo: Vec<_> = devs.iter().filter(|d| d.disabled).collect();
    if todo.is_empty() {
        return Outcome::AlreadyDone("the in-box Hands-Free driver is already enabled".into());
    }
    for d in todo {
        log.line(format!("enabling: {}", d.name));
        if let Err(e) = pnp::enable(&d.instance_id) {
            return Outcome::Failed(format!("cannot enable {}: {e}", d.name));
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    Outcome::Done("in-box Hands-Free restored".into())
}

/// Every step runs; the first failure is the result.
fn all(steps: Vec<Outcome>) -> Result<(), String> {
    match steps.into_iter().find(Outcome::failed) {
        Some(r) => Err(r.message().into()),
        None => Ok(()),
    }
}

pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    use crate::sink;
    all(vec![
        log.step(&FREE_CHANNEL, || free_hands_free_channel(o, log)),
        log.step(&sink::DISABLE_SINK, || sink::disable_sink(o, log)),
    ])
}

pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    use crate::sink;
    all(vec![
        log.step(&RESTORE_CHANNEL, || restore_hands_free_channel(o, log)),
        log.step(&sink::RESTORE_SINK, || sink::restore_sink(o, log)),
    ])
}

/// The dev-mode identity package `msix\AppxManifest.xml` (`hfpcli.builtin`), which gives the
/// built-in backend package identity and the `phoneCall` capability. Not part of [`install`]: it
/// needs Developer Mode and is for development builds only.
#[cfg(feature = "builtin")]
pub mod identity {
    use tetherly_windows::setup::{Log, Opts, Outcome, Step};
    use windows::Foundation::Uri;
    use windows::Management::Deployment::{PackageManager, RegisterPackageOptions};
    use windows::core::HSTRING;

    pub const NAME: &str = "hfpcli.builtin";
    pub const PUBLISHER: &str = "CN=hfpcli-dev";

    pub const REGISTER: Step = Step {
        id: "identity-package",
        title: "Register the phone calls identity package (development builds)",
        admin: false,
    };

    pub fn manifest() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"msix\AppxManifest.xml")
    }

    /// Full names of the registered package for this user.
    pub fn registered() -> Vec<String> {
        let f = || -> windows::core::Result<Vec<String>> {
            let pm = PackageManager::new()?;
            let it = pm.FindPackagesByUserSecurityIdNamePublisher(&HSTRING::new(), &HSTRING::from(NAME), &HSTRING::from(PUBLISHER))?;
            let mut out = Vec::new();
            let cur = it.First()?;
            while cur.HasCurrent()? {
                out.push(cur.Current()?.Id()?.FullName()?.to_string());
                cur.MoveNext()?;
            }
            Ok(out)
        };
        f().unwrap_or_default()
    }

    /// `Add-AppxPackage -Register msix\AppxManifest.xml` through PackageManager (developer mode).
    pub fn register_identity_package(_o: &Opts, _log: &Log) -> Outcome {
        if !registered().is_empty() {
            return Outcome::AlreadyDone(format!("{NAME} is registered"));
        }
        let m = manifest();
        if !m.exists() {
            return Outcome::Failed(format!("{} is missing", m.display()));
        }
        let r = (|| -> windows::core::Result<(i32, String)> {
            let uri = Uri::CreateUri(&HSTRING::from(format!("file:///{}", m.display().to_string().replace('\\', "/"))))?;
            let opts = RegisterPackageOptions::new()?;
            opts.SetDeveloperMode(true)?;
            let res = PackageManager::new()?.RegisterPackageByUriAsync(&uri, &opts)?.join()?;
            Ok((res.ExtendedErrorCode()?.0, res.ErrorText()?.to_string()))
        })();
        match r {
            Ok((0, _)) => Outcome::Done(format!("{NAME} registered")),
            Ok((c, t)) => Outcome::Failed(format!("registering {NAME} failed (0x{c:08X}): {t}")),
            Err(e) => Outcome::Failed(format!("registering {NAME} failed: {e}")),
        }
    }

    pub fn unregister_identity_package(_o: &Opts, _log: &Log) -> Outcome {
        let names = registered();
        if names.is_empty() {
            return Outcome::AlreadyDone(format!("{NAME} is not registered"));
        }
        for n in names {
            let r = PackageManager::new().and_then(|pm| pm.RemovePackageAsync(&HSTRING::from(n.as_str()))?.join());
            if let Err(e) = r {
                return Outcome::Failed(format!("removing {n} failed: {e}"));
            }
        }
        Outcome::Done(format!("{NAME} removed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_the_script() {
        let d = |svc: &str, name: &str, addr: &str| pnp::Device {
            service: svc.into(),
            name: name.into(),
            instance_id: format!(r"BTHENUM\{{0000111F-0000-1000-8000-00805F9B34FB}}_VID&0001004C_PID&2013\7&1515969E&0&{addr}_C00000000"),
            ..Default::default()
        };
        let phone = &[0xF87D76AE406B];
        assert!(is_iphone_hands_free(&d("BthHFEnum", "Sam's iPhone Hands-Free AG", "F87D76AE406B"), phone));
        assert!(is_iphone_hands_free(&d("bthhfenum", "Sam's phone", "F87D76AE406B"), phone));
        assert!(!is_iphone_hands_free(&d("BthHFEnum", "AirPods Hands-Free", "40DA5CCDD311"), phone));
        assert!(!is_iphone_hands_free(&d("BthHFEnum", "iPhone Hands-Free AG", "F87D76AE406C"), phone));
        assert!(!is_iphone_hands_free(&d("BthA2dp", "iPhone", "F87D76AE406B"), phone));
    }

    #[test]
    fn check_is_read_only() {
        assert_eq!(check().items.len(), 2);
    }
}
