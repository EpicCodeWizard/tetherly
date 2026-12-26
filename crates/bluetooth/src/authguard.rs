//! Tetherly answers the phone's classic authentication requests itself, the way Settings does for
//! a device it pairs, so Windows never shows its own "Add a device" toast for the phone. Win32
//! `BluetoothRegisterForAuthenticationEx` for the phone's classic address only; every other
//! device is left to Windows.
//!
//! A phone that bonded over LE (setup or Repair) still pairs its classic half (HFP, PBAP) with a
//! numeric comparison or Just Works request of its own. The answer ([`answer`]):
//!
//! - this PC holds a current LE bond with the phone (one of the LE records setup or Repair
//!   recorded): numeric comparison and Just Works are accepted, every other method is refused;
//! - this PC has no LE bond with it: refused (the phone has nothing current to pair with), but
//!   only outside setup, Repair and Pair and the [`FLOW_SETTLE`] after one (the old bond is gone
//!   and the new one is being made then), and only when a second read [`REREAD`] later agrees
//!   (one read can catch Windows rewriting its records);
//! - one of Tetherly's own classic pairings runs (`classic::pair`): it steps aside ([`step_aside`]).
//!
//! Registered at all times, setup, Repair and Pair included. The registration takes a classic
//! address, so the LE pairing's `DeviceInformationCustomPairing` handler is never touched.
//!
//! A refusal is never evidence that the phone forgot this PC: it says nothing about the phone's
//! keys.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A refusal is logged at most once per this long.
pub const LOG_WINDOW: Duration = Duration::from_secs(60);

/// How long a request waits for the LE bond check before it is answered without it.
const BOND_CHECK_WAIT: Duration = Duration::from_secs(3);

/// After setup, Repair or Pair ends, its new bond may still be settling in Windows' records: no
/// refusal for a missing LE bond this long.
pub const FLOW_SETTLE: Duration = Duration::from_secs(60);

/// A "no LE bond" read is read again after this long before it can refuse.
pub const REREAD: Duration = Duration::from_millis(700);

/// Win32 `BLUETOOTH_AUTHENTICATION_METHOD` values.
pub const METHOD_LEGACY: i32 = 1;
pub const METHOD_OOB: i32 = 2;
pub const METHOD_NUMERIC_COMPARISON: i32 = 3;
pub const METHOD_PASSKEY_NOTIFICATION: i32 = 4;
pub const METHOD_PASSKEY: i32 = 5;

/// What the guard does with one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Not the phone's, or Tetherly's own pairing runs: left alone.
    Pass,
    /// Accepted: numeric comparison or Just Works from the known phone with a current LE bond.
    Accept,
    /// Refused quietly.
    Refuse,
}

/// Why a request was refused, for the log.
pub fn refuse_reason(method: i32, le_bond: Option<bool>) -> &'static str {
    if le_bond == Some(false) {
        "no LE bond with the phone on this PC"
    } else if method == METHOD_PASSKEY || method == METHOD_PASSKEY_NOTIFICATION {
        "passkey not accepted"
    } else {
        "method not accepted"
    }
}

/// Pure: the answer to a request from `addr` with `method`. `ours` is the phone's classic
/// address, `le_bond` whether this PC holds a current LE bond with it (None: unreadable, which
/// is no reason to refuse), `own_pairing` whether one of Tetherly's classic pairings runs,
/// `in_flow` whether setup, Repair or Pair runs or ended less than [`FLOW_SETTLE`] ago (the bond
/// is being replaced: a missing one is no reason to refuse).
pub fn answer(addr: u64, ours: Option<u64>, method: i32, le_bond: Option<bool>, own_pairing: bool, in_flow: bool) -> Answer {
    const MASK: u64 = 0xFFFF_FFFF_FFFF;
    if own_pairing || !ours.is_some_and(|o| o & MASK == addr & MASK) {
        return Answer::Pass;
    }
    if le_bond == Some(false) && !in_flow {
        return Answer::Refuse;
    }
    // Windows reports Just Works as a numeric comparison with a NoInputNoOutput peer
    if method == METHOD_NUMERIC_COMPARISON {
        Answer::Accept
    } else {
        Answer::Refuse
    }
}

/// Pure: the answer while the stale hold is on ([`crate::gate::set_stale_hold`]): the iPhone forgot
/// this PC, and the clean re-pair removes Windows' half before it pairs anew. Outside setup,
/// Repair and Pair nothing is accepted then, so no classic pairing finishes on the old records.
pub fn held_answer(verdict: Answer, stale_hold: bool, in_flow: bool) -> Answer {
    if stale_hold && !in_flow && verdict == Answer::Accept {
        Answer::Refuse
    } else {
        verdict
    }
}

/// Pure: a request is evidence that the phone forgot this PC ([`crate::stale::Event::ClassicRequest`]):
/// a numeric comparison from the phone outside setup, Repair and Pair while Windows still holds
/// both its classic key and its LE bond. A phone that still had the key would authenticate with
/// it instead of pairing anew.
pub fn stale_evidence(method: i32, in_flow: bool, classic_paired: Option<bool>, le_bond: Option<bool>) -> bool {
    method == METHOD_NUMERIC_COMPARISON && !in_flow && classic_paired == Some(true) && le_bond == Some(true)
}

/// Pure: a refusal is logged now.
pub fn logs(since_last: Option<Duration>) -> bool {
    since_last.is_none_or(|s| s >= LOG_WINDOW)
}

type BondCheck = Box<dyn Fn() -> Option<bool> + Send + Sync>;
type Target = Box<dyn Fn() -> Option<u64> + Send + Sync>;
type Accepted = Box<dyn Fn() + Send + Sync>;

static ADDR: AtomicU64 = AtomicU64::new(0);
/// Tetherly's own classic pairings running now ([`step_aside`]).
static OWN: AtomicU32 = AtomicU32::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static ACCEPTED: AtomicU64 = AtomicU64::new(0);
static LAST_LOG: Mutex<Option<Instant>> = Mutex::new(None);
static BOND_CHECK: OnceLock<BondCheck> = OnceLock::new();
static TARGET: OnceLock<Target> = OnceLock::new();
static ON_ACCEPTED: OnceLock<Accepted> = OnceLock::new();
/// The registration handle (`HBLUETOOTH_AUTHENTICATION_REGISTRATION`), 0 when none.
static HANDLE: Mutex<isize> = Mutex::new(0);
/// A setup, Repair or Pair runs now.
static FLOW_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// When the last one ended.
static FLOW_ENDED: Mutex<Option<Instant>> = Mutex::new(None);

/// Pure: a flow runs, or ended less than [`FLOW_SETTLE`] ago.
pub fn in_flow_at(on: bool, ended_ago: Option<Duration>) -> bool {
    on || ended_ago.is_some_and(|d| d < FLOW_SETTLE)
}

fn in_flow() -> bool {
    in_flow_at(FLOW_ON.load(Ordering::SeqCst), FLOW_ENDED.lock().unwrap_or_else(|e| e.into_inner()).map(|t| t.elapsed()))
}

/// Set once: whether this PC holds a current LE bond with the phone (an LE record setup or
/// Repair recorded, matched by address). Blocking is fine: it runs on its own thread.
pub fn set_le_bond_check(f: impl Fn() -> Option<bool> + Send + Sync + 'static) {
    let _ = BOND_CHECK.set(Box::new(f));
}

/// Set once: the phone's classic address as Tetherly knows it (its identity). Without one, the
/// paired classic iPhone record is used.
pub fn set_target(f: impl Fn() -> Option<u64> + Send + Sync + 'static) {
    let _ = TARGET.set(Box::new(f));
}

/// Set once: called (off the Bluetooth stack's thread) after a request was accepted.
pub fn set_on_accepted(f: impl Fn() + Send + Sync + 'static) {
    let _ = ON_ACCEPTED.set(Box::new(f));
}

fn ours() -> Option<u64> {
    match ADDR.load(Ordering::SeqCst) {
        0 => None,
        a => Some(a),
    }
}

/// The handler is registered now.
pub fn registered() -> bool {
    *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) != 0
}

/// When the phone last asked for a new classic pairing (numeric comparison), whatever the
/// answer: a phone that pairs anew holds no pairing with this PC.
static PHONE_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);

/// Time since the phone last asked for a new classic pairing, if it did on this run of the app.
pub fn phone_request_age() -> Option<Duration> {
    PHONE_REQUEST.lock().unwrap_or_else(|e| e.into_inner()).map(|t| t.elapsed())
}

/// Requests refused this run.
pub fn refused() -> u64 {
    REFUSED.load(Ordering::SeqCst)
}

/// Requests accepted this run.
pub fn accepted() -> u64 {
    ACCEPTED.load(Ordering::SeqCst)
}

/// Registers for the phone's classic address. Blocking; call off the UI thread. Idempotent; a
/// changed address registers again.
#[cfg(windows)]
pub fn start() {
    crate::com::ensure_mta();
    let addr = TARGET.get().and_then(|f| f()).or_else(|| crate::hfp::builtin::btsock::iphone_bt_address().ok().flatten().map(|(a, _)| a));
    if let Some(addr) = addr {
        if ADDR.swap(addr, Ordering::SeqCst) != addr {
            unregister();
        }
    }
    if OWN.load(Ordering::SeqCst) == 0 {
        register();
    }
}

#[cfg(not(windows))]
pub fn start() {}

/// A setup, Repair or Pair the user started begins (`on`) or ends. The guard stays registered
/// either way; the phone's classic record may change, so its address is read again.
pub fn flow(on: bool) {
    FLOW_ON.store(on, Ordering::SeqCst);
    if !on {
        *FLOW_ENDED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
    #[cfg(windows)]
    let _ = std::thread::Builder::new().name("bt-auth-guard".into()).spawn(start);
}

/// Unregisters (app exit).
pub fn stop() {
    #[cfg(windows)]
    unregister();
}

/// While the returned value lives, the guard is unregistered so a classic pairing Tetherly runs
/// through WinRT gets the requests itself.
pub fn step_aside() -> Aside {
    OWN.fetch_add(1, Ordering::SeqCst);
    #[cfg(windows)]
    unregister();
    Aside(())
}

pub struct Aside(());

impl Drop for Aside {
    fn drop(&mut self) {
        if OWN.fetch_sub(1, Ordering::SeqCst) == 1 {
            #[cfg(windows)]
            register();
        }
    }
}

#[cfg(windows)]
fn register() {
    use windows::Win32::Devices::Bluetooth::{BluetoothRegisterForAuthenticationEx, BLUETOOTH_ADDRESS, BLUETOOTH_ADDRESS_0, BLUETOOTH_DEVICE_INFO};
    let Some(addr) = ours() else { return };
    let mut h = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if *h != 0 {
        return;
    }
    let info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        Address: BLUETOOTH_ADDRESS { Anonymous: BLUETOOTH_ADDRESS_0 { ullLong: addr } },
        ..Default::default()
    };
    let mut out: isize = 0;
    // SAFETY: `info` and `out` outlive the call; the callback is a plain fn with no captured state
    let rc = unsafe { BluetoothRegisterForAuthenticationEx(Some(&info), &mut out, Some(on_auth), None) };
    if rc == 0 && out != 0 {
        *h = out;
    }
    crate::btlog::log(serde_json::json!({ "auth_guard": if rc == 0 { "registered" } else { "not registered" }, "target": crate::addr::format_bt_address(addr), "code": rc }));
}

#[cfg(windows)]
fn unregister() {
    let mut h = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if *h == 0 {
        return;
    }
    // SAFETY: the handle came from BluetoothRegisterForAuthenticationEx and is released once
    let ok = unsafe { windows::Win32::Devices::Bluetooth::BluetoothUnregisterAuthentication(*h) }.is_ok();
    *h = 0;
    crate::btlog::log(serde_json::json!({ "auth_guard": "unregistered", "ok": ok }));
}

/// The LE bond check on its own thread (it reads Windows' records), waited for a short while.
fn le_bond_now() -> Option<bool> {
    let f = BOND_CHECK.get()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("bt-auth-bond".into()).spawn(move || {
        let _ = tx.send(f());
    });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(BOND_CHECK_WAIT).ok().flatten()
}

/// Runs on the Bluetooth stack's thread and answers before it returns.
#[cfg(windows)]
unsafe extern "system" fn on_auth(
    _param: *const core::ffi::c_void,
    params: *const windows::Win32::Devices::Bluetooth::BLUETOOTH_AUTHENTICATION_CALLBACK_PARAMS,
) -> windows::core::BOOL {
    use windows::Win32::Devices::Bluetooth::{BluetoothSendAuthenticationResponseEx, BLUETOOTH_AUTHENTICATE_RESPONSE, BLUETOOTH_AUTHENTICATE_RESPONSE_0, BLUETOOTH_NUMERIC_COMPARISON_INFO};
    // SAFETY: the stack passes a valid pointer for the duration of the call, or null
    let Some(p) = (unsafe { params.as_ref() }) else { return false.into() };
    // SAFETY: both union views are plain bytes of the same address
    let addr = unsafe { p.deviceInfo.Address.Anonymous.ullLong };
    let method = p.authenticationMethod.0;
    let own = OWN.load(Ordering::SeqCst) > 0;
    // only the phone's requests read Windows' records
    if answer(addr, ours(), method, None, own, false) == Answer::Pass {
        return false.into();
    }
    if method == METHOD_NUMERIC_COMPARISON {
        *PHONE_REQUEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
    let flow = in_flow();
    let mut le_bond = if flow { None } else { le_bond_now() };
    if le_bond == Some(false) {
        // one read can catch Windows rewriting its records: a refusal needs a second (an
        // unreadable second read accepts)
        std::thread::sleep(REREAD);
        le_bond = le_bond_now();
    }
    let verdict = held_answer(answer(addr, ours(), method, le_bond, own, flow), crate::gate::stale_hold(), flow);
    if verdict == Answer::Pass {
        return false.into();
    }
    if method == METHOD_NUMERIC_COMPARISON && !flow && le_bond == Some(true) {
        // whether Windows still holds the classic key, off the stack's thread
        let _ = std::thread::Builder::new().name("bt-auth-stale".into()).spawn(move || {
            crate::com::ensure_mta();
            let classic = Some(crate::classic::is_paired(addr));
            if stale_evidence(method, false, classic, le_bond) {
                crate::btlog::log(serde_json::json!({ "auth_guard": "pairing asked although Windows holds the keys", "target": crate::addr::format_bt_address(addr) }));
                crate::stale::note(crate::stale::Event::ClassicRequest);
            }
        });
    }
    let accept = verdict == Answer::Accept;
    let mut resp = BLUETOOTH_AUTHENTICATE_RESPONSE { bthAddressRemote: p.deviceInfo.Address, authMethod: p.authenticationMethod, negativeResponse: u8::from(!accept), ..Default::default() };
    if accept {
        // SAFETY: a numeric comparison request carries Numeric_Value
        let value = unsafe { p.Anonymous.Numeric_Value };
        resp.Anonymous = BLUETOOTH_AUTHENTICATE_RESPONSE_0 { numericCompInfo: BLUETOOTH_NUMERIC_COMPARISON_INFO { NumericValue: value } };
    }
    // SAFETY: `resp` outlives the call
    let rc = unsafe { BluetoothSendAuthenticationResponseEx(None, &resp) };
    let io = p.ioCapability.0;
    if accept {
        ACCEPTED.fetch_add(1, Ordering::SeqCst);
        let _ = std::thread::Builder::new().name("bt-auth-accepted".into()).spawn(move || {
            crate::btlog::log(serde_json::json!({
                "auth_guard": "accepted", "target": crate::addr::format_bt_address(addr), "method": method, "io": io, "le_bond": le_bond, "code": rc,
            }));
            if rc == 0 {
                if let Some(f) = ON_ACCEPTED.get() {
                    f();
                }
            }
        });
        return true.into();
    }
    let n = REFUSED.fetch_add(1, Ordering::SeqCst) + 1;
    let log_now = {
        let mut last = LAST_LOG.lock().unwrap_or_else(|e| e.into_inner());
        let now = logs(last.map(|t| t.elapsed()));
        if now {
            *last = Some(Instant::now());
        }
        now
    };
    if log_now {
        let _ = std::thread::Builder::new().name("bt-auth-refused".into()).spawn(move || {
            crate::btlog::log(serde_json::json!({
                "auth_guard": "refused", "target": crate::addr::format_bt_address(addr), "method": method, "io": io, "le_bond": le_bond,
                "why": refuse_reason(method, le_bond), "code": rc, "refused_so_far": n,
            }));
        });
    }
    true.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: u64 = 0xF87D_76AE_406B;

    #[test]
    fn known_phone_with_an_le_bond_is_accepted() {
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(true), false, false), Answer::Accept);
        // an unreadable bond list is no reason to refuse
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_NUMERIC_COMPARISON, None, false, false), Answer::Accept);
        assert_eq!(answer(PHONE | 0xFFFF_0000_0000_0000, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(true), false, false), Answer::Accept, "only the 48 address bits count");
    }

    #[test]
    fn passkey_and_other_methods_are_refused() {
        for m in [METHOD_PASSKEY, METHOD_PASSKEY_NOTIFICATION, METHOD_LEGACY, METHOD_OOB] {
            assert_eq!(answer(PHONE, Some(PHONE), m, Some(true), false, false), Answer::Refuse, "{m}");
        }
        assert_eq!(refuse_reason(METHOD_PASSKEY, Some(true)), "passkey not accepted");
    }

    #[test]
    fn no_le_bond_is_refused() {
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(false), false, false), Answer::Refuse);
        assert_eq!(refuse_reason(METHOD_NUMERIC_COMPARISON, Some(false)), "no LE bond with the phone on this PC");
    }

    #[test]
    fn a_missing_le_bond_never_refuses_during_a_flow() {
        // Repair removed the old bond and the new one is not made yet
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(false), false, true), Answer::Accept);
        // passkey stays refused either way
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_PASSKEY, Some(false), false, true), Answer::Refuse);
        assert!(in_flow_at(true, None));
        assert!(in_flow_at(false, Some(Duration::from_secs(5))), "just ended: the bond may still settle");
        assert!(!in_flow_at(false, Some(FLOW_SETTLE)));
        assert!(!in_flow_at(false, None));
    }

    #[test]
    fn other_devices_and_own_pairings_pass() {
        assert_eq!(answer(0x0102_0304_0506, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(false), false, false), Answer::Pass, "another device is left to Windows");
        assert_eq!(answer(0x0102_0304_0506, Some(PHONE), METHOD_PASSKEY, Some(true), false, false), Answer::Pass);
        assert_eq!(answer(PHONE, None, METHOD_NUMERIC_COMPARISON, Some(false), false, false), Answer::Pass, "no phone known: nothing answered");
        assert_eq!(answer(PHONE, Some(PHONE), METHOD_NUMERIC_COMPARISON, Some(false), true, false), Answer::Pass, "Tetherly's own pairing answers");
    }

    #[test]
    fn step_aside_nests() {
        let a = step_aside();
        let b = step_aside();
        assert_eq!(OWN.load(Ordering::SeqCst), 2);
        drop(a);
        assert_eq!(OWN.load(Ordering::SeqCst), 1);
        drop(b);
        assert_eq!(OWN.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_stale_hold_refuses_outside_a_flow() {
        assert_eq!(held_answer(Answer::Accept, true, false), Answer::Refuse);
        assert_eq!(held_answer(Answer::Accept, true, true), Answer::Accept, "the clean re-pair's own run");
        assert_eq!(held_answer(Answer::Accept, false, false), Answer::Accept);
        assert_eq!(held_answer(Answer::Pass, true, false), Answer::Pass, "other devices stay Windows'");
    }

    #[test]
    fn a_new_pairing_with_the_keys_held_is_stale_evidence() {
        assert!(stale_evidence(METHOD_NUMERIC_COMPARISON, false, Some(true), Some(true)));
        // setup, Repair or Pair: the classic half pairs then
        assert!(!stale_evidence(METHOD_NUMERIC_COMPARISON, true, Some(true), Some(true)));
        // no classic key on Windows: the classic half was never paired (CTKD)
        assert!(!stale_evidence(METHOD_NUMERIC_COMPARISON, false, Some(false), Some(true)));
        assert!(!stale_evidence(METHOD_NUMERIC_COMPARISON, false, Some(true), None));
        assert!(!stale_evidence(METHOD_PASSKEY, false, Some(true), Some(true)));
    }

    #[test]
    fn logged_once_per_window() {
        assert!(logs(None));
        assert!(!logs(Some(Duration::from_secs(5))));
        assert!(logs(Some(LOG_WINDOW)));
    }
}
