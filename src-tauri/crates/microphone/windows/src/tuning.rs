//! Process tuning while the microphone runs. Nothing here is system-wide: the power plan and
//! power mode are never changed. HIGH is the highest priority class ever used; never REALTIME.

use tetherly_windows::process;
use usb::amds::{AMDS_BOOST, Boost, BoostRules, TaskError, amds_pid};

pub use tetherly_windows::process::active_scheme;

/// Shared keys: another feature in the process keeps a setting until the last holder lets go.
pub struct ProcessTuning {
    _guards: Vec<process::Shared>,
    pub summary: String,
}

/// HIGH priority class, EcoQoS off, system kept awake.
pub fn acquire_process() -> ProcessTuning {
    let (g1, high) = process::priority_class_guard();
    let (g2, thr) = process::throttling_guard();
    let (g3, _) =
        process::keep_awake_guard("ContinuityMicrophone is streaming the iPhone's microphone", false);
    let mut summary = String::new();
    if high {
        summary += "HIGH priority class";
    }
    if thr {
        summary += ", power throttling off";
    }
    summary += ", system kept awake";
    ProcessTuning {
        _guards: vec![g1, g2, g3],
        summary,
    }
}

/// The relay priority task (`relay-boost on|off`, run as SYSTEM) when usbmuxd cannot be opened
/// from here.
fn relay_task(on: bool) -> Result<(), TaskError> {
    use crate::relay::{Action, TriggerError};
    crate::relay::trigger(if on { Action::On } else { Action::Off }).map_err(|e| match e {
        TriggerError::NotInstalled => TaskError::NotInstalled,
        TriggerError::Failed(m) => TaskError::Failed(m),
    })
}

/// usbmuxd relays every byte from USB, so it runs at HIGH with throttling off while we run; if
/// another program lowers it, it goes back to HIGH.
const BOOST: BoostRules = BoostRules {
    gpu: false,
    elevate_hint: "run elevated to boost it",
    keep_key_when_denied: false,
    reassert: true,
    task: Some(relay_task),
};

#[derive(Default)]
pub struct Boosts {
    amds: Boost,
}

impl Boosts {
    pub fn refresh(&mut self, amds: bool) -> Vec<String> {
        if !amds {
            return Vec::new();
        }
        self.amds.refresh(AMDS_BOOST, amds_pid(), "usbmuxd (127.0.0.1:27015)", &BOOST)
    }

    pub fn restore_all(&mut self) {
        self.amds.release();
    }
}
