//! Reconnect: the Reconnect button. With the cable plugged in it resends the profile over USB,
//! repairs the Bluetooth devices, re-tests the profile's link and probes again when that fails.
//!
//! Steps (each one is a [`ReconnectProgress::Step`]):
//!
//! 1. `profile`: which profile (the id given, or the one for the network the PC is on);
//! 2. `channel`: open the coordination channel on the allowed transport: Bluetooth LE (the
//!    phone's GATT service) when the setting allows it and the phone answers, else the usbmux
//!    cable (phone port 47130). A [`ReconnectProgress::Transport`] event says which;
//! 3. `resend`: `hello` with `mode: "reconnect"`, the whole profile list (`profiles`), then the
//!    target profile (`profile`) with a fresh PC token; the phone answers `profile_ack`;
//! 4. `bluetooth`: the [`BluetoothSteps`] the app passes in (pairing and connection, the existing
//!    Rust steps; this crate does not depend on the Bluetooth crates). Never touches the iPhone's
//!    lockdown pair record;
//! 5. `revalidate`: one PING/PONG over the profile's link;
//! 6. `reprobe`: the full probe when 5 fails (a second coordination session);
//! 7. `save`: the result goes into the profile.
//!
//! Nothing here asks for administrator rights. A step that needs them (the phone-calls channel,
//! the firewall rules) is reported in the log and left to the guided setup's elevated helper.

use crate::coord::{Conn, Msg};
use crate::ble::{TransportChoice, UsedTransport};
use crate::probe::{self, OpenError};
use crate::profiles::{Profile, ProfileDraft, ProfileStore};
use crate::store::{self, RevalidateOpts, Revalidation};
use crate::{Outcome, ProbeOpts, Progress};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconnectStep {
    Profile,
    /// Opening the control channel (Bluetooth or cable).
    Channel,
    Resend,
    Bluetooth,
    Revalidate,
    Reprobe,
    Save,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Started,
    Ok,
    /// Not needed or not available (no Bluetooth steps given, the link answered).
    Skipped,
    Failed,
}

/// One Bluetooth sub-step, as the app reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothEvent {
    /// `radio`, `find`, `pair`, `connect`, ...
    pub id: String,
    pub title: String,
    pub status: StepStatus,
    pub message: String,
}

/// A Bluetooth sub-step that failed, with its id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothFailure {
    pub step: String,
    pub message: String,
}

/// Pairing and connecting the phone's Bluetooth, supplied by the app (it calls the existing
/// `bluetooth` crate functions). Blocking: it runs on a blocking thread.
pub trait BluetoothSteps: Send + Sync {
    /// Runs the steps in order; `report` gets an event when each starts and ends. The Ok text is
    /// one line for the UI ("paired and connected").
    fn repair(&self, report: &dyn Fn(BluetoothEvent)) -> Result<String, BluetoothFailure>;
}

/// Progress events, in order; each serializes as `{"kind": ..., ...}` (a Tauri event payload).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ReconnectProgress {
    Step { step: ReconnectStep, status: StepStatus, message: String },
    Bluetooth { event: BluetoothEvent },
    /// A progress event of the re-probe.
    Probe { progress: Progress },
    Log { line: String },
    /// Which transport the control channel runs on.
    Transport { via: UsedTransport },
    Finished { outcome: ReconnectOutcome },
}

pub type ReconnectProgressFn = Arc<dyn Fn(ReconnectProgress) + Send + Sync>;

/// How the reconnect ended. Suggested UI text is in `setup-architecture.md`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ReconnectOutcome {
    /// The profile's link answered; nothing had to change.
    Ok { profile_id: String, method: String, rtt_ms: f64 },
    /// The link no longer answered; a new probe chose a link (`changed`: another method).
    Reprobed { profile_id: String, method: String, previous: Option<String>, changed: bool },
    /// The new probe found no wireless method: only Bluetooth and wired will work.
    OnlyBluetoothAndWired { profile_id: String, message: String },
    /// Wired only, and no phone on the cable (or Apple's service is not answering).
    NoCable { message: String },
    /// The cable is in but the cable service (csmuxd) does not answer. The name is kept for the
    /// wire; Apple Mobile Device Service is not used.
    AppleServiceMissing { message: String },
    /// The cable is in but the phone is locked or has not trusted this PC: "Unlock your iPhone and tap Trust".
    PhoneLocked { message: String },
    /// Bluetooth only, and the phone does not answer over Bluetooth.
    NoBluetooth { message: String },
    /// Bluetooth and the cable were both allowed and neither reaches the phone.
    NoCableNoBluetooth { message: String },
    /// The phone is on the cable but the Tetherly app is not open.
    PhoneAppClosed { message: String },
    /// No profile for this network (`Current`) or no such id: create one.
    NoProfile { message: String },
    /// A Bluetooth step failed (`step` is the id of the sub-step).
    BluetoothFailed { profile_id: String, step: String, message: String },
    /// The coordination session or the probe could not finish.
    Failed { message: String },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconnectTarget {
    /// The profile for the network the PC is on now.
    Current,
    Profile { id: String },
}

#[derive(Clone)]
pub struct ReconnectOpts {
    /// Transport, ports and timeouts of the re-probe; the transport is also used for the resend.
    pub probe: ProbeOpts,
    pub revalidate: RevalidateOpts,
    pub hello_timeout: Duration,
    /// How long to wait for each answer to a profile message.
    pub ack_timeout: Duration,
    /// Give the PC side a new token with every reconnect (sent over the cable first).
    pub rotate_tokens: bool,
    /// None: the Bluetooth step is skipped.
    pub bluetooth: Option<Arc<dyn BluetoothSteps>>,
    /// Overrides the profile's transport setting for this run (None: the profile's, else the
    /// global default). `probe.ble` must hold the Bluetooth connector for Bluetooth to be tried.
    pub transport: Option<TransportChoice>,
}

impl Default for ReconnectOpts {
    fn default() -> Self {
        ReconnectOpts {
            probe: ProbeOpts::default(),
            revalidate: RevalidateOpts::default(),
            hello_timeout: Duration::from_secs(10),
            ack_timeout: Duration::from_secs(10),
            rotate_tokens: true,
            bluetooth: None,
            transport: None,
        }
    }
}

struct Emit(ReconnectProgressFn);

impl Emit {
    fn step(&self, step: ReconnectStep, status: StepStatus, message: impl Into<String>) {
        (self.0)(ReconnectProgress::Step { step, status, message: message.into() });
    }
    fn log(&self, line: impl Into<String>) {
        (self.0)(ReconnectProgress::Log { line: line.into() });
    }
}

/// A fresh random token for the PC side's PING/PONG key.
pub fn fresh_token() -> String {
    let mut b = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The Reconnect button. Assumes the cable is plugged in; `NoCable` and `PhoneAppClosed` say
/// when it is not. Always returns an outcome and emits `Finished` with it.
pub async fn reconnect(store: &ProfileStore, target: ReconnectTarget, opts: ReconnectOpts, progress: ReconnectProgressFn, cancel: CancellationToken) -> ReconnectOutcome {
    let e = Emit(progress);
    let out = tokio::select! {
        o = run(store, target, opts, &e, &cancel) => o,
        _ = cancel.cancelled() => ReconnectOutcome::Cancelled,
    };
    (e.0)(ReconnectProgress::Finished { outcome: out.clone() });
    out
}

async fn run(store: &ProfileStore, target: ReconnectTarget, opts: ReconnectOpts, e: &Emit, cancel: &CancellationToken) -> ReconnectOutcome {
    use ReconnectStep as S;
    use StepStatus as T;

    // 1. which profile
    e.step(S::Profile, T::Started, "finding the profile");
    let profile = match &target {
        ReconnectTarget::Profile { id } => store.get(id).ok_or_else(|| "this profile no longer exists".to_string()),
        ReconnectTarget::Current => {
            let net = store.network_source();
            let key = tokio::task::spawn_blocking(move || net.current(None)).await.unwrap_or_else(|_| crate::netkey::NetworkKey::from_facts(&Default::default()));
            store.find_for_key(&key).map(|(p, how)| {
                e.log(format!("profile {} chosen by {:?} match", p.name, how));
                p
            }).ok_or_else(|| "no profile for this network yet".to_string())
        }
    };
    let mut profile = match profile {
        Ok(p) => p,
        Err(message) => {
            e.step(S::Profile, T::Failed, &message);
            return ReconnectOutcome::NoProfile { message };
        }
    };
    e.step(S::Profile, T::Ok, format!("profile {}", profile.name));
    let previous = profile.link.as_ref().map(|l| l.method.to_string());

    // 2. the control channel: Bluetooth when allowed and reachable, else the cable
    let mut opts = opts;
    opts.probe.choice = opts.transport.unwrap_or_else(|| store.effective_transport(&profile));
    e.step(S::Channel, T::Started, "opening the channel to the phone");
    let (stream, via) = match probe::open(&opts.probe).await {
        Ok(x) => x,
        Err(err) => {
            let message = err.message();
            e.step(S::Channel, T::Failed, &message);
            return match err {
                OpenError::NoCable(_) => ReconnectOutcome::NoCable { message },
                OpenError::AppClosed(_) => ReconnectOutcome::PhoneAppClosed { message },
                OpenError::NoBluetooth(_) => ReconnectOutcome::NoBluetooth { message },
                OpenError::ServiceMissing(_) => ReconnectOutcome::AppleServiceMissing { message },
                OpenError::PhoneLocked(_) | OpenError::NotTrusted(_) => ReconnectOutcome::PhoneLocked { message },
                OpenError::Neither { .. } | OpenError::NoLink(_) => ReconnectOutcome::NoCableNoBluetooth { message },
            };
        }
    };
    (e.0)(ReconnectProgress::Transport { via });
    // the re-probe, if it comes, runs on the transport that worked
    opts.probe.choice = match via {
        UsedTransport::Bluetooth => TransportChoice::Bluetooth,
        UsedTransport::Cable => TransportChoice::Wired,
        UsedTransport::DataLink => TransportChoice::Auto,
    };
    e.step(S::Channel, T::Ok, match via {
        UsedTransport::Bluetooth => "connected over Bluetooth",
        UsedTransport::Cable => "connected over the cable",
        UsedTransport::DataLink => "connected over the data link",
    });

    // 3. resend the profile and fresh tokens
    e.step(S::Resend, T::Started, "sending the profile to the phone");
    match resend(store, &mut profile, stream, &opts, e).await {
        Ok(()) => e.step(S::Resend, T::Ok, "the phone stored the profile"),
        Err(message) => {
            e.step(S::Resend, T::Failed, &message);
            return ReconnectOutcome::Failed { message };
        }
    }

    // 4. Bluetooth
    match &opts.bluetooth {
        None => e.step(S::Bluetooth, T::Skipped, "Bluetooth is not part of this run"),
        Some(bt) => {
            e.step(S::Bluetooth, T::Started, "repairing the Bluetooth connection");
            let bt = bt.clone();
            let sink = e.0.clone();
            let res = tokio::task::spawn_blocking(move || bt.repair(&|ev| sink(ReconnectProgress::Bluetooth { event: ev }))).await;
            match res {
                Ok(Ok(msg)) => e.step(S::Bluetooth, T::Ok, msg),
                Ok(Err(f)) => {
                    e.step(S::Bluetooth, T::Failed, &f.message);
                    return ReconnectOutcome::BluetoothFailed { profile_id: profile.id.clone(), step: f.step, message: f.message };
                }
                Err(err) => {
                    e.step(S::Bluetooth, T::Failed, "the Bluetooth repair crashed");
                    return ReconnectOutcome::BluetoothFailed { profile_id: profile.id.clone(), step: "repair".into(), message: format!("the Bluetooth repair crashed: {err}") };
                }
            }
        }
    }

    // 5. is the link still good
    if let Some(link) = &profile.link {
        e.step(S::Revalidate, T::Started, "testing the saved link");
        match store::revalidate(link, &opts.revalidate).await {
            Revalidation::Valid { link, rtt_ms } => {
                e.step(S::Revalidate, T::Ok, format!("{} answered", link.method));
                e.step(S::Reprobe, T::Skipped, "the saved link works");
                e.step(S::Save, T::Started, "saving");
                let _ = store.mark_used(&profile.id);
                e.step(S::Save, T::Ok, "saved");
                return ReconnectOutcome::Ok { profile_id: profile.id, method: link.method.to_string(), rtt_ms };
            }
            Revalidation::NeedsProbe { reason } => e.step(S::Revalidate, T::Failed, reason),
        }
    } else {
        e.step(S::Revalidate, T::Skipped, "this profile had no wireless link");
    }

    // 6. probe again
    e.step(S::Reprobe, T::Started, "probing again");
    let mut popts = opts.probe.clone();
    // a re-probe must choose and save a link; listing alone would leave the profile empty
    if popts.mode == Some(crate::MeasureMode::UltraQuick) {
        popts.mode = None;
    }
    popts.profile = Some(ProfileDraft { id: profile.id.clone(), name: profile.name.clone(), created_ms: profile.created_ms, transport: profile.transport, net: store.network_source() });
    let sink = e.0.clone();
    let report = crate::probe(popts, Arc::new(move |p| sink(ReconnectProgress::Probe { progress: p })), cancel.clone()).await;

    // 7. save
    match report.outcome {
        Outcome::LinkChosen | Outcome::NetworkUnavailable => {
            e.step(S::Reprobe, T::Ok, report.message.clone());
            e.step(S::Save, T::Started, "saving");
            let Some(new) = report.profile.clone() else {
                e.step(S::Save, T::Failed, "the probe made no profile");
                return ReconnectOutcome::Failed { message: "the probe made no profile".into() };
            };
            if let Err(m) = store.set_link(&profile.id, new.link.clone(), Some(new.network.clone())) {
                e.step(S::Save, T::Failed, &m);
                return ReconnectOutcome::Failed { message: m };
            }
            e.step(S::Save, T::Ok, "saved");
            match new.link {
                Some(l) => {
                    let method = l.method.to_string();
                    ReconnectOutcome::Reprobed { profile_id: profile.id, changed: previous.as_deref() != Some(method.as_str()), previous, method }
                }
                None => ReconnectOutcome::OnlyBluetoothAndWired { profile_id: profile.id, message: report.message },
            }
        }
        Outcome::Cancelled => {
            e.step(S::Reprobe, T::Failed, "cancelled");
            ReconnectOutcome::Cancelled
        }
        // a listing saves nothing; the re-probe is never run in that mode (see above)
        Outcome::Failed | Outcome::MethodsListed => {
            e.step(S::Reprobe, T::Failed, report.message.clone());
            ReconnectOutcome::Failed { message: report.message }
        }
    }
}

/// Step 3 on an open stream. On success the profile (with its new token) is saved and `profile`
/// holds it.
async fn resend(store: &ProfileStore, profile: &mut Profile, stream: crate::ble::Stream, opts: &ReconnectOpts, e: &Emit) -> Result<(), String> {
    let conn = Conn::new(stream);
    conn.send(&Msg::Hello { v: crate::coord::VERSION, role: "pc".into(), profiles: Some(crate::coord::PROFILES_VERSION), mode: Some("reconnect".into()) })
        .await
        .map_err(|x| format!("cannot talk to the phone: {x}"))?;
    match next(&conn, opts.hello_timeout, |m| matches!(m, Msg::Hello { .. })).await? {
        Msg::Hello { v, role, profiles, .. } if v == crate::coord::VERSION && role == "phone" => {
            if profiles.unwrap_or(0) < 1 {
                return Err("the Tetherly app on the phone is too old for profiles: update it".into());
            }
        }
        Msg::Hello { v, role, .. } => return Err(format!("unexpected hello from the phone (v {v}, role {role})")),
        _ => unreachable!(),
    }
    // the fresh PC token goes to the phone first and into the file only once the phone has it
    let mut fresh = profile.clone();
    if opts.rotate_tokens {
        if let Some(l) = fresh.link.as_mut() {
            l.pc_token = fresh_token();
        }
    }
    let file = store.load();
    let active = file.active.clone();
    let list: Vec<_> = file
        .profiles
        .iter()
        .map(|p| {
            let q = if p.id == fresh.id { &fresh } else { p };
            q.wire(active.as_deref() == Some(q.id.as_str()) || q.id == fresh.id)
        })
        .collect();
    let mut with_target = list;
    if !with_target.iter().any(|w| w.id == fresh.id) {
        with_target.push(fresh.wire(true));
    }
    conn.send(&Msg::Profiles { list: with_target, active: Some(fresh.id.clone()) }).await.map_err(|x| x.to_string())?;
    if let Msg::Ack { ok: Some(false), detail, .. } = next(&conn, opts.ack_timeout, |m| matches!(m, Msg::Ack { of, .. } if of == "profiles")).await? {
        return Err(format!("the phone did not take the profile list: {}", detail.unwrap_or_default()));
    }
    conn.send(&Msg::Profile(fresh.wire(true))).await.map_err(|x| x.to_string())?;
    match next(&conn, opts.ack_timeout, |m| matches!(m, Msg::ProfileAck { id, .. } if *id == fresh.id)).await? {
        Msg::ProfileAck { ok: true, .. } => {}
        Msg::ProfileAck { detail, .. } => return Err(format!("the phone did not store the profile: {detail}")),
        _ => unreachable!(),
    }
    // the phone has it: keep it here too
    fresh.updated_ms = crate::coord::unix_ms();
    store.set_link(&fresh.id, fresh.link.clone(), None)?;
    store.set_active(&fresh.id)?;
    *profile = store.get(&fresh.id).unwrap_or(fresh);
    let _ = conn.send(&Msg::Bye).await;
    e.log("profile and tokens resent over the cable");
    Ok(())
}

async fn next<S, F>(conn: &Conn<S>, t: Duration, f: F) -> Result<Msg, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send,
    F: Fn(&Msg) -> bool,
{
    let end = tokio::time::Instant::now() + t;
    loop {
        match tokio::time::timeout_at(end, conn.recv()).await {
            Err(_) => return Err("the phone did not answer in time".into()),
            Ok(Err(e)) => return Err(format!("the USB link failed: {e}")),
            Ok(Ok(None)) => return Err("the phone closed the USB link".into()),
            Ok(Ok(Some(Msg::Error { msg }))) => return Err(msg),
            Ok(Ok(Some(m))) if f(&m) => return Ok(m),
            Ok(Ok(Some(_))) => {}
        }
    }
}
