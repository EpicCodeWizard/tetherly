//! The local Bluetooth adapter and radio (was `remote::ble::adapter`, `speaker::engine::radio`
//! and the adapter half of `notifications::preflight`). The owner's rule: when this PC has a
//! Bluetooth radio and it is off, Tetherly switches it on, at start, whenever it goes off while
//! Tetherly runs ([`start_keeper`], on the radio's StateChanged event) and whenever a step needs
//! it ([`request_on`]). Rate limited by [`Backoff`] so a user who keeps turning it off is not
//! fought in a loop. Only the Bluetooth radio: Wi-Fi is never touched.
//!
//! All calls block on WinRT; run them on an MTA thread.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{Duration, Instant};

/// The shortest gap between two automatic switch-ons.
pub const MIN_GAP: Duration = Duration::from_secs(30);
/// The longest gap the backoff grows to while the radio keeps being turned off.
pub const MAX_GAP: Duration = Duration::from_secs(8 * 60);

/// When the radio may be switched on again. Each try is at least the current gap after the
/// last one; a try that comes within twice the gap (the radio was turned off again soon after
/// Tetherly turned it on) doubles the gap up to [`MAX_GAP`], a later one resets it to
/// [`MIN_GAP`].
#[derive(Debug, Clone)]
pub struct Backoff {
    last: Option<Instant>,
    gap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { last: None, gap: MIN_GAP }
    }
}

impl Backoff {
    pub const fn new() -> Self {
        Self { last: None, gap: MIN_GAP }
    }

    /// `Ok` and records the try, or `Err(wait)` until the next one is allowed.
    pub fn try_at(&mut self, now: Instant) -> Result<(), Duration> {
        if let Some(last) = self.last {
            let since = now.saturating_duration_since(last);
            if since < self.gap {
                return Err(self.gap - since);
            }
            self.gap = if since < self.gap * 2 { (self.gap * 2).min(MAX_GAP) } else { MIN_GAP };
        }
        self.last = Some(now);
        Ok(())
    }

    pub fn gap(&self) -> Duration {
        self.gap
    }
}

/// What one automatic switch-on did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOn {
    AlreadyOn,
    /// No Bluetooth radio on this PC.
    Absent,
    /// The radio is disabled in Windows (a driver or device setting): not switchable.
    Disabled,
    TurnedOn,
    /// Too soon after the last try; one more try is scheduled after this wait.
    Later(Duration),
    /// Windows refused (access denied) or the call failed.
    Failed(String),
}

pub const NO_ADAPTER: &str = "this PC has no Bluetooth adapter";
pub const RADIO_DISABLED: &str = "Bluetooth is disabled in Windows on this PC";
pub const RADIO_STAYS_OFF: &str = "Windows did not turn Bluetooth on";
pub const NO_PERIPHERAL: &str = "this PC's Bluetooth cannot act as an LE peripheral";

/// Pure: why this PC cannot do the Bluetooth setup (the phone pairs with this PC as an LE
/// peripheral), None when it can. `radio`: what turning the radio on did just now; `last`: the
/// last try that reached Windows, for a `Later` (rate limited) one; `peripheral`: the default
/// adapter's LE peripheral role, None with no adapter. The role is judged only with the radio on
/// (some drivers report no roles while it is off).
pub fn setup_blocker(radio: &TurnOn, last: Option<&TurnOn>, peripheral: Option<bool>) -> Option<&'static str> {
    let radio = match radio {
        TurnOn::Later(_) => last.unwrap_or(radio),
        r => r,
    };
    match radio {
        TurnOn::Absent => return Some(NO_ADAPTER),
        TurnOn::Disabled => return Some(RADIO_DISABLED),
        TurnOn::Failed(_) => return Some(RADIO_STAYS_OFF),
        _ => {}
    }
    let on = matches!(radio, TurnOn::AlreadyOn | TurnOn::TurnedOn);
    match peripheral {
        None => Some(NO_ADAPTER),
        Some(false) if on => Some(NO_PERIPHERAL),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bluetooth_setup_needs_an_adapter_a_radio_that_turns_on_and_the_peripheral_role() {
        let later = TurnOn::Later(Duration::from_secs(5));
        let failed = TurnOn::Failed("access denied".into());
        // the usual PC: the radio on (or turned on), the peripheral role there
        assert_eq!(setup_blocker(&TurnOn::AlreadyOn, None, Some(true)), None);
        assert_eq!(setup_blocker(&TurnOn::TurnedOn, None, Some(true)), None);
        // no adapter, by the radio list or the adapter itself
        assert_eq!(setup_blocker(&TurnOn::Absent, None, None), Some(NO_ADAPTER));
        assert_eq!(setup_blocker(&TurnOn::AlreadyOn, None, None), Some(NO_ADAPTER));
        // the radio cannot be turned on
        assert_eq!(setup_blocker(&TurnOn::Disabled, None, Some(true)), Some(RADIO_DISABLED));
        assert_eq!(setup_blocker(&failed, None, Some(true)), Some(RADIO_STAYS_OFF));
        // a rate limited try counts as the last real one
        assert_eq!(setup_blocker(&later, Some(&failed), Some(false)), Some(RADIO_STAYS_OFF));
        assert_eq!(setup_blocker(&later, Some(&TurnOn::TurnedOn), Some(true)), None);
        // no LE peripheral role: only judged with the radio on
        assert_eq!(setup_blocker(&TurnOn::AlreadyOn, None, Some(false)), Some(NO_PERIPHERAL));
        assert_eq!(setup_blocker(&later, None, Some(false)), None);
    }

    #[test]
    fn backoff_allows_one_try_per_gap_and_grows_while_fought() {
        let t0 = Instant::now();
        let mut b = Backoff::new();
        assert!(b.try_at(t0).is_ok());
        // a second event at once waits out the 30 s
        assert_eq!(b.try_at(t0 + Duration::from_secs(10)), Err(Duration::from_secs(20)));
        // turned off again soon after: allowed at 30 s, and the gap doubles
        assert!(b.try_at(t0 + Duration::from_secs(30)).is_ok());
        assert_eq!(b.gap(), Duration::from_secs(60));
        assert!(b.try_at(t0 + Duration::from_secs(60)).is_err());
        assert!(b.try_at(t0 + Duration::from_secs(90)).is_ok());
        assert_eq!(b.gap(), Duration::from_secs(120));
        // it never passes the cap
        let mut t = t0 + Duration::from_secs(90);
        for _ in 0..10 {
            t += b.gap();
            assert!(b.try_at(t).is_ok());
        }
        assert_eq!(b.gap(), MAX_GAP);
        // left on for a long while: back to 30 s
        assert!(b.try_at(t + MAX_GAP * 3).is_ok());
        assert_eq!(b.gap(), MIN_GAP);
    }
}

/// Mirror of `Windows.Devices.Radios.RadioState` plus an "absent" case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum RadioState {
    On,
    Off,
    Disabled,
    Unknown,
    /// No Bluetooth radio present on the machine.
    Absent,
}

impl fmt::Display for RadioState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RadioState::On => "On",
            RadioState::Off => "Off",
            RadioState::Disabled => "Disabled",
            RadioState::Unknown => "Unknown",
            RadioState::Absent => "Absent",
        })
    }
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::{Backoff, RadioState, TurnOn};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows::core::{IInspectable, Ref};
    use windows::Devices::Bluetooth::BluetoothAdapter;
    use windows::Devices::Radios::{Radio, RadioKind, RadioState as WinRadioState};
    use windows::Foundation::TypedEventHandler;

    /// The default adapter. `Ok(None)` when there is none (a null result, which windows 0.62
    /// reports as a `join()` error); `Err` only when the request itself could not be made.
    pub fn default_adapter() -> windows::core::Result<Option<BluetoothAdapter>> {
        let op = BluetoothAdapter::GetDefaultAsync()?;
        Ok(op.join().ok())
    }

    #[derive(Debug, Clone)]
    pub struct AdapterInfo {
        pub name: String,
        pub address: u64,
        pub peripheral_supported: bool,
        pub central_supported: bool,
        pub low_energy_supported: bool,
        pub powered_on: bool,
    }

    impl AdapterInfo {
        pub fn address_string(&self) -> String {
            crate::addr::format_bt_address(self.address)
        }
    }

    /// The default adapter's roles and radio. `Ok(None)` when there is no adapter or its address
    /// cannot be read.
    pub fn adapter_info() -> windows::core::Result<Option<AdapterInfo>> {
        let Some(adapter) = default_adapter()? else {
            return Ok(None);
        };
        let Ok(address) = adapter.BluetoothAddress() else {
            return Ok(None);
        };
        let peripheral_supported = adapter.IsPeripheralRoleSupported().unwrap_or(false);
        let central_supported = adapter.IsCentralRoleSupported().unwrap_or(false);
        let low_energy_supported = adapter.IsLowEnergySupported().unwrap_or(false);

        let (name, powered_on) = match adapter.GetRadioAsync().and_then(|op| op.join()) {
            Ok(radio) => {
                let name = radio.Name().map(|h| h.to_string_lossy()).unwrap_or_default();
                let on = radio.State().map(|s| s == WinRadioState::On).unwrap_or(false);
                (name, on)
            }
            Err(_) => (String::new(), false),
        };
        let name = if name.is_empty() { "Bluetooth Adapter".to_string() } else { name };

        Ok(Some(AdapterInfo {
            name,
            address,
            peripheral_supported,
            central_supported,
            low_energy_supported,
            powered_on,
        }))
    }

    pub fn radios() -> windows::core::Result<Vec<Radio>> {
        let radios = Radio::GetRadiosAsync()?.join()?;
        let n = radios.Size()?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            out.push(radios.GetAt(i)?);
        }
        Ok(out)
    }

    /// Every radio as `name [kind]: state`.
    pub fn list_radios() -> windows::core::Result<Vec<String>> {
        Ok(radios()?
            .into_iter()
            .map(|radio| {
                let name = radio.Name().map(|h| h.to_string_lossy()).unwrap_or_default();
                let kind = radio.Kind().map(|k| format!("{k:?}")).unwrap_or_default();
                let state = radio.State().map(|s| format!("{s:?}")).unwrap_or_default();
                format!("{name} [{kind}]: {state}")
            })
            .collect())
    }

    /// The first Bluetooth radio.
    pub fn bluetooth_radio() -> windows::core::Result<Option<Radio>> {
        for r in radios()? {
            if r.Kind()? == RadioKind::Bluetooth {
                return Ok(Some(r));
            }
        }
        Ok(None)
    }

    pub fn map_state(s: WinRadioState) -> RadioState {
        match s {
            WinRadioState::On => RadioState::On,
            WinRadioState::Off => RadioState::Off,
            WinRadioState::Disabled => RadioState::Disabled,
            _ => RadioState::Unknown,
        }
    }

    /// `Absent` if there is no radio.
    pub fn radio_state() -> windows::core::Result<RadioState> {
        match bluetooth_radio()? {
            None => Ok(RadioState::Absent),
            Some(r) => Ok(map_state(r.State()?)),
        }
    }

    pub fn radio_name() -> windows::core::Result<Option<String>> {
        match bluetooth_radio()? {
            None => Ok(None),
            Some(r) => Ok(Some(r.Name()?.to_string())),
        }
    }

    /// The name other devices see for this PC (the iPhone lists it under Settings > Bluetooth):
    /// `BLUETOOTH_RADIO_INFO.szName` of the first radio. None with no radio or an empty name.
    /// [`radio_name`] is Windows' label for the radio itself ("Bluetooth"), not this.
    pub fn local_name() -> Option<String> {
        use windows::Win32::Devices::Bluetooth::{BluetoothFindFirstRadio, BluetoothFindRadioClose, BluetoothGetRadioInfo, BLUETOOTH_FIND_RADIO_PARAMS, BLUETOOTH_RADIO_INFO};
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        let p = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
        let mut radio = HANDLE::default();
        // SAFETY: plain Win32 calls with sized structs; the handles are closed here
        let name = unsafe {
            let find = BluetoothFindFirstRadio(&p, &mut radio).ok()?;
            let _ = BluetoothFindRadioClose(find);
            let mut info = BLUETOOTH_RADIO_INFO { dwSize: std::mem::size_of::<BLUETOOTH_RADIO_INFO>() as u32, ..Default::default() };
            let rc = BluetoothGetRadioInfo(radio, &mut info);
            let _ = CloseHandle(radio);
            if rc != 0 {
                return None;
            }
            String::from_utf16_lossy(&info.szName).trim_end_matches('\0').trim().to_string()
        };
        (!name.is_empty()).then_some(name)
    }

    /// `RequestAccessAsync`, then `SetStateAsync(On)` on the Bluetooth radio. No rate limit:
    /// callers go through [`turn_on_if_off`]. Blocking; MTA.
    fn switch_on(r: &Radio) -> Result<(), String> {
        use windows::Devices::Radios::RadioAccessStatus;
        crate::com::ensure_mta();
        let access = Radio::RequestAccessAsync().and_then(|op| op.join()).map_err(|e| format!("radio access: {e}"))?;
        if access != RadioAccessStatus::Allowed {
            return Err(format!("Windows denied radio access ({access:?})"));
        }
        match r.SetStateAsync(WinRadioState::On).and_then(|op| op.join()).map_err(|e| format!("set state: {e}"))? {
            RadioAccessStatus::Allowed => Ok(()),
            other => Err(format!("Windows did not switch the radio on ({other:?})")),
        }
    }

    static BACKOFF: Mutex<Backoff> = Mutex::new(Backoff::new());
    /// A deferred try is waiting out the backoff.
    static DEFERRED: AtomicBool = AtomicBool::new(false);

    /// The last try that reached Windows (not `Later`): what turning the radio on does here.
    static LAST_TRY: Mutex<Option<TurnOn>> = Mutex::new(None);

    /// The last [`turn_on_if_off`] outcome other than `Later`. None before the first.
    pub fn last_turn_on() -> Option<TurnOn> {
        LAST_TRY.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn log_turn_on(reason: &str, out: &TurnOn) {
        if !matches!(out, TurnOn::Later(_)) {
            *LAST_TRY.lock().unwrap_or_else(|e| e.into_inner()) = Some(out.clone());
        }
        let result = match out {
            TurnOn::AlreadyOn | TurnOn::Absent => return,
            TurnOn::Disabled => "radio disabled in Windows, not switchable".to_string(),
            TurnOn::TurnedOn => "turned on".to_string(),
            TurnOn::Later(w) => format!("too soon after the last try, retry in {} s", w.as_secs().max(1)),
            TurnOn::Failed(e) => format!("failed: {e}"),
        };
        crate::btlog::log(serde_json::json!({ "radio": "auto on", "reason": reason, "result": result }));
    }

    /// Switches this PC's Bluetooth radio on when it is off, at most once per backoff gap
    /// ([`Backoff`], 30 s at least). Too soon: one deferred try is scheduled for the end of the
    /// gap. Logged. Blocking; MTA.
    pub fn turn_on_if_off(reason: &str) -> TurnOn {
        crate::com::ensure_mta();
        let out = match bluetooth_radio() {
            Err(e) => TurnOn::Failed(format!("radio list: {e}")),
            Ok(None) => TurnOn::Absent,
            Ok(Some(r)) => match r.State().map(map_state) {
                Ok(RadioState::On) => TurnOn::AlreadyOn,
                Ok(RadioState::Disabled) => TurnOn::Disabled,
                Err(e) => TurnOn::Failed(format!("radio state: {e}")),
                Ok(_) => {
                    let allowed = BACKOFF.lock().unwrap_or_else(|e| e.into_inner()).try_at(Instant::now());
                    match allowed {
                        Err(wait) => {
                            defer(wait);
                            TurnOn::Later(wait)
                        }
                        Ok(()) => match switch_on(&r) {
                            Ok(()) => TurnOn::TurnedOn,
                            Err(e) => TurnOn::Failed(e),
                        },
                    }
                }
            },
        };
        log_turn_on(reason, &out);
        out
    }

    /// One try after `wait`, unless one is already scheduled. A timer, not a poll.
    fn defer(wait: Duration) {
        if DEFERRED.swap(true, Ordering::SeqCst) {
            return;
        }
        let spawned = std::thread::Builder::new().name("bt-radio-retry".into()).spawn(move || {
            std::thread::sleep(wait + Duration::from_millis(100));
            DEFERRED.store(false, Ordering::SeqCst);
            turn_on_if_off("retry after backoff");
        });
        if spawned.is_err() {
            DEFERRED.store(false, Ordering::SeqCst);
        }
    }

    /// [`setup_blocker`] now: turns the radio on when it is off (as the app always does), then
    /// reads the default adapter's LE peripheral role. Blocking (WinRT joins, a second at most
    /// after a switch-on); MTA.
    pub fn setup_blocker_now() -> Option<&'static str> {
        crate::com::ensure_mta();
        let radio = turn_on_if_off("setup check");
        let peripheral = || adapter_info().ok().flatten().map(|a| a.peripheral_supported);
        let mut p = peripheral();
        // the roles may lag a radio that was just switched on
        if radio == TurnOn::TurnedOn && p == Some(false) {
            std::thread::sleep(Duration::from_secs(1));
            p = peripheral();
        }
        super::setup_blocker(&radio, last_turn_on().as_ref(), p)
    }

    /// [`turn_on_if_off`] on its own thread: for a step that needs the radio and should not
    /// block on WinRT. Returns at once.
    pub fn request_on(reason: &'static str) {
        let _ = std::thread::Builder::new().name("bt-radio-on".into()).spawn(move || {
            turn_on_if_off(reason);
        });
    }

    static KEEPER: AtomicBool = AtomicBool::new(false);

    /// Keeps the radio on while the process runs: one try now, then one per StateChanged event
    /// that finds it off (rate limited). Starts once; later calls do nothing. No radio: logs
    /// that and stops (the status shows it).
    pub fn start_keeper() {
        if KEEPER.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = std::thread::Builder::new().name("bt-radio-keeper".into()).spawn(|| {
            crate::com::ensure_mta();
            if turn_on_if_off("startup") == TurnOn::Absent {
                crate::btlog::log(serde_json::json!({ "radio": "auto on", "reason": "startup", "result": "this PC has no Bluetooth radio" }));
                return;
            }
            match subscribe_radio_state(|on| {
                if !on {
                    request_on("radio went off");
                }
            }) {
                // the subscription lives as long as the process
                Ok(Some(sub)) => std::mem::forget(sub),
                Ok(None) => {}
                Err(e) => crate::btlog::log(serde_json::json!({ "radio": "auto on", "result": format!("radio not watched: {e}") })),
            }
        });
    }

    /// Calls `on_change(true)` when the radio turns On, `false` otherwise. Keep the returned
    /// `Radio` alive or the subscription ends. `Ok(None)` when there is no radio.
    pub fn subscribe_radio_state(
        on_change: impl Fn(bool) + Send + 'static,
    ) -> windows::core::Result<Option<(Radio, i64)>> {
        let radio = match bluetooth_radio()? {
            Some(r) => r,
            None => return Ok(None),
        };
        let handler = TypedEventHandler::<Radio, IInspectable>::new(
            move |sender: Ref<Radio>, _args: Ref<IInspectable>| {
                if let Some(r) = sender.as_ref() {
                    on_change(r.State().map(|s| s == WinRadioState::On).unwrap_or(false));
                }
                Ok(())
            },
        );
        let token = radio.StateChanged(&handler)?;
        Ok(Some((radio, token)))
    }
}
