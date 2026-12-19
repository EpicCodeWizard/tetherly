//! LE pairing with the phone, for the Tetherly GATT service. Its data and coordination
//! characteristics require encryption, and Windows does not start LE pairing by itself when a
//! GATT access is refused: an iPhone paired over classic Bluetooth only has no LE bond, so every
//! access fails with `AccessDenied`. [`pair_le`] then pairs from the PC
//! (`DeviceInformation.Pairing.Custom.PairWithProtectionLevelAsync`), accepting the ceremony the
//! stack picks: Just Works (`ConfirmOnly`), numeric comparison (`ConfirmPinMatch`, the iPhone shows
//! the code and a Pair button) or passkey display (`DisplayPin`, the iPhone asks for the code). The
//! iPhone shows its own pairing request, which the user accepts. It only sees the PC's request
//! while the Tetherly app advertises (in the foreground), so the UI says so on failure.
//!
//! The decisions and texts are plain functions (tested on any host); the WinRT part is Windows only.

/// What the UI shows while pairing runs, and its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairNote {
    /// The PC asked; the iPhone shows a pairing request.
    Asking,
    /// Numeric comparison: the iPhone shows this code with a Pair button.
    Confirm { pin: Option<String> },
    /// Passkey: the iPhone asks for this code.
    Enter { pin: String },
    /// Pairing ended.
    Done { paired: bool, status: String },
}

impl PairNote {
    /// One short line for the UI; None once pairing ended.
    pub fn text(&self) -> Option<String> {
        match self {
            PairNote::Asking => Some("Accept the pairing request on the iPhone".into()),
            PairNote::Confirm { pin: Some(p) } => Some(format!("Tap Pair on the iPhone (code {p})")),
            PairNote::Confirm { pin: None } => Some("Tap Pair on the iPhone".into()),
            PairNote::Enter { pin } => Some(format!("Enter {pin} on the iPhone")),
            PairNote::Done { .. } => None,
        }
    }
}

/// Where the pairing notes go (the data link's status). Called on WinRT threads.
pub type Notes = std::sync::Arc<dyn Fn(PairNote) + Send + Sync>;

pub fn no_notes() -> Notes {
    std::sync::Arc::new(|_| {})
}

/// The pairing ceremony Windows asks the app to handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ceremony {
    ConfirmOnly,
    ConfirmPinMatch,
    DisplayPin,
    ProvidePin,
    Other,
}

/// `DevicePairingKinds` values.
pub fn ceremony(kind: u32) -> Ceremony {
    match kind {
        1 => Ceremony::ConfirmOnly,
        2 => Ceremony::DisplayPin,
        4 => Ceremony::ProvidePin,
        8 => Ceremony::ConfirmPinMatch,
        _ => Ceremony::Other,
    }
}

/// The kinds the PC offers: Just Works, numeric comparison, and showing a passkey. Entering a code
/// the phone shows is left out: the iPhone never shows one to a PC that can display.
pub const OFFERED_KINDS: u32 = 1 | 2 | 8;

/// Whether the PC accepts the ceremony at once (the user confirms on the iPhone).
pub fn accept(c: Ceremony) -> bool {
    matches!(c, Ceremony::ConfirmOnly | Ceremony::ConfirmPinMatch | Ceremony::DisplayPin)
}

/// The note for a ceremony the PC accepted.
pub fn note_for(c: Ceremony, pin: Option<String>) -> PairNote {
    match (c, pin) {
        (Ceremony::ConfirmPinMatch, pin) => PairNote::Confirm { pin },
        (Ceremony::DisplayPin, Some(pin)) => PairNote::Enter { pin },
        _ => PairNote::Asking,
    }
}

/// `DevicePairingResultStatus` names.
pub fn status_name(s: i32) -> &'static str {
    match s {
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
    }
}

pub fn paired(s: i32) -> bool {
    s == 0 || s == 3
}

/// The phone cannot meet authenticated encryption (MITM protection): try encryption only.
pub fn try_lower_protection(s: i32) -> bool {
    s == 11
}

/// The UI text for a pairing that failed with status `s`.
pub fn failure_text(s: i32) -> String {
    match s {
        // the iPhone did not answer or the user declined
        4 | 7 | 9 | 14 | 17 => "Bluetooth pairing was not accepted on the iPhone: open Tetherly there and tap Pair".into(),
        // the phone is not reachable over LE now: its app does not advertise
        1 | 6 | 10 => "Open Tetherly on the iPhone to finish Bluetooth pairing".into(),
        15 => "Bluetooth pairing is already running: accept it on the iPhone".into(),
        _ => format!("Bluetooth pairing failed ({})", status_name(s)),
    }
}

/// The scan found no advertisement. Without an LE bond the phone can only be reached while its app
/// advertises in the foreground; with one Windows also finds it in the background.
pub fn not_advertising_text(bonded: bool) -> String {
    if bonded {
        "the phone's Tetherly app is not advertising: open it on the phone".into()
    } else {
        "Open Tetherly on the iPhone to finish Bluetooth pairing".into()
    }
}

/// How long a connect waits for a pairing another caller runs before giving up on it. Well past
/// the 30 s the user gets to tap Pair on the iPhone (the SMP timeout), so a waiter never gives up
/// on a pairing that is still going.
pub const PAIR_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// One LE pairing at a time, for the whole process. A second caller (the background retry, another
/// workflow, the control channel) never starts or cancels a pairing beside the one in flight: it
/// waits for it and takes its outcome. Starting a second `PairAsync` makes Windows fail it with
/// `OperationAlreadyInProgress`, and removing the bond under a running one cancels that one.
pub struct PairGate {
    st: std::sync::Mutex<GateSt>,
    cv: std::sync::Condvar,
}

struct GateSt {
    running: bool,
    /// Pairings that ended, so a waiter knows the one it waited for ended.
    ended: u64,
    last: Option<Result<(), String>>,
}

/// What [`PairGate::run`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gated {
    /// No pairing was in flight: this caller paired.
    Ran(Result<(), String>),
    /// Another pairing was in flight: this caller waited for it and got its outcome.
    Joined(Result<(), String>),
}

impl Gated {
    pub fn result(self) -> Result<(), String> {
        match self {
            Gated::Ran(r) | Gated::Joined(r) => r,
        }
    }
}

/// The text for a waiter whose wait ran out.
pub const STILL_PAIRING: &str = "Bluetooth pairing is already running: accept it on the iPhone";

impl PairGate {
    pub const fn new() -> PairGate {
        PairGate { st: std::sync::Mutex::new(GateSt { running: false, ended: 0, last: None }), cv: std::sync::Condvar::new() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateSt> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pairing is in flight.
    pub fn busy(&self) -> bool {
        self.lock().running
    }

    /// Runs `pair` when no pairing is in flight; otherwise waits (at most `wait`) for the one in
    /// flight to end and returns its outcome without starting another.
    pub fn run(&self, wait: std::time::Duration, pair: impl FnOnce() -> Result<(), String>) -> Gated {
        {
            let mut g = self.lock();
            if g.running {
                return Gated::Joined(self.wait_locked(g, wait).unwrap_or_else(|| Err(STILL_PAIRING.into())));
            }
            g.running = true;
        }
        // released even if `pair` panics, so no caller waits forever
        struct Release<'a>(&'a PairGate, Option<Result<(), String>>);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                let mut g = self.0.lock();
                g.running = false;
                g.ended += 1;
                g.last = Some(self.1.take().unwrap_or_else(|| Err("Bluetooth pairing failed".into())));
                self.0.cv.notify_all();
            }
        }
        let mut rel = Release(self, None);
        let r = pair();
        rel.1 = Some(r.clone());
        drop(rel);
        Gated::Ran(r)
    }

    /// Waits (at most `wait`) for the pairing in flight; None when none is in flight or the wait
    /// ran out.
    pub fn wait(&self, wait: std::time::Duration) -> Option<Result<(), String>> {
        let g = self.lock();
        if !g.running {
            return None;
        }
        self.wait_locked(g, wait)
    }

    fn wait_locked(&self, g: std::sync::MutexGuard<'_, GateSt>, wait: std::time::Duration) -> Option<Result<(), String>> {
        let ended = g.ended;
        let (g, _) = self.cv.wait_timeout_while(g, wait, |s| s.ended == ended).unwrap_or_else(|e| e.into_inner());
        (g.ended != ended).then(|| g.last.clone().unwrap_or(Ok(())))
    }
}

impl Default for PairGate {
    fn default() -> Self {
        PairGate::new()
    }
}

/// The process's one pairing gate.
pub static GATE: PairGate = PairGate::new();

/// The owner's rule: the PC and the phone pair exactly once, in setup's pairing step. Open only
/// while that step runs (`setup_gatt::bond`); every other path that could start a pairing (the
/// data link, notifications, the speaker, a classic page) is refused instead of asking the user
/// again.
static SETUP_PAIRING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Opens or closes the one pairing window (setup's pairing step only).
pub fn allow_setup_pairing(on: bool) {
    SETUP_PAIRING.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// Err unless setup's pairing step is running.
pub fn may_pair() -> Result<(), String> {
    if SETUP_PAIRING.load(std::sync::atomic::Ordering::SeqCst) {
        Ok(())
    } else {
        Err("Pairing only happens in setup".into())
    }
}

/// An LE pairing with the phone is in flight now.
pub fn pairing_now() -> bool {
    GATE.busy()
}

/// ATT error codes that say the link lacks the security a bond gives: insufficient
/// authentication (0x05), authorization (0x08), encryption key size (0x0C), encryption (0x0F).
pub fn att_security_error(code: u8) -> bool {
    matches!(code, 0x05 | 0x08 | 0x0C | 0x0F)
}

/// Why the phone refused a GATT access to its encrypted characteristics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Definitely for security: `AccessDenied`, or a protocol error with an ATT security code.
    Security,
    /// A protocol error with another code or none: the phone's GATT server restarting, the app
    /// going to the background, a dropped link. Says nothing about the bond.
    Unclear,
}

/// The refusal behind a GATT status: `access_denied` for `AccessDenied`, else the protocol
/// error's ATT code when the stack gave one.
pub fn refused(access_denied: bool, att: Option<u8>) -> Refused {
    if access_denied || att.is_some_and(att_security_error) {
        Refused::Security
    } else {
        Refused::Unclear
    }
}

/// How many times a bonded connect tries again (after [`BONDED_RETRY_GAP`]) before deciding.
/// Windows encrypts with the bond on its own after the first refusal; the phone's GATT server
/// may still be coming up after the app returned to the foreground.
pub const BONDED_RETRIES: u32 = 2;
pub const BONDED_RETRY_GAP: std::time::Duration = std::time::Duration::from_millis(1500);

/// What a connect does about a refused access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondStep {
    /// No LE bond yet: pair.
    Pair,
    /// Bonded: wait [`BONDED_RETRY_GAP`] and try again with the bond.
    Retry,
    /// Bonded, refused for security on every try while the phone's app is in the foreground:
    /// the phone forgot the PC. Remove the bond and pair again.
    Repair,
    /// Bonded, refused for an unclear reason or with the app in the background: keep the bond
    /// and fail this connect; a later one uses the bond.
    Keep,
}

/// The decision for a refused access (`tries`: the refusals so far in this connect, from 1;
/// `foreground`: the phone's Tetherly app advertises now). A bond is only ever removed on a
/// definite security refusal with the app in the foreground, never on a transient error.
pub fn bond_step(bonded: bool, why: Refused, tries: u32, foreground: bool) -> BondStep {
    if !bonded {
        BondStep::Pair
    } else if tries <= BONDED_RETRIES {
        BondStep::Retry
    } else if why == Refused::Security && foreground {
        BondStep::Repair
    } else {
        BondStep::Keep
    }
}

/// The text for a bonded connect that was refused and kept its bond.
pub const KEPT_BOND_TEXT: &str = "the phone refused the Bluetooth link for now: open Tetherly on the iPhone";

/// The device has an LE bond with this PC.
#[cfg(windows)]
pub fn is_bonded(dev: &windows::Devices::Bluetooth::BluetoothLEDevice) -> bool {
    dev.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.IsPaired()).unwrap_or(false)
}

/// Removes the PC's LE bond with the phone ([`BondStep::Repair`] only, through [`repair_le`]).
#[cfg(windows)]
fn unpair(dev: &windows::Devices::Bluetooth::BluetoothLEDevice) {
    if let Ok(p) = dev.DeviceInformation().and_then(|i| i.Pairing()) {
        let _ = p.UnpairAsync().and_then(|op| op.join());
    }
}

/// Pairs the PC with the phone over LE (see the module text), through [`GATE`]: when another
/// pairing is in flight this waits for it and returns its outcome instead. Blocking: call from an
/// MTA thread. Never removes an existing bond (see [`unpair`]); a device that is already bonded
/// counts as paired. No timeout of its own: Windows ends the ceremony (at least 30 s for the
/// user to tap Pair on the iPhone).
#[cfg(windows)]
pub fn pair_le(dev: &windows::Devices::Bluetooth::BluetoothLEDevice, notes: &Notes) -> Result<(), String> {
    GATE.run(PAIR_WAIT, || pair_le_now(dev, notes)).result()
}

/// [`BondStep::Repair`]: removes the bond the phone refuses and pairs again, both inside [`GATE`]
/// so the removal never lands under another caller's pairing.
#[cfg(windows)]
pub fn repair_le(dev: &windows::Devices::Bluetooth::BluetoothLEDevice, notes: &Notes) -> Result<(), String> {
    GATE.run(PAIR_WAIT, || {
        unpair(dev);
        pair_le_now(dev, notes)
    })
    .result()
}

#[cfg(windows)]
fn pair_le_now(dev: &windows::Devices::Bluetooth::BluetoothLEDevice, notes: &Notes) -> Result<(), String> {
    use windows::Devices::Enumeration::{DeviceInformationCustomPairing, DevicePairingKinds, DevicePairingProtectionLevel, DevicePairingRequestedEventArgs};
    use windows::Foundation::TypedEventHandler;
    let info = dev.DeviceInformation().map_err(|e| format!("Bluetooth pairing: {e}"))?;
    let pairing = info.Pairing().map_err(|e| format!("Bluetooth pairing: {e}"))?;
    // bonded meanwhile (another caller's pairing ended just before this one started)
    if pairing.IsPaired().unwrap_or(false) {
        return Ok(());
    }
    may_pair()?;
    let custom = pairing.Custom().map_err(|e| format!("Bluetooth pairing: {e}"))?;
    let n = notes.clone();
    let handler = TypedEventHandler::<DeviceInformationCustomPairing, DevicePairingRequestedEventArgs>::new(move |_, a: windows::core::Ref<DevicePairingRequestedEventArgs>| {
        if let Some(a) = a.as_ref() {
            let c = ceremony(a.PairingKind().map(|k| k.0).unwrap_or(1));
            let pin = a.Pin().ok().map(|p| p.to_string()).filter(|p| !p.is_empty());
            if accept(c) {
                n(note_for(c, pin));
                // the PC's side of every offered ceremony: the user confirms on the iPhone
                let _ = a.Accept();
            }
        }
        Ok(())
    });
    let token = custom.PairingRequested(&handler).map_err(|e| format!("Bluetooth pairing: {e}"))?;
    notes(PairNote::Asking);
    let kinds = DevicePairingKinds(OFFERED_KINDS);
    let run = |level| -> Result<i32, String> {
        let r = custom.PairWithProtectionLevelAsync(kinds, level).and_then(|op| op.join()).map_err(|e| format!("Bluetooth pairing: {e}"))?;
        r.Status().map(|s| s.0).map_err(|e| format!("Bluetooth pairing: {e}"))
    };
    let mut status = run(DevicePairingProtectionLevel::EncryptionAndAuthentication);
    if matches!(status, Ok(s) if try_lower_protection(s)) {
        status = run(DevicePairingProtectionLevel::Encryption);
    }
    let _ = custom.RemovePairingRequested(token);
    match status {
        Ok(s) => {
            notes(PairNote::Done { paired: paired(s), status: status_name(s).into() });
            if paired(s) {
                Ok(())
            } else {
                Err(failure_text(s))
            }
        }
        Err(e) => {
            notes(PairNote::Done { paired: false, status: e.clone() });
            Err(e)
        }
    }
}

// ---- removing the phone ("Pair an iPhone" replaces the one set up) ----

/// A paired LE record, as [`phone_le_targets`] sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeRecord {
    pub id: String,
    pub name: String,
}

/// The remote address in an LE device id (`BluetoothLE#BluetoothLE<pc>-<phone>`).
pub fn le_id_address(id: &str) -> Option<u64> {
    let tail = id.rsplit_once('-')?.1;
    let hex: String = tail.chars().filter(|c| *c != ':').collect();
    if hex.len() != 12 {
        return None;
    }
    u64::from_str_radix(&hex, 16).ok().filter(|a| *a != 0)
}

/// The LE bonds that are the set-up phone's, and only those: the bond setup made (`hint`, the
/// notifications device), and any paired record with the classic pairing's address or name (one
/// phone, CTKD) or the address the phone last opened the link from. Other devices stay paired.
pub fn phone_le_targets(records: &[LeRecord], hint: Option<&str>, classic: Option<(u64, &str)>, last: Option<u64>) -> Vec<String> {
    let mut out: Vec<String> = hint.map(str::to_string).into_iter().collect();
    for r in records {
        let addr = le_id_address(&r.id);
        let mine = classic.is_some_and(|(a, n)| addr == Some(a) || (!n.trim().is_empty() && r.name.trim() == n.trim()))
            || (last.is_some() && addr == last);
        if mine && !out.iter().any(|o| o.eq_ignore_ascii_case(&r.id)) {
            out.push(r.id.clone());
        }
    }
    out
}

/// What [`forget_phone`] removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Forgotten {
    /// LE device ids unpaired (or already gone).
    pub le: Vec<String>,
    /// The classic record's address, when there was one.
    pub classic: Option<u64>,
    /// What could not be removed, in plain words.
    pub errors: Vec<String>,
}

/// Plain words for an unpairing that did not end unpaired (`DeviceUnpairingResultStatus`).
pub fn unpair_failure_text(status: i32) -> String {
    match status {
        2 => "Windows is already removing it".into(),
        3 => "Windows refused access".into(),
        _ => format!("Windows could not remove it (status {status})"),
    }
}

/// The classic records that are the same phone as the LE bonds being removed: its address, or
/// its name when no other paired classic record has that name. A name two records share (two
/// phones called "iPhone") says nothing, so neither goes by name. Any other phone stays paired.
pub fn classic_targets(classic: &[(u64, String)], le_addrs: &[u64], le_names: &[String]) -> Vec<u64> {
    let mut out = Vec::new();
    for (addr, name) in classic {
        let n = name.trim();
        let unique = !n.is_empty() && classic.iter().filter(|(_, o)| o.trim() == n).count() == 1;
        let by_name = unique && le_names.iter().any(|l| l.trim() == n);
        if (le_addrs.contains(addr) || by_name) && !out.contains(addr) {
            out.push(*addr);
        }
    }
    out
}

/// What the app knows of its own phone apart from the LE records: the classic address (the
/// cable's lockdown `BluetoothAddress`, kept in `identity.json`) and the names it was seen with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownPhone {
    pub classic: Vec<u64>,
    pub names: Vec<String>,
}

/// The classic records of Tetherly's phone: [`classic_targets`] on the LE bonds being removed,
/// plus the known phone's own address and names. An iPhone's LE record has a random address and
/// often a junk name ("4"), so the LE side alone may match nothing.
pub fn phone_classic_targets(classic: &[(u64, String)], le_addrs: &[u64], le_names: &[String], phone: &KnownPhone) -> Vec<u64> {
    let addrs: Vec<u64> = le_addrs.iter().chain(&phone.classic).copied().collect();
    let names: Vec<String> = le_names.iter().chain(&phone.names).cloned().collect();
    classic_targets(classic, &addrs, &names)
}

/// A phone that bonded and then wrote a code this PC does not show: its LE record, the classic
/// records [`classic_targets`] says are the same phone, and their CTKD LE records. Nothing that is
/// (or matches) a phone in `keep` (the LE ids of Tetherly's own phone) is ever a target, so the
/// phone being set up, or set up before, stays paired. Returns (LE ids, classic addresses).
pub fn stray_targets(records: &[LeRecord], classic: &[(u64, String)], device: &str, keep: &[String]) -> (Vec<String>, Vec<u64>) {
    if keep.iter().any(|k| k.eq_ignore_ascii_case(device)) {
        return (Vec::new(), Vec::new());
    }
    let name_of = |id: &str| records.iter().find(|r| r.id.eq_ignore_ascii_case(id)).map(|r| r.name.trim().to_string()).filter(|n| !n.is_empty());
    let keep_addrs: Vec<u64> = keep.iter().filter_map(|k| le_id_address(k)).collect();
    let keep_names: Vec<String> = keep.iter().filter_map(|k| name_of(k)).collect();
    let kept_classic = classic_targets(classic, &keep_addrs, &keep_names);
    let addrs: Vec<u64> = le_id_address(device).into_iter().filter(|a| !keep_addrs.contains(a)).collect();
    let names: Vec<String> = name_of(device).into_iter().filter(|n| !keep_names.contains(n)).collect();
    let ctargets: Vec<u64> = classic_targets(classic, &addrs, &names).into_iter().filter(|a| !kept_classic.contains(a)).collect();
    let mut le = vec![device.to_string()];
    for a in &ctargets {
        let n = classic.iter().find(|(c, _)| c == a).map(|(_, n)| n.as_str()).unwrap_or("");
        for id in phone_le_targets(records, None, Some((*a, n)), None) {
            let kept = keep.iter().any(|k| k.eq_ignore_ascii_case(&id)) || le_id_address(&id).is_some_and(|x| keep_addrs.contains(&x));
            if !kept && !le.iter().any(|t| t.eq_ignore_ascii_case(&id)) {
                le.push(id);
            }
        }
    }
    (le, ctargets)
}

/// Removes this PC's pairings with the set-up phone: the bond setup made (the notifications
/// device), the record the link last used, and that phone's classic record (see
/// [`classic_targets`]), then forgets the notifications device. Nothing else is unpaired. No
/// elevation: `DeviceInformationPairing.UnpairAsync` as the user. Blocking.
#[cfg(windows)]
pub fn forget_phone() -> Forgotten {
    forget_tetherly_phone(&[], true, &KnownPhone::default())
}

/// Removes Tetherly's phone and only it: the LE bonds in `known` (the records that wrote this
/// PC's setup code; only a phone running Tetherly does that), with `current` also the bond setup
/// made and the link's last address, then the classic record of the same phone and its CTKD LE
/// record. `phone`: the known phone's classic address and names, which find its classic record
/// when the LE side does not ([`phone_classic_targets`]). Never "any paired iPhone": other
/// phones paired with this PC are never touched.
#[cfg(windows)]
pub fn forget_tetherly_phone(known: &[String], current: bool, phone: &KnownPhone) -> Forgotten {
    use windows::Devices::Bluetooth::BluetoothDevice;
    use windows::Devices::Enumeration::DeviceUnpairingResultStatus as S;
    use windows::core::HSTRING;
    crate::com::ensure_mta();
    let mut out = Forgotten::default();
    let records: Vec<LeRecord> = crate::devices::find_le_by_pairing(true)
        .unwrap_or_default()
        .iter()
        .filter_map(|d| Some(LeRecord { id: d.Id().ok()?.to_string(), name: d.Name().map(|n| n.to_string()).unwrap_or_default() }))
        .collect();
    let paired = |id: &str| records.iter().any(|r| r.id.eq_ignore_ascii_case(id));
    // the phone's own LE records: tried even when already gone (that reads AlreadyUnpaired)
    let hint = if current { crate::ancs::pairing::hint().map(|h| h.id) } else { None };
    let last = if current { crate::link_gatt::last_address() } else { None };
    let mut seeds = phone_le_targets(&records, hint.as_deref(), None, last);
    for id in known {
        if paired(id) && !seeds.iter().any(|s| s.eq_ignore_ascii_case(id)) {
            seeds.push(id.clone());
        }
    }
    let addrs: Vec<u64> = seeds.iter().filter_map(|id| le_id_address(id)).collect();
    let names: Vec<String> = seeds
        .iter()
        .filter_map(|id| records.iter().find(|r| r.id.eq_ignore_ascii_case(id)))
        .map(|r| r.name.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    let classic: Vec<(u64, String)> = BluetoothDevice::GetDeviceSelectorFromPairingState(true)
        .ok()
        .and_then(|sel| crate::devices::find_all(&sel).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|d| {
            let addr = d.Id().ok().and_then(|i| crate::devices::open_classic(&i).ok()).and_then(|b| b.BluetoothAddress().ok())?;
            Some((addr, d.Name().map(|n| n.to_string()).unwrap_or_default()))
        })
        .collect();
    let ctargets = phone_classic_targets(&classic, &addrs, &names, phone);
    // the same phone's CTKD LE record (the classic address or name)
    let mut le_targets = seeds;
    for a in &ctargets {
        let n = classic.iter().find(|(c, _)| c == a).map(|(_, n)| n.as_str()).unwrap_or("");
        for id in phone_le_targets(&records, None, Some((*a, n)), None) {
            if !le_targets.iter().any(|t| t.eq_ignore_ascii_case(&id)) {
                le_targets.push(id);
            }
        }
    }
    let mut note = |what: &str, r: windows::core::Result<S>| -> bool {
        match r {
            Ok(s) if s == S::Unpaired || s == S::AlreadyUnpaired => true,
            Ok(s) => {
                out.errors.push(format!("{what}: {}", unpair_failure_text(s.0)));
                false
            }
            Err(e) => {
                out.errors.push(format!("{what}: {}", e.message()));
                false
            }
        }
    };
    let mut le = Vec::new();
    for id in le_targets {
        if note("Bluetooth LE pairing", crate::devices::unpair(&HSTRING::from(id.as_str()), true)) {
            le.push(id);
        }
    }
    for a in &ctargets {
        let info = BluetoothDevice::FromBluetoothAddressAsync(*a).and_then(|op| op.join()).and_then(|d| d.DeviceInformation());
        note("Bluetooth pairing", info.and_then(|i| crate::devices::unpair_info(&i, true)));
    }
    out.le = le;
    out.classic = ctargets.first().copied();
    if current {
        crate::ancs::pairing::forget_hint();
    }
    crate::btlog::log(serde_json::json!({
        "forget_tetherly_phone": {
            "known": known,
            "current": current,
            "known_classic": phone.classic.iter().map(|a| crate::addr::format_bt_address(*a)).collect::<Vec<_>>(),
            "known_names": phone.names,
            "le": out.le,
            "classic": ctargets.iter().map(|a| crate::addr::format_bt_address(*a)).collect::<Vec<_>>(),
            "classic_candidates": classic.len(),
            "classic_records": classic.iter().map(|(a, n)| format!("{} {n}", crate::addr::format_bt_address(*a))).collect::<Vec<_>>(),
            "errors": out.errors,
        }
    }));
    out
}

/// Removes the pairings of a phone that bonded and then wrote a wrong code ([`stray_targets`]):
/// only that phone's records, never one of `keep`'s. No elevation. Blocking.
#[cfg(windows)]
pub fn forget_stray_phone(device: &str, keep: &[String]) -> Forgotten {
    use windows::Devices::Bluetooth::BluetoothDevice;
    use windows::Devices::Enumeration::DeviceUnpairingResultStatus as S;
    use windows::core::HSTRING;
    crate::com::ensure_mta();
    let mut out = Forgotten::default();
    let records: Vec<LeRecord> = crate::devices::find_le_by_pairing(true)
        .unwrap_or_default()
        .iter()
        .filter_map(|d| Some(LeRecord { id: d.Id().ok()?.to_string(), name: d.Name().map(|n| n.to_string()).unwrap_or_default() }))
        .collect();
    let classic: Vec<(u64, String)> = BluetoothDevice::GetDeviceSelectorFromPairingState(true)
        .ok()
        .and_then(|sel| crate::devices::find_all(&sel).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|d| {
            let addr = d.Id().ok().and_then(|i| crate::devices::open_classic(&i).ok()).and_then(|b| b.BluetoothAddress().ok())?;
            Some((addr, d.Name().map(|n| n.to_string()).unwrap_or_default()))
        })
        .collect();
    let (le_targets, ctargets) = stray_targets(&records, &classic, device, keep);
    let mut note = |what: &str, r: windows::core::Result<S>| -> bool {
        match r {
            Ok(s) if s == S::Unpaired || s == S::AlreadyUnpaired => true,
            Ok(s) => {
                out.errors.push(format!("{what}: {}", unpair_failure_text(s.0)));
                false
            }
            Err(e) => {
                out.errors.push(format!("{what}: {}", e.message()));
                false
            }
        }
    };
    for id in le_targets {
        if note("Bluetooth LE pairing", crate::devices::unpair(&HSTRING::from(id.as_str()), true)) {
            out.le.push(id);
        }
    }
    for a in &ctargets {
        let info = BluetoothDevice::FromBluetoothAddressAsync(*a).and_then(|op| op.join()).and_then(|d| d.DeviceInformation());
        note("Bluetooth pairing", info.and_then(|i| crate::devices::unpair_info(&i, true)));
    }
    out.classic = ctargets.first().copied();
    crate::btlog::log(serde_json::json!({
        "forget_stray_phone": {
            "device": device,
            "le": out.le,
            "classic": ctargets.iter().map(|a| crate::addr::format_bt_address(*a)).collect::<Vec<_>>(),
            "errors": out.errors,
        }
    }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_code_phone_loses_only_its_own_pairings() {
        let r = |id: &str, name: &str| LeRecord { id: id.into(), name: name.into() };
        let c = |a: u64, n: &str| (a, n.to_string());
        let pc = "BluetoothLE#BluetoothLE84:00:00:00:00:03";
        let stray = format!("{pc}-60:00:00:00:00:04");
        let stray_ctkd = format!("{pc}-f8:00:00:00:00:01");
        let ours = format!("{pc}-63:00:00:00:00:05");
        let ours_ctkd = format!("{pc}-01:02:03:04:05:06");
        let mouse = format!("{pc}-aa:bb:cc:dd:ee:ff");
        let recs = vec![r(&stray, "Old iPhone"), r(&stray_ctkd, "Old iPhone"), r(&ours, "Sam's iPhone"), r(&ours_ctkd, ""), r(&mouse, "MX Master")];
        let classic = vec![c(0xf80000000001, "Old iPhone"), c(0x010203040506, "Sam's iPhone"), c(0x0a0b0c0d0e0f, "MX Keys")];
        // the stray phone: its LE record, its classic record by name, and that one's CTKD record
        let (le, cl) = stray_targets(&recs, &classic, &stray, &[ours.clone()]);
        assert_eq!(le, vec![stray.clone(), stray_ctkd.clone()]);
        assert_eq!(cl, vec![0xf80000000001]);
        // the phone being set up is never a stray
        assert_eq!(stray_targets(&recs, &classic, &ours, &[ours.clone()]), (Vec::new(), Vec::new()));
        // a stray with the same name as the kept phone takes nothing of the kept phone's
        let twin = format!("{pc}-22:22:22:22:22:22");
        let recs2 = vec![r(&twin, "Sam's iPhone"), r(&ours, "Sam's iPhone")];
        let classic2 = vec![c(0x010203040506, "Sam's iPhone")];
        assert_eq!(stray_targets(&recs2, &classic2, &twin, &[ours.clone()]), (vec![twin.clone()], Vec::new()));
        // unknown name: only its own LE record
        assert_eq!(stray_targets(&[], &classic, &stray, &[]), (vec![stray.clone()], Vec::new()));
    }

    #[test]
    fn le_id_address_reads_the_phone_side() {
        assert_eq!(le_id_address("BluetoothLE#BluetoothLE84:00:00:00:00:03-63:00:00:00:00:05"), Some(0x630000000005));
        assert_eq!(le_id_address("BluetoothLE#BluetoothLE84:00:00:00:00:03"), None);
        assert_eq!(le_id_address("x-00:00:00:00:00:00"), None);
        assert_eq!(le_id_address("x-zz:00:00:00:00:00"), None);
    }

    #[test]
    fn only_the_phone_s_le_bonds_are_removed() {
        let r = |id: &str, name: &str| LeRecord { id: id.into(), name: name.into() };
        let pc = "BluetoothLE#BluetoothLE84:00:00:00:00:03";
        let phone = format!("{pc}-63:00:00:00:00:05");
        let ctkd = format!("{pc}-f8:00:00:00:00:01");
        let watch = format!("{pc}-11:22:33:44:55:66");
        let mouse = format!("{pc}-aa:bb:cc:dd:ee:ff");
        let other_phone = format!("{pc}-01:02:03:04:05:06");
        let recs = vec![
            r(&phone, "Sam's iPhone"),
            r(&ctkd, ""),
            r(&watch, "Sam's Apple Watch"),
            r(&mouse, "MX Master"),
            r(&other_phone, "Work iPhone"),
        ];
        let classic = Some((0xf80000000001, "Sam's iPhone"));
        let got = phone_le_targets(&recs, Some(&phone), classic, None);
        assert_eq!(got, vec![phone.clone(), ctkd.clone()], "hint first, no duplicate, by address and name");
        // no hint: the classic record's name and address still find it
        assert_eq!(phone_le_targets(&recs, None, classic, None), vec![phone.clone(), ctkd.clone()]);
        // the link's last address
        assert_eq!(phone_le_targets(&recs, None, None, Some(0x630000000005)), vec![phone.clone()]);
        // nothing known of the phone: nothing removed, not every iPhone
        assert!(phone_le_targets(&recs, None, None, None).is_empty());
        // a blank classic name matches nothing by name
        assert_eq!(phone_le_targets(&recs, None, Some((0xf80000000001, " ")), None), vec![ctkd]);
        // a hint already unpaired is still tried (it reads AlreadyUnpaired)
        assert_eq!(phone_le_targets(&[], Some("BluetoothLE#x-1"), None, None), vec!["BluetoothLE#x-1".to_string()]);
    }

    #[test]
    fn only_the_phone_s_classic_record_is_removed() {
        let c = |a: u64, n: &str| (a, n.to_string());
        let classic = vec![c(0xf80000000001, "Sam's iPhone"), c(0x010203040506, "Work iPhone"), c(0x0a0b0c0d0e0f, "MX Keys")];
        let names = vec!["Sam's iPhone".to_string()];
        assert_eq!(classic_targets(&classic, &[], &names), vec![0xf80000000001]);
        // by address too
        assert_eq!(classic_targets(&classic, &[0x010203040506], &[]), vec![0x010203040506]);
        // nothing known of the phone: no "any paired iPhone"
        assert!(classic_targets(&classic, &[], &[]).is_empty());
        // two phones with the same name: neither goes by name
        let twins = vec![c(1, "iPhone"), c(2, "iPhone")];
        assert!(classic_targets(&twins, &[], &["iPhone".to_string()]).is_empty());
        assert_eq!(classic_targets(&twins, &[2], &["iPhone".to_string()]), vec![2]);
        // a blank name matches nothing
        assert!(classic_targets(&[c(3, " ")], &[], &[" ".to_string()]).is_empty());
    }

    #[test]
    fn the_known_phone_s_classic_record_is_found_when_the_le_side_says_nothing() {
        let c = |a: u64, n: &str| (a, n.to_string());
        // the owner's repair: LE record from a random address with the junk name "4"
        let classic = vec![c(0xf80000000001, "iPhone-sim"), c(0x010203040506, "Work iPhone"), c(0x0a0b0c0d0e0f, "MX Keys")];
        let le_addrs = [0x720000000006];
        let le_names = vec!["4".to_string()];
        assert!(phone_classic_targets(&classic, &le_addrs, &le_names, &KnownPhone::default()).is_empty());
        // identity.json's btAddress
        let by_addr = KnownPhone { classic: vec![0xf80000000001], names: vec![] };
        assert_eq!(phone_classic_targets(&classic, &le_addrs, &le_names, &by_addr), vec![0xf80000000001]);
        // the name it was seen with
        let by_name = KnownPhone { classic: vec![], names: vec!["iPhone-sim".into()] };
        assert_eq!(phone_classic_targets(&classic, &le_addrs, &le_names, &by_name), vec![0xf80000000001]);
        // never another phone: an address not paired matches nothing, a shared name says nothing
        let gone = KnownPhone { classic: vec![0x111111111111], names: vec![] };
        assert!(phone_classic_targets(&classic, &le_addrs, &le_names, &gone).is_empty());
        let twins = vec![c(1, "iPhone"), c(2, "iPhone")];
        let generic = KnownPhone { classic: vec![], names: vec!["iPhone".into()] };
        assert!(phone_classic_targets(&twins, &[], &[], &generic).is_empty());
    }

    #[test]
    fn unpair_failures_read_plainly() {
        assert_eq!(unpair_failure_text(3), "Windows refused access");
        assert!(unpair_failure_text(4).contains("status 4"));
    }

    #[test]
    fn every_ceremony_the_pc_offers_is_accepted() {
        for k in [1u32, 2, 8] {
            assert_eq!(OFFERED_KINDS & k, k);
            assert!(accept(ceremony(k)), "{k}");
        }
        // entering a code the phone shows is not offered and not accepted
        assert_eq!(OFFERED_KINDS & 4, 0);
        assert!(!accept(ceremony(4)));
        assert!(!accept(ceremony(16)));
    }

    #[test]
    fn notes_tell_the_user_what_to_do_on_the_iphone() {
        assert_eq!(note_for(Ceremony::ConfirmPinMatch, Some("123456".into())).text().unwrap(), "Tap Pair on the iPhone (code 123456)");
        assert_eq!(note_for(Ceremony::DisplayPin, Some("042042".into())).text().unwrap(), "Enter 042042 on the iPhone");
        assert_eq!(note_for(Ceremony::ConfirmOnly, None), PairNote::Asking);
        assert!(PairNote::Done { paired: true, status: "Paired".into() }.text().is_none());
        for n in [PairNote::Asking, PairNote::Confirm { pin: None }, PairNote::Enter { pin: "1".into() }] {
            let t = n.text().unwrap();
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
    }

    #[test]
    fn statuses_map_to_success_retry_and_short_texts() {
        assert!(paired(0) && paired(3));
        assert!(!paired(7) && !paired(19));
        assert!(try_lower_protection(11) && !try_lower_protection(7));
        assert!(failure_text(14).contains("tap Pair"));
        assert_eq!(failure_text(1), "Open Tetherly on the iPhone to finish Bluetooth pairing");
        assert_eq!(failure_text(19), "Bluetooth pairing failed (Failed)");
        assert_eq!(not_advertising_text(false), "Open Tetherly on the iPhone to finish Bluetooth pairing");
        assert!(not_advertising_text(true).contains("not advertising"));
    }

    #[test]
    fn a_transient_failure_never_removes_a_bond() {
        // a protocol error without a security code (the app backgrounded, the GATT server
        // restarting, the link dropped) keeps the bond on every try, foreground or not
        let why = refused(false, None);
        assert_eq!(why, Refused::Unclear);
        assert_eq!(refused(false, Some(0x01)), Refused::Unclear);
        assert_eq!(refused(false, Some(0x0E)), Refused::Unclear);
        for tries in 1..=8 {
            for fg in [false, true] {
                assert_ne!(bond_step(true, why, tries, fg), BondStep::Repair, "tries {tries} fg {fg}");
                assert_ne!(bond_step(true, why, tries, fg), BondStep::Pair);
            }
        }
        assert_eq!(bond_step(true, why, BONDED_RETRIES + 1, true), BondStep::Keep);
        // a security refusal with the app in the background keeps it too
        assert_eq!(bond_step(true, Refused::Security, BONDED_RETRIES + 1, false), BondStep::Keep);
        // the first refusals with a bond only retry: Windows encrypts with the bond on its own
        for tries in 1..=BONDED_RETRIES {
            assert_eq!(bond_step(true, Refused::Security, tries, true), BondStep::Retry);
        }
        // only a definite security refusal on every try, in the foreground, pairs again
        assert_eq!(bond_step(true, Refused::Security, BONDED_RETRIES + 1, true), BondStep::Repair);
        for code in [0x05u8, 0x08, 0x0C, 0x0F] {
            assert_eq!(refused(false, Some(code)), Refused::Security);
        }
        assert_eq!(refused(true, None), Refused::Security);
        // without a bond any refusal pairs (nothing to remove)
        assert_eq!(bond_step(false, Refused::Unclear, 1, false), BondStep::Pair);
        assert_eq!(bond_step(false, Refused::Security, 1, true), BondStep::Pair);
    }

    #[test]
    fn only_one_pairing_runs_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let gate = Arc::new(PairGate::new());
        let running = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let (gate, running, max, ran) = (gate.clone(), running.clone(), max.clone(), ran.clone());
                std::thread::spawn(move || {
                    gate.run(std::time::Duration::from_secs(10), || {
                        let n = running.fetch_add(1, Ordering::SeqCst) + 1;
                        max.fetch_max(n, Ordering::SeqCst);
                        ran.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        running.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                })
            })
            .collect();
        let out: Vec<Gated> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(max.load(Ordering::SeqCst), 1, "two pairings overlapped");
        // callers that found one in flight took its outcome instead of starting their own
        assert_eq!(out.iter().filter(|g| matches!(g, Gated::Ran(_))).count(), ran.load(Ordering::SeqCst));
        assert!(out.iter().any(|g| matches!(g, Gated::Joined(Ok(())))));
        assert!(!gate.busy());
    }

    #[test]
    fn a_retry_during_a_pairing_waits_for_it_and_never_cancels_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let gate = Arc::new(PairGate::new());
        let finished = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let g = gate.clone();
        let f = finished.clone();
        // the user takes a while to tap Pair
        let first = std::thread::spawn(move || {
            g.run(std::time::Duration::from_secs(10), || {
                started_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(400));
                f.store(true, Ordering::SeqCst);
                Ok(())
            })
        });
        started_rx.recv().unwrap();
        assert!(gate.busy());
        // the retry 5 s later: it must not start a pairing of its own
        let t = std::time::Instant::now();
        let second = gate.run(std::time::Duration::from_secs(10), || panic!("a second pairing started beside the first"));
        assert_eq!(second, Gated::Joined(Ok(())));
        assert!(finished.load(Ordering::SeqCst), "the waiter returned before the pairing ended");
        assert!(t.elapsed() >= std::time::Duration::from_millis(200));
        assert_eq!(first.join().unwrap(), Gated::Ran(Ok(())));
        // a plain wait with nothing in flight returns at once
        assert_eq!(gate.wait(std::time::Duration::from_secs(5)), None);
        // a waiter whose wait runs out reports the pairing as still running, never cancels it
        let g = gate.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let long = std::thread::spawn(move || {
            g.run(std::time::Duration::from_secs(10), || {
                tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
                Err("not accepted".into())
            })
        });
        rx.recv().unwrap();
        assert_eq!(gate.run(std::time::Duration::from_millis(20), || Ok(())), Gated::Joined(Err(STILL_PAIRING.into())));
        assert_eq!(long.join().unwrap(), Gated::Ran(Err("not accepted".into())));
        // the next caller after a failed pairing gets to run its own
        assert_eq!(gate.run(std::time::Duration::from_secs(1), || Ok(())), Gated::Ran(Ok(())));
    }

    #[test]
    fn the_user_gets_at_least_30_seconds_to_tap_pair() {
        assert!(PAIR_WAIT >= std::time::Duration::from_secs(30));
        for t in [STILL_PAIRING, KEPT_BOND_TEXT] {
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'));
        }
    }
}
