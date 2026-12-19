//! Windows' in-box A2DP sink for the iPhone (`BthA2dp`, the "iPhone A2DP SNK" device). While it
//! is enabled, the phone's audio can end up on this PC whether Tetherly runs or not. The owner's
//! rule: the PC plays the phone's audio only in the Screen window's audio-only case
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
/// Apple's Bluetooth vendor id in a BTHENUM instance id.
const APPLE_VID: &str = "VID&0001004C";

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

/// The iPhone by name (as the Hands-Free filter) or by Apple's vendor id.
pub fn is_apple(d: &pnp::Device) -> bool {
    d.name.to_ascii_lowercase().contains("iphone") || d.instance_id.to_ascii_uppercase().contains(APPLE_VID)
}

pub fn is_iphone_a2dp_sink(d: &pnp::Device) -> bool {
    d.service.eq_ignore_ascii_case(A2DP_SERVICE) && is_apple(d)
}

pub fn sink_devices(present_only: bool) -> Result<Vec<pnp::Device>, String> {
    Ok(pnp::devices(None, present_only)?.into_iter().filter(is_iphone_a2dp_sink).collect())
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

// ---- unelevated, at run time ----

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

    #[test]
    fn filter_finds_the_iphone_sink_only() {
        let id = r"BTHENUM\{0000110A-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&760B\7&1515969E&0&F80000000001_C00000000";
        assert!(is_iphone_a2dp_sink(&dev("BthA2dp", "iPhone A2DP SNK", id)));
        assert!(is_iphone_a2dp_sink(&dev("bthA2DP", "Sam's phone A2DP SNK", id)));
        assert!(!is_iphone_a2dp_sink(&dev("BthA2dp", "Pixel A2DP SNK", r"BTHENUM\{0000110A}_VID&000100E0_PID&1\X")));
        assert!(!is_iphone_a2dp_sink(&dev("BthHFEnum", "iPhone Hands-Free HF", id)));
    }

}
