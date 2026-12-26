//! Windows' in-box A2DP sink for the iPhone (`BthA2dp`, the "iPhone A2DP SNK" device). While it
//! is enabled, the phone's audio can end up on this PC whether Tetherly runs or not. The PC
//! plays the phone's audio only in the Screen window's audio-only case
//! (`speakerpolicy`), so the device stays disabled (Device Manager's disable, kept across
//! restarts and across a killed Tetherly) and is enabled only while the `bluetooth-speaker` row
//! runs ([`SinkHold`]).
//!
//! Enabling and disabling a device needs administrator rights: Set up (elevated) disables it, and
//! [`SinkHold`] runs `tetherly.exe --tool phone-calls a2dp-sink on|off` elevated: through the
//! app's session helper with no prompt, else one prompt each way. Nothing turns the sink back
//! on at exit: a row that was killed leaves it on until the next
//! start, whose setup check disables it again.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tetherly_windows::setup::pnp;
use tetherly_windows::setup::{Log, Opts, Outcome, Step};

pub const A2DP_SERVICE: &str = "BthA2dp";

pub const DISABLE_SINK: Step = Step {
    id: "a2dp-sink-off",
    title: "Keep Windows from taking the iPhone's audio (in-box A2DP sink off)",
    admin: true,
};
pub const ENABLE_SINK: Step = Step {
    id: "a2dp-sink-on",
    title: "Turn the A2DP sink on for the Screen window's audio-only mode",
    admin: true,
};
pub const RESTORE_SINK: Step = Step {
    id: "a2dp-sink-restore",
    title: "Give the A2DP sink back to Windows",
    admin: true,
};

/// Tells Tetherly which phone is its own: the classic addresses `identity.json` holds. Set in the
/// app and in every `--tool` process before a setup step runs.
static PHONE: Mutex<Option<fn() -> Vec<u64>>> = Mutex::new(None);

pub fn set_phone_addresses(f: fn() -> Vec<u64>) {
    *PHONE.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// The paired iPhone's classic addresses: the one `identity.json` knows, else the paired record
/// phone calls and contacts connect to. Empty when neither is known: then no device matches, so
/// other Apple devices (AirPods, a Mac, an earlier iPhone) are never touched.
pub fn phone_addresses() -> Vec<u64> {
    let known = PHONE.lock().unwrap_or_else(|e| e.into_inner()).map(|f| f()).unwrap_or_default();
    if !known.is_empty() {
        return known;
    }
    bluetooth::hfp::builtin::btsock::iphone_bt_address().ok().flatten().map(|(a, _)| vec![a]).unwrap_or_default()
}

/// The remote address in a BTHENUM instance id: `...\7&1515969E&0&F87D76AE406B_C00000000`.
pub fn bt_address_of(instance_id: &str) -> Option<u64> {
    if !instance_id.get(..8)?.eq_ignore_ascii_case("BTHENUM\\") {
        return None;
    }
    let last = instance_id.rsplit('\\').next()?.rsplit('&').next()?;
    let hex = last.split('_').next()?;
    if hex.len() != 12 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// The paired iPhone's own device, by address; never by name or Apple's vendor id.
pub fn is_phone(d: &pnp::Device, phone: &[u64]) -> bool {
    bt_address_of(&d.instance_id).is_some_and(|a| phone.contains(&a))
}

pub fn is_iphone_a2dp_sink(d: &pnp::Device, phone: &[u64]) -> bool {
    d.service.eq_ignore_ascii_case(A2DP_SERVICE) && is_phone(d, phone)
}

pub fn sink_devices(present_only: bool) -> Result<Vec<pnp::Device>, String> {
    let phone = phone_addresses();
    if phone.is_empty() {
        return Ok(Vec::new());
    }
    Ok(pnp::devices(None, present_only)?.into_iter().filter(|d| is_iphone_a2dp_sink(d, &phone)).collect())
}

/// Read-only: off when no present iPhone A2DP sink is enabled.
pub fn check_sink_off() -> (bool, String) {
    match sink_devices(true) {
        Err(e) => (false, e),
        Ok(v) => {
            let on: Vec<_> = v.iter().filter(|d| !d.disabled).collect();
            if on.is_empty() {
                (true, if v.is_empty() { "no iPhone A2DP sink device".into() } else { "the in-box A2DP sink is disabled for the iPhone".into() })
            } else {
                (false, format!("enabled: {}", on.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")))
            }
        }
    }
}

/// Live [`SinkHold`]s; the lock also orders on and off.
static HOLDS: Mutex<u32> = Mutex::new(0);

/// Read-only: Set up has to turn the sink off (not while the speaker row holds it on).
pub fn needs_admin() -> bool {
    *HOLDS.lock().unwrap_or_else(|e| e.into_inner()) == 0 && !check_sink_off().0
}

/// [`needs_admin`] over a device list already read (present devices) for the phone's addresses.
pub fn needs_admin_among(present: &[pnp::Device], phone: &[u64]) -> bool {
    *HOLDS.lock().unwrap_or_else(|e| e.into_inner()) == 0
        && present.iter().any(|d| is_iphone_a2dp_sink(d, phone) && !d.disabled)
}

/// Disables every present, enabled iPhone A2DP sink. Admin.
pub fn disable_sink(_o: &Opts, log: &Log) -> Outcome {
    let devs = match sink_devices(true) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(e),
    };
    if devs.is_empty() {
        return Outcome::AlreadyDone("no iPhone A2DP sink device (pair the phone first)".into());
    }
    let todo: Vec<_> = devs.iter().filter(|d| !d.disabled).collect();
    if todo.is_empty() {
        return Outcome::AlreadyDone("already off".into());
    }
    for d in todo {
        log.line(format!("disabling: {}  [{}]", d.name, d.instance_id));
        if let Err(e) = pnp::disable(&d.instance_id) {
            return Outcome::Failed(format!("cannot disable {}: {e}", d.name));
        }
    }
    Outcome::Done("Windows can no longer take the iPhone's audio".into())
}

/// Enables every present iPhone A2DP sink. Admin (`a2dp-sink on`).
pub fn enable_sink(_o: &Opts, log: &Log) -> Outcome {
    let devs = match sink_devices(true) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(e),
    };
    let todo: Vec<_> = devs.iter().filter(|d| d.disabled).collect();
    if todo.is_empty() {
        return Outcome::AlreadyDone(if devs.is_empty() { "no iPhone A2DP sink device" } else { "already on" }.into());
    }
    for d in todo {
        log.line(format!("enabling: {}  [{}]", d.name, d.instance_id));
        if let Err(e) = pnp::enable(&d.instance_id) {
            return Outcome::Failed(format!("cannot enable {}: {e}", d.name));
        }
        // the sink's interface comes up once the device has started
        pnp::wait_ok(&d.instance_id, 3000, 100);
    }
    Outcome::Done("the A2DP sink is on".into())
}

/// Enables every iPhone A2DP sink, present or not: Windows' default again (uninstall). Admin.
pub fn restore_sink(_o: &Opts, log: &Log) -> Outcome {
    let devs = match sink_devices(false) {
        Ok(v) => v,
        Err(e) => return Outcome::Failed(e),
    };
    for d in devs.iter().filter(|d| d.disabled) {
        log.line(format!("enabling: {}", d.name));
        if let Err(e) = pnp::enable(&d.instance_id) {
            return Outcome::Failed(format!("cannot enable {}: {e}", d.name));
        }
    }
    Outcome::Done("the A2DP sink is Windows' again".into())
}

/// `--tool phone-calls a2dp-sink on|off`, elevated.
pub fn tool_on(o: &Opts, log: &Log) -> Result<(), String> {
    let r = log.step(&ENABLE_SINK, || enable_sink(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

pub fn tool_off(o: &Opts, log: &Log) -> Result<(), String> {
    let r = log.step(&DISABLE_SINK, || disable_sink(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

// unelevated, at run time

/// True when a present iPhone sink is disabled (`enable`) or enabled (`!enable`).
fn wrong_state(enable: bool) -> Result<bool, String> {
    Ok(sink_devices(true)?.iter().any(|d| d.disabled == enable))
}

/// Runs `tetherly.exe --tool phone-calls a2dp-sink on|off` elevated (the app's session helper, or
/// one prompt) when the device is not in that state already.
fn switch(enable: bool) -> Result<(), String> {
    if !wrong_state(enable)? {
        return Ok(());
    }
    let verb = if enable { "on" } else { "off" };
    let log = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Tetherly")
        .join("logs")
        .join(format!("tool-phone-calls-a2dp-sink-{verb}.log"));
    if let Some(d) = log.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let args: Vec<String> = ["--tool-log", &log.display().to_string(), "--tool", "phone-calls", "a2dp-sink", verb]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let code = tetherly_windows::elevate::run_self_elevated(&args)?;
    if code == tetherly_windows::elevate::DECLINED {
        return Err("the administrator prompt was declined".into());
    }
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if !wrong_state(enable)? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("a2dp-sink {verb} exited {code} but the device did not change (see {})", log.display()))
}

/// Turns the sink off when it is on with no [`SinkHold`] alive: a speaker row that was killed,
/// or an off prompt that was declined, leaves it on, and the next start's Set up can be declined
/// too. Returns true when it switched it off (one administrator prompt). For a call coming up:
/// the PC must never be the call's audio device.
pub fn off_if_unheld() -> Result<bool, String> {
    // held across the switch, so a speaker row starting now waits for it
    let n = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    if *n > 0 || !wrong_state(false)? {
        return Ok(false);
    }
    switch(false)?;
    Ok(true)
}

/// The in-box A2DP sink is on while this lives (the `bluetooth-speaker` row), off after.
pub struct SinkHold(());

impl SinkHold {
    pub fn acquire() -> Result<SinkHold, String> {
        let mut n = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        if *n == 0 {
            switch(true)?;
        }
        *n += 1;
        Ok(SinkHold(()))
    }
}

impl Drop for SinkHold {
    fn drop(&mut self) {
        let mut n = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        if *n == 0 {
            if let Err(e) = switch(false) {
                eprintln!("a2dp sink: off: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(svc: &str, name: &str, id: &str) -> pnp::Device {
        pnp::Device { service: svc.into(), name: name.into(), instance_id: id.into(), ..Default::default() }
    }

    const PHONE: &[u64] = &[0xF80000000001];

    #[test]
    fn filter_finds_the_paired_iphone_sink_only() {
        let id = r"BTHENUM\{0000110A-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&760B\7&1515969E&0&F80000000001_C00000000";
        assert!(is_iphone_a2dp_sink(&dev("BthA2dp", "iPhone A2DP SNK", id), PHONE));
        assert!(is_iphone_a2dp_sink(&dev("bthA2DP", "Sam's phone A2DP SNK", id), PHONE));
        assert!(!is_iphone_a2dp_sink(&dev("BthHFEnum", "iPhone Hands-Free HF", id), PHONE));
        // AirPods and an earlier iPhone: Apple's vendor id, another address
        let airpods = r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&2013\7&1515969E&0&40DA5CCDD311_C00000000";
        assert!(!is_iphone_a2dp_sink(&dev("BthA2dp", "AirPods", airpods), PHONE));
        let other = r"BTHENUM\{0000110A-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&760B\7&1515969E&0&F80000000002_C00000000";
        assert!(!is_iphone_a2dp_sink(&dev("BthA2dp", "iPhone A2DP SNK", other), PHONE));
        assert!(!is_iphone_a2dp_sink(&dev("BthA2dp", "iPhone A2DP SNK", id), &[]));
    }

    #[test]
    fn address_from_instance_id() {
        assert_eq!(bt_address_of(r"BTHENUM\{X}_VID&0001004C_PID&2013\7&1515969E&0&40DA5CCDD311_C00000000"), Some(0x40DA5CCDD311));
        assert_eq!(bt_address_of(r"BTHENUM\{X}_LOCALMFG&0000\7&1&0&000000000000_00000000"), Some(0));
        assert_eq!(bt_address_of(r"USB\VID_05AC&PID_12A8\00008110000A"), None);
    }

}
