//! The link: which transports are up, the ordered list of links, which one is active, the
//! workflows that keep it so, the events, and the feature API.
//!
//! The list ([`Status::links`]) is always ordered: the cable and the Wi-Fi links together by
//! goodput, fastest first, then Bluetooth (the last resort, whatever its speed). A figure is the
//! speed test's, else the one cached for this network (the network identity: gateway MAC and
//! subnet) and method, else the probe's; a cable not tested yet ranks first and a Wi-Fi link with
//! no figure at all after the ones with one. A Wi-Fi method joins the list the moment it comes up
//! and moves as its figure lands. Any link (cable, Wi-Fi, Bluetooth) joins the list the moment it
//! works, before any speed test, and leaves it the moment it stops working. One rule, the watcher
//! ([`Link::repick`]), runs on every change to the list (a link up, down, listed, ranked or
//! re-measured): the fastest link; the same as the active one: nothing; another: switch to it at
//! once, every time, whatever streams on the active one (no margin, no deferral). Each decision
//! is an [`Event::Links`] saying what changed. Camera and screen are refused only while Bluetooth
//! is the active link.
//!
//! Every event runs only its own workflow ([`Workflow`]), each in its own task, side by side; none
//! checks every link and none waits for another:
//! - cable changes (usbmux attach or detach, the phone's `wired` report): switch to the best link
//!   up, check whether the phone answers over the cable; no: the cable leaves the list (taken
//!   down); yes: it is in the list.
//! - Bluetooth changes (the PC's radio, paired devices connecting, disconnecting, pairing or
//!   unpairing, the Tetherly advertisement, the phone's `bluetooth` report and its BLE state): the
//!   same for Bluetooth.
//! - Wi-Fi or cellular changes (the PC's network, the phone's `wifi`, `cellular` or `wifi_net`
//!   report, a profile job's end): switch to the best link up; nothing up: stop. Else the link
//!   probe runs over the link in use (the cable while it is up, else the active Wi-Fi link's
//!   `_probe` channel even when another is faster, Bluetooth only when it is the one in use), once
//!   the phone answers over it; it is stopped only when it stalls for [`PROBE_LIMIT`], and finds
//!   the methods that work now. A probe that did not complete (the phone did not answer yet, its
//!   carrier dropped, any other error), or that completed with no method working, runs again
//!   [`PROBE_RETRY_WAIT`] later, every time, with no backoff and no limit, until one completes
//!   on this pair with a method working.
//!   The pipeline: every Wi-Fi method of the master list is fed at once to the probe's testing
//!   queue (at most [`linkprobe::TEST_SLOTS`] availability tests in flight, the rest waiting in
//!   order); each method that passes comes up that moment and goes to the speed queue below
//!   ([`Link::offer_probed`]), while the other availability tests go on; nothing waits for the
//!   whole availability phase. A method with a speed cached for this pair joins the list by it
//!   at once and is not tested again. After the probe, what it found that is not up or tested
//!   yet comes up and is queued too. Wi-Fi links the probe no longer finds go.
//!
//! Every speed test (cable, Bluetooth, Wi-Fi, a link back up, the manual retest) goes through one
//! FIFO queue with one worker ([`Link::queue_test`]): one test at a time in the order queued (5 s
//! each, a [`TEST_GAP`] break between), never twice for a link already measured or a Wi-Fi method
//! already tested on this pair of networks. Each result is cached and moves the list (the watcher
//! switches if it is the fastest) the moment it lands. A session down before its turn is skipped;
//! a new pair of networks drops the queued Wi-Fi tests.
//!
//! A link that drops: the best link still up takes over at once, and the dropped one is repaired
//! (a few bounded reconnects, [`REPAIR`]); once it is back the rule above applies again. When
//! nothing at all is up (launch, total loss) the search ([`Workflow::Search`]) tries every saved
//! link with a few bounded retries; nothing: [`Reach::Unreachable`] (the UI asks for Bluetooth or
//! the cable).
//!
//! One run per workflow at a time; events during a run make one more run of that workflow. A Wi-Fi
//! hint (the PC's network, the phone's network line) that leaves the network as it was is an echo
//! of a run's own effects (a probe takes the phone's coordination port over, the watcher's held
//! connection comes back after it) and runs nothing ([`Link::kick_soft`]).
//!
//! The probe and speed cache is keyed by the pair of networks: the PC's (its network identity)
//! and the phone's (`wifi:<its subnet>`, `cellular`, from its `net` report;
//! [`store::phone_key`]). The probe runs only when the pair is new to it: nothing cached for it
//! (or the manual run). The phone moving from Wi-Fi to cellular, back, or to another Wi-Fi is a
//! new pair, so the probe runs for it over whatever channel is up (Bluetooth too); coming back to
//! a pair it knows, the methods that worked there are brought up and the ones that did not stay
//! skipped. Only a probe that completed writes a pair's probe results: a connect that fails
//! leaves them as they are (it shows in [`Status::errors`] only).
//!
//! The probe runs once per real need: setup's bond (the app's hold released while the rest of
//! setup goes on) or its end, a new pair of networks, the manual run. One
//! run at a time; a run that completed on a pair with a method working is not run
//! again for it automatically, so links coming, going or coming back, the phone's reports, the
//! retry and repeated setup ends never restart it. One that did not complete, or found no method
//! working, is retried. When the carrier its coordination runs over drops
//! mid-run, the run resumes over the link in use next ([`ProbeProgress::Resumed`]) within the
//! same bound, keeping the methods it already saw working.
//!
//! The background retry (the only timer besides the keepalive and the bounded waits): while the cable, Bluetooth or Wi-Fi is down, its cheap bring-up runs every 5 s
//! ([`RETRY_EVERY`]): the cable while usbmux lists an iPhone on USB (or its `Listen` session is
//! down, so no attach would be seen), the BLE connect while the radio is on, the Wi-Fi targets
//! that worked here before. It never runs beside a run of the same workflow, pauses while the
//! radio is off or nothing points at the phone (an event resumes it, and an event restarts its
//! countdown), and stops at shutdown. The probe is never part of it.
//!
//! usbmux `Listen` stays open for the app's life ([`Link::ensure_usb_listen`]): when Apple's
//! service restarts the session ends and is reopened after 0.5 s, 1 s, 2 s, then every 5 s
//! ([`LISTEN_BACKOFF`]) until usbmux takes it; the iPhone the new session reports runs the cable
//! workflow at once (its attach may have come while nobody listened).

use crate::channel::{block_on, Channel, ChannelStatus};
use crate::detect::{Candidate, Detect, NetScope, ProbeDone, ProbeRequest, System, UsbEvent, Via};
use crate::session::Session;
use crate::transport::{Bluetooth, Class, Kind, Transport, TransportId, Wired};
use crate::wire::PhoneNet;
use crate::wire::Priority;
use crate::{pace, probe, services, store, OpenError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Part of the paired phone's Bluetooth name, as the coordination channel uses it.
pub const PHONE_NAME_HINT: &str = "iphone";
/// The search tries again after these waits (an interface that just changed may still be
/// settling), then gives up until the next event.
const RETRY: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
/// A dropped link is reconnected after these waits, then given up until its own event.
pub const REPAIR: [Duration; 3] = [Duration::ZERO, Duration::from_secs(1), Duration::from_secs(3)];
/// How long the cable or Bluetooth check waits for the phone's answer on a link that is up.
const CHECK: Duration = Duration::from_secs(3);
/// The break between two solo tests of the speed queue's rematch.
pub const TEST_GAP: Duration = Duration::from_millis(500);
/// How many speed tests run at once: more side by side would split the radio too thin for the
/// figures to mean much.
pub const SPEED_SLOTS: usize = 3;
/// A Wi-Fi link in use gives way to another Wi-Fi link only when that one's measured figure is
/// this much above its own measured figure: not on a near tie, never on an unmeasured guess (each
/// switch moves every channel).
pub const WIFI_SWITCH_MARGIN: f64 = 1.10;
/// The longest the link probe may go without progress (a method result, a figure, a log line);
/// past it the probe is cancelled, the profile job lock released and the step reported skipped.
/// A probe that keeps making progress runs as long as it needs.
pub const PROBE_LIMIT: Duration = Duration::from_secs(60);
/// How many times one probe run resumes over another carrier after its own dropped.
pub const MAX_RESUMES: u32 = 3;
/// The first wait before a probe that did not complete (or found nothing) runs again; each run
/// in a row that ends the same way doubles it, up to [`PROBE_RETRY_MAX`]. No retry at all while a
/// Wi-Fi link is up.
const PROBE_RETRY_WAIT: Duration = Duration::from_secs(2);
/// The longest wait between two tries of a probe that keeps ending with nothing.
const PROBE_RETRY_MAX: Duration = Duration::from_secs(60);
/// The background retry's interval for the cable, Bluetooth and Wi-Fi while they are down.
pub const RETRY_EVERY: Duration = Duration::from_secs(5);
/// The waits before reopening usbmux `Listen` after it ended or was refused; the last repeats.
/// Why a transport of a held kind does not come up ([`Link::allow`]).
pub const HELD: &str = "Finish setup first";

fn kind_bit(k: Kind) -> u8 {
    match k {
        Kind::Wired => 1,
        Kind::Wifi => 2,
        Kind::Bluetooth => 4,
    }
}

pub const LISTEN_BACKOFF: [Duration; 4] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5)];
/// The workflows with a background retry.
const RETRIED: [Workflow; 3] = [Workflow::Wired, Workflow::Bluetooth, Workflow::Wifi];
/// A Wi-Fi or Bluetooth hint this soon after a run of its workflow (or a Bluetooth bring-up),
/// with things as the run left them, is its echo: the run's own connection made the OS event.
pub const ECHO: Duration = Duration::from_secs(10);
/// Why the Bluetooth retry waits: a pairing is in flight (it waits for the pairing's end).
pub const PAIRING_PAUSE: &str = "Bluetooth pairing runs";

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn kind_text(k: Kind) -> &'static str {
    match k {
        Kind::Wired => "the cable",
        Kind::Wifi => "Wi-Fi",
        Kind::Bluetooth => "Bluetooth",
    }
}

fn mbps_to_bytes(mbps: f64) -> u64 {
    (mbps * 125_000.0).max(1.0) as u64
}

/// The three per-event workflows, and the search for when nothing is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workflow {
    Wired,
    Bluetooth,
    Wifi,
    Search,
}

impl Workflow {
    pub const ALL: [Workflow; 4] = [Workflow::Wired, Workflow::Bluetooth, Workflow::Wifi, Workflow::Search];
}

/// The step a workflow is on (for the UI).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    /// Switching to the most preferred link up.
    Switch,
    /// Checking that the phone answers over `kind`.
    Check { kind: Kind },
    /// The link probe runs over `via`.
    Probe { via: Kind },
    /// `saved` methods ranked by their cached speeds, `testing` new ones speed tested (`tested`
    /// of them done).
    Methods { saved: usize, testing: usize, tested: usize },
    /// Nothing is up: trying every saved link (attempt 1 to 3).
    Search { attempt: u32 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowInfo {
    pub workflow: Workflow,
    pub running: bool,
    pub step: Option<Step>,
    /// Runs finished since launch.
    pub runs: u64,
    /// How the last run ended.
    pub last: Option<String>,
    /// The run (running or last) was the background retry's.
    #[serde(default)]
    pub retry: bool,
}

/// The background retry of one link (the cable, Bluetooth or Wi-Fi), for the UI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetryInfo {
    pub workflow: Workflow,
    /// When the next try runs (Unix ms); None while paused.
    pub next_at_ms: Option<u64>,
    /// Why it does not retry now (the link is up, its radio is off, ...).
    pub paused: Option<String>,
    pub tries: u64,
    /// When the last try ended (Unix ms) and how.
    pub last_at_ms: Option<u64>,
    pub last: Option<String>,
}

impl RetryInfo {
    fn new(workflow: Workflow) -> RetryInfo {
        RetryInfo { workflow, next_at_ms: None, paused: None, tries: 0, last_at_ms: None, last: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// The transport features are routed to now (None: nothing is up).
    Active { transport: Option<TransportId> },
    Up { transport: TransportId, class: Class },
    Down { transport: TransportId, reason: String },
    /// Bringing a transport up failed (the reason is for the UI).
    Failed { transport: TransportId, message: String },
    /// The services features may open now, and the ones refused for bandwidth.
    Availability { allowed: Vec<String>, refused: Vec<String> },
    Probe { progress: ProbeProgress },
    Speed { transport: TransportId, mbps: f64, up_mbps: f64, down_mbps: f64 },
    /// The phone's service list on a transport changed (frame `services`).
    Services { transport: TransportId, services: Vec<String> },
    /// The speed figure channels on `transport` see changed (re-measured, saved figure loaded), or
    /// the active transport changed and channels move to it.
    Link { transport: TransportId, class: Class, bytes_per_sec: u64, measured: bool },
    /// Whether anything reaches the phone (see [`Reach`]).
    Reach { reach: Reach },
    /// The phone's own interfaces changed (frame `net`).
    PhoneNet { net: PhoneNet },
    /// Any workflow started or all ended, or the Wi-Fi workflow started or ended (for the UI).
    Rechecking { rechecking: bool, probe_pending: bool },
    /// A workflow started, moved to another step or ended.
    Workflow { info: WorkflowInfo },
    /// The background retry of a link was scheduled, paused or tried.
    Retry { info: RetryInfo },
    /// Bluetooth pairing: what the user does on the iPhone now (None: not pairing).
    Pairing { message: Option<String> },
    /// The list of links changed (a link up, down, listed, ranked or re-measured) or the watcher
    /// decided otherwise: the list with its figures, the active link, what was decided, and what
    /// changed in the list (`pushed wifi:x`, `removed wired`, `re-ranked`).
    Links {
        links: Vec<LinkRank>,
        active: Option<TransportId>,
        decision: Decision,
        reason: String,
        #[serde(default)]
        change: String,
    },
    /// A speed test started, ended or waits for realtime channels to close.
    Testing { transport: TransportId, testing: bool, deferred: bool },
}

/// One entry of [`Event::Links`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkRank {
    pub transport: TransportId,
    /// The figure it ranks by (None: no figure yet).
    pub mbps: Option<f64>,
    /// From its speed test now (not cached, not the probe's).
    pub measured: bool,
}

/// What the watcher decided on a change to the list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// The active link is the fastest.
    #[default]
    Keep,
    /// Switched to another link.
    Switch,
}

/// Whether the phone is reachable at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Nothing looked yet.
    #[default]
    Idle,
    /// Nothing is up and the search is looking.
    Searching,
    Up,
    /// The search found nothing: the user has to connect by Bluetooth or the cable.
    Unreachable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum ProbeProgress {
    /// `linkprobe` runs over `via` for `methods` methods.
    Started {
        via: Kind,
        #[serde(default)]
        methods: usize,
    },
    /// The saved profile's wifi transports came up without a probe.
    Revalidated { wifi: Vec<TransportId> },
    Linkprobe { progress: linkprobe::Progress },
    Finished {
        outcome: linkprobe::Outcome,
        message: String,
        wifi: Vec<TransportId>,
        #[serde(default)]
        probed: usize,
    },
    Skipped { reason: String },
    /// The carrier the run's coordination went over dropped (`reason`): the same run goes on over
    /// `via` for the `left` methods it has not seen working yet.
    Resumed { via: Kind, attempt: u32, reason: String, left: usize },
    /// `methods` wifi methods were ranked by their cached speeds (`worked` of them came up).
    Cached { methods: usize, worked: usize },
    /// The phone does not answer over `via` (the link in use) yet: the probe runs when it reports
    /// back. A note, not a run's end.
    Waiting { via: Kind, reason: String },
}

/// OS events the app already listens to, forwarded so the link reacts without polling. Each runs
/// its own workflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A phone was attached to or detached from USB: the cable workflow.
    Usb,
    /// The phone app started or stopped answering on the cable: the cable workflow.
    PhoneApp,
    /// The radio, the phone's BLE connection or its advertisement changed: the Bluetooth workflow.
    Bluetooth,
    /// The PC's network changed: the Wi-Fi workflow.
    Network,
    /// The phone's network went up or down (the cable's `phone_net` line): the Wi-Fi workflow.
    Phone,
    /// A profile job ended (a profile or link may be new): the Wi-Fi workflow.
    Saved,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TransportInfo {
    pub transport: Option<TransportId>,
    pub class: Option<Class>,
    pub active: bool,
    /// Measured, else cached, else the probe's figure; None for wired before its test.
    pub mbps: Option<f64>,
    pub measured: bool,
    /// Ranked by its saved speed: no speed test ran for it this time.
    #[serde(default)]
    pub cached: bool,
    /// In the list of links (Wi-Fi: from the moment it is up until a failed speed test).
    #[serde(default)]
    pub listed: bool,
    pub up_mbps: Option<f64>,
    pub down_mbps: Option<f64>,
    pub testing: bool,
    /// The speed test waits for realtime channels on a path it would share to close.
    #[serde(default)]
    pub speed_deferred: bool,
    /// What channels on it see (`Channel::link`).
    #[serde(default)]
    pub bytes_per_sec: u64,
    /// Open realtime channels with their measured rates, and the caps they put on the rest.
    #[serde(default)]
    pub sharing: crate::pace::Sharing,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub active: Option<TransportId>,
    pub transports: Vec<TransportInfo>,
    /// The list of links, most preferred first: the cable and Wi-Fi by speed, then Bluetooth.
    #[serde(default)]
    pub links: Vec<TransportId>,
    pub connecting: Vec<TransportId>,
    pub allowed: Vec<String>,
    pub refused: Vec<String>,
    pub phone_id: Option<String>,
    pub profile_id: Option<String>,
    pub probe_running: bool,
    pub last_probe: Option<ProbeProgress>,
    /// The last failure per transport, for the UI.
    pub errors: BTreeMap<String, String>,
    #[serde(default)]
    pub reach: Reach,
    /// A workflow is running.
    #[serde(default)]
    pub rechecking: bool,
    /// Workflow runs finished since launch.
    #[serde(default)]
    pub rechecks: u64,
    /// Every workflow: running or not, its step, its last result.
    #[serde(default)]
    pub workflows: Vec<WorkflowInfo>,
    /// The phone's own interfaces, as it last reported them.
    #[serde(default)]
    pub phone_net: Option<PhoneNet>,
    /// The Wi-Fi workflow is running (the probe included).
    #[serde(default)]
    pub probe_pending: bool,
    /// Wi-Fi workflow runs finished since launch.
    #[serde(default)]
    pub probe_steps: u64,
    /// The network identity the Wi-Fi cache is keyed by now (a hash).
    #[serde(default)]
    pub network: Option<String>,
    /// The background retry of the cable, Bluetooth and Wi-Fi.
    #[serde(default)]
    pub retries: Vec<RetryInfo>,
    /// usbmux `Listen` is open (attach and detach are seen); false while Apple's service is
    /// stopped or restarting (it is reopened on its own).
    #[serde(default)]
    pub usb_listening: bool,
    /// Bluetooth pairing runs: what to do on the iPhone.
    #[serde(default)]
    pub bluetooth_pairing: Option<String>,
    /// The PC paired with the phone over LE once.
    #[serde(default)]
    pub bluetooth_bonded: bool,
    /// The kind of the last link that was active (saved, so it survives restarts); None before
    /// any link came up with this phone.
    #[serde(default)]
    pub last_link: Option<Kind>,
    /// A probe run ended on the current pair of networks: its result is reused, and no automatic
    /// run comes until the pair changes.
    #[serde(default)]
    pub probe_done: bool,
    /// The probe waits for the phone to answer over the link in use, and runs when it does.
    #[serde(default)]
    pub probe_waiting: bool,
}

#[derive(Clone, Copy, Default)]
struct Rank {
    /// Its figure was taken beside the probe or another Wi-Fi test (not cached; retested alone).
    contended: bool,
    mbps: f64,
    up: f64,
    down: f64,
    measured: bool,
    /// Ranked by the saved figure, no test.
    cached: bool,
    /// In the list (up; Wi-Fi leaves it when its speed test fails).
    listed: bool,
    testing: bool,
    deferred: bool,
}

#[derive(Default)]
struct Wf {
    running: bool,
    again: bool,
    /// A Wi-Fi or Bluetooth hint came during the run: one more run only if its fingerprint
    /// changed meanwhile.
    again_soft: bool,
    /// The run going now is the background retry's.
    retry_run: bool,
    force: bool,
    step: Option<Step>,
    runs: u64,
    last: Option<String>,
}

/// Who started a run: an event (or setup call), or the background retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Event,
    Retry,
}

#[derive(Default)]
pub(crate) struct State {
    started: bool,
    /// The phone's Bluetooth link came up once (saved): the search tries Bluetooth.
    bluetooth_known: bool,
    shutting_down: bool,
    detect: Option<Arc<dyn Detect>>,
    wf: BTreeMap<Workflow, Wf>,
    reach: Reach,
    pub(crate) phone_net: Option<PhoneNet>,
    pub(crate) sessions: BTreeMap<TransportId, Arc<Session>>,
    connecting: BTreeSet<TransportId>,
    rank: BTreeMap<TransportId, Rank>,
    /// Goodput the probe saw for each wifi transport.
    probe_mbps: BTreeMap<TransportId, f64>,
    active: Option<TransportId>,
    availability: Option<(Vec<String>, Vec<String>)>,
    phone_id: Option<String>,
    pub(crate) profile_id: Option<String>,
    /// File-wide saved speeds: the cable, Bluetooth (wifi while no network is known).
    saved_speeds: BTreeMap<String, f64>,
    /// The network the PC is on, and the wifi speeds cached for it.
    net: Option<NetScope>,
    net_speeds: BTreeMap<String, f64>,
    /// Phone addresses the PC has no route to (os error 10051): skipped until the network changes.
    no_route: HashSet<std::net::SocketAddr>,
    /// Sessions ended on purpose by [`Link::drop_sessions`]: not repaired.
    unrepaired: HashSet<u64>,
    /// Test harness: shorter waits than [`TEST_GAP`] and [`PROBE_LIMIT`].
    test_gap: Option<Duration>,
    probe_limit: Option<Duration>,
    pub(crate) probe_running: bool,
    pub(crate) last_probe: Option<ProbeProgress>,
    /// A task waits for realtime channels on wifi to close, then runs the Wi-Fi workflow.
    probe_waiting: bool,
    /// A `Listen` session is open now; the task that keeps one open runs.
    usb_listening: bool,
    usb_task: bool,
    wired_device: Option<(i64, CancellationToken)>,
    errors: BTreeMap<String, String>,
    /// What each method did in the probes for this pair of networks (method id text).
    net_probed: BTreeMap<String, store::Probed>,
    /// The cache key `net_speeds` and `net_probed` belong to: the PC's and the phone's network
    /// ([`store::pair_key`]).
    pub(crate) pair: Option<String>,
    /// The background retry per link; `retry_off` (test harness) and the interval override.
    retry: BTreeMap<Workflow, RetryInfo>,
    retry_off: bool,
    retry_every: Option<Duration>,
    echo: Option<Duration>,
    /// Per soft workflow (Wi-Fi, Bluetooth): the fingerprint when its running run started, and
    /// the last one it (or a Bluetooth bring-up) left, with when.
    fp_start: BTreeMap<Workflow, String>,
    fp_end: BTreeMap<Workflow, (String, std::time::Instant)>,
    bt_pairing: Option<String>,
    bluetooth_bonded: bool,
    /// The kind of the last active link (saved in `datalink.json`).
    last_link: Option<Kind>,
    /// The kinds held ([`Link::allow`]), one bit each: none of them comes up.
    held: u8,
    retry_started: bool,
    /// What the watcher last reported, so an unchanged list is not reported again.
    last_watch: Option<(Vec<LinkRank>, Option<TransportId>, Decision)>,
    /// The pair of networks ([`store::pair_key`]) a probe run last ended on, whatever its
    /// outcome: no automatic run for it again (only another pair, setup's end or the manual run).
    probe_tried: Option<String>,
    /// A resume run ended on `pair` (saved in its cache): no second one.
    net_resumed: bool,
    /// The pair a running probe started on: what it finds is saved under it whatever the phone
    /// reports meanwhile.
    pub(crate) probe_pair: Option<String>,
    /// A task waits [`PROBE_RETRY_WAIT`] to run the Wi-Fi workflow (and its probe) again.
    probe_retry_armed: bool,
    /// `pair` was chosen without a firm phone report (none yet, `offline`, or no subnet): the
    /// phone's next firm report runs the Wi-Fi workflow when it names another pair.
    phone_assumed: bool,
    /// The speed-test queue ([`Link::queue_test`]): first in, first out, one test at a time.
    tests: std::collections::VecDeque<Queued>,
    /// The tests running now (they run side by side).
    test_now: Vec<Queued>,
    /// Bumped by every Wi-Fi speed test that starts: one that starts during another's makes
    /// both contended.
    wifi_epoch: u64,
    /// Cancels the probe in flight (set while one runs): a network change supersedes it.
    pub(crate) probe_cancel: Option<CancellationToken>,
    /// The running probe was cancelled because the network changed: no retry for it, the new
    /// network's run follows at once.
    probe_superseded: bool,
    /// The pair of networks the last probe ran on.
    probed_pair: Option<String>,
    /// A suspect run (nothing working where methods worked, or credentials out of sync) was
    /// redone once already; cleared by the next run that is not suspect.
    probe_redone: bool,
    /// The next Wi-Fi run is that redo (whatever is cached).
    probe_redo_pending: bool,
    /// The last run was cut short (its carrier dropped, the phone did not answer): the next
    /// carrier up or the phone app's return runs it again at once.
    probe_cut: bool,
    /// The phone app is in the background past its keep-alive: its listeners are suspended, so
    /// no probe runs (its results would be void) until it reports it listens again.
    phone_away: bool,
    /// Probe runs in a row that ended with nothing (no run, or nothing worked): the retry's wait
    /// doubles with each.
    probe_fails: u32,
    /// The queue's worker runs.
    test_worker: bool,
    /// Wi-Fi methods tested on the current pair of networks (passed or failed): not tested again
    /// for it, unless a manual run asks for a retest.
    tested: HashSet<TransportId>,
    /// The running probe is the manual one: the methods it finds are tested again even with a
    /// speed cached for the pair.
    probe_force: bool,
    /// Realtime streams a feature keeps alive across its channels ([`Link::hold_realtime`]), by
    /// hold id: they count as realtime on the active link even between a channel's end and its
    /// reopen.
    holds: BTreeMap<u64, String>,
    next_hold: u64,
}

/// A feature's realtime stream, held from its start to its stop ([`Link::hold_realtime`]). Drop
/// it when the stream stops.
pub struct RealtimeHold {
    link: &'static Link,
    id: u64,
}

impl Drop for RealtimeHold {
    fn drop(&mut self) {
        self.link.st().holds.remove(&self.id);
        pace::bump_realtime_changes();
    }
}

/// A held realtime stream counts on the active link's path (it reopens there).
fn held_on(st: &State, t: &TransportId) -> bool {
    !st.holds.is_empty() && st.active.as_ref().is_some_and(|a| shares_path(a, t))
}

/// A speed test waiting in the queue: the session, and for Wi-Fi the pair of networks it was
/// queued on (a change of pair drops it).
#[derive(Clone)]
struct Queued {
    s: Arc<Session>,
    pair: Option<String>,
}

/// What the watcher leaves to do outside the state lock: the old active link's channels to move,
/// the last link's kind to save.
struct Watched {
    moved: Option<Arc<Session>>,
    save_last: Option<Kind>,
}

/// What [`Link::pick`] decided: the link to use now, the fastest one, and why.
struct Pick {
    to: Option<TransportId>,
    decision: Decision,
    reason: String,
}

pub struct Link {
    rt: tokio::runtime::Runtime,
    st: Mutex<State>,
    ev: broadcast::Sender<Event>,
    pc_id: OnceLock<String>,
    /// True while any workflow runs.
    busy: tokio::sync::watch::Sender<bool>,
    /// Bumped whenever a bring-up starts or ends (waiters for one in another task).
    bringing: tokio::sync::watch::Sender<u64>,
    /// Bumped whenever a queued speed test ends or is dropped.
    test_done: tokio::sync::watch::Sender<u64>,
    /// A test was queued while the worker runs others: it starts now, beside them.
    test_kick: tokio::sync::Notify,
    /// In a `--tool` child: whether this link is the app's (over a pipe) or its own.
    pub(crate) child: crate::share::ChildState,
    /// Wakes the background retry of the cable, Bluetooth and Wi-Fi (an event, a link down,
    /// shutdown).
    wake_wired: tokio::sync::Notify,
    wake_bt: tokio::sync::Notify,
    wake_wifi: tokio::sync::Notify,
    /// Cancelled at shutdown: the usbmux listener ends.
    closing: CancellationToken,
    /// A usbmux hint (csmuxd's listener appeared or came back): the `Listen` session reopens
    /// now instead of after its backoff.
    relisten: tokio::sync::Notify,
}

static LINK: OnceLock<Link> = OnceLock::new();

impl Link {
    pub fn global() -> &'static Link {
        LINK.get_or_init(|| Link {
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("datalink").enable_all().build().expect("datalink runtime"),
            st: Mutex::new(State::default()),
            ev: broadcast::channel(256).0,
            pc_id: OnceLock::new(),
            busy: tokio::sync::watch::channel(false).0,
            bringing: tokio::sync::watch::channel(0).0,
            test_done: tokio::sync::watch::channel(0).0,
            test_kick: tokio::sync::Notify::new(),
            child: crate::share::ChildState::new(),
            wake_wired: tokio::sync::Notify::new(),
            wake_bt: tokio::sync::Notify::new(),
            wake_wifi: tokio::sync::Notify::new(),
            closing: CancellationToken::new(),
            relisten: tokio::sync::Notify::new(),
        })
    }

    /// The link if anything has used it yet (no runtime is made otherwise).
    pub fn get() -> Option<&'static Link> {
        LINK.get()
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.rt
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        let rx = self.ev.subscribe();
        crate::share::kick();
        rx
    }

    pub(crate) fn emit(&self, e: Event) {
        if matches!(e, Event::Probe { .. }) {
            probe::beat();
        }
        let _ = self.ev.send(e);
    }

    fn pc_id(&self) -> String {
        self.pc_id.get_or_init(store::pc_id).clone()
    }

    pub fn active(&self) -> Option<TransportId> {
        if let Some(r) = self.child.remote_now() {
            return r.status().active;
        }
        self.st().active.clone()
    }

    /// Opens a channel to `service` on the phone over the active transport. Blocking: call from a
    /// plain thread, not from an async task (use [`Link::open_async`] there).
    pub fn open(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        if priority != Priority::Interactive {
            // an own stream takes several round trips with the phone: cheaper on the runtime
            return block_on(self.open_async(service, priority));
        }
        // one round trip: on the calling thread inside the link's context (timers, spawns), no
        // hop to a runtime task and back
        let _g = self.rt.enter();
        block_on(self.open_inner(service, priority))
    }

    /// [`Link::open`] for async code, on any tokio runtime.
    pub async fn open_async(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        let svc = service.to_string();
        self.rt.spawn(async move { self.open_inner(&svc, priority).await }).await.map_err(|e| OpenError::Io(e.to_string()))?
    }

    async fn open_inner(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        if let Some(r) = crate::share::route(self).await {
            return r.open(service, priority).await;
        }
        let s = {
            let st = self.st();
            st.active.as_ref().and_then(|a| st.sessions.get(a).cloned())
        };
        let s = s.ok_or(OpenError::NoTransport)?;
        if s.transport.class() == Class::Low && services::high_bandwidth(service) {
            return Err(OpenError::Bandwidth);
        }
        s.open(service, priority, false).await.map(|(c, _)| c)
    }

    /// Sends the Bluetooth request (frame `pair_bt`) to the phone over the cable or Wi-Fi (the
    /// active link when it is one of those, else the cable, else any Wi-Fi). Returns the transport it
    /// went on and the phone's answers. `NoTransport`: neither the cable nor Wi-Fi is up.
    pub fn pair_bluetooth(&self, req: &crate::wire::PairBluetooth) -> Result<(TransportId, tokio::sync::watch::Receiver<Option<crate::wire::PairBluetoothState>>), OpenError> {
        if self.child.remote_now().is_some() {
            return Err(OpenError::NoTransport);
        }
        let s = {
            let st = self.st();
            let not_bt = |s: &&Arc<Session>| s.tid.kind != Kind::Bluetooth && !s.down.is_cancelled();
            let active = st.active.as_ref().and_then(|a| st.sessions.get(a)).filter(not_bt);
            let wired = st.sessions.get(&TransportId::of(Kind::Wired)).filter(not_bt);
            active.or(wired).or_else(|| st.sessions.values().find(not_bt)).cloned()
        };
        let s = s.ok_or(OpenError::NoTransport)?;
        let rx = s.pair_bt_watch();
        s.pair_bluetooth(req);
        Ok((s.tid.clone(), rx))
    }

    fn info(st: &State, w: Workflow) -> WorkflowInfo {
        let f = st.wf.get(&w);
        WorkflowInfo { workflow: w, running: f.is_some_and(|f| f.running), step: f.and_then(|f| f.step.clone()), runs: f.map_or(0, |f| f.runs), last: f.and_then(|f| f.last.clone()), retry: f.is_some_and(|f| f.retry_run) }
    }

    pub fn status(&self) -> Status {
        if let Some(r) = self.child.remote_now() {
            return r.status();
        }
        crate::share::kick();
        let st = self.st();
        let transports = st
            .sessions
            .iter()
            .map(|(t, s)| {
                let r = st.rank.get(t).copied().unwrap_or_default();
                let guess = if r.measured || r.cached { Some(r.mbps) } else { Self::saved_of(&st, t).or(st.probe_mbps.get(t).copied()) };
                TransportInfo {
                    transport: Some(t.clone()),
                    class: Some(s.transport.class()),
                    active: st.active.as_ref() == Some(t),
                    mbps: guess,
                    measured: r.measured,
                    cached: r.cached,
                    listed: Self::listed(&st, t),
                    up_mbps: r.measured.then_some(r.up),
                    down_mbps: r.measured.then_some(r.down),
                    testing: r.testing,
                    speed_deferred: r.deferred,
                    bytes_per_sec: s.link_speed().bytes_per_sec,
                    sharing: s.pacer.sharing(),
                }
            })
            .collect();
        let (allowed, refused) = st.availability.clone().unwrap_or_default();
        let workflows: Vec<WorkflowInfo> = Workflow::ALL.iter().map(|w| Self::info(&st, *w)).collect();
        let wifi = st.wf.get(&Workflow::Wifi);
        Status {
            active: st.active.clone(),
            transports,
            links: Self::order(&st),
            connecting: st.connecting.iter().cloned().collect(),
            allowed,
            refused,
            phone_id: st.phone_id.clone(),
            profile_id: st.profile_id.clone(),
            probe_running: st.probe_running,
            last_probe: st.last_probe.clone(),
            errors: st.errors.clone(),
            reach: st.reach,
            rechecking: st.wf.values().any(|f| f.running),
            rechecks: st.wf.values().map(|f| f.runs).sum(),
            workflows,
            phone_net: st.phone_net.clone(),
            probe_pending: wifi.is_some_and(|f| f.running),
            probe_steps: wifi.map_or(0, |f| f.runs),
            network: st.net.as_ref().map(|n| n.id.chars().take(12).collect()),
            retries: RETRIED.iter().map(|w| st.retry.get(w).cloned().unwrap_or_else(|| RetryInfo::new(*w))).collect(),
            usb_listening: st.usb_listening,
            bluetooth_pairing: st.bt_pairing.clone(),
            bluetooth_bonded: st.bluetooth_bonded,
            last_link: st.last_link,
            probe_done: st.pair.is_some() && st.probe_tried == st.pair,
            probe_waiting: st.probe_retry_armed,
        }
    }

    /// Turns the automatic part on: the app at launch, a setup call, or the first hint. Loads
    /// what was saved, and usb arrival brings wired up from then on.
    pub(crate) fn start(&'static self) {
        let first = !std::mem::replace(&mut self.st().started, true);
        if first {
            store::migrate();
            let f = store::load();
            {
                let mut st = self.st();
                st.bluetooth_known |= f.bluetooth_known;
                st.bluetooth_bonded |= f.bluetooth_bonded;
                st.last_link = st.last_link.or(f.last_link);
                // Bluetooth is never speed tested: a figure saved by an older build is ignored
                for (k, v) in f.speeds.into_iter().filter(|(k, _)| !k.starts_with("bluetooth")) {
                    st.saved_speeds.entry(k).or_insert(v);
                }
            }
            self.detector().start(self);
            self.ensure_usb_listen();
            // children this process starts use this link
            crate::share::serve(false);
            self.start_retry();
        }
    }

    /// Starts the background retry of the cable, Bluetooth and Wi-Fi (once).
    fn start_retry(&'static self) {
        if std::mem::replace(&mut self.st().retry_started, true) {
            return;
        }
        let _g = self.rt.enter();
        for w in RETRIED {
            self.rt.spawn(self.retry_loop(w));
        }
    }

    fn retry_wake(&self, w: Workflow) -> &tokio::sync::Notify {
        match w {
            Workflow::Wired => &self.wake_wired,
            Workflow::Bluetooth => &self.wake_bt,
            _ => &self.wake_wifi,
        }
    }

    /// An event or a link down for `w`: its retry looks again and its countdown starts over.
    fn wake(&self, w: Workflow) {
        self.retry_wake(w).notify_one();
    }

    fn retry_every(&self) -> Option<Duration> {
        let st = self.st();
        (!st.retry_off).then(|| st.retry_every.unwrap_or(RETRY_EVERY))
    }

    fn echo(&self) -> Duration {
        self.st().echo.unwrap_or(ECHO)
    }

    /// Test harness: the retry off (None) or on with this interval; the echo window.
    #[cfg(feature = "test-harness")]
    pub fn set_retry(&'static self, every: Option<Duration>) {
        {
            let mut st = self.st();
            st.retry_off = every.is_none();
            st.retry_every = every;
            st.retry.clear();
        }
        self.start_retry();
        for w in RETRIED {
            self.wake(w);
        }
    }

    #[cfg(feature = "test-harness")]
    pub fn set_echo(&self, d: Duration) {
        self.st().echo = Some(d);
    }

    fn set_retry_info(&self, w: Workflow, f: impl FnOnce(&mut RetryInfo)) {
        let info = {
            let mut st = self.st();
            let r = st.retry.entry(w).or_insert_with(|| RetryInfo::new(w));
            let old = r.clone();
            f(r);
            (old != *r).then(|| r.clone())
        };
        if let Some(info) = info {
            self.emit(Event::Retry { info });
        }
    }

    /// A session is up and the phone's report is live.
    fn phone_live(&self) -> Option<PhoneNet> {
        let st = self.st();
        if st.sessions.is_empty() {
            return None;
        }
        st.phone_net.clone()
    }

    fn realtime_any(&self) -> bool {
        let st = self.st();
        !st.holds.is_empty() || st.sessions.values().any(|s| s.pacer.realtime_open() > 0)
    }

    /// Holds a feature's realtime stream (camera, microphone, screen) from its start to its stop,
    /// across the moments between one channel ending (moved, lost, stalled) and the next opening.
    /// While held, the speed tests and the probe treat the active link's path as carrying a
    /// realtime stream, as they do for an open realtime channel; a test running on it is dropped
    /// and redone once the last hold and channel are gone.
    pub fn hold_realtime(&'static self, service: &str) -> RealtimeHold {
        let id = {
            let mut st = self.st();
            st.next_hold += 1;
            let id = st.next_hold;
            st.holds.insert(id, service.to_string());
            id
        };
        pace::bump_realtime_changes();
        RealtimeHold { link: self, id }
    }

    /// Why the retry of `w` waits for an event instead of trying; None: worth a try now.
    async fn retry_why_not(&'static self, w: Workflow) -> Option<String> {
        let kind = match w {
            Workflow::Wired => Kind::Wired,
            Workflow::Bluetooth => Kind::Bluetooth,
            _ => Kind::Wifi,
        };
        if !self.allowed(kind) {
            return Some(HELD.into());
        }
        let d = self.detector();
        if w == Workflow::Wired {
            if self.is_up_or_connecting(&TransportId::of(Kind::Wired)) {
                return Some("the cable is up".into());
            }
            if d.candidates(self, &[Kind::Wired]).await.is_empty() {
                return Some(if self.usb_listen_down() { "usbmux does not answer".into() } else { "no iPhone on USB".into() });
            }
            return None;
        }
        if w == Workflow::Bluetooth {
            if self.is_up_or_connecting(&TransportId::of(Kind::Bluetooth)) {
                return Some("Bluetooth is up".into());
            }
            // never a second bring-up beside a pairing: it would wait on it anyway, and the
            // pairing's end wakes this retry
            if self.st().bt_pairing.is_some() {
                return Some(PAIRING_PAUSE.into());
            }
            let seen = d.bluetooth_seen(self).await;
            if !seen.radio_on {
                return Some("Bluetooth is off on this PC".into());
            }
            if self.phone_live().is_some_and(|n| !n.bluetooth) {
                return Some("Bluetooth is off on the iPhone".into());
            }
            if !self.bluetooth_worth_trying(seen) {
                return Some("the iPhone is not paired with this PC".into());
            }
            return None;
        }
        if self.st().sessions.keys().any(|t| t.kind == Kind::Wifi) {
            return Some("Wi-Fi is up".into());
        }
        if d.network(self).await.is_none() {
            return Some("this PC has no network".into());
        }
        if self.phone_live().is_some_and(|n| !n.wifi && !n.cellular) {
            return Some("the iPhone has no network".into());
        }
        if !self.any_up() && d.candidates(self, &[Kind::Wifi]).await.is_empty() {
            return Some("no saved Wi-Fi link".into());
        }
        None
    }

    /// One link's retry: every [`RETRY_EVERY`] while it is worth a try, a run of its workflow
    /// (the cheap bring-up), never beside a run of the same workflow. Paused until an event while
    /// it is not; an event restarts the countdown (its own run goes at once). Ends at shutdown.
    async fn retry_loop(&'static self, w: Workflow) {
        loop {
            if self.st().shutting_down {
                self.set_retry_info(w, |r| {
                    r.next_at_ms = None;
                    r.paused = Some("the app is closing".into());
                });
                return;
            }
            let why = match self.retry_every() {
                None => Some("off".to_string()),
                Some(_) => self.retry_why_not(w).await,
            };
            let Some(every) = self.retry_every().filter(|_| why.is_none()) else {
                self.set_retry_info(w, |r| {
                    r.next_at_ms = None;
                    r.paused = why;
                });
                // with usbmux `Listen` down no attach would wake the cable's retry: it looks
                // again every interval until the session is back
                let poll = match self.retry_every() {
                    Some(every) if w == Workflow::Wired && self.usb_listen_down() => Some(every),
                    _ => None,
                };
                match poll {
                    Some(every) => {
                        tokio::select! {
                            _ = tokio::time::sleep(every) => {}
                            _ = self.retry_wake(w).notified() => {}
                        }
                    }
                    None => self.retry_wake(w).notified().await,
                }
                continue;
            };
            self.set_retry_info(w, |r| {
                r.paused = None;
                r.next_at_ms = Some(now_ms() + every.as_millis() as u64);
            });
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = self.retry_wake(w).notified() => continue,
            }
            if self.st().shutting_down || self.retry_why_not(w).await.is_some() {
                continue;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            // a run of this workflow is going (an event's): this try is skipped, no overlap
            if !self.launch(w, Mode::Retry, false, Some(tx)) {
                continue;
            }
            let res = rx.await.unwrap_or_default();
            let why = {
                let st = self.st();
                let bt = TransportId::of(Kind::Bluetooth);
                match st.errors.get(&bt.to_string()) {
                    Some(e) if w == Workflow::Bluetooth && !st.sessions.contains_key(&bt) => e.clone(),
                    _ => res,
                }
            };
            self.set_retry_info(w, |r| {
                r.tries += 1;
                r.last_at_ms = Some(now_ms());
                r.last = Some(why);
            });
        }
    }

    /// A pairing step of the Bluetooth bring-up (from the transport's blocking connect).
    pub(crate) fn pairing_note(&self, n: bluetooth::bond::PairNote) {
        let msg = n.text();
        let bonded = matches!(n, bluetooth::bond::PairNote::Done { paired: true, .. });
        let changed = {
            let mut st = self.st();
            if bonded {
                st.bluetooth_bonded = true;
            }
            std::mem::replace(&mut st.bt_pairing, msg.clone()) != msg
        };
        if bonded {
            store::update(|f| f.bluetooth_bonded = true);
        }
        if changed {
            let ended = msg.is_none();
            self.emit(Event::Pairing { message: msg });
            if ended {
                self.wake(Workflow::Bluetooth);
            }
        }
    }

    /// What one probe found per method, kept for this pair of networks (see
    /// [`probe::save_probed`]).
    pub(crate) fn note_probed(&self, pair: &str, results: &[(String, bool)], at_ms: u64) {
        let mut st = self.st();
        if st.pair.as_deref() == Some(pair) {
            for (m, worked) in results {
                st.net_probed.insert(m.clone(), store::Probed { worked: *worked, at_ms });
            }
        }
    }

    /// The Wi-Fi fingerprint: the PC's network and the phone's network report.
    async fn wifi_fp(&'static self) -> String {
        let pc = self.detector().fingerprint(self).await;
        let phone = self.st().phone_net.as_ref().map(|n| (n.wifi, n.cellular, n.wifi_net.clone()));
        format!("{pc}|{phone:?}")
    }

    /// The Bluetooth fingerprint: what the PC's stack knows of the phone (radio, pairing, the
    /// phone's carrier open) and whether the phone says its Bluetooth is on. A bring-up's own GATT
    /// connection and its drop (the OS's `ConnectionStatusChanged`, half a second later) leave it
    /// as it was: that event is the run's echo, not news.
    async fn bt_fp(&'static self) -> String {
        let seen = self.detector().bluetooth_seen(self).await;
        let phone = self.st().phone_net.as_ref().map(|n| n.bluetooth);
        format!("{seen:?}|{phone:?}")
    }

    /// The fingerprint of a soft workflow (None for the others, whose hints always run them).
    async fn soft_fp(&'static self, w: Workflow) -> Option<String> {
        match w {
            Workflow::Wifi => Some(self.wifi_fp().await),
            Workflow::Bluetooth => Some(self.bt_fp().await),
            _ => None,
        }
    }

    /// Notes how a run (or a Bluetooth bring-up) of `w` left things, for the echo check.
    fn note_fp(&self, w: Workflow, fp: String) {
        self.st().fp_end.insert(w, (fp, std::time::Instant::now()));
    }

    /// A hint for `w` now is the echo of its last run: within the echo window, with the
    /// fingerprint as that run left it.
    async fn is_echo(&'static self, w: Workflow) -> bool {
        let last = self.st().fp_end.get(&w).cloned();
        match last {
            Some((fp, at)) if at.elapsed() < self.echo() => self.soft_fp(w).await.as_ref() == Some(&fp),
            _ => false,
        }
    }

    /// Replaces what the workflows try (test harness: the fake phone). Call before anything else.
    pub fn set_detect(&self, d: Arc<dyn Detect>) {
        self.st().detect = Some(d);
    }

    pub(crate) fn detector(&self) -> Arc<dyn Detect> {
        self.st().detect.clone().unwrap_or_else(|| Arc::new(System))
    }

    pub(crate) fn bluetooth_known(&self) -> bool {
        self.st().bluetooth_known
    }

    /// Whether the Bluetooth bring-up is worth a try (a scan and a GATT connect): the radio is on
    /// and the phone is paired by any means (classic or LE), its Tetherly advertisement was heard,
    /// its Bluetooth link came up before, or the phone itself says its Bluetooth is on. No
    /// "connected" status is needed: an iPhone shows connected on classic only while audio runs.
    pub fn bluetooth_worth_trying(&self, seen: crate::detect::BluetoothSeen) -> bool {
        let phone = self.st().phone_net.as_ref().is_some_and(|n| n.bluetooth);
        crate::detect::bluetooth_worth_trying(seen, self.bluetooth_known(), phone)
    }

    /// Phone addresses with no route from this PC right now.
    pub(crate) fn no_route(&self) -> HashSet<std::net::SocketAddr> {
        self.st().no_route.clone()
    }

    fn test_gap(&self) -> Duration {
        self.st().test_gap.unwrap_or(TEST_GAP)
    }

    fn probe_limit(&self) -> Duration {
        self.st().probe_limit.unwrap_or(PROBE_LIMIT)
    }

    /// Test harness: the break between speed tests and the probe's bound.
    #[cfg(feature = "test-harness")]
    pub fn set_timing(&self, gap: Duration, probe_limit: Duration) {
        let mut st = self.st();
        st.test_gap = Some(gap);
        st.probe_limit = Some(probe_limit);
    }

    /// Reacts to an OS event the app saw, or the phone reported: the event's own workflow, and
    /// the search when nothing is up.
    pub fn hint(&'static self, h: Hint) {
        self.start();
        match h {
            Hint::Usb | Hint::PhoneApp => {
                self.detector().start(self);
                self.ensure_usb_listen();
                // usbmux may be served anew (csmuxd after Apple's service, or the service back):
                // with the cable down, `Listen` reopens at once, and the devices the new session
                // reports run the cable workflow
                if h == Hint::Usb && !self.is_up_or_connecting(&TransportId::of(Kind::Wired)) {
                    self.relisten.notify_one();
                }
                self.wake(Workflow::Wired);
                self.kick(Workflow::Wired, false);
            }
            Hint::Bluetooth => {
                // the Bluetooth workflow's own connection makes these events (the paired
                // iPhone's connection status, on and off): an echo neither runs it again nor
                // restarts its retry, or each run would kick the next (twice a second)
                self.bluetooth_hint();
                return;
            }
            Hint::Network => {
                // a route that was missing may be there now
                self.st().no_route.clear();
                self.wake(Workflow::Wifi);
                self.supersede_if_moved();
                self.kick_soft(Workflow::Wifi);
            }
            Hint::Phone => {
                self.wake(Workflow::Wifi);
                self.kick_soft(Workflow::Wifi);
            }
            Hint::Saved => {
                self.wake(Workflow::Wifi);
                self.kick(Workflow::Wifi, false);
            }
        }
        if !self.any_up() {
            self.kick(Workflow::Search, false);
        }
    }

    /// A Bluetooth event: its workflow once more unless the event is the echo of its last run (a
    /// hint during a run makes one more only if the fingerprint changed meanwhile), and the
    /// search when nothing is up. The background retry keeps trying every [`RETRY_EVERY`]
    /// whatever is dropped here.
    fn bluetooth_hint(&'static self) {
        let w = Workflow::Bluetooth;
        {
            let mut st = self.st();
            if st.shutting_down {
                return;
            }
            let f = st.wf.entry(w).or_default();
            if f.running {
                f.again_soft = true;
                return;
            }
        }
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            if self.is_echo(w).await {
                return;
            }
            self.wake(w);
            self.kick(w, false);
            if !self.any_up() {
                self.kick(Workflow::Search, false);
            }
        });
    }

    /// Wifi transports bound to a local address this PC no longer has are gone now, not after
    /// three missed pings.
    async fn drop_lost_wifi(&'static self) {
        let bound = self.st().sessions.values().any(|s| s.tid.kind == Kind::Wifi);
        if !bound {
            return;
        }
        let have: HashSet<std::net::IpAddr> = tokio::task::spawn_blocking(|| linkprobe::netinfo::adapters().into_iter().map(|a| a.ip).collect()).await.unwrap_or_default();
        let lost: Vec<Arc<Session>> = {
            let st = self.st();
            st.sessions.values().filter(|s| s.tid.kind == Kind::Wifi && wifi_local_ip(s).is_some_and(|ip| !have.contains(&ip))).cloned().collect()
        };
        for s in lost {
            s.set_down("the PC lost that network address", ChannelStatus::Moved);
            self.session_down(&s);
        }
    }

    /// Runs workflow `w` now, or once more after the run in progress (any number of events during
    /// a run make one more run). `force` (Wi-Fi): every method probed and tested again.
    pub fn kick(&'static self, w: Workflow, force: bool) {
        self.launch(w, Mode::Event, force, None);
    }

    /// A Wi-Fi hint that may be an echo of a run's own effects: during a run it makes one more run
    /// only if the network changed meanwhile; soon after one, only if it differs from how the run
    /// left it.
    pub(crate) fn kick_soft(&'static self, w: Workflow) {
        {
            let mut st = self.st();
            if st.shutting_down {
                return;
            }
            let f = st.wf.entry(w).or_default();
            if f.running {
                f.again_soft = true;
                return;
            }
        }
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            if self.is_echo(w).await {
                return;
            }
            self.kick(w, false);
        });
    }

    /// Starts a run of `w` in `mode`. False when one is going (an event then asks for one more;
    /// the retry skips its try) or the app is closing. `done` gets the first run's result.
    fn launch(&'static self, w: Workflow, mode: Mode, force: bool, done: Option<tokio::sync::oneshot::Sender<String>>) -> bool {
        // a held kind's workflow does not run at all: a run that only says "held" is still news
        // to the app's watcher, whose check makes the Bluetooth events that kick it again (a busy
        // loop while setup is incomplete). `allow` runs it once its kind is let go
        if self.workflow_held(w) {
            // nothing may come up: nothing is searched for (one event, only on a change)
            if w == Workflow::Search && !self.any_up() {
                self.set_reach(Reach::Unreachable);
            }
            if let Some(tx) = done {
                let _ = tx.send(format!("{w:?} is held: {HELD}"));
            }
            return false;
        }
        {
            let mut st = self.st();
            if st.shutting_down {
                return false;
            }
            let f = st.wf.entry(w).or_default();
            if mode == Mode::Event {
                f.force |= force;
            }
            if f.running {
                if mode == Mode::Event {
                    f.again = true;
                }
                return false;
            }
            f.running = true;
            f.retry_run = mode == Mode::Retry;
            f.step = None;
            // under the state lock, so it always matches the flags there
            self.busy.send_replace(true);
        }
        self.emit_wf(w);
        self.emit_busy();
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            let (mut mode, mut done) = (mode, done);
            loop {
                let force = if mode == Mode::Event { std::mem::take(&mut self.st().wf.entry(w).or_default().force) } else { false };
                if let Some(fp) = self.soft_fp(w).await {
                    self.st().fp_start.insert(w, fp);
                }
                let last = match (w, mode) {
                    (Workflow::Wired, _) => self.run_check(w, Kind::Wired).await,
                    (Workflow::Bluetooth, _) => self.run_check(w, Kind::Bluetooth).await,
                    (Workflow::Wifi, Mode::Event) => self.run_wifi(force, false).await,
                    (Workflow::Wifi, Mode::Retry) => self.run_wifi(false, true).await,
                    (Workflow::Search, _) => self.run_search().await,
                };
                if let Some(tx) = done.take() {
                    let _ = tx.send(last.clone());
                }
                // hints during a Wi-Fi or Bluetooth run that left things as they were are the
                // run's echo
                let soft = std::mem::take(&mut self.st().wf.entry(w).or_default().again_soft);
                let fp_end = self.soft_fp(w).await;
                let mut st = self.st();
                let soft_real = soft && fp_end.is_some() && fp_end.as_ref() != st.fp_start.get(&w);
                if let Some(fp) = fp_end {
                    st.fp_end.insert(w, (fp, std::time::Instant::now()));
                }
                let shutting = st.shutting_down;
                let f = st.wf.entry(w).or_default();
                f.runs += 1;
                f.last = Some(last);
                f.step = None;
                let more = std::mem::take(&mut f.again) || soft_real;
                if !more || shutting {
                    f.running = false;
                    let any = st.wf.values().any(|f| f.running);
                    self.busy.send_replace(any);
                    drop(st);
                    self.emit_wf(w);
                    self.emit_busy();
                    // the retry's countdown starts from the end of a run of its link
                    if RETRIED.contains(&w) && mode == Mode::Event {
                        self.wake(w);
                    }
                    break;
                }
                f.retry_run = false;
                mode = Mode::Event;
                drop(st);
                self.emit_wf(w);
            }
        });
        true
    }

    fn emit_wf(&self, w: Workflow) {
        let info = Self::info(&self.st(), w);
        self.emit(Event::Workflow { info });
    }

    fn set_step(&self, w: Workflow, step: Step) {
        self.st().wf.entry(w).or_default().step = Some(step);
        self.emit_wf(w);
    }

    fn emit_busy(&self) {
        let (rechecking, probe_pending) = {
            let st = self.st();
            (st.wf.values().any(|f| f.running), st.wf.get(&Workflow::Wifi).is_some_and(|f| f.running))
        };
        self.emit(Event::Rechecking { rechecking, probe_pending });
    }

    /// Returns once no workflow runs (at once when none does).
    pub async fn settled(&self) {
        let mut rx = self.busy.subscribe();
        let _ = rx.wait_for(|r| !*r).await;
    }

    fn any_up(&self) -> bool {
        !self.st().sessions.is_empty()
    }

    fn set_reach(&self, r: Reach) {
        let changed = std::mem::replace(&mut self.st().reach, r) != r;
        if changed {
            self.emit(Event::Reach { reach: r });
        }
    }

    /// The cable and Bluetooth workflows: switch to the best link up, check the phone over
    /// `kind`; no answer: it leaves the list (its session is taken down); an answer: it is in the
    /// list. Either way the list rule then picks the active link.
    async fn run_check(&'static self, w: Workflow, kind: Kind) -> String {
        let name = if kind == Kind::Wired { "the cable" } else { "Bluetooth" };
        if !self.allowed(kind) {
            return format!("{name} is held: {HELD}");
        }
        self.set_step(w, Step::Switch);
        self.switch();
        self.set_step(w, Step::Check { kind });
        if !self.check(kind).await {
            return format!("the phone does not answer over {name}");
        }
        self.set_step(w, Step::Switch);
        self.switch();
        format!("the phone answers over {name}")
    }

    /// Whether the phone answers over `kind`: a check ping on its session when it is up, else a
    /// bring-up from what the OS knows (the phone on USB, the paired phone).
    async fn check(&'static self, kind: Kind) -> bool {
        let id = TransportId::of(kind);
        let up = self.st().sessions.get(&id).cloned();
        if let Some(s) = up {
            // Bluetooth's pong can wait behind seconds of queued data on a busy link
            let within = if kind == Kind::Bluetooth { CHECK * 3 } else { CHECK };
            if s.answers(within).await {
                return true;
            }
            s.set_down("no answer to the check", ChannelStatus::Moved);
            self.session_down(&s);
        }
        let kinds: &'static [Kind] = if kind == Kind::Wired { &[Kind::Wired] } else { &[Kind::Bluetooth] };
        for c in self.detector().candidates(self, kinds).await {
            if self.bring_up_cand(c, true).await.is_some() {
                return true;
            }
        }
        false
    }

    /// The Wi-Fi workflow (see the module text). `force`: the manual run, every method probed and
    /// every speed tested whatever is cached. `retry`: the background retry's cheap run: the
    /// targets that worked on this network come up, never a probe, and no speed test while a
    /// realtime stream is open.
    async fn run_wifi(&'static self, force: bool, retry: bool) -> String {
        let w = Workflow::Wifi;
        self.drop_lost_wifi().await;
        self.set_step(w, Step::Switch);
        self.switch();
        if !retry && !self.any_up() {
            return "nothing is up to probe over".into();
        }
        let d = self.detector();
        let Some(net) = d.network(self).await else {
            return "the PC has no network".into();
        };
        // the cache of this pair of networks (the PC's, the phone's); the phone moving from
        // Wi-Fi to cellular, back, or to another Wi-Fi is another pair
        let pair = self.set_net(&net).await;
        let phone_now = self.st().phone_net.as_ref().and_then(|n| n.wifi_net.clone());
        // the master cache: one result per method under this pair of networks (the laptop's and
        // the phone's identities) and the method. A hit only lets the run jump ahead: the cached
        // working links come up at once by their cached speeds (below), and the probe still tests
        // every method and speed tests every one that works; fresh results update the cache and
        // move the list (a cached link whose fresh test fails is dropped). It runs once per pair
        // per app run: at startup and on every network change of either side (a new pair); an
        // event that changes nothing (an echo, a report blip) does not run it again, a run cut
        // short does (on the next carrier or the retry)
        let tried = self.st().probe_tried.as_deref() == Some(pair.as_str());
        let resume = false;
        let untested: Vec<String> = Vec::new();
        let away = self.st().phone_away;
        // a suspect run's redo tests the same methods again
        let redo = !retry && std::mem::take(&mut self.st().probe_redo_pending);
        let want = !probe::held() && !retry && !away && (force || redo || !tried);
        let quiet = !retry || !self.realtime_any();
        // the methods with a speed cached for this pair join the list now, beside the probe, not
        // after it (a resume probes only what no run reached)
        let early = if want && !force {
            let speeds = self.st().net_speeds.clone();
            let mut groups: BTreeMap<TransportId, Vec<Candidate>> = BTreeMap::new();
            for c in d.candidates(self, &[Kind::Wifi]).await {
                if speeds.contains_key(&c.id().to_string()) {
                    groups.entry(c.id()).or_default().push(c);
                }
            }
            (!groups.is_empty()).then(|| {
                let _g = self.rt.enter();
                self.rt.spawn(self.join_cached(groups.into_iter().collect(), speeds))
            })
        } else {
            None
        };
        // 3: the probe over the best comms channel up
        let mut done = ProbeDone::default();
        let mut resuming = false;
        let mut waiting = false;
        if net.methods.is_empty() || !want || !self.any_up() || !quiet || self.st().probe_running {
        } else if self.realtime_on_wifi() {
            // a note, not a run's end: the last run's result stays the status's
            self.emit(Event::Probe { progress: ProbeProgress::Skipped { reason: "waits for the camera, microphone or screen stream on Wi-Fi to end".into() } });
            self.probe_after_realtime();
        } else if let Some(via) = self.probe_via() {
            // the phone must answer over the link in use first: one that just came back to the
            // foreground (or a cable session left over from before) does not yet
            let (via, ready) = self.ready_via(via).await;
            if !ready {
                done.message = format!("waits for the iPhone to answer over {}", kind_text(via.kind()));
            } else {
                resuming = !force && !redo && resume;
                let scope = if resuming { NetScope { methods: untested.clone(), ..net.clone() } } else { net.clone() };
                {
                    let mut st = self.st();
                    st.probed_pair = Some(pair.clone());
                    st.probe_superseded = false;
                    st.probe_pair = Some(pair.clone());
                    // every method the probe finds is speed tested again, cached or not
                    st.probe_force = true;
                    if force {
                        st.tested.clear();
                    }
                }
                done = self.probe_run(via.clone(), &scope, force).await;
                {
                    let mut st = self.st();
                    st.probe_pair = None;
                    st.probe_force = false;
                }
            }
            // a run cancelled for a network change is not a failure: the new network's follows
            let superseded = std::mem::take(&mut self.st().probe_superseded);
            // a run that completed cached a result for every method it tested, working or not:
            // nothing to run again; only a run cut short retries (with the doubling wait)
            let failed = !done.busy && !superseded && !done.ran();
            {
                let mut st = self.st();
                st.probe_fails = if failed { st.probe_fails.saturating_add(1) } else { 0 };
            }
            let again = failed && self.probe_retry_later(force);
            waiting = again;
            // the job lock was taken: it did not run, and the job's end runs this again. No retry
            // (a completed run, or the background retry off): the cache stands
            {
                let mut st = self.st();
                // cut short for a known cause: it runs again the moment a carrier comes up or the
                // phone app is back (the timer is only the fallback)
                st.probe_cut = failed;
            }
            if !done.busy && !again && !superseded {
                self.st().probe_tried = Some(pair.clone());
                if ready && resuming {
                    {
                        let mut st = self.st();
                        if st.pair.as_deref() == Some(pair.as_str()) {
                            st.net_resumed = true;
                        }
                    }
                    let key = pair.clone();
                    let _ = tokio::task::spawn_blocking(move || store::set_resumed(&key)).await;
                }
            }
            // failed methods are saved too, so they stay skipped for this pair; only a completed
            // probe writes them, a failed connect never does.
            // A run that finds nothing working where the pair's cache has successes (or whose
            // methods did not authenticate) is suspect: the cache is kept and the run is redone
            // once, at once, with fresh credentials. A run over methods new to the pair may well
            // find none working, so that alone is not suspect
            let had_ok = { let st = self.st(); done.results.iter().any(|(m, _)| st.net_probed.get(m).is_some_and(|p| p.worked)) };
            let none_ok = done.ran() && !done.results.iter().any(|(_, ok)| *ok);
            let suspect = done.auth_mismatch || (had_ok && none_ok);
            if done.ran() && !(had_ok && none_ok) {
                probe::save_probed(self, &pair, &done.results, phone_now.clone()).await;
            }
            let redo = {
                let mut st = self.st();
                let redo = suspect && !superseded && !std::mem::replace(&mut st.probe_redone, true);
                if !suspect {
                    st.probe_redone = false;
                }
                if redo {
                    st.probe_tried = None;
                    st.probe_redo_pending = true;
                }
                redo
            };
            if redo {
                self.emit(Event::Probe { progress: ProbeProgress::Skipped { reason: "the run found nothing that authenticates where methods worked before: run again with fresh credentials".into() } });
                self.kick(Workflow::Wifi, false);
            }
            let found: Vec<TransportId> = done.found.iter().map(|c| c.id()).collect();
            if !ready && again {
                // nothing ran: a shown result stays, the panel says what it waits for
                probe::report(self, ProbeProgress::Waiting { via: via.kind(), reason: std::mem::take(&mut done.message) });
            } else {
                let reason = done.message.clone();
                probe::report(
                    self,
                    match done.outcome {
                        Some(outcome) if done.ran() => ProbeProgress::Finished { outcome, message: std::mem::take(&mut done.message), wifi: found, probed: net.methods.len() },
                        _ => ProbeProgress::Skipped { reason: if done.message.is_empty() { "the probe did not run".into() } else { std::mem::take(&mut done.message) } },
                    },
                );
                if again {
                    // the run may have gone on over another link: the one in use now
                    let now = self.probe_via().map_or(via.kind(), |v| v.kind());
                    probe::report(self, ProbeProgress::Waiting { via: now, reason });
                }
            }
        }
        let ran = done.ran();
        // what a run that did not complete saw working comes up too
        // (a resume probed only what no run reached: the pair's cached links come up beside it)
        let partial: Vec<Candidate> = if ran && !resuming { vec![] } else { std::mem::take(&mut done.found) };
        let found: Vec<Candidate> = if ran && !resuming {
            std::mem::take(&mut done.found)
        } else {
            // no probe: the saved targets with a speed cached for this network, or that the probe
            // found working here (they get their speed test)
            let (speeds, worked) = {
                let st = self.st();
                let worked: HashSet<String> = st.net_probed.iter().filter(|(_, p)| p.worked).map(|(m, _)| m.clone()).collect();
                (st.net_speeds.clone(), worked)
            };
            let have: HashSet<TransportId> = partial.iter().map(|c| c.id()).collect();
            let mut v: Vec<Candidate> = d.candidates(self, &[Kind::Wifi]).await.into_iter().filter(|c| { let id = c.id(); !have.contains(&id) && (speeds.contains_key(&id.to_string()) || worked.contains(&id.name)) }).collect();
            v.extend(partial);
            v
        };
        // methods the probe found not working here go from the list
        if ran {
            let failed: HashSet<&String> = done.results.iter().filter(|(_, ok)| !ok).map(|(m, _)| m).collect();
            let gone: Vec<Arc<Session>> = self.st().sessions.values().filter(|s| s.tid.kind == Kind::Wifi && failed.contains(&s.tid.name)).cloned().collect();
            for s in gone {
                s.set_down("the probe no longer finds this method", ChannelStatus::Moved);
                self.session_down(&s);
            }
        }
        // in the order found: the speed tests are queued in it
        let mut groups: Vec<(TransportId, Vec<Candidate>)> = Vec::new();
        for c in found {
            let id = c.id();
            match groups.iter_mut().find(|(g, _)| *g == id) {
                Some((_, list)) => list.push(c),
                None => groups.push((id, vec![c])),
            }
        }
        let speeds = self.st().net_speeds.clone();
        // a run that probed tests what it found; without a probe the cache stands
        let (cached, mut fresh): (Vec<_>, Vec<_>) = groups.into_iter().partition(|(id, _)| !(force || ran) && speeds.contains_key(&id.to_string()));
        // the retry runs no speed test beside a realtime stream
        if !quiet {
            fresh.clear();
        }
        let (n_saved, n_new) = (cached.len(), fresh.len());
        self.set_step(w, Step::Methods { saved: n_saved, testing: n_new, tested: 0 });
        if let Some(h) = early {
            let _ = h.await;
        }
        // 4a: the cached ones join the list by their saved speeds at once (the list rule switches)
        let saved = async {
            if cached.is_empty() {
                return;
            }
            let worked = self.join_cached(cached, speeds.clone()).await;
            probe::report(self, ProbeProgress::Cached { methods: n_saved, worked });
        };
        // 4b: the others all come up at once and join the list by the probe's figure; each is
        // queued for its speed test the moment it is up (the ones the probe offered mid-run are
        // queued already, or tested: not again). The queue runs them one at a time; each moves
        // in the list as its test ends. The run ends when all of them are done.
        let new = async {
            let ids: Vec<TransportId> = fresh.iter().map(|(id, _)| id.clone()).collect();
            // all come up at once; each is queued as soon as it and the ones found before it are
            // up (or failed), so the tests keep the order found
            let ups: Vec<_> = fresh
                .into_iter()
                .map(|(_, list)| {
                    self.rt.spawn(async move {
                        for c in list {
                            if let Some(s) = self.bring_up_cand(c, false).await {
                                return Some(s);
                            }
                        }
                        None
                    })
                })
                .collect();
            for h in ups {
                if let Ok(Some(s)) = h.await {
                    self.queue_test(s, false);
                }
            }
            self.wait_tests(&ids, |n| {
                let mut st = self.st();
                if let Some(Step::Methods { tested, .. }) = st.wf.get_mut(&Workflow::Wifi).and_then(|f| f.step.as_mut()) {
                    *tested = n;
                }
                drop(st);
                self.emit_wf(Workflow::Wifi);
            })
            .await;
        };
        tokio::join!(saved, new);
        // the probe is done: the links whose figures it crowded get their solo test
        if ran {
            self.wake_tests();
        }
        // 5: all new ones done: the most preferred link
        self.set_step(w, Step::Switch);
        self.switch();
        if force {
            let wired = self.st().sessions.get(&TransportId::of(Kind::Wired)).cloned();
            if let Some(s) = wired {
                self.queue_test(s, true);
            }
        }
        let how = if ran {
            "probed"
        } else if net.methods.is_empty() {
            "nothing to probe"
        } else if !want {
            "known networks, cache used"
        } else if waiting {
            "waits for the phone, cache used"
        } else {
            "probe not run, cache used"
        };
        let up = self.st().sessions.keys().filter(|t| t.kind == Kind::Wifi).count();
        if retry {
            return if up > 0 { format!("{up} Wi-Fi link up") } else if n_saved + n_new == 0 { "no saved Wi-Fi link answers".into() } else { format!("none of {} saved Wi-Fi links came up", n_saved + n_new) };
        }
        format!("{how}: {n_saved} saved, {n_new} tested")
    }

    /// Brings up each cached method (the candidates of one id in turn until one comes up) and
    /// ranks it by its saved speed: each joins the list, and the watcher runs, the moment it is
    /// up. Returns how many came up.
    async fn join_cached(&'static self, groups: Vec<(TransportId, Vec<Candidate>)>, speeds: BTreeMap<String, f64>) -> usize {
        let mut set = tokio::task::JoinSet::new();
        for (id, list) in groups {
            let m = speeds.get(&id.to_string()).copied().unwrap_or(0.0);
            set.spawn(async move {
                for c in list {
                    if let Some(s) = self.bring_up_cand(c, false).await {
                        self.rank_cached(&s, m);
                        return true;
                    }
                }
                false
            });
        }
        let mut worked = 0;
        while let Some(r) = set.join_next().await {
            worked += usize::from(r.unwrap_or(false));
        }
        worked
    }

    /// One probe run: started once and bounded by the probe limit as a whole. When the carrier
    /// its coordination runs over drops mid-run, it resumes over the next carrier up (up to
    /// [`MAX_RESUMES`] times): the methods it already saw working are kept and not probed again,
    /// and the panel sees one run, not a new start.
    async fn probe_run(&'static self, mut via: Via, net: &NetScope, force: bool) -> ProbeDone {
        let w = Workflow::Wifi;
        let d = self.detector();
        let limit = self.probe_limit();
        probe::beat();
        let mut methods = net.methods.clone();
        let mut kept: Vec<Candidate> = Vec::new();
        let mut confirmed: Vec<String> = Vec::new();
        let mut resumes = 0u32;
        self.st().probe_running = true;
        probe::report(self, ProbeProgress::Started { via: via.kind(), methods: net.methods.len() });
        let mut done = loop {
            self.set_step(w, Step::Probe { via: via.kind() });
            let carrier = self.carrier_of(&via);
            let req = ProbeRequest { via: via.clone(), profile: net.profile.clone(), methods: methods.clone(), full: force || net.profile.is_none(), limit };
            // bounded by stalls, not by length: the probe's own cancel stops it once it makes no
            // progress for the limit (lock released, report built); dropping it is the last resort.
            // A network change or the phone app leaving cancels it (`supersede_probe`): it then
            // ends its session with the phone and lets the job lock go
            let token = CancellationToken::new();
            self.st().probe_cancel = Some(token.clone());
            let run = probe::until_stalled(limit + Duration::from_secs(10), d.discover(self, req));
            tokio::pin!(run);
            let mut done = tokio::select! {
                r = &mut run => match r {
                    Some(done) => done,
                    None => ProbeDone { message: format!("the probe made no progress for {} s", limit.as_secs()), ..Default::default() },
                },
                _ = token.cancelled() => {
                    // the run's own cancel ends it cleanly (its listeners, advertisements and
                    // session with the phone) before the next one binds the same ports
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut run).await;
                    ProbeDone { outcome: Some(linkprobe::Outcome::Cancelled), message: "superseded".into(), ..Default::default() }
                }
            };
            self.st().probe_cancel = None;
            if token.is_cancelled() {
                break done;
            }
            if done.ran() || done.busy {
                break done;
            }
            for m in std::mem::take(&mut done.confirmed) {
                if !confirmed.contains(&m) {
                    confirmed.push(m);
                }
            }
            kept.append(&mut done.found);
            let lost = done.carrier_lost || self.carrier_of(&via) != carrier;
            if !lost || resumes >= MAX_RESUMES {
                break done;
            }
            let Some(next) = self.wait_via(tokio::time::Instant::now() + limit).await else {
                done.message = format!("{}; no carrier came back to finish over", done.message);
                break done;
            };
            resumes += 1;
            via = next;
            methods.retain(|m| !confirmed.contains(m));
            probe::report(self, ProbeProgress::Resumed { via: via.kind(), attempt: resumes, reason: done.message.clone(), left: methods.len() });
            if methods.is_empty() {
                // every method was seen working before the drop: nothing left to ask
                break ProbeDone { outcome: Some(linkprobe::Outcome::LinkChosen), message: "every method worked".into(), ..Default::default() };
            }
        };
        if done.ran() || (done.outcome.is_some() && methods.is_empty()) {
            for m in &confirmed {
                if !done.results.iter().any(|(x, _)| x == m) {
                    done.results.push((m.clone(), true));
                }
            }
        }
        let later = std::mem::take(&mut done.found);
        let ids: HashSet<TransportId> = later.iter().map(|c| c.id()).collect();
        kept.retain(|c| !ids.contains(&c.id()));
        kept.extend(later);
        done.found = kept;
        self.st().probe_running = false;
        done
    }

    /// The session the probe's coordination depends on (its id): the cable's or Bluetooth's, or
    /// the data link session it opens its channel on. None: that one is down.
    fn carrier_of(&self, via: &Via) -> Option<u64> {
        let st = self.st();
        match via {
            Via::Wired => st.sessions.get(&TransportId::of(Kind::Wired)).map(|s| s.id),
            Via::Bluetooth => st.sessions.get(&TransportId::of(Kind::Bluetooth)).map(|s| s.id),
            Via::Link(s) => st.sessions.get(&s.tid).filter(|x| x.id == s.id).map(|x| x.id),
        }
    }

    /// The next carrier for the probe's coordination, once one is up and the phone answers over
    /// it (woken by bring-ups, no timer); None at `deadline` or shutdown.
    async fn wait_via(&'static self, deadline: tokio::time::Instant) -> Option<Via> {
        let mut rx = self.bringing.subscribe();
        loop {
            if let Some(v) = self.probe_via() {
                if self.via_answers(&v).await {
                    return Some(v);
                }
            }
            tokio::select! {
                r = rx.changed() => if r.is_err() { return None },
                _ = tokio::time::sleep_until(deadline) => return None,
                _ = self.closing.cancelled() => return None,
            }
        }
    }

    /// What the probe's coordination runs over: the link in use (the cable while it is up, which
    /// then leads; else the Wi-Fi link in use, even when another is faster; Bluetooth only when it
    /// is the one in use). Nothing active: the cable, else any Wi-Fi link, else Bluetooth.
    fn probe_via(&self) -> Option<Via> {
        let st = self.st();
        let via = |s: &Arc<Session>| match s.tid.kind {
            Kind::Wired => Via::Wired,
            Kind::Bluetooth => Via::Bluetooth,
            Kind::Wifi => Via::Link(s.clone()),
        };
        // a session already ending is not the link in use any more
        let live = |s: &&Arc<Session>| !s.down.is_cancelled();
        if let Some(s) = st.active.as_ref().and_then(|a| st.sessions.get(a)).filter(live) {
            return Some(via(s));
        }
        let of = |k: Kind| st.sessions.values().filter(live).find(|s| s.tid.kind == k);
        of(Kind::Wired).or_else(|| of(Kind::Wifi)).or_else(|| of(Kind::Bluetooth)).map(via)
    }

    /// The link in use the phone answers over now, starting with `via`: one that went down while
    /// it was checked gives way to the next link in use; one that is up but does not answer
    /// (the phone app not back yet) is waited for. False: the phone does not answer over `via`.
    async fn ready_via(&'static self, mut via: Via) -> (Via, bool) {
        let mut seen: HashSet<Option<u64>> = HashSet::new();
        loop {
            let id = self.carrier_of(&via);
            if self.via_answers(&via).await {
                return (via, true);
            }
            seen.insert(id);
            match self.probe_via() {
                Some(next) if !seen.contains(&self.carrier_of(&next)) => via = next,
                _ => return (via, false),
            }
        }
    }

    /// Whether the phone answers on the data link session of `via` now (a check ping): a link
    /// that is listed but whose phone app is not back yet does not.
    async fn via_answers(&self, via: &Via) -> bool {
        let s = {
            let st = self.st();
            match via {
                Via::Wired => st.sessions.get(&TransportId::of(Kind::Wired)).cloned(),
                Via::Bluetooth => st.sessions.get(&TransportId::of(Kind::Bluetooth)).cloned(),
                Via::Link(s) => st.sessions.get(&s.tid).filter(|x| x.id == s.id).cloned(),
            }
        };
        match s {
            Some(s) => s.answers(CHECK).await,
            None => false,
        }
    }

    /// The probe did not complete: the Wi-Fi workflow runs it again [`PROBE_RETRY_WAIT`] later
    /// (at most the retry interval, so the test harness's short interval stays short), every
    /// time it fails, with no backoff and no limit. False only while the background retry is off
    /// (test harness). One retry is armed at a time.
    /// The wait before the next try after `fails` runs in a row ended with nothing: 2 s, then
    /// doubling up to a minute. A new carrier or a phone report kicks the workflow sooner.
    pub(crate) fn probe_retry_wait(base: Duration, fails: u32) -> Duration {
        let n = fails.saturating_sub(1).min(5);
        (base * 2u32.pow(n)).min(PROBE_RETRY_MAX)
    }


    fn probe_retry_later(&'static self, force: bool) -> bool {
        let Some(every) = self.retry_every() else {
            return false;
        };
        if std::mem::replace(&mut self.st().probe_retry_armed, true) {
            return true;
        }
        let fails = self.st().probe_fails.max(1);
        let wait = Self::probe_retry_wait(PROBE_RETRY_WAIT.min(every), fails);
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.closing.cancelled() => {
                    self.st().probe_retry_armed = false;
                    return;
                }
            }
            self.st().probe_retry_armed = false;
            self.kick(Workflow::Wifi, force);
        });
        true
    }

    /// The search: only while nothing is up. Every saved link at once, then the bounded retries;
    /// nothing: unreachable. Something: the Wi-Fi workflow looks for wifi methods over it.
    async fn run_search(&'static self) -> String {
        let w = Workflow::Search;
        if self.any_up() {
            return "a link is up".into();
        }
        let d = self.detector();
        if let Some(net) = d.network(self).await {
            self.set_net(&net).await;
        }
        for (attempt, wait) in std::iter::once(None).chain(RETRY.iter().map(Some)).enumerate() {
            if let Some(wt) = wait {
                // a newer event runs the whole thing again anyway
                if self.any_up() || self.st().wf.get(&w).is_some_and(|f| f.again) {
                    break;
                }
                tokio::time::sleep(*wt).await;
            }
            if self.any_up() {
                break;
            }
            self.set_reach(Reach::Searching);
            self.set_step(w, Step::Search { attempt: attempt as u32 + 1 });
            // held kinds are not tried at all
            if ![Kind::Wired, Kind::Bluetooth, Kind::Wifi].into_iter().any(|k| self.allowed(k)) {
                break;
            }
            let c: Vec<Candidate> = d.candidates(self, &[Kind::Wired, Kind::Bluetooth, Kind::Wifi]).await.into_iter().filter(|c| self.allowed(c.id().kind)).collect();
            self.bring_up_all(c).await;
            if self.any_up() {
                break;
            }
        }
        self.switch();
        if self.any_up() {
            self.set_reach(Reach::Up);
            self.kick(Workflow::Wifi, false);
            "found a link".into()
        } else {
            self.set_reach(Reach::Unreachable);
            "nothing reaches the phone".into()
        }
    }

    /// The network the PC is on, with the phone's as it last reported it: the cache of that pair
    /// ranks Wi-Fi links from now on. For another pair the figures measured so far count as saved
    /// ones until the workflow replaces them. Returns the pair's cache key.
    async fn set_net(&self, net: &NetScope) -> String {
        let (same_net, live, cur) = {
            let st = self.st();
            (st.net.as_ref().is_some_and(|n| n.id == net.id), st.phone_net.as_ref().map(store::phone_key), st.pair.clone())
        };
        // a firm report names the phone's network; none yet (a restart, a link up before the
        // phone's first report), `offline` or `wifi` with no subnet (a blip) keep the pair in
        // use, else the phone's network last seen with this PC network
        let firm = live.clone().filter(|k| k != "offline" && k != "wifi");
        let (phone, assumed) = match firm {
            Some(k) => (Some(k), false),
            None if same_net && cur.is_some() => {
                let key = cur.clone().unwrap_or_default();
                let phone = key.strip_prefix(&format!("{}|", net.id)).map(str::to_string);
                (phone, true)
            }
            None => {
                let id = net.id.clone();
                let last = tokio::task::spawn_blocking(move || store::last_phone(&id)).await.ok().flatten();
                // an old phone build never names a subnet: its `wifi` stands when nothing better
                // was ever seen
                let last = last.filter(|l| live.as_deref() != Some("wifi") || l.starts_with("wifi"));
                (last.or(live.filter(|k| k == "wifi")), true)
            }
        };
        let key = store::pair_key(&net.id, phone.as_deref());
        let same = same_net && cur.as_deref() == Some(key.as_str());
        self.st().phone_assumed = assumed;
        if !same {
            let id = net.id.clone();
            let cache = tokio::task::spawn_blocking(move || {
                if let (Some(p), false) = (phone.as_deref(), assumed) {
                    store::set_last_phone(&id, p);
                }
                store::net_pair(&id, phone.as_deref())
            })
            .await
            .unwrap_or_default();
            let mut st = self.st();
            st.net_speeds = cache.speeds;
            st.net_probed = cache.probed;
            st.net_resumed = cache.resumed;
            st.pair = Some(key.clone());
            // the probe's figures were for the pair before, and so were the Wi-Fi tests queued
            // or done: the new pair's run tests again
            st.probe_mbps.clear();
            st.tests.retain(|q| q.s.tid.kind != Kind::Wifi);
            st.tested.clear();
            for (t, r) in st.rank.iter_mut() {
                if t.kind == Kind::Wifi && r.measured {
                    r.measured = false;
                    r.cached = true;
                }
            }
        }
        let mut st = self.st();
        if !same_net {
            st.no_route.clear();
        }
        st.net = Some(net.clone());
        key
    }

    /// A Wi-Fi method the probe found usable mid-run, with its figure so far: it comes up now (or
    /// moves, when up) and joins the list by that figure, so a faster one takes over at once, and
    /// its speed test is queued at once ([`Link::queue_test`]) while the probe goes on finding the
    /// others; the test's figure replaces the probe's the moment it lands. A method with a speed
    /// cached for this pair is not tested again, unless the probe is the manual run.
    pub(crate) fn offer_probed(&'static self, c: Candidate, mbps: Option<f64>) {
        let id = c.id();
        let up = {
            let mut st = self.st();
            if let Some(m) = mbps {
                st.probe_mbps.insert(id.clone(), m);
            }
            st.sessions.get(&id).cloned()
        };
        let then = move |s: Arc<Session>| {
            let (m, test) = {
                let st = self.st();
                // a speed cached for this pair ranks it at once and stands for its test
                let cached = if st.probe_force { None } else { st.net_speeds.get(&s.tid.to_string()).copied() };
                (cached.or_else(|| st.probe_mbps.get(&s.tid).copied()), cached.is_none())
            };
            if let Some(m) = m {
                self.rank_cached(&s, m);
            }
            if test {
                self.queue_test(s, false);
            }
        };
        if let Some(s) = up {
            then(s);
            return;
        }
        // a bring-up of it already under way (the cached target, maybe at the phone's old address)
        // is waited for; if it fails, this candidate (where the probe just reached the phone) is
        // tried after it instead of dropped
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            for _ in 0..2 {
                if let Some(s) = self.bring_up_cand(c.clone(), false).await {
                    then(s);
                    return;
                }
                let until = tokio::time::Instant::now() + Duration::from_secs(10);
                while self.is_up_or_connecting(&id) && tokio::time::Instant::now() < until {
                    if let Some(s) = self.st().sessions.get(&id).cloned() {
                        then(s);
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });
    }

    /// Ranks `s` by its cached speed (a figure measured on this network stays).
    fn rank_cached(&'static self, s: &Arc<Session>, m: f64) {
        {
            let mut st = self.st();
            let Some(r) = st.rank.get_mut(&s.tid) else { return };
            if r.measured {
                r.listed = true;
            } else {
                *r = Rank { mbps: m, up: m, down: m, cached: true, listed: true, ..Rank::default() };
            }
        }
        if s.set_speed(mbps_to_bytes(m), false) {
            self.emit_link(s);
        }
        self.repick();
    }

    /// A realtime channel is open on a wifi transport (the probe's measurements would crowd it).
    pub(crate) fn realtime_on_wifi(&self) -> bool {
        let st = self.st();
        let held = !st.holds.is_empty() && st.active.as_ref().is_some_and(|a| a.kind == Kind::Wifi);
        held || st.sessions.values().any(|s| s.tid.kind == Kind::Wifi && s.pacer.realtime_open() > 0)
    }

    /// Runs the Wi-Fi workflow once no realtime channel is open on wifi any more. Woken by the
    /// pacers' realtime changes, not a timer.
    pub(crate) fn probe_after_realtime(&'static self) {
        if std::mem::replace(&mut self.st().probe_waiting, true) {
            return;
        }
        self.rt.spawn(async move {
            let mut ch = pace::realtime_changes();
            while self.realtime_on_wifi() {
                if ch.changed().await.is_err() {
                    break;
                }
            }
            self.st().probe_waiting = false;
            self.kick(Workflow::Wifi, false);
        });
    }

    /// The saved speed of `id`: wifi under the network in use, the rest file-wide.
    fn saved_of(st: &State, id: &TransportId) -> Option<f64> {
        if id.kind == Kind::Bluetooth {
            return None;
        }
        let key = id.to_string();
        if id.kind == Kind::Wifi && st.net.is_some() {
            return st.net_speeds.get(&key).copied();
        }
        st.saved_speeds.get(&key).copied()
    }

    /// Test harness: an app restart as the Wi-Fi cache sees it: what is kept in memory only
    /// (the pair in use, its cache, the phone's last report, the runs tried) is forgotten; the
    /// file stays.
    #[cfg(feature = "test-harness")]
    pub fn forget_memory(&self) {
        let mut st = self.st();
        st.net_speeds.clear();
        st.net = None;
        st.net_probed.clear();
        st.net_resumed = false;
        st.pair = None;
        st.probe_mbps.clear();
        st.phone_net = None;
        st.phone_assumed = false;
        st.fp_end.clear();
        st.last_probe = None;
        st.probe_tried = None;
        st.no_route.clear();
        st.tested.clear();
        st.probe_cut = false;
        st.phone_away = false;
        st.probe_redone = false;
        st.probe_redo_pending = false;
    }

    /// Forgets every saved speed and probe result, here and on disk (the phone was removed from
    /// this PC, or a test starts clean). This PC's id stays.
    pub fn forget_cache(&self) {
        let mut st = self.st();
        st.saved_speeds.clear();
        st.net_speeds.clear();
        st.net = None;
        st.net_probed.clear();
        st.pair = None;
        st.probe_mbps.clear();
        // the phone's last report keys the cache too
        st.phone_net = None;
        st.fp_end.clear();
        st.last_probe = None;
        st.probe_tried = None;
        st.net_resumed = false;
        st.phone_assumed = false;
        st.bluetooth_known = false;
        st.last_link = None;
        st.no_route.clear();
        st.tested.clear();
        st.probe_cut = false;
        st.phone_away = false;
        st.probe_redone = false;
        st.probe_redo_pending = false;
        store::clear();
    }

    /// Forgets what is known of the phone's Bluetooth, here and on disk: that its link came up
    /// once, that the PC bonded with it, the Bluetooth link's saved speed, a pairing note, and
    /// Bluetooth as the last link used. The iPhone forgot this PC and the bond is made again; the
    /// cable and Wi-Fi caches stay. A Bluetooth session up now ends and is not repaired (the app
    /// holds the kind meanwhile, [`Link::allow`]).
    pub fn forget_bluetooth(&'static self, reason: &str) {
        let gone: Vec<Arc<Session>> = {
            let mut st = self.st();
            st.bluetooth_known = false;
            st.bluetooth_bonded = false;
            st.bt_pairing = None;
            st.saved_speeds.retain(|k, _| !k.starts_with("bluetooth"));
            if st.last_link == Some(Kind::Bluetooth) {
                st.last_link = None;
            }
            let gone: Vec<Arc<Session>> = st.sessions.values().filter(|s| s.tid.kind == Kind::Bluetooth).cloned().collect();
            st.unrepaired.extend(gone.iter().map(|s| s.id));
            gone
        };
        store::update(|f| {
            f.bluetooth_known = false;
            f.bluetooth_bonded = false;
            f.speeds.retain(|k, _| !k.starts_with("bluetooth"));
            if f.last_link == Some(Kind::Bluetooth) {
                f.last_link = None;
            }
        });
        let _g = self.rt.enter();
        for s in gone {
            s.bye(reason);
        }
    }

    /// Brings up every candidate that is not up, all at once; candidates that share a transport
    /// id one after another until one comes up.
    async fn bring_up_all(&'static self, cands: Vec<Candidate>) {
        let mut groups: BTreeMap<TransportId, Vec<Candidate>> = BTreeMap::new();
        for c in cands {
            groups.entry(c.id()).or_default().push(c);
        }
        let mut set = tokio::task::JoinSet::new();
        for (id, list) in groups {
            if self.is_up_or_connecting(&id) {
                continue;
            }
            set.spawn(async move {
                for c in list {
                    if self.bring_up_cand(c, true).await.is_some() {
                        break;
                    }
                }
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// Brings `c` up (or finds it up, or waits for a bring-up of it already under way); its
    /// session when it is up after. `test`: a link with no cached speed has its speed test
    /// queued (the Wi-Fi workflow queues its own).
    async fn bring_up_cand(&'static self, c: Candidate, test: bool) -> Option<Arc<Session>> {
        let id = c.id();
        let _ = match c {
            Candidate::Wired(dev) => self.try_wired_on(Some(dev)).await,
            Candidate::Bluetooth => self.try_bluetooth().await,
            Candidate::Wifi { target, pc_token, profile } => {
                if let Some(m) = target.probe_mbps {
                    self.st().probe_mbps.insert(id.clone(), m);
                }
                let r = self.bring_up(Arc::new(crate::transport::Wifi::new(target, &pc_token)), test).await;
                if matches!(&r, Err(e) if e == crate::wire::TOKEN_REFUSED) {
                    self.forget_token(&id, profile, pc_token).await;
                }
                r
            }
            Candidate::Other(t) => self.bring_up(t, test).await,
        };
        let mut rx = self.bringing.subscribe();
        loop {
            {
                let st = self.st();
                if !st.connecting.contains(&id) {
                    return st.sessions.get(&id).cloned();
                }
            }
            if rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Frame `net` from the phone: what changed runs its own workflow. Without Wi-Fi on the
    /// phone no wifi transport can work, so those go at once rather than after three pings.
    async fn follow_phone_net(&'static self, s: Arc<Session>) {
        let mut rx = s.phone_net_watch();
        loop {
            tokio::select! {
                r = rx.changed() => if r.is_err() { return },
                _ = s.down.cancelled() => return,
            }
            let Some(n) = rx.borrow_and_update().clone() else { continue };
            self.phone_net(n);
        }
    }

    pub(crate) fn phone_net(&'static self, n: PhoneNet) {
        let old = std::mem::replace(&mut self.st().phone_net, Some(n.clone()));
        if old.as_ref() == Some(&n) {
            return;
        }
        self.emit(Event::PhoneNet { net: n.clone() });
        // any phone report: the retries look again
        for w in RETRIED {
            self.wake(w);
        }
        if !n.wifi {
            let wifi: Vec<Arc<Session>> = self.st().sessions.iter().filter(|(t, _)| t.kind == Kind::Wifi).map(|(_, s)| s.clone()).collect();
            for s in wifi {
                s.set_down("the phone lost Wi-Fi", ChannelStatus::Moved);
            }
        }
        // the first report mostly says how things are; a change after it is news. Bluetooth on
        // at the phone while it is not up here is news either way: worth a try now.
        let Some(old) = old else {
            if n.bluetooth && !self.is_up_or_connecting(&TransportId::of(Kind::Bluetooth)) {
                self.kick(Workflow::Bluetooth, false);
            }
            // the Wi-Fi workflow ran before this report on an assumed pair: it runs again when
            // the report names another one (the same pair needs nothing)
            let other = {
                let st = self.st();
                let k = store::phone_key(&n);
                let firm = k != "offline" && k != "wifi";
                st.phone_assumed && firm && st.net.as_ref().is_some_and(|net| st.pair.as_deref() != Some(store::pair_key(&net.id, Some(&k)).as_str()))
            };
            if other {
                self.kick(Workflow::Wifi, false);
            }
            return;
        };
        if old.wired != n.wired {
            self.kick(Workflow::Wired, false);
        }
        if old.bluetooth != n.bluetooth || old.ble != n.ble || old.ble_central != n.ble_central || old.ble_seq != n.ble_seq {
            self.kick(Workflow::Bluetooth, false);
        }
        // the phone app's listeners: suspended in the background past its keep-alive, or back
        let away = n.listening == Some(false);
        if away != (old.listening == Some(false)) {
            self.st().phone_away = away;
            if away {
                // what the run sees now is void: it is cancelled, nothing of it cached or counted
                self.supersede_probe("the iPhone app went to the background");
            } else {
                // back: every method with no result runs at once
                {
                    let mut st = self.st();
                    st.probe_tried = None;
                    st.probe_cut = false;
                }
                self.kick(Workflow::Wifi, false);
            }
        }
        if old.wifi != n.wifi || old.cellular != n.cellular || old.wifi_net != n.wifi_net || old.wifi_id != n.wifi_id {
            // the phone's network changed: the run for the old one is cancelled, the new one's
            // starts at once (the Wi-Fi workflow probes a changed pair whatever is cached)
            self.supersede_probe("the phone's network changed");
            self.kick(Workflow::Wifi, false);
        }
    }

    /// Cancels the probe in flight for the network that just changed (the next Wi-Fi run probes
    /// the new pair at once).
    fn supersede_probe(&self, why: &str) {
        let token = {
            let mut st = self.st();
            let t = st.probe_cancel.take();
            if t.is_some() {
                st.probe_superseded = true;
            }
            t
        };
        if let Some(t) = token {
            self.emit(Event::Probe { progress: ProbeProgress::Skipped { reason: format!("{why}: probing the new network") } });
            t.cancel();
        }
    }

    /// A PC network event: when the network really changed since the running Wi-Fi run began
    /// (its fingerprint), that run's probe is for the old network and is cancelled.
    fn supersede_if_moved(&'static self) {
        if self.st().probe_cancel.is_none() {
            return;
        }
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            let fp = self.wifi_fp().await;
            let moved = self.st().fp_start.get(&Workflow::Wifi).is_some_and(|f| *f != fp);
            if moved {
                self.supersede_probe("the PC's network changed");
            }
        });
    }

    /// usbmux `Listen`, kept open for the app's life (one task; a no-op when it runs): an iPhone
    /// attached on USB runs the cable workflow unless the cable is up, a detach of the cable's
    /// device takes it down first and runs it. When the session ends or usbmux refuses it (Apple's
    /// service stopped or restarting, a phone handed back from WSL) it is reopened after
    /// [`LISTEN_BACKOFF`] until usbmux takes it. The devices a new session reports first are the
    /// ones attached now: news after a reopen, since their attach came while nobody listened. Ends
    /// at shutdown, or when the detector has no usbmux.
    pub(crate) fn ensure_usb_listen(&'static self) {
        {
            let mut st = self.st();
            if st.shutting_down || std::mem::replace(&mut st.usb_task, true) {
                return;
            }
        }
        let _g = self.rt.enter();
        self.rt.spawn(async move {
            let wired = TransportId::of(Kind::Wired);
            let mut fails = 0usize;
            while !self.closing.is_cancelled() {
                let opened = tokio::select! {
                    r = self.detector().usb_listen() => r,
                    _ = self.closing.cancelled() => break,
                };
                let mut rx = match opened {
                    None => break,
                    Some(Ok(rx)) => rx,
                    Some(Err(_)) => {
                        let wait = LISTEN_BACKOFF[fails.min(LISTEN_BACKOFF.len() - 1)];
                        fails += 1;
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            _ = self.relisten.notified() => fails = 0,
                            _ = self.closing.cancelled() => break,
                        }
                        continue;
                    }
                };
                fails = 0;
                self.st().usb_listening = true;
                self.wake(Workflow::Wired);
                loop {
                    let e = tokio::select! {
                        e = rx.recv() => e,
                        // a usbmux hint with the cable down: a session that may sit on a
                        // service gone quiet is replaced by a fresh one
                        _ = self.relisten.notified() => None,
                        _ = self.closing.cancelled() => None,
                    };
                    let Some(e) = e else { break };
                    match e {
                        UsbEvent::Attached { device, usb: true } => {
                            self.wake(Workflow::Wired);
                            // a cable up on another device id is stale (the phone re-enumerated
                            // under another usbmux): it goes, and this one is tried
                            let stale = self.st().wired_device.as_ref().filter(|(d, _)| *d != device).map(|(_, g)| g.clone());
                            if let Some(g) = &stale {
                                g.cancel();
                            }
                            // every attach of the phone tries the connect, unless it is up on it
                            if stale.is_some() || !self.is_up_or_connecting(&wired) {
                                self.kick(Workflow::Wired, false);
                            }
                        }
                        UsbEvent::Attached { .. } => {}
                        UsbEvent::Detached(id) => {
                            self.wake(Workflow::Wired);
                            let g = self.st().wired_device.as_ref().filter(|(d, _)| *d == id).map(|(_, g)| g.clone());
                            if let Some(g) = g {
                                g.cancel();
                                self.kick(Workflow::Wired, false);
                            }
                        }
                    }
                }
                // the session ended: Apple's service stopped or restarted. The cable's retry looks
                // every interval until it is back; the reopen starts at once, then backs off.
                self.st().usb_listening = false;
                self.wake(Workflow::Wired);
            }
            let mut st = self.st();
            st.usb_listening = false;
            st.usb_task = false;
        });
    }

    /// The usbmux listener runs but has no session now (usbmux down or restarting).
    fn usb_listen_down(&self) -> bool {
        let st = self.st();
        st.usb_task && !st.usb_listening
    }

    pub(crate) async fn try_wired(&'static self) -> Result<(), String> {
        self.try_wired_on(None).await
    }

    async fn try_wired_on(&'static self, device: Option<i64>) -> Result<(), String> {
        let id = TransportId::of(Kind::Wired);
        if self.is_up_or_connecting(&id) {
            return Ok(());
        }
        if !self.allowed(Kind::Wired) {
            return Err(HELD.into());
        }
        let w = match device {
            Some(d) => Wired::on(d),
            None => match Wired::find().await {
                Ok(w) => w,
                Err(e) => return Err(self.failed(&id, e.to_string())),
            },
        };
        let (dev, gone) = (w.device_id, w.gone());
        self.st().wired_device = Some((dev, gone));
        self.bring_up(Arc::new(w), true).await
    }

    pub(crate) async fn try_bluetooth(&'static self) -> Result<(), String> {
        let id = TransportId::of(Kind::Bluetooth);
        if self.is_up_or_connecting(&id) {
            return Ok(());
        }
        // the workflow, its retry and every caller wait for setup's one pairing
        #[cfg(windows)]
        bluetooth::gate::check()?;
        let r = self.bring_up(Arc::new(Bluetooth::new(PHONE_NAME_HINT)), true).await;
        // the bring-up's GATT connection (the search's too, not only the workflow's) makes
        // connection status events after it: how it left things marks them as its echo
        let fp = self.bt_fp().await;
        self.note_fp(Workflow::Bluetooth, fp);
        r
    }

    /// The phone refused a saved profile's token: it lost its copy (seen after a reinstall), so
    /// every saved Wi-Fi link failed on it forever. Dropping the link makes the next probe a full
    /// one, which gives the phone a new token. Only while the token is still the refused one.
    async fn forget_token(&'static self, id: &TransportId, profile: String, refused: String) {
        let done = tokio::task::spawn_blocking(move || {
            let store = linkprobe::profiles::ProfileStore::system();
            let mut p = store.get(&profile)?;
            if p.link.as_ref().map(|l| l.pc_token.as_str()) != Some(refused.as_str()) {
                return None;
            }
            p.link = None;
            store.upsert(p, false).ok()
        })
        .await;
        if matches!(done, Ok(Some(()))) {
            self.failed(id, "the phone refused the saved token; the next probe makes a new one".into());
        }
    }

    fn is_up_or_connecting(&self, id: &TransportId) -> bool {
        let st = self.st();
        st.sessions.contains_key(id) || st.connecting.contains(id)
    }

    fn failed(&self, id: &TransportId, message: String) -> String {
        self.st().errors.insert(id.to_string(), message.clone());
        self.emit(Event::Failed { transport: id.clone(), message: message.clone() });
        message
    }

    /// Brings up any transport, as the setup functions do for the real ones. Test harness only:
    /// it points the link at a loopback carrier without touching USB or the network.
    #[cfg(feature = "test-harness")]
    pub async fn attach(&'static self, t: Arc<dyn Transport>) -> Result<(), String> {
        let l = self;
        self.rt.spawn(async move { l.bring_up(t, true).await }).await.map_err(|e| e.to_string())?
    }

    fn connecting(&self, id: &TransportId, on: bool) -> bool {
        let changed = {
            let mut st = self.st();
            if on {
                !st.sessions.contains_key(id) && st.connecting.insert(id.clone())
            } else {
                st.connecting.remove(id)
            }
        };
        if changed {
            self.bringing.send_modify(|n| *n += 1);
        }
        changed
    }

    /// Brings `t` up: it joins the list at once, ranked by its cached figure, else the probe's.
    /// `test`: one with no cached figure has its speed test queued ([`Link::queue_test`]) and
    /// moves in the list when the test ends.
    fn bring_up(&'static self, t: Arc<dyn Transport>, test: bool) -> crate::BoxFut<Result<(), String>> {
        Box::pin(async move {
            let id = t.id();
            // a held kind never comes up: no failure either, nothing went wrong
            if !self.allowed(id.kind) {
                return Err(HELD.into());
            }
            if !self.connecting(&id, true) {
                return Ok(());
            }
            let phone_id = self.st().phone_id.clone();
            let r = Session::start(t.clone(), &self.pc_id(), phone_id).await;
            let s = match r {
                Ok(s) => s,
                Err(e) => {
                    // no route to that address from here (os error 10051): not worth a try again
                    // until the network changes
                    if e.kind() == std::io::ErrorKind::NetworkUnreachable || e.raw_os_error() == Some(10051) {
                        if let Some(a) = t.remote() {
                            self.st().no_route.insert(a);
                        }
                    }
                    self.connecting(&id, false);
                    return Err(self.failed(&id, e.to_string()));
                }
            };
            // held while it connected: it ends at once and never joins the list
            if !self.allowed(id.kind) {
                s.bye(HELD);
                self.connecting(&id, false);
                return Err(HELD.into());
            }
            let (new_bt, cached) = {
                let mut st = self.st();
                st.errors.remove(&id.to_string());
                if !s.phone_id.is_empty() {
                    st.phone_id = Some(s.phone_id.clone());
                }
                st.sessions.insert(id.clone(), s.clone());
                // cache first: a saved figure ranks it and no speed test runs
                let cached = Self::saved_of(&st, &id);
                let rank = match cached {
                    Some(m) => Rank { mbps: m, up: m, down: m, cached: true, listed: true, ..Rank::default() },
                    None => Rank { listed: true, ..Rank::default() },
                };
                st.rank.insert(id.clone(), rank);
                // the link speed until the speed test (if any): cached, else the probe's figure
                if let Some(m) = cached.or_else(|| st.probe_mbps.get(&id).copied()) {
                    s.set_speed(mbps_to_bytes(m), false);
                }
                (id.kind == Kind::Bluetooth && !std::mem::replace(&mut st.bluetooth_known, true), cached)
            };
            self.connecting(&id, false);
            if new_bt {
                let _ = tokio::task::spawn_blocking(|| store::update(|f| f.bluetooth_known = true)).await;
            }
            self.emit(Event::Up { transport: id.clone(), class: t.class() });
            // a run cut short runs again the moment a carrier is back
            let rerun = {
                let mut st = self.st();
                let r = st.probe_cut && !st.probe_running && !st.phone_away;
                if r {
                    st.probe_cut = false;
                    st.probe_tried = None;
                }
                r
            };
            if rerun {
                self.kick(Workflow::Wifi, false);
            }
            self.set_reach(Reach::Up);
            self.rt.spawn(self.follow_services(s.clone()));
            self.rt.spawn(self.follow_phone_net(s.clone()));
            let gone = t.gone();
            let watched = s.clone();
            self.rt.spawn(async move {
                tokio::select! {
                    _ = watched.down.cancelled() => {}
                    _ = gone.cancelled() => watched.set_down("the transport went away", ChannelStatus::Moved),
                }
                self.session_down(&watched);
            });
            self.repick();
            if test && cached.is_none() {
                self.queue_test(s, false);
            }
            Ok(())
        })
    }

    /// A session ended: the best link still up takes over at once and the dropped one is
    /// repaired; nothing up: the search. Safe to call more than once per session.
    fn session_down(&'static self, s: &Arc<Session>) {
        {
            let mut st = self.st();
            if st.sessions.get(&s.tid).is_some_and(|x| x.id == s.id) {
                st.sessions.remove(&s.tid);
                st.rank.remove(&s.tid);
                if s.tid.kind == Kind::Wired {
                    st.wired_device = None;
                }
            } else {
                return;
            }
        }
        self.emit(Event::Down { transport: s.tid.clone(), reason: s.reason() });
        self.repick();
        match s.tid.kind {
            Kind::Bluetooth => self.wake(Workflow::Bluetooth),
            Kind::Wifi => self.wake(Workflow::Wifi),
            Kind::Wired => self.wake(Workflow::Wired),
        }
        if self.st().shutting_down {
            return;
        }
        if !self.any_up() {
            self.set_reach(Reach::Searching);
            self.kick(Workflow::Search, false);
        }
        self.repair(s.clone());
    }

    /// Reconnects a dropped link a few times ([`REPAIR`]); once it is back it rejoins the list
    /// (by its cached speed) and the link switches to the most preferred again.
    fn repair(&'static self, s: Arc<Session>) {
        if self.st().unrepaired.remove(&s.id) {
            return;
        }
        if s.transport.fresh().is_none() {
            return;
        }
        self.rt.spawn(async move {
            for wait in REPAIR {
                tokio::time::sleep(wait).await;
                if self.st().shutting_down || self.is_up_or_connecting(&s.tid) {
                    return;
                }
                // the cable by whatever device id usbmux lists now: after a re-plug or a driver
                // change the old id answers BADDEV
                if s.tid.kind == Kind::Wired {
                    for c in self.detector().candidates(self, &[Kind::Wired]).await {
                        if self.bring_up_cand(c, true).await.is_some() {
                            return;
                        }
                    }
                    continue;
                }
                let Some(t) = s.transport.fresh() else { return };
                if self.bring_up(t, true).await.is_ok() && self.st().sessions.contains_key(&s.tid) {
                    return;
                }
            }
        });
    }

    /// Frame `services` from the phone: the new list counts for availability at once, and the
    /// events wake features that got `unknown_service`.
    async fn follow_services(&'static self, s: Arc<Session>) {
        let mut rx = s.services_watch();
        loop {
            tokio::select! {
                r = rx.changed() => if r.is_err() { return },
                _ = s.down.cancelled() => return,
            }
            let list = rx.borrow_and_update().clone();
            let current = self.st().sessions.get(&s.tid).is_some_and(|x| x.id == s.id);
            if !current {
                return;
            }
            self.emit(Event::Services { transport: s.tid.clone(), services: list });
            self.repick();
        }
    }

    fn emit_link(&self, s: &Session) {
        let l = s.link_speed();
        self.emit(Event::Link { transport: s.tid.clone(), class: l.class, bytes_per_sec: l.bytes_per_sec, measured: l.measured });
    }

    /// A realtime channel is open on `t` or on a transport whose path the test would share.
    fn realtime_near(&self, t: &TransportId) -> bool {
        let st = self.st();
        held_on(&st, t) || st.sessions.values().any(|o| shares_path(&o.tid, t) && o.pacer.realtime_open() > 0)
    }

    fn set_test_state(&self, t: &TransportId, testing: bool, deferred: bool) {
        let changed = match self.st().rank.get_mut(t) {
            Some(r) if (r.testing, r.deferred) != (testing, deferred) => {
                r.testing = testing;
                r.deferred = deferred;
                true
            }
            _ => false,
        };
        if changed {
            self.emit(Event::Testing { transport: t.clone(), testing, deferred });
        }
    }

    /// Queues the speed test of `s`. Every speed test goes through this one queue (the cable,
    /// Bluetooth, each Wi-Fi method the probe finds, a link that comes back, a manual retest):
    /// first in, first out, run by one worker, so no two tests overlap or skew each other. Not
    /// queued: `s` is not its link's live session any more, its test is queued or running
    /// already, or (unless `retest`) the link is measured already, or it is a Wi-Fi method
    /// tested on this pair of networks already. Returns whether it was queued.
    fn queue_test(&'static self, s: Arc<Session>, retest: bool) -> bool {
        // Bluetooth is always the last resort whatever its speed: never tested
        if s.tid.kind == Kind::Bluetooth {
            return false;
        }
        let spawn = {
            let mut st = self.st();
            if s.down.is_cancelled() || !st.sessions.get(&s.tid).is_some_and(|x| x.id == s.id) {
                return false;
            }
            let pair = if s.tid.kind == Kind::Wifi { st.pair.clone() } else { None };
            let pending = st.test_now.iter().chain(st.tests.iter()).any(|q| q.s.tid == s.tid && q.pair == pair);
            let done = st.rank.get(&s.tid).is_some_and(|r| r.measured) || (s.tid.kind == Kind::Wifi && st.tested.contains(&s.tid));
            if pending || (done && !retest) {
                return false;
            }
            st.tests.push_back(Queued { s, pair });
            !std::mem::replace(&mut st.test_worker, true)
        };
        if spawn {
            let _g = self.rt.enter();
            self.rt.spawn(self.test_worker());
        } else {
            self.test_kick.notify_one();
        }
        true
    }

    /// Whether a test of `t` is queued or running.
    fn test_pending(st: &State, t: &TransportId) -> bool {
        st.test_now.iter().chain(st.tests.iter()).any(|q| &q.s.tid == t)
    }

    /// Waits until none of `ids` has a test queued or running; `tick` gets how many of them are
    /// done each time that number grows.
    async fn wait_tests(&self, ids: &[TransportId], mut tick: impl FnMut(usize)) {
        let mut rx = self.test_done.subscribe();
        let mut shown = 0;
        loop {
            let left = {
                let st = self.st();
                ids.iter().filter(|t| Self::test_pending(&st, t)).count()
            };
            if ids.len() - left > shown {
                shown = ids.len() - left;
                tick(shown);
            }
            if left == 0 || rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// The queue's worker: up to [`SPEED_SLOTS`] tests at a time, the rest started in the order
    /// queued as slots free up (the first Wi-Fi link never waits behind a whole queue). Figures
    /// taken side by side, or beside the probe, rank links for now and are not cached; once the
    /// queue is drained and the probe done, [`Link::solo_pass`] tests those links again alone. A
    /// session that went down, or a Wi-Fi test queued on another pair of networks, is dropped.
    async fn test_worker(&'static self) {
        let mut running = tokio::task::JoinSet::new();
        loop {
            while running.len() < SPEED_SLOTS {
                let q = {
                    let mut st = self.st();
                    let Some(q) = st.tests.pop_front() else { break };
                    let live = !q.s.down.is_cancelled() && st.sessions.get(&q.s.tid).is_some_and(|x| x.id == q.s.id) && (q.s.tid.kind != Kind::Wifi || q.pair == st.pair);
                    if live {
                        st.test_now.push(q.clone());
                    }
                    live.then_some(q)
                };
                let Some(q) = q else {
                    self.test_done.send_modify(|n| *n += 1);
                    continue;
                };
                running.spawn(async move {
                    self.measure(q.s.clone(), q.pair.clone()).await;
                    self.st().test_now.retain(|x| x.s.id != q.s.id);
                    self.test_done.send_modify(|n| *n += 1);
                });
            }
            if running.is_empty() {
                // the queue is drained and the probe is done: every link whose figure was taken
                // side by side gets a solo one (cached)
                if !self.st().probe_running {
                    self.solo_pass().await;
                }
                let mut st = self.st();
                if st.tests.is_empty() {
                    st.test_worker = false;
                    break;
                }
                continue;
            }
            tokio::select! {
                _ = running.join_next() => {}
                _ = self.test_kick.notified() => {}
            }
        }
        self.test_done.send_modify(|n| *n += 1);
    }

    /// Each listed Wi-Fi link whose figure was contended (taken beside the probe or another
    /// test), tested again alone, one after another ([`TEST_GAP`] apart): the list and the cache
    /// go by these. Stops when the probe starts again or a test is queued (the worker comes back).
    async fn solo_pass(&'static self) {
        loop {
            let next = {
                let st = self.st();
                if st.probe_running || !st.tests.is_empty() {
                    return;
                }
                st.rank
                    .iter()
                    .filter(|(t, r)| t.kind == Kind::Wifi && r.contended && r.listed && !r.testing)
                    .filter_map(|(t, _)| st.sessions.get(t).cloned())
                    .find(|s| !s.down.is_cancelled())
                    .map(|s| Queued { s, pair: st.pair.clone() })
            };
            let Some(q) = next else { return };
            tokio::time::sleep(self.test_gap()).await;
            self.st().test_now.push(q.clone());
            let ran = self.measure(q.s.clone(), q.pair.clone()).await;
            self.st().test_now.retain(|x| x.s.id != q.s.id);
            self.test_done.send_modify(|n| *n += 1);
            if !ran {
                // deferred (a realtime stream) or gone: not retried in a loop
                if let Some(r) = self.st().rank.get_mut(&q.s.tid) {
                    r.contended = false;
                }
            }
        }
    }

    /// Runs the queue's worker when it is idle (it ends with the solo pass).
    fn wake_tests(&'static self) {
        let spawn = !std::mem::replace(&mut self.st().test_worker, true);
        if spawn {
            let _g = self.rt.enter();
            self.rt.spawn(self.test_worker());
        }
    }

    /// The speed test (deferred while realtime channels share the path), run by the queue's
    /// worker only. Its figure ranks the link, which joins the list, and is cached: wifi under
    /// `pair` (the pair it was queued on; a result for a pair no longer in use is dropped), the
    /// rest file-wide. The list changed: the rule picks the active link, under the same lock as
    /// the change. Returns whether the test ran.
    async fn measure(&'static self, s: Arc<Session>, pair: Option<String>) -> bool {
        let tid = s.tid.clone();
        let wifi = tid.kind == Kind::Wifi;
        // a Wi-Fi figure taken beside the probe's traffic or another Wi-Fi test is low and
        // uneven: it ranks the link for now but is never cached (the solo pass after the probe
        // caches a clean one)
        let busy = |st: &State, me: u64| st.probe_running || st.wifi_epoch != me || st.test_now.iter().filter(|q| q.s.tid.kind == Kind::Wifi && q.s.id != s.id).count() > 0;
        let epoch = {
            let mut st = self.st();
            if wifi {
                st.wifi_epoch += 1;
            }
            st.wifi_epoch
        };
        let contended_start = wifi && busy(&self.st(), epoch);
        let d = self.detector();
        let run = || d.speed(s.clone());
        let res = when_quiet(|| self.realtime_near(&tid), &s.down, |testing, deferred| self.set_test_state(&tid, testing, deferred), run).await;
        let Some(res) = res else { return false };
        let contended = wifi && (contended_start || busy(&self.st(), epoch));
        if let Ok(m) = &res {
            // outside the state lock: it queues a frame for the phone
            s.set_speed(mbps_to_bytes(m.mbps), true);
        }
        let (net, w) = {
            let mut st = self.st();
            if wifi && st.pair != pair {
                // measured on a pair of networks no longer in use: its run on the new pair tests again
                if let Some(r) = st.rank.get_mut(&tid) {
                    r.testing = false;
                }
                return true;
            }
            let net = if wifi && st.net.is_some() { pair.clone() } else { None };
            if wifi {
                st.tested.insert(tid.clone());
            }
            let current = st.sessions.get(&tid).is_some_and(|x| x.id == s.id);
            let Some(r) = st.rank.get_mut(&tid).filter(|_| current) else { return true };
            r.testing = false;
            match &res {
                Ok(m) => {
                    *r = Rank { mbps: m.mbps, up: m.up_mbps, down: m.down_mbps, measured: true, listed: true, contended, ..Rank::default() };
                    match &net {
                        _ if contended => None,
                        Some(_) => st.net_speeds.insert(tid.to_string(), m.mbps),
                        None => st.saved_speeds.insert(tid.to_string(), m.mbps),
                    };
                    self.emit(Event::Speed { transport: tid.clone(), mbps: m.mbps, up_mbps: m.up_mbps, down_mbps: m.down_mbps });
                    self.emit_link(&s);
                }
                Err(e) => {
                    // a Wi-Fi method that carries no data leaves the list (still up, the last pick)
                    // a cached figure does not keep a link whose fresh test failed
                    if wifi && !r.measured {
                        r.listed = false;
                    }
                    st.errors.insert(tid.to_string(), format!("speed test: {e}"));
                }
            }
            // the list moves now, not after the cache write, and is reported as this result left it
            (net, self.watch(&mut st))
        };
        self.after_watch(w);
        if let (Ok(m), false) = (res, contended) {
            let key = tid.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                store::update(|f| match net {
                    Some(n) => f.nets.entry(n).or_default().speeds.insert(key, m.mbps),
                    None => f.speeds.insert(key, m.mbps),
                })
            })
            .await;
        }
        true
    }

    /// [`Link::set_profile`] when `id` is not the profile in use already.
    pub(crate) fn use_profile(&self, id: &str) {
        if self.st().profile_id.as_deref() != Some(id) {
            self.set_profile(id);
        }
    }

    /// The profile of the network in use (for the status; speeds go by network identity).
    pub(crate) fn set_profile(&self, id: &str) {
        self.st().profile_id = Some(id.to_string());
    }

    fn listed(st: &State, t: &TransportId) -> bool {
        st.sessions.contains_key(t) && (t.kind != Kind::Wifi || st.rank.get(t).is_some_and(|r| r.listed))
    }

    /// The figure `t` ranks by: its speed test's, else the cached one, else the probe's (Wi-Fi).
    fn figure(st: &State, t: &TransportId) -> Option<f64> {
        let r = st.rank.get(t).copied().unwrap_or_default();
        if r.measured || r.cached {
            Some(r.mbps)
        } else if t.kind == Kind::Wifi {
            st.probe_mbps.get(t).copied()
        } else {
            None
        }
    }

    /// The sort key: the figure; a cable not tested yet leads, a Wi-Fi link with no figure trails.
    fn score(st: &State, t: &TransportId) -> f64 {
        match Self::figure(st, t) {
            Some(m) => m,
            None if t.kind == Kind::Wired => f64::INFINITY,
            None => 0.0,
        }
    }

    /// The list of links, most preferred first: the cable and the Wi-Fi links together by
    /// goodput, fastest first (a cable not tested yet leads until its figure lands; on a tie the
    /// cable leads), then Bluetooth, the last resort whatever its figure.
    fn order(st: &State) -> Vec<TransportId> {
        let mut out: Vec<TransportId> = st.sessions.keys().filter(|t| t.kind != Kind::Bluetooth && Self::listed(st, t)).cloned().collect();
        out.sort_by(|a, b| {
            Self::score(st, b)
                .total_cmp(&Self::score(st, a))
                .then_with(|| (a.kind != Kind::Wired).cmp(&(b.kind != Kind::Wired)))
                .then_with(|| a.cmp(b))
        });
        out.extend(st.sessions.keys().filter(|t| t.kind == Kind::Bluetooth && Self::listed(st, t)).cloned());
        out
    }

    /// The watcher's decision on the list as it is now: the top of the list, always.
    fn pick(st: &State) -> Pick {
        let list = Self::order(st);
        let Some(best) = list.first().cloned() else {
            // nothing listed: a Wi-Fi link whose speed test failed rather than nothing
            let keep = st.active.clone().filter(|a| st.sessions.contains_key(a));
            let to = keep.or_else(|| st.sessions.keys().find(|t| t.kind == Kind::Wifi).cloned());
            let decision = if to == st.active { Decision::Keep } else { Decision::Switch };
            return Pick { to, decision, reason: "nothing in the list".into() };
        };
        let Some(cur) = st.active.clone().filter(|c| Self::listed(st, c)) else {
            let reason = match &st.active {
                Some(a) if st.sessions.contains_key(a) => format!("{a} left the list"),
                Some(a) => format!("{a} went down"),
                None => "nothing was active".into(),
            };
            return Pick { to: Some(best), decision: Decision::Switch, reason };
        };
        if cur == best {
            let reason = if cur.kind == Kind::Wired && Self::figure(st, &cur).is_none() { "the cable leads until its speed test ends".to_string() } else { format!("{cur} is the fastest") };
            return Pick { to: Some(cur.clone()), decision: Decision::Keep, reason };
        }
        let shown = |t: &TransportId| match Self::figure(st, t) {
            Some(v) => format!("{v:.1} Mbps"),
            None => "untested".to_string(),
        };
        // Wi-Fi to Wi-Fi only on measured figures (a test now or saved for this network): the first
        // Wi-Fi link up stays in use until a measured one beats its measured figure by the margin,
        // so links found together do not flip it back and forth on the probe's guesses
        if cur.kind == Kind::Wifi && best.kind == Kind::Wifi {
            let tested = |t: &TransportId| st.rank.get(t).is_some_and(|r| r.measured || r.cached);
            let clearly = tested(&cur) && tested(&best) && Self::figure(st, &best).unwrap_or(0.0) >= Self::figure(st, &cur).unwrap_or(f64::INFINITY) * WIFI_SWITCH_MARGIN;
            if !clearly {
                return Pick { to: Some(cur.clone()), decision: Decision::Keep, reason: format!("{cur} {} stays: {best} {} is not measured clearly faster", shown(&cur), shown(&best)) };
            }
        }
        let reason = if cur.kind == Kind::Bluetooth {
            format!("{best} instead of Bluetooth, the last resort")
        } else if best.kind == Kind::Wired && Self::figure(st, &best).is_none() {
            format!("the cable is up: it leads {cur} {} until its speed test ends", shown(&cur))
        } else {
            format!("{best} {} leads {cur} {}", shown(&best), shown(&cur))
        };
        Pick { to: Some(best), decision: Decision::Switch, reason }
    }

    /// What changed between two lists, for the log: links pushed, removed, or the order.
    fn change(old: &[LinkRank], new: &[LinkRank]) -> String {
        let ids = |l: &[LinkRank]| l.iter().map(|r| r.transport.clone()).collect::<Vec<_>>();
        let (o, n) = (ids(old), ids(new));
        let mut parts = Vec::new();
        let pushed: Vec<String> = n.iter().filter(|t| !o.contains(t)).map(|t| t.to_string()).collect();
        let removed: Vec<String> = o.iter().filter(|t| !n.contains(t)).map(|t| t.to_string()).collect();
        if !pushed.is_empty() {
            parts.push(format!("pushed {}", pushed.join(", ")));
        }
        if !removed.is_empty() {
            parts.push(format!("removed {}", removed.join(", ")));
        }
        if parts.is_empty() {
            let kept: Vec<&TransportId> = o.iter().filter(|t| n.contains(t)).collect();
            parts.push(if kept.iter().copied().ne(n.iter()) { "re-ranked".into() } else if old != new { "re-measured".into() } else { "unchanged".into() });
        }
        parts.join("; ")
    }

    /// The watcher: runs on every change to the list (a link up, down, listed, ranked or
    /// re-measured). Switches to the top of the list whenever it is not the active link, and
    /// reports each new decision as [`Event::Links`]. Decided under the state lock, so concurrent
    /// workflows never race on it.
    fn repick(&'static self) {
        let w = self.watch(&mut self.st());
        self.after_watch(w);
    }

    /// The watcher's decision on `st`, made and reported (its events sent) under the caller's
    /// lock: a change to the list and its report are one step, so two changes landing at once
    /// (two links' results, say) are each reported with the list as they left it, in order.
    /// What must not run under the lock comes back for [`Link::after_watch`].
    fn watch(&self, st: &mut State) -> Watched {
        let mut moved = None;
        let mut events = Vec::new();
        let mut save_last = None;
        {
            let p = Self::pick(st);
            let new = p.to.clone();
            if new != st.active {
                if let Some(old) = st.active.as_ref().and_then(|a| st.sessions.get(a)) {
                    moved = Some(old.clone());
                }
                st.active = new.clone();
                // the last link used: kept when nothing is up, so it says how the phone was reached
                if let Some(k) = new.as_ref().map(|t| t.kind).filter(|k| st.last_link != Some(*k)) {
                    st.last_link = Some(k);
                    save_last = Some(k);
                }
                let link = new.as_ref().and_then(|a| st.sessions.get(a)).map(|s| (s.tid.clone(), s.link_speed()));
                events.push(Event::Active { transport: new });
                // channels move: their reopened selves see this transport's figure
                if let Some((t, l)) = link {
                    events.push(Event::Link { transport: t, class: l.class, bytes_per_sec: l.bytes_per_sec, measured: l.measured });
                }
            }
            let avail = Self::availability(&st);
            if st.availability.as_ref() != Some(&avail) {
                st.availability = Some(avail.clone());
                events.push(Event::Availability { allowed: avail.0, refused: avail.1 });
            }
            let links: Vec<LinkRank> = Self::order(&st)
                .into_iter()
                .map(|t| LinkRank { mbps: Self::figure(&st, &t), measured: st.rank.get(&t).is_some_and(|r| r.measured), transport: t })
                .collect();
            let key = (links.clone(), st.active.clone(), p.decision);
            if st.last_watch.as_ref() != Some(&key) {
                let change = Self::change(st.last_watch.as_ref().map_or(&[][..], |w| &w.0[..]), &links);
                st.last_watch = Some(key);
                events.push(Event::Links { links, active: st.active.clone(), decision: p.decision, reason: p.reason, change });
            }
        }
        for e in events {
            self.emit(e);
        }
        Watched { moved, save_last }
    }

    fn after_watch(&'static self, w: Watched) {
        let Watched { moved, save_last } = w;
        if let Some(k) = save_last {
            self.rt.spawn_blocking(move || store::update(|f| f.last_link = Some(k)));
        }
        // the old transport stays up (keepalive and all); only the features move
        if let Some(old) = moved {
            old.move_features();
        }
    }

    /// A workflow's switch step: the same rule.
    fn switch(&'static self) {
        self.repick();
    }

    fn availability(st: &State) -> (Vec<String>, Vec<String>) {
        let Some(s) = st.active.as_ref().and_then(|a| st.sessions.get(a)) else { return (vec![], vec![]) };
        let offered = s.services().into_iter().filter(|x| !x.starts_with('_'));
        if s.transport.class() == Class::High {
            return (offered.collect(), vec![]);
        }
        let (refused, allowed): (Vec<String>, Vec<String>) = offered.partition(|x| services::high_bandwidth(x));
        let mut refused: BTreeSet<String> = refused.into_iter().collect();
        refused.extend(services::HIGH_BANDWIDTH.iter().map(|x| x.to_string()));
        (allowed, refused.into_iter().collect())
    }

    /// Ends every session with `bye` and repairs none of them: the phone was removed from this
    /// PC. The link keeps running, so the search finds the next phone (the cable, or Bluetooth
    /// once setup opens it again); the phone's id is forgotten.
    pub fn drop_sessions(&'static self, reason: &str) {
        let all: Vec<Arc<Session>> = {
            let mut st = self.st();
            st.phone_id = None;
            let all: Vec<Arc<Session>> = st.sessions.values().cloned().collect();
            st.unrepaired.extend(all.iter().map(|s| s.id));
            all
        };
        let _g = self.rt.enter();
        for s in all {
            s.bye(reason);
        }
    }

    /// Whether a transport of `kind` may come up now (see [`Link::allow`]).
    pub fn allowed(&self, kind: Kind) -> bool {
        self.st().held & kind_bit(kind) == 0
    }

    /// Workflow `w` has nothing it may bring up: the cable's or Bluetooth's kind is held, or (the
    /// search) every kind is. The Wi-Fi workflow always runs (it only reports when held).
    fn workflow_held(&self, w: Workflow) -> bool {
        match w {
            Workflow::Wired => !self.allowed(Kind::Wired),
            Workflow::Bluetooth => !self.allowed(Kind::Bluetooth),
            Workflow::Search => ![Kind::Wired, Kind::Bluetooth, Kind::Wifi].into_iter().any(|k| self.allowed(k)),
            Workflow::Wifi => false,
        }
    }

    /// The kinds of transport that may come up; every other kind is held: none of its transports
    /// comes up, and its sessions up now end with `bye` and are not repaired. Every kind until
    /// the app says otherwise; it holds them all until setup completes, all but the cable in
    /// wired mode. A kind let go runs its own workflow now (a phone plugged in meanwhile has no
    /// attach event left), and the search when nothing is up.
    pub fn allow(&'static self, kinds: &[Kind]) {
        let only = only_kinds();
        let held = [Kind::Wired, Kind::Wifi, Kind::Bluetooth]
            .into_iter()
            .filter(|k| !kinds.contains(k) || only.is_some_and(|o| !o.contains(k)))
            .fold(0, |b, k| b | kind_bit(k));
        let (old, gone, started) = {
            let mut st = self.st();
            let old = std::mem::replace(&mut st.held, held);
            let gone: Vec<Arc<Session>> = st.sessions.values().filter(|s| held & kind_bit(s.tid.kind) != 0).cloned().collect();
            st.unrepaired.extend(gone.iter().map(|s| s.id));
            (old, gone, st.started)
        };
        let _g = self.rt.enter();
        for s in gone {
            s.bye(HELD);
        }
        let freed = old & !held;
        if freed == 0 || !started {
            return;
        }
        for (k, w) in [(Kind::Wired, Workflow::Wired), (Kind::Bluetooth, Workflow::Bluetooth), (Kind::Wifi, Workflow::Wifi)] {
            if freed & kind_bit(k) != 0 {
                self.wake(w);
            }
        }
        if freed & kind_bit(Kind::Wired) != 0 {
            self.kick(Workflow::Wired, false);
        }
        if !self.any_up() {
            self.kick(Workflow::Search, false);
        }
    }

    /// Ends every session with `bye` (app exit).
    pub fn shutdown(&'static self, reason: &str) {
        self.st().shutting_down = true;
        // the retries and the usbmux listener end
        self.closing.cancel();
        for w in RETRIED {
            self.wake(w);
        }
        let all: Vec<Arc<Session>> = self.st().sessions.values().cloned().collect();
        let _g = self.rt.enter();
        for s in all {
            s.bye(reason);
        }
    }
}

/// The local address a wifi session is bound to, if any.
fn wifi_local_ip(s: &Session) -> Option<std::net::IpAddr> {
    s.transport.local_ip()
}

/// Whether a speed test on `b` would crowd traffic on `a`: the same transport, or two wifi
/// transports (one radio and one network, whatever the method). Wired and Bluetooth are paths
/// of their own.
pub fn shares_path(a: &TransportId, b: &TransportId) -> bool {
    a == b || (a.kind == Kind::Wifi && b.kind == Kind::Wifi)
}

/// Runs `run` (the speed test) only while `busy` is false: it waits for realtime channels to
/// close, and drops a test in progress when one opens, to run it again once they are gone. Woken
/// by realtime opens and closes on any pacer, never by a timer. `state(testing, deferred)` tracks
/// it for `Status`. None when `down` fired first.
pub(crate) async fn when_quiet<T, Fut: std::future::Future<Output = T>>(busy: impl Fn() -> bool, down: &CancellationToken, state: impl Fn(bool, bool), mut run: impl FnMut() -> Fut) -> Option<T> {
    loop {
        let mut changes = pace::realtime_changes();
        if busy() {
            state(false, true);
            tokio::select! {
                r = changes.changed() => if r.is_err() { return None },
                _ = down.cancelled() => return None,
            }
            continue;
        }
        state(true, false);
        let opened = async {
            loop {
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
                if busy() {
                    return;
                }
            }
        };
        tokio::select! {
            r = run() => {
                state(false, false);
                return Some(r);
            }
            _ = opened => {}
            _ = down.cancelled() => {
                state(false, false);
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pace::Pacer;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    fn wifi(n: &str) -> TransportId {
        TransportId { kind: Kind::Wifi, name: n.into() }
    }

    #[test]
    fn which_paths_are_shared() {
        let wired = TransportId::of(Kind::Wired);
        let bt = TransportId::of(Kind::Bluetooth);
        assert!(shares_path(&wired, &wired));
        assert!(shares_path(&wifi("same:tcp"), &wifi("same:tcp6")));
        assert!(!shares_path(&wired, &wifi("same:tcp")));
        assert!(!shares_path(&bt, &wifi("same:tcp")));
        assert!(!shares_path(&bt, &wired));
    }

    fn pacer() -> Arc<Pacer> {
        Arc::new(Pacer::with(pace::config_for(30_000_000), false))
    }

    #[tokio::test]
    async fn speed_test_waits_for_realtime_to_close() {
        let p = pacer();
        let cam = p.realtime("camera");
        let runs = Arc::new(AtomicU32::new(0));
        let deferred = Arc::new(Mutex::new(Vec::new()));
        let down = CancellationToken::new();
        let task = {
            let (p, runs, deferred, down) = (p.clone(), runs.clone(), deferred.clone(), down.clone());
            tokio::spawn(async move {
                when_quiet(
                    || p.realtime_open() > 0,
                    &down,
                    |t, d| deferred.lock().unwrap().push((t, d)),
                    || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        async { 42 }
                    },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0, "no test while the camera streams");
        assert_eq!(deferred.lock().unwrap().first(), Some(&(false, true)));
        drop(cam);
        let r = tokio::time::timeout(Duration::from_secs(2), task).await.expect("ran once realtime closed").unwrap();
        assert_eq!(r, Some(42));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(deferred.lock().unwrap().last(), Some(&(false, false)));
    }

    #[tokio::test]
    async fn realtime_opening_mid_test_restarts_it_later() {
        let p = pacer();
        let runs = Arc::new(AtomicU32::new(0));
        let down = CancellationToken::new();
        let task = {
            let (p, runs, down) = (p.clone(), runs.clone(), down.clone());
            tokio::spawn(async move {
                when_quiet(
                    || p.realtime_open() > 0,
                    &down,
                    |_, _| {},
                    || {
                        let n = runs.fetch_add(1, Ordering::SeqCst);
                        async move {
                            // the first run is long enough to be interrupted
                            if n == 0 {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                            n
                        }
                    },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mic = p.realtime("microphone");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop(mic);
        let r = tokio::time::timeout(Duration::from_secs(2), task).await.expect("second run").unwrap();
        assert_eq!(r, Some(1));
    }

    #[test]
    fn a_held_stream_counts_on_the_active_path() {
        let mut st = State::default();
        st.active = Some(wifi("same:bonjour"));
        assert!(!held_on(&st, &wifi("same:ssdp")), "no hold: nothing held");
        st.holds.insert(1, "camera".into());
        assert!(held_on(&st, &wifi("same:ssdp")), "another wifi method shares the radio");
        assert!(held_on(&st, &wifi("same:bonjour")));
        assert!(!held_on(&st, &TransportId::of(Kind::Wired)), "the cable is a path of its own");
        st.active = Some(TransportId::of(Kind::Wired));
        assert!(held_on(&st, &TransportId::of(Kind::Wired)));
        assert!(!held_on(&st, &wifi("same:ssdp")));
        st.active = None;
        assert!(!held_on(&st, &TransportId::of(Kind::Wired)), "no active link: the stream has nowhere to be");
    }

    /// The camera's video channel ends (the phone gave up on a stalled write, the link moved) and
    /// the camera reopens it: the speed test that waited must not start in between.
    #[tokio::test]
    async fn a_hold_keeps_the_test_waiting_between_channels() {
        let p = pacer();
        let st = Arc::new(Mutex::new(State::default()));
        {
            let mut s = st.lock().unwrap();
            s.active = Some(wifi("same:bonjour"));
            s.holds.insert(1, "camera".into());
        }
        let cam = p.realtime("camera");
        let runs = Arc::new(AtomicU32::new(0));
        let down = CancellationToken::new();
        let task = {
            let (p, st, runs, down) = (p.clone(), st.clone(), runs.clone(), down.clone());
            tokio::spawn(async move {
                let t = wifi("same:ssdp");
                when_quiet(
                    || held_on(&st.lock().unwrap(), &t) || p.realtime_open() > 0,
                    &down,
                    |_, _| {},
                    || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        async { 7 }
                    },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        // the channel ends; the hold stays while the camera reopens
        drop(cam);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0, "no test between the camera's channels");
        let again = p.realtime("camera");
        drop(again);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // the camera stops: the hold goes, and the test runs at once
        st.lock().unwrap().holds.clear();
        pace::bump_realtime_changes();
        let r = tokio::time::timeout(Duration::from_secs(2), task).await.expect("ran once the hold went").unwrap();
        assert_eq!(r, Some(7));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn down_ends_a_deferred_test() {
        let p = pacer();
        let _cam = p.realtime("camera");
        let down = CancellationToken::new();
        let d2 = down.clone();
        let task = tokio::spawn(async move { when_quiet(|| p.realtime_open() > 0, &d2, |_, _| {}, || async { 1 }).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        down.cancel();
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap(), None);
    }
}

/// `TETHERLY_LINK_KINDS` (`wired`, `wired,wifi`, ...): only these kinds ever come up, whatever
/// [`Link::allow`] is given. For the mock phone, so the app never reaches a real phone over
/// Bluetooth or Wi-Fi. Unset: no effect.
pub fn only_kinds() -> Option<&'static [Kind]> {
    static ONLY: std::sync::OnceLock<Option<Vec<Kind>>> = std::sync::OnceLock::new();
    ONLY.get_or_init(|| {
        let v = std::env::var("TETHERLY_LINK_KINDS").ok()?;
        Some(
            v.split(',')
                .filter_map(|k| match k.trim() {
                    "wired" => Some(Kind::Wired),
                    "wifi" => Some(Kind::Wifi),
                    "bluetooth" => Some(Kind::Bluetooth),
                    _ => None,
                })
                .collect(),
        )
    })
    .as_deref()
}
