//! Network link (P2P) probe for onboarding.
//!
//! Finds every way the PC and the phone can talk directly over the network (the same-network
//! set of client2same.py and the cross-network set of client2diff.py, run together because
//! Tetherly cannot know which applies), measures what worked and chooses the link. The result is
//! kept in a connection profile tied to the network ([`profiles`], `%APPDATA%\Tetherly\profiles.json`).
//! All coordination (blobs, start, results, measurements, the choice, the profile) goes over the
//! USB link: newline-delimited JSON on the phone app's usbmux port 47130.
//!
//! Entry points: [`probe`] (or [`start`] for a handle with cancel), [`revalidate`],
//! [`revalidate_or_probe`], the profile API ([`profiles::ProfileStore`]) and [`reconnect::reconnect`].
//! Firewall setup: [`setup`]. The contract is documented in `app\docs\setup-architecture.md`,
//! sections "Network link (P2P) probe" and "Connection profiles and reconnect".

pub mod ble;
pub mod coord;
pub mod diff;
pub mod engine;
pub mod icmp;
pub mod measure;
pub mod methods;
pub mod net;
pub mod netinfo;
pub mod netkey;
pub mod phone;
pub mod probe;
pub mod profiles;
pub mod quic;
pub mod reconnect;
pub mod rtc;
pub mod same;
pub mod select;
pub mod setup;
pub mod side;
pub mod store;
pub mod tls;
pub mod watch;
pub mod wire;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use linkxfer;
pub use ble::{BleConnector, TransportChoice, UsedTransport};
pub use engine::{DirResult, Metrics, Status};
pub use methods::{MethodId, Set};
pub use select::{Selection, SelectionKind};
pub use side::SideOpts;
pub use netkey::{current_network, MatchKind, NetKind, NetworkKey};
pub use profiles::{Profile, ProfileDraft, ProfileStore, ProfileSummary};
pub use store::{RevalidateOpts, Revalidation, StoredLink};

pub type BoxFut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;
/// Candidates of one method: a label and the attempt (the PONG's `via`, None, or the error).
pub type Attempts = Vec<(String, BoxFut<Result<Option<String>, String>>)>;

/// How the PC reaches the phone app's coordination port.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Transport {
    /// Apple's usbmux (Apple Mobile Device Service), device port 47130. None: the first USB phone.
    Usbmux { device_id: Option<i64> },
    /// A plain TCP address (tests: a fake phone on 127.0.0.1).
    Tcp { addr: String },
}

/// How much time the measurement may take, and so how sure the model can be.
/// Quick: one round on the paths that matter (revalidation, about 10 s). Standard: three rounds
/// interleaved across methods, the clearly dominated methods dropped after the first (onboarding,
/// about 1.5 to 2.5 minutes). Thorough: five rounds, longer phases (about 4 minutes).
/// UltraQuick: no measurement, no choice, no stored link or profile: only which methods connect
/// (the discovery phase alone, about a minute, well under 1 MB).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasureMode {
    #[serde(rename = "ultraquick")]
    UltraQuick,
    Quick,
    Standard,
    Thorough,
}

impl MeasureMode {
    /// (rounds, rounds before the dominated methods are dropped, the message's `secs`)
    pub fn rounds(self) -> (u32, u32, u64) {
        match self {
            MeasureMode::UltraQuick => (0, 0, 0),
            MeasureMode::Quick => (1, 1, 2),
            MeasureMode::Standard => (3, 1, 4),
            MeasureMode::Thorough => (5, 2, 8),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProbeOpts {
    pub transport: Transport,
    /// The `run` message's `secs`: the probing budget (hole punching runs for secs - 10).
    pub secs: u64,
    /// Seconds per measurement; 0 skips measuring (selection then uses registry order).
    pub measure_secs: u64,
    /// None: Quick when `measure_secs` is 1 or 2, else Standard.
    pub mode: Option<MeasureMode>,
    pub hello_timeout: Duration,
    /// How long to wait for the phone's blobs (the cross-network one needs STUN and port mapping).
    pub blob_timeout: Duration,
    /// How long to wait for the phone's `done` after the PC finished.
    pub done_timeout: Duration,
    /// Set: the run also builds a [`Profile`] for this id and name and sends it to the phone after
    /// the choice (`ProbeReport::profile`). None: no profile (a plain probe).
    pub profile: Option<ProfileDraft>,
    /// Which transport the control session may use. `Auto`: Bluetooth when `ble` is set and the
    /// phone answers, else the cable.
    pub choice: TransportChoice,
    /// The PC's Bluetooth LE client (the app supplies it). None: the cable only.
    pub ble: Option<Arc<dyn BleConnector>>,
    pub side: SideOpts,
}

impl Default for ProbeOpts {
    fn default() -> Self {
        ProbeOpts {
            transport: Transport::Usbmux { device_id: None },
            secs: 60,
            measure_secs: 5,
            mode: None,
            hello_timeout: Duration::from_secs(10),
            blob_timeout: Duration::from_secs(45),
            done_timeout: Duration::from_secs(30),
            profile: None,
            choice: TransportChoice::Auto,
            ble: None,
            side: SideOpts::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Preparing,
    Connecting,
    Exchanging,
    Probing,
    Measuring,
    Choosing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// A link was chosen and stored.
    LinkChosen,
    /// No method worked: "only Bluetooth and wired will work".
    NetworkUnavailable,
    /// UltraQuick: the methods that connect are listed; nothing was measured, chosen or stored.
    MethodsListed,
    /// The probe could not run (no phone on USB, app not open, link dropped).
    Failed,
    Cancelled,
}

/// One direction as the phone reported it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhoneDir {
    pub ok: bool,
    pub relay: bool,
    pub detail: String,
    #[serde(rename = "if")]
    pub iface: Option<String>,
}

/// Progress events, in order; each serializes as `{"kind": ..., ...}` (a Tauri event payload).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum Progress {
    Phase { phase: Phase, message: String },
    /// Which transport the control session runs on (sent once, before the first phase).
    Transport { via: UsedTransport },
    /// A result from either side ("pc" or "phone").
    Method { side: String, set: Set, method: String, dir: engine::Dir, status: Status, detail: String, #[serde(rename = "if")] iface: Option<String> },
    Metrics { set: Set, method: String, metrics: Metrics },
    Log { line: String },
    Finished { outcome: Outcome, message: String },
}

pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MethodReport {
    pub set: Set,
    pub method: String,
    pub desc: String,
    pub reliable: bool,
    /// OK in at least one direction (relay excluded).
    pub worked: bool,
    pub pc_out: Option<DirResult>,
    /// The phone's PING arrived here (with the interface).
    pub pc_in: Option<String>,
    pub phone_out: Option<PhoneDir>,
    pub phone_in: Option<PhoneDir>,
    pub metrics: Option<Metrics>,
    /// Where the PC reached the phone with this method in this run (`ip:port`), when the PC
    /// dialed. The quick check refreshes a saved link's phone address from it (IPv6 privacy
    /// addresses rotate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub outcome: Outcome,
    /// One line for the UI.
    pub message: String,
    pub methods: Vec<MethodReport>,
    pub selection: Option<Selection>,
    pub link: Option<StoredLink>,
    /// The profile this run built (`ProbeOpts::profile`), with the full link. Not serialized: the
    /// link holds the PC's private key. Profile commands return [`ProfileSummary`] instead.
    #[serde(skip)]
    pub profile: Option<Profile>,
    /// Listener and router setup notes (failed binds, NAT type, mappings).
    pub notes: Vec<String>,
    pub log: Vec<String>,
    pub started_ms: u64,
    pub finished_ms: u64,
}

impl ProbeReport {
    pub fn worked(&self) -> Vec<&MethodReport> {
        self.methods.iter().filter(|m| m.worked).collect()
    }
}

/// Selects rustls' ring provider for the process. Needed once both ring and aws-lc-rs are linked
/// (the sideload crate brings aws-lc-rs), or rustls panics on first use. Safe to call repeatedly.
pub fn ensure_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Runs a full probe. Never panics on a failing method; returns a report in every case.
pub async fn probe(opts: ProbeOpts, progress: ProgressFn, cancel: CancellationToken) -> ProbeReport {
    ensure_crypto();
    match probe::open(&opts).await {
        Ok((s, via)) => {
            progress(Progress::Transport { via });
            probe::run(opts, s, progress, cancel).await
        }
        Err(e) => {
            let e = e.message();
            progress(Progress::Finished { outcome: Outcome::Failed, message: e.clone() });
            let now = coord::unix_ms();
            ProbeReport {
                outcome: Outcome::Failed,
                message: e,
                methods: vec![],
                selection: None,
                link: None,
                profile: None,
                notes: vec![],
                log: vec![],
                started_ms: now,
                finished_ms: now,
            }
        }
    }
}

/// UltraQuick: runs only the discovery phase and reports which methods connect
/// (`ProbeReport::methods`, `worked`). Nothing is measured, chosen or stored, on either side.
pub async fn list_methods(mut opts: ProbeOpts, progress: ProgressFn, cancel: CancellationToken) -> ProbeReport {
    opts.mode = Some(MeasureMode::UltraQuick);
    opts.profile = None;
    probe(opts, progress, cancel).await
}

/// A running probe.
pub struct ProbeHandle {
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<ProbeReport>,
}

impl ProbeHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub async fn join(self) -> ProbeReport {
        self.join.await.unwrap_or_else(|e| {
            let now = coord::unix_ms();
            ProbeReport {
                outcome: Outcome::Failed,
                message: format!("probe task failed: {e}"),
                methods: vec![],
                selection: None,
                link: None,
                profile: None,
                notes: vec![],
                log: vec![],
                started_ms: now,
                finished_ms: now,
            }
        })
    }
}

/// Starts [`probe`] on the current tokio runtime.
pub fn start(opts: ProbeOpts, progress: ProgressFn) -> ProbeHandle {
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    ProbeHandle { cancel, join: tokio::spawn(async move { probe(opts, progress, c).await }) }
}

pub use store::revalidate;

/// What the app does on start: the link if it still answers, else a full probe (the cable must
/// be in). With no link (`None`) it goes straight to the probe.
pub async fn revalidate_or_probe(
    link: Option<&StoredLink>,
    r: RevalidateOpts,
    opts: ProbeOpts,
    progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<StoredLink, ProbeReport> {
    let reason = match link {
        Some(l) => match revalidate(l, &r).await {
            Revalidation::Valid { link, .. } => return Ok(link),
            Revalidation::NeedsProbe { reason } => reason,
        },
        None => "no stored link".to_string(),
    };
    progress(Progress::Log { line: format!("stored link not usable ({reason}); running a full probe") });
    let rep = probe(opts, progress, cancel).await;
    match &rep.link {
        Some(l) if rep.outcome == Outcome::LinkChosen => Ok(l.clone()),
        _ => Err(rep),
    }
}
