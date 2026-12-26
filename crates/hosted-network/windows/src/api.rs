//! Start, stop and status of the hosted network, newest tier first. Every call blocks (a failing
//! start can take most of a minute when it reaches the netsh tier), so call it from a worker
//! thread, never the UI thread.

use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde::Serialize;
use windows::Devices::WiFiDirect::WiFiDirectAdvertisementPublisher;

use crate::{Credentials, Invalid, Log, address, handoff, netsh, radio, tool, wifi_direct, wlan};

/// How long to wait for the Wi-Fi Direct publisher to report a terminal status.
const PUBLISHER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait for the AP's virtual adapter to pick up a routable IPv4 after the radio
/// reports it is up. Windows normally assigns 192.168.137.1 within a second or two.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(8);
const ADDRESS_POLL: Duration = Duration::from_millis(400);

/// How long the legacy tier waits for its elevated step. With the session's elevated helper
/// there is no prompt; without it the UAC prompt is part of this wait, and what is left covers
/// a whole Tetherly process starting up and running `netsh wlan set` and `netsh wlan start`. A
/// step that outlives it is still watched: an AP it brings up later is recorded as ours, so it
/// shows and a stop reaches it.
const LEGACY_ELEVATED_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    WiFiDirect,
    NetshLegacy,
    Unsupported,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WiFiDirect => "wifi_direct",
            Self::NetshLegacy => "netsh_legacy",
            Self::Unsupported => "unsupported",
        }
    }
}

/// What is known about the hosted network right now. `advertised` means the platform accepted
/// the start; `host_ipv4` being set is the evidence that a client could actually associate.
/// Neither tier can be asked to drop the passphrase, so Windows never brings up an open network:
/// both negotiate WPA2-Personal (only the legacy tier can be read back, as netsh's
/// `Authentication : WPA2-Personal`; the Wi-Fi Direct one is the documented and observed value).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    pub backend: Option<Backend>,
    pub ssid: String,
    pub advertised: bool,
    pub host_ipv4: Option<String>,
}

/// Why a start brought nothing up. The window says it in its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Invalid(Invalid),
    /// The Wi-Fi radio is off.
    WifiOff,
    /// The user's own Mobile Hotspot holds the radio and the netsh tier is not there either.
    HotspotOn,
    /// The administrator prompt of the netsh tier was dismissed.
    Declined,
    /// No tier on this PC could start an AP.
    NoBackend,
}

/// What became of the elevated `netsh` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElevatedRun {
    Exited(u32),
    Declined,
    TimedOut,
    Failed(String),
}

/// Runs `tetherly.exe --tool hosted-network <verb> <args..>` elevated and waits for it. The app
/// passes the session's route (its elevated helper, else one prompt); this crate never builds an
/// elevated command line itself.
pub type Elevate = Arc<dyn Fn(&str, &[String]) -> ElevatedRun + Send + Sync>;

/// The Wi-Fi Direct publisher *is* agile and must be kept, since dropping it is the only way the
/// advertisement ends. The netsh network lives in the WLAN service.
enum Active {
    WiFiDirect(WiFiDirectAdvertisementPublisher),
    NetshLegacy,
}

fn active() -> &'static Mutex<Option<Active>> {
    static ACTIVE: OnceLock<Mutex<Option<Active>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(None))
}

fn status() -> &'static Mutex<Status> {
    static STATUS: OnceLock<Mutex<Status>> = OnceLock::new();
    STATUS.get_or_init(|| Mutex::new(Status::default()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serialises start and stop: a stop racing a start would stop half of one. Held only on worker
/// threads.
fn op() -> MutexGuard<'static, ()> {
    static OP: Mutex<()> = Mutex::new(());
    lock(&OP)
}

pub fn current() -> Status {
    lock(status()).clone()
}

/// The netsh legacy tier's capability. A static property of the installed WLAN driver, so it is
/// computed at most once per process.
fn legacy_supported(log: &Log) -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        if let Some(capable) = wlan::hosted_network_capable() {
            log(&format!("[hosted-network] WlanQueryInterface(hosted_network_capable) => {capable} (locale-independent)"));
            return capable;
        }
        log("[hosted-network] the WLAN service could not answer hosted_network_capable; falling back to `netsh wlan show drivers`");
        match netsh::drivers_capable() {
            Some(supported) => {
                log(&format!("[hosted-network] legacy netsh hosted network supported: {supported}"));
                supported
            }
            None => {
                // unknown, not a "no", but the tier below this one is "unsupported" either way
                log("[hosted-network] `netsh wlan show drivers` did not name hosted-network support (localized Windows?); assuming the legacy tier is unavailable");
                false
            }
        }
    })
}

/// The best backend this machine can actually run, newest first.
pub fn probe_backend(log: &Log) -> Backend {
    if wifi_direct::available(log) {
        return Backend::WiFiDirect;
    }
    if legacy_supported(log) {
        return Backend::NetshLegacy;
    }
    Backend::Unsupported
}

/// Wait for the AP's virtual adapter to hold a routable IPv4. Without one there is no DHCP and
/// no client can join, whatever the radio's own status says.
fn wait_for_ap_address() -> Option<String> {
    let deadline = std::time::Instant::now() + ADDRESS_TIMEOUT;
    loop {
        if let Some(ip) = address::hosted_network_ipv4().into_iter().next() {
            return Some(ip);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(ADDRESS_POLL);
    }
}

fn record(backend: Option<Backend>, ssid: &str, advertised: bool, host_ipv4: Option<String>) -> Status {
    let s = Status { backend, ssid: ssid.to_string(), advertised, host_ipv4 };
    *lock(status()) = s.clone();
    s
}

/// Starts the network on the first tier that comes up. A network of ours already up is stopped
/// first (a restart with new credentials goes through here too).
pub fn start(creds: &Credentials, log: &Log, elevate: &Elevate) -> Result<Status, Failure> {
    let _op = op();
    let name = creds.name.as_str();
    crate::validate_name(name).map_err(Failure::Invalid)?;
    crate::validate_passphrase(&creds.password).map_err(Failure::Invalid)?;
    if lock(active()).is_some() {
        stop_locked(log, elevate);
    }

    let mut started: Option<Backend> = None;
    let mut declined = false;
    let hotspot_on = wifi_direct::user_hotspot_on();

    if hotspot_on {
        log("[hosted-network] the user's Mobile Hotspot is on; it takes precedence over Wi-Fi Direct");
    } else {
        let (success_tx, success_rx) = channel::<bool>();
        match wifi_direct::start(name, &creds.password, success_tx, log.clone()) {
            Ok(publisher) => match success_rx.recv_timeout(PUBLISHER_TIMEOUT) {
                Ok(true) => {
                    log("[hosted-network] Wi-Fi Direct legacy AP started (no band control)");
                    *lock(active()) = Some(Active::WiFiDirect(publisher));
                    started = Some(Backend::WiFiDirect);
                }
                Ok(false) => {
                    log("[hosted-network] the Wi-Fi Direct publisher aborted");
                    wifi_direct::stop(&publisher);
                }
                Err(_) => {
                    log(&format!(
                        "[hosted-network] the Wi-Fi Direct publisher never reported a status within {}s",
                        PUBLISHER_TIMEOUT.as_secs()
                    ));
                    wifi_direct::stop(&publisher);
                }
            },
            Err(e) => log(&format!("[hosted-network] Wi-Fi Direct failed: {e}")),
        }
    }

    if started.is_none() && legacy_supported(log) {
        match start_legacy(creds, log, elevate) {
            Legacy::Started => {
                log("[hosted-network] legacy netsh hosted network started");
                *lock(active()) = Some(Active::NetshLegacy);
                started = Some(Backend::NetshLegacy);
            }
            Legacy::Declined => declined = true,
            Legacy::Failed => {}
        }
    }

    let Some(backend) = started else {
        log("[hosted-network] no hosted-network backend on this machine could start an AP");
        record(None, name, false, None);
        return Err(if radio::wifi_on() == Some(false) {
            Failure::WifiOff
        } else if declined {
            Failure::Declined
        } else if hotspot_on {
            Failure::HotspotOn
        } else {
            Failure::NoBackend
        });
    };

    let host_ipv4 = wait_for_ap_address();
    match &host_ipv4 {
        None => log(&format!(
            "[hosted-network] '{name}' is advertised on {} but its adapter never got an IPv4 address; clients will be able to see it and not join (no DHCP)",
            backend.as_str()
        )),
        Some(ip) => log(&format!("[hosted-network] '{name}' verified on {} at {ip}", backend.as_str())),
    }
    Ok(record(Some(backend), name, true, host_ipv4))
}

enum Legacy {
    Started,
    Declined,
    Failed,
}

/// The parent's wait on the elevated step, and the step's thread, share this.
enum Wait {
    Waiting,
    Done(ElevatedRun),
    /// The start stopped waiting: the step's thread records a late AP itself.
    GaveUp,
}

fn start_legacy(creds: &Credentials, log: &Log, elevate: &Elevate) -> Legacy {
    let Some(dir) = handoff::dir() else {
        log("[hosted-network] no private directory to hand the passphrase over in; refusing");
        return Legacy::Failed;
    };
    handoff::sweep(&dir);
    let key = match handoff::write(&dir, creds) {
        Ok(k) => k,
        Err(e) => {
            log(&format!("[hosted-network] could not hand the passphrase over: {e}"));
            return Legacy::Failed;
        }
    };
    let shared = Arc::new((Mutex::new(Wait::Waiting), Condvar::new()));
    let spawned = {
        let shared = shared.clone();
        let elevate = elevate.clone();
        let log = log.clone();
        let name = creds.name.clone();
        std::thread::Builder::new().name("hostednetwork-elevated".into()).spawn(move || {
            let run = elevate(tool::VERB_NETSH_START, &[key.token().to_string()]);
            // the hand-over file stays while the step may still be at its elevation prompt, and
            // goes when the step is over, whatever it returned
            drop(key);
            let (m, cv) = &*shared;
            let mut w = lock(m);
            if matches!(*w, Wait::GaveUp) {
                drop(w);
                watch_late_legacy(run, &name, &log);
            } else {
                *w = Wait::Done(run);
                cv.notify_all();
            }
        })
    };
    if let Err(e) = spawned {
        log(&format!("[hosted-network] could not start the elevated step: {e}"));
        return Legacy::Failed;
    }
    let run = {
        let (m, cv) = &*shared;
        let (mut w, _) = cv
            .wait_timeout_while(lock(m), LEGACY_ELEVATED_TIMEOUT, |w| matches!(w, Wait::Waiting))
            .unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *w, Wait::GaveUp) {
            Wait::Done(run) => run,
            _ => ElevatedRun::TimedOut,
        }
    };
    match run {
        ElevatedRun::Exited(code) => {
            if code != 0 {
                log(&format!("[hosted-network] elevated netsh step exited with {code}"));
            }
            // the WLAN service's own state is the verdict, whatever the step's code said
            if legacy_active() { Legacy::Started } else { Legacy::Failed }
        }
        ElevatedRun::Declined => {
            log("[hosted-network] the administrator prompt for the legacy tier was dismissed");
            Legacy::Declined
        }
        ElevatedRun::TimedOut => {
            log(&format!(
                "[hosted-network] the elevated netsh step did not finish within {} s; an AP it brings up later is recorded so it can be stopped",
                LEGACY_ELEVATED_TIMEOUT.as_secs()
            ));
            Legacy::Failed
        }
        ElevatedRun::Failed(e) => {
            log(&format!("[hosted-network] elevated netsh step failed: {e}"));
            Legacy::Failed
        }
    }
}

/// Whether an AP the slow elevated step brought up after the start gave up on it should be
/// recorded as ours: only when the WLAN service says it is up and no other tier has been started
/// since (that one owns the record now).
fn adopt_late_legacy(another_tier_active: bool, legacy_up: Option<bool>) -> bool {
    !another_tier_active && legacy_up == Some(true)
}

/// The start has already reported failure; what this buys is that the AP is then shown and a
/// stop reaches it, rather than running unowned until reboot.
fn watch_late_legacy(run: ElevatedRun, name: &str, log: &Log) {
    let _op = op();
    let another_tier_active = lock(active()).is_some();
    let legacy_up = wlan::hosted_network_active();
    if !adopt_late_legacy(another_tier_active, legacy_up) {
        log(&format!(
            "[hosted-network] the slow elevated netsh step finished ({run:?}); legacy AP up: {legacy_up:?}, another tier active: {another_tier_active}; not recorded"
        ));
        return;
    }
    *lock(active()) = Some(Active::NetshLegacy);
    let host_ipv4 = address::hosted_network_ipv4().into_iter().next();
    record(Some(Backend::NetshLegacy), name, true, host_ipv4);
    log(&format!(
        "[hosted-network] the legacy netsh hosted network '{name}' came up after the start gave up on it ({run:?}); recorded so it can be stopped"
    ));
}

/// Whether the legacy hosted network is up: the WLAN service, else netsh's English status.
fn legacy_active() -> bool {
    wlan::hosted_network_active().unwrap_or_else(netsh::hostednetwork_started)
}

/// What a stop reports and what `advertised` becomes.
///
/// `registered` is whether this process had a network of its own to stop. With nothing
/// registered the stop reports success and clears the flag: left set, it would label the user's
/// own Wi-Fi Direct adapter with Tetherly's network. A stop that failed leaves the flag as it was.
fn stop_outcome(registered: bool, stopped: bool, was_running: bool) -> (bool, bool) {
    match (registered, stopped) {
        (false, _) => (true, false),
        (true, true) => (true, false),
        (true, false) => (false, was_running),
    }
}

/// Stops whatever network of ours runs. True when nothing of ours is left on the air.
pub fn stop(log: &Log, elevate: &Elevate) -> bool {
    let _op = op();
    stop_locked(log, elevate)
}

fn stop_locked(log: &Log, elevate: &Elevate) -> bool {
    // taken, not borrowed: it goes back if the stop fails
    let running = lock(active()).take();
    let registered = running.is_some();
    let stopped = match running {
        Some(Active::NetshLegacy) => {
            let ok = match netsh::stop() {
                Ok(()) => true,
                Err(e) => {
                    log(&format!("[hosted-network] {e}; stopping it elevated"));
                    match elevate(tool::VERB_NETSH_STOP, &[]) {
                        ElevatedRun::Exited(0) => true,
                        other => {
                            log(&format!("[hosted-network] the elevated stop did not take: {other:?}"));
                            false
                        }
                    }
                }
            };
            if !ok {
                // still ours and still up: keep it for the next attempt
                *lock(active()) = Some(Active::NetshLegacy);
            }
            ok
        }
        Some(Active::WiFiDirect(publisher)) => {
            wifi_direct::stop(&publisher);
            true
        }
        None => true,
    };
    let mut s = lock(status());
    if stopped {
        *s = Status::default();
    }
    let (reported, now_running) = stop_outcome(registered, stopped, s.advertised);
    s.advertised = now_running;
    reported
}

/// Whether the hosted network is up, read from the platform object we hold (or the WLAN service
/// for the netsh tier): no process is spawned, so it can be asked often. A network the OS took
/// down on its own reads as down here, and the status follows.
pub fn is_live() -> bool {
    let live = match &*lock(active()) {
        Some(Active::WiFiDirect(publisher)) => Some(wifi_direct::started(publisher)),
        Some(Active::NetshLegacy) => wlan::hosted_network_active(),
        None => Some(false),
    };
    let mut s = lock(status());
    match live {
        Some(running) => {
            s.advertised = running;
            running
        }
        None => s.advertised,
    }
}

/// The network of ours runs and the address check can be done again (a slow DHCP start).
pub fn refresh_address() {
    if !is_live() {
        return;
    }
    let ip = address::hosted_network_ipv4().into_iter().next();
    lock(status()).host_ipv4 = ip;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_names_are_stable() {
        assert_eq!(Backend::WiFiDirect.as_str(), "wifi_direct");
        assert_eq!(Backend::NetshLegacy.as_str(), "netsh_legacy");
        assert_eq!(Backend::Unsupported.as_str(), "unsupported");
        assert_eq!(serde_json::to_string(&Backend::NetshLegacy).unwrap(), "\"netsh_legacy\"");
    }

    #[test]
    fn a_late_legacy_ap_is_adopted_only_when_up_and_unclaimed() {
        assert!(adopt_late_legacy(false, Some(true)));
        assert!(!adopt_late_legacy(true, Some(true)));
        assert!(!adopt_late_legacy(false, Some(false)));
        assert!(!adopt_late_legacy(false, None));
    }

    #[test]
    fn stop_never_marks_a_network_running() {
        // nothing of ours: success, and the flag is clear
        assert_eq!(stop_outcome(false, false, false), (true, false));
        assert_eq!(stop_outcome(false, false, true), (true, false));
        // ours and stopped
        assert_eq!(stop_outcome(true, true, true), (true, false));
        // ours and the stop failed: the flag stays as it was
        assert_eq!(stop_outcome(true, false, true), (false, true));
        assert_eq!(stop_outcome(true, false, false), (false, false));
    }

    #[test]
    fn a_bad_name_or_passphrase_starts_nothing() {
        let log: Log = Arc::new(|_| {});
        let elevate: Elevate = Arc::new(|_, _| panic!("nothing elevates for a refused start"));
        let bad = Credentials { name: "Tetherly".into(), password: "short".into() };
        assert_eq!(start(&bad, &log, &elevate), Err(Failure::Invalid(Invalid::PassphraseLength(5))));
        let bad = Credentials { name: "a\"b".into(), password: "12345678".into() };
        assert_eq!(start(&bad, &log, &elevate), Err(Failure::Invalid(Invalid::NameCharacters)));
        assert_eq!(current(), Status::default());
    }

    #[test]
    fn a_stop_with_nothing_running_succeeds_without_elevating() {
        let log: Log = Arc::new(|_| {});
        let elevate: Elevate = Arc::new(|_, _| panic!("nothing to stop elevated"));
        assert!(stop(&log, &elevate));
        assert!(!is_live());
    }

    #[test]
    #[ignore = "read-only report of this machine's backend; run with --ignored --nocapture"]
    fn report_backend() {
        let log: Log = Arc::new(|l| println!("{l}"));
        println!("backend: {:?}", probe_backend(&log));
        println!("Wi-Fi on: {:?}", radio::wifi_on());
        println!("user's Mobile Hotspot on: {}", wifi_direct::user_hotspot_on());
    }
}
