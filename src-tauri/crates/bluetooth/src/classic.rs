//! Classic (BR/EDR) pairing with the iPhone, for calls (HFP) and contacts (PBAP). Run after the one
//! LE pairing of setup (`setup_gatt`: the iPhone app is the central and connects with transport
//! bridging, so iOS pages the PC's BR/EDR side and CTKD gives both sides the classic key). An
//! iPhone's LE identity address is a random static one, not its BR/EDR address, so the classic
//! address comes from what Windows records. The order is:
//! 1. bridging: a classic record for the iPhone that Windows adds after the LE bond (paired, or
//!    connected but not yet paired, which the PC then pairs: the key exists, so no new prompt);
//! 2. the address lockdown gives over the cable, paged;
//! 3. the LE identity when it is public (never for an iPhone so far), paged;
//! 4. last resort: discovery while Settings > Bluetooth is open on the iPhone.
//!
//! The decisions are plain functions (tested on any host); the WinRT part is Windows only and
//! blocking: call from an MTA thread.

/// Where the classic address came from, and how the pairing ended up done. Logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A classic record Windows added after the LE bond (transport bridging, CTKD).
    Bridging,
    /// The bonded LE device's public identity address.
    LeIdentity,
    /// Read live over the cable (lockdown `BluetoothAddress`).
    Cable,
    /// Found by discovery (Settings > Bluetooth open on the iPhone).
    Discovery,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Bridging => "bridging",
            Source::LeIdentity => "le-identity",
            Source::Cable => "cable",
            Source::Discovery => "discovery",
        }
    }
}

/// `BluetoothAddressType`: 0 public, 1 random.
pub const ADDRESS_PUBLIC: i32 = 0;

/// The address to page: the one the cable gave (live from lockdown), else the LE identity when it
/// is public (an RPA or random static address is not the BR/EDR address).
pub fn pick_address(le: Option<(u64, i32)>, cable: Option<u64>) -> Option<(u64, Source)> {
    if let Some(a) = cable.filter(|a| *a != 0) {
        return Some((a, Source::Cable));
    }
    match le {
        Some((a, ADDRESS_PUBLIC)) if a != 0 => Some((a, Source::LeIdentity)),
        _ => None,
    }
}

/// A classic record as Windows shows it, for the log and the bridging pick.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Seen {
    pub addr: u64,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
}

/// The iPhone's classic record after the LE bond: an address Windows did not have paired before
/// the bond, paired now, or connected (the phone paged the PC) with the iPhone's name.
pub fn bridged(before: &[u64], s: &Seen, hint: &str) -> bool {
    if s.addr == 0 || before.contains(&s.addr) {
        return false;
    }
    let named = !hint.is_empty() && s.name.to_lowercase().contains(&hint.to_lowercase());
    (s.paired && (named || s.name.to_lowercase().contains("iphone"))) || (s.connected && named)
}

/// What the classic step does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Bridging made the classic pairing.
    Done(u64),
    /// Page this address and pair (the phone shows a request unless CTKD made the key).
    Pair(u64, Source),
    /// No address: discovery, with Settings > Bluetooth open on the iPhone.
    Settings,
}

pub fn next(bridged: Option<&Seen>, le: Option<(u64, i32)>, cable: Option<u64>) -> Next {
    match bridged {
        Some(s) if s.paired => Next::Done(s.addr),
        Some(s) => Next::Pair(s.addr, Source::Bridging),
        None => pick_address(le, cable).map(|(a, src)| Next::Pair(a, src)).unwrap_or(Next::Settings),
    }
}

/// The kinds the PC offers for classic pairing. ProvidePin is there for legacy PIN pairing only;
/// an iPhone uses Secure Simple Pairing (numeric comparison).
pub const OFFERED_KINDS: u32 = 1 | 2 | 4 | 8;

/// Legacy PIN answer when Windows asks for one (never seen with an iPhone).
pub const LEGACY_PIN: &str = "0000";

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use crate::bond::{self, Notes, PairNote};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};
    use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
    use windows::Foundation::TypedEventHandler;

    /// The bonded LE device's address and its type (0 public), once Windows resolved it.
    pub fn le_identity(addr: u64) -> Option<(u64, i32)> {
        crate::com::ensure_mta();
        let dev = BluetoothLEDevice::FromBluetoothAddressAsync(addr).ok()?.join().ok()?;
        let a = dev.BluetoothAddress().ok()?;
        let t = dev.BluetoothAddressType().ok()?.0;
        Some((a, t))
    }

    /// Windows has a paired classic record for `addr`.
    pub fn is_paired(addr: u64) -> bool {
        crate::com::ensure_mta();
        BluetoothDevice::FromBluetoothAddressAsync(addr)
            .and_then(|op| op.join())
            .and_then(|d| d.DeviceInformation())
            .and_then(|i| i.Pairing())
            .and_then(|p| p.IsPaired())
            .unwrap_or(false)
    }

    /// Any paired classic device whose name contains "iphone": its address.
    pub fn any_paired_iphone() -> Option<u64> {
        crate::hfp::builtin::btsock::iphone_bt_address().ok().flatten().map(|(a, _)| a)
    }

    /// Runs a device watcher on `selector` and returns the first device `pick` accepts, or None
    /// after `wait`. Event driven: no polling.
    fn watch_for(selector: &windows::core::HSTRING, wait: Duration, pick: impl Fn(&windows::core::HSTRING) -> Option<u64> + Send + Sync + Clone + 'static) -> Option<u64> {
        crate::com::ensure_mta();
        let watcher = DeviceInformation::CreateWatcherAqsFilter(selector).ok()?;
        let (tx, rx) = mpsc::channel::<windows::core::HSTRING>();
        let t1 = tx.clone();
        let added = TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(move |_, d: windows::core::Ref<DeviceInformation>| {
            if let Some(d) = d.as_ref() {
                if let Ok(id) = d.Id() {
                    let _ = t1.send(id);
                }
            }
            Ok(())
        });
        let updated = TypedEventHandler::<DeviceWatcher, DeviceInformationUpdate>::new(move |_, d: windows::core::Ref<DeviceInformationUpdate>| {
            if let Some(d) = d.as_ref() {
                if let Ok(id) = d.Id() {
                    let _ = tx.send(id);
                }
            }
            Ok(())
        });
        let a = watcher.Added(&added).ok()?;
        let u = watcher.Updated(&updated).ok();
        watcher.Start().ok()?;
        let deadline = std::time::Instant::now() + wait;
        let mut found = None;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left) {
                Ok(id) => {
                    if let Some(addr) = pick(&id) {
                        found = Some(addr);
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = watcher.Stop();
        let _ = watcher.RemoveAdded(a);
        if let Some(u) = u {
            let _ = watcher.RemoveUpdated(u);
        }
        found
    }

    fn classic_addr_of(id: &windows::core::HSTRING) -> Option<(u64, BluetoothDevice)> {
        let d = crate::devices::open_classic(id).ok()?;
        Some((d.BluetoothAddress().ok()?, d))
    }

    fn seen_of(id: &windows::core::HSTRING) -> Option<super::Seen> {
        let (addr, d) = classic_addr_of(id)?;
        Some(super::Seen {
            addr,
            name: d.Name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            paired: d.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.IsPaired()).unwrap_or(false),
            connected: d.ConnectionStatus().map(|c| c == windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected).unwrap_or(false),
        })
    }

    /// Every paired classic record now.
    pub fn paired_list() -> Vec<super::Seen> {
        crate::com::ensure_mta();
        let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(true) else { return Vec::new() };
        let Ok(all) = DeviceInformation::FindAllAsyncAqsFilter(&sel).and_then(|op| op.join()) else { return Vec::new() };
        all.into_iter().filter_map(|d| d.Id().ok()).filter_map(|id| seen_of(&id)).collect()
    }

    /// Paired classic records whose class of device is a phone. An iPhone's classic name is the
    /// one set in Settings > General > About > Name, even where iOS gives apps a generic one.
    pub fn paired_phones() -> Vec<super::Seen> {
        use windows::Devices::Bluetooth::BluetoothMajorClass;
        crate::com::ensure_mta();
        let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(true) else { return Vec::new() };
        let Ok(all) = DeviceInformation::FindAllAsyncAqsFilter(&sel).and_then(|op| op.join()) else { return Vec::new() };
        all.into_iter()
            .filter_map(|d| d.Id().ok())
            .filter_map(|id| classic_addr_of(&id))
            .filter(|(_, d)| d.ClassOfDevice().and_then(|c| c.MajorClass()).is_ok_and(|m| m == BluetoothMajorClass::Phone))
            .map(|(addr, d)| super::Seen {
                addr,
                name: d.Name().map(|n| n.to_string_lossy()).unwrap_or_default(),
                paired: true,
                connected: d.ConnectionStatus().map(|c| c == windows::Devices::Bluetooth::BluetoothConnectionStatus::Connected).unwrap_or(false),
            })
            .collect()
    }

    /// Waits (at most `wait`) for the classic record bridging makes (see [`super::bridged`]),
    /// watching paired and unpaired records at once. Returns it and every record seen meanwhile.
    pub fn wait_bridged(before: &[u64], hint: &str, wait: Duration) -> (Option<super::Seen>, Vec<super::Seen>) {
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<super::Seen>>> = Arc::default();
        let (tx, rx) = mpsc::channel::<Option<u64>>();
        for paired in [true, false] {
            let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(paired) else {
                let _ = tx.send(None);
                continue;
            };
            let (before, hint, log, tx) = (before.to_vec(), hint.to_string(), log.clone(), tx.clone());
            let _ = std::thread::Builder::new().name("bt-bridged".into()).spawn(move || {
                let found = watch_for(&sel, wait, move |id| {
                    let s = seen_of(id)?;
                    let hit = super::bridged(&before, &s, &hint);
                    let mut l = log.lock().unwrap_or_else(|e| e.into_inner());
                    if !l.contains(&s) {
                        l.push(s.clone());
                    }
                    hit.then_some(s.addr)
                });
                let _ = tx.send(found);
            });
        }
        drop(tx);
        let mut hit = None;
        // the first watcher that finds it wins; the other ends at its own deadline
        while let Ok(r) = rx.recv() {
            if let Some(a) = r {
                hit = Some(a);
                break;
            }
        }
        let l = log.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut found = hit.and_then(|a| l.iter().rev().find(|s| s.addr == a).cloned());
        // paired a moment after it was seen connected
        if let Some(s) = found.as_mut() {
            s.paired |= is_paired(s.addr);
        }
        (found, l)
    }

    /// Waits (at most `wait`) for a paired classic record for `addr` to appear: CTKD derives it
    /// from the LE bond, and Windows adds the record a moment later.
    pub fn wait_paired(addr: u64, wait: Duration) -> bool {
        if is_paired(addr) {
            return true;
        }
        let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(true) else { return false };
        let found = watch_for(&sel, wait, move |id| classic_addr_of(id).filter(|(a, _)| *a == addr).map(|(a, _)| a));
        found.is_some() || is_paired(addr)
    }

    /// Discovery, last resort: an unpaired classic device whose name contains `hint` (any case),
    /// seen while the iPhone shows Settings > Bluetooth (it is discoverable only there).
    pub fn discover(hint: &str, wait: Duration) -> Option<u64> {
        let Ok(sel) = BluetoothDevice::GetDeviceSelectorFromPairingState(false) else { return None };
        let hint = hint.to_ascii_lowercase();
        watch_for(&sel, wait, move |id| {
            let (a, d) = classic_addr_of(id)?;
            let name = d.Name().ok()?.to_string().to_ascii_lowercase();
            name.contains(&hint).then_some(a)
        })
    }

    /// Pages `addr` and pairs over BR/EDR, accepting every ceremony on the PC side (the user taps
    /// Pair on the iPhone once). Through the process's pairing gate, so it never overlaps the LE
    /// pairing. Windows ends the ceremony itself (at least 30 s for the tap).
    pub fn pair(addr: u64, notes: &Notes) -> Result<(), String> {
        bond::GATE.run(bond::PAIR_WAIT, || pair_now(addr, notes)).result()
    }

    fn pair_now(addr: u64, notes: &Notes) -> Result<(), String> {
        crate::bond::may_pair()?;
        use windows::Devices::Enumeration::{DeviceInformationCustomPairing, DevicePairingKinds, DevicePairingProtectionLevel, DevicePairingRequestedEventArgs};
        crate::com::ensure_mta();
        let fail = |e: windows::core::Error| format!("Bluetooth pairing for calls: {e}");
        let dev = BluetoothDevice::FromBluetoothAddressAsync(addr).and_then(|op| op.join()).map_err(fail)?;
        let pairing = dev.DeviceInformation().and_then(|i| i.Pairing()).map_err(fail)?;
        if pairing.IsPaired().unwrap_or(false) {
            return Ok(());
        }
        let custom = pairing.Custom().map_err(fail)?;
        // this pairing's own handler answers, not the auth guard
        let _aside = crate::authguard::step_aside();
        let n = notes.clone();
        let handler = TypedEventHandler::<DeviceInformationCustomPairing, DevicePairingRequestedEventArgs>::new(move |_, a: windows::core::Ref<DevicePairingRequestedEventArgs>| {
            if let Some(a) = a.as_ref() {
                let c = bond::ceremony(a.PairingKind().map(|k| k.0).unwrap_or(1));
                let pin = a.Pin().ok().map(|p| p.to_string()).filter(|p| !p.is_empty());
                if c == bond::Ceremony::ProvidePin {
                    n(PairNote::Asking);
                    let _ = a.AcceptWithPin(&windows::core::HSTRING::from(super::LEGACY_PIN));
                } else {
                    n(bond::note_for(c, pin));
                    let _ = a.Accept();
                }
            }
            Ok(())
        });
        let token = custom.PairingRequested(&handler).map_err(fail)?;
        notes(PairNote::Asking);
        let status = custom
            .PairWithProtectionLevelAsync(DevicePairingKinds(super::OFFERED_KINDS), DevicePairingProtectionLevel::Default)
            .and_then(|op| op.join())
            .and_then(|r| r.Status())
            .map(|s| s.0)
            .map_err(fail);
        let _ = custom.RemovePairingRequested(token);
        match status {
            Ok(s) => {
                notes(PairNote::Done { paired: bond::paired(s), status: bond::status_name(s).into() });
                if bond::paired(s) {
                    Ok(())
                } else {
                    Err(bond::failure_text(s))
                }
            }
            Err(e) => {
                notes(PairNote::Done { paired: false, status: e.clone() });
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_public_identity_is_paged() {
        assert_eq!(pick_address(Some((0xA4C3F0112233, 0)), None), Some((0xA4C3F0112233, Source::LeIdentity)));
        // a random (RPA or static) address is not the BR/EDR address: the test phone had
        // LE 00:11:22:33:44:55 (type 1) and a different classic address
        assert_eq!(pick_address(Some((0x650000000002, 1)), None), None);
        assert_eq!(pick_address(Some((0x5A0000000001, 1)), Some(7)), Some((7, Source::Cable)));
        // the cable's address (lockdown) wins over the LE identity
        assert_eq!(pick_address(Some((9, 0)), Some(7)), Some((7, Source::Cable)));
        assert_eq!(pick_address(None, Some(0)), None);
        assert_eq!(Source::Discovery.name(), "discovery");
        assert_eq!(Source::Bridging.name(), "bridging");
    }

    fn seen(addr: u64, name: &str, paired: bool, connected: bool) -> Seen {
        Seen { addr, name: name.into(), paired, connected }
    }

    #[test]
    fn bridging_picks_the_new_iphone_record() {
        let before = [0x111111111111u64];
        // the record bridging made: new and paired
        assert!(bridged(&before, &seen(0xF80000000001, "Sam's iPhone", true, true), "Sam's iPhone"));
        // paired with an iPhone name though the LE name is unknown
        assert!(bridged(&before, &seen(0xF80000000001, "iPhone", true, false), ""));
        // connected, not paired yet, with the LE name: paired by the PC next
        assert!(bridged(&before, &seen(0xF80000000001, "Sam's iPhone", false, true), "sam's iphone"));
        // a record paired before the bond, a speaker, an unconnected stranger
        assert!(!bridged(&before, &seen(0x111111111111, "Sam's iPhone", true, true), "Sam's iPhone"));
        assert!(!bridged(&before, &seen(0x222222222222, "Speaker", true, true), "Sam's iPhone"));
        assert!(!bridged(&before, &seen(0x333333333333, "Sam's iPhone", false, false), "Sam's iPhone"));
        assert!(!bridged(&before, &seen(0x444444444444, "Other iPhone", false, true), ""));
    }

    #[test]
    fn classic_falls_back_from_bridging_to_the_cable_to_settings() {
        let b = seen(0xF80000000001, "iPhone", true, true);
        assert_eq!(next(Some(&b), None, Some(7)), Next::Done(0xF80000000001));
        let c = Seen { paired: false, ..b.clone() };
        assert_eq!(next(Some(&c), None, Some(7)), Next::Pair(0xF80000000001, Source::Bridging));
        assert_eq!(next(None, Some((0x650000000002, 1)), Some(7)), Next::Pair(7, Source::Cable));
        assert_eq!(next(None, Some((9, 0)), None), Next::Pair(9, Source::LeIdentity));
        // a failed run seen in practice: random LE identity, no cable
        assert_eq!(next(None, Some((0x650000000002, 1)), None), Next::Settings);
    }

    #[test]
    fn every_ssp_ceremony_is_offered() {
        for k in [1u32, 2, 4, 8] {
            assert_eq!(OFFERED_KINDS & k, k);
        }
    }
}
