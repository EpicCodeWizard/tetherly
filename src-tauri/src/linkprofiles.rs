//! Tauri commands for connection profiles and the Reconnect button. The UI is the owner's: these
//! are the functions it binds to. Documented in `app\docs\setup-architecture.md`, section
//! "Connection profiles and reconnect".
//!
//! Events: `linkprobe://progress` (payload: `linkprobe::Progress`, while `profile_create` runs)
//! and `reconnect://progress` (payload: `linkprobe::reconnect::ReconnectProgress`).
//! `profile_create` and `reconnect` need the phone on the cable or reachable over Bluetooth (the
//! transport setting decides); only one of them runs at a time
//! and `profile_cancel` stops it.

use linkprobe::profiles::{ProfileMatch, ProfileStore, ProfileSummary};
use linkprobe::reconnect::{
    BluetoothEvent, BluetoothFailure, BluetoothSteps, ReconnectOpts, ReconnectOutcome, ReconnectTarget, StepStatus,
};
use linkprobe::ble::{BleConnector, GattLink, GattWriter};
use linkprobe::{BoxFut, NetworkKey, Outcome, ProbeOpts, TransportChoice};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

/// The PC's Bluetooth LE client for the control channel: the paired iPhone's Tetherly GATT
/// service, through `bluetooth::coord` (WinRT). Windows 10 1703 or later for the GATT calls; on
/// an older build `connect` fails with a text and the cable is used.
#[derive(Debug)]
pub struct WinBle {
    pub name_hint: String,
}

impl Default for WinBle {
    fn default() -> Self {
        WinBle { name_hint: "iphone".into() }
    }
}

struct WinWriter(Arc<bluetooth::coord::Central>);

impl GattWriter for WinWriter {
    fn write(&self, chunk: Vec<u8>) -> BoxFut<Result<(), String>> {
        let c = self.0.clone();
        Box::pin(async move { tauri::async_runtime::spawn_blocking(move || c.write(&chunk)).await.map_err(|e| e.to_string())? })
    }
}

impl BleConnector for WinBle {
    fn connect(&self) -> BoxFut<Result<GattLink, String>> {
        let hint = self.name_hint.clone();
        Box::pin(async move {
            let (central, rx) = tauri::async_runtime::spawn_blocking(move || bluetooth::coord::connect(&hint, Duration::from_secs(8)))
                .await
                .map_err(|e| e.to_string())??;
            let mtu = central.mtu();
            let (tx, notifications) = tokio::sync::mpsc::unbounded_channel();
            tauri::async_runtime::spawn_blocking(move || {
                // ends when the link is dropped (the sender side) or nobody listens any more
                while !tx.is_closed() {
                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(c) => {
                            if tx.send(c).is_err() {
                                break;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(_) => break,
                    }
                }
            });
            Ok(GattLink { mtu, writer: Arc::new(WinWriter(Arc::new(central))), notifications })
        })
    }
}

pub(crate) fn probe_opts() -> ProbeOpts {
    ProbeOpts { ble: Some(Arc::new(WinBle::default())), ..ProbeOpts::default() }
}

/// The one running create or reconnect.
static RUNNING: Mutex<Option<CancellationToken>> = Mutex::new(None);

pub(crate) struct RunGuard {
    /// A user-started job: its end is a reason to evaluate connectivity again. The watcher's own
    /// automatic check is quiet, or it would trigger itself.
    notify: bool,
}

impl RunGuard {
    fn begin() -> Result<(RunGuard, CancellationToken), String> {
        Self::start(true)
    }

    /// For the connectivity watcher's automatic check.
    pub(crate) fn begin_quiet() -> Result<(RunGuard, CancellationToken), String> {
        Self::start(false)
    }

    fn start(notify: bool) -> Result<(RunGuard, CancellationToken), String> {
        let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            return Err(i18n::t("probe.backend.jobRunning").into());
        }
        let t = CancellationToken::new();
        *g = Some(t.clone());
        Ok((RunGuard { notify }, t))
    }
}

/// A create, list or reconnect is running.
pub(crate) fn job_running() -> bool {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if self.notify {
            crate::connectivity::trigger(linkprobe::watch::Trigger::JobEnded);
        }
    }
}

/// Result of `profile_create`. The probe report is left out: it holds the PC's private key.
#[derive(Clone, Serialize)]
pub struct CreateResult {
    pub outcome: Outcome,
    /// One line for the UI.
    pub message: String,
    pub profile: Option<ProfileSummary>,
}

#[tauri::command]
pub async fn network_current() -> NetworkKey {
    tauri::async_runtime::spawn_blocking(linkprobe::current_network).await.unwrap_or_else(|_| linkprobe::NetworkKey::from_facts(&Default::default()))
}

#[tauri::command]
pub async fn profiles_list() -> Result<Vec<ProfileSummary>, String> {
    tauri::async_runtime::spawn_blocking(|| ProfileStore::system().summaries()).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn profile_for_current_network() -> Result<Option<ProfileMatch>, String> {
    tauri::async_runtime::spawn_blocking(|| ProfileStore::system().match_for_current_network()).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn profile_rename(id: String, name: String) -> Result<ProfileSummary, String> {
    tauri::async_runtime::spawn_blocking(move || linkprobe::profiles::rename_profile(&id, &name)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn profile_delete(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || linkprobe::profiles::delete_profile(&id)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn profile_set_active(id: String) -> Result<ProfileSummary, String> {
    tauri::async_runtime::spawn_blocking(move || linkprobe::profiles::set_active(&id)).await.map_err(|e| e.to_string())?
}

/// Runs the probe (cable in, phone app open) and saves the result as a profile for the network
/// the PC is on now.
#[tauri::command]
pub async fn profile_create(app: AppHandle, name: String, transport: Option<TransportChoice>) -> Result<CreateResult, String> {
    let (_guard, cancel) = RunGuard::begin()?;
    let sink = app.clone();
    let progress = Arc::new(move |p: linkprobe::Progress| {
        let _ = sink.emit("linkprobe://progress", p);
    });
    let c = ProfileStore::system().create(&name, transport, probe_opts(), progress, cancel).await?;
    Ok(CreateResult { outcome: c.outcome, message: c.message, profile: c.profile })
}

/// Result of `linkprobe_list_methods`: every method and whether it connects. Holds no keys.
#[derive(Clone, Serialize)]
pub struct ListResult {
    pub outcome: Outcome,
    pub message: String,
    pub methods: Vec<linkprobe::MethodReport>,
}

/// Ultraquick: which network methods connect between the PC and the phone, nothing else.
/// Nothing is measured, chosen or saved. Progress on `linkprobe://progress`; `profile_cancel`
/// stops it. About a minute, well under 1 MB of data even when the phone is on cellular.
#[tauri::command]
pub async fn linkprobe_list_methods(app: AppHandle, transport: Option<TransportChoice>) -> Result<ListResult, String> {
    let (_guard, cancel) = RunGuard::begin()?;
    let sink = app.clone();
    let progress = Arc::new(move |p: linkprobe::Progress| {
        let _ = sink.emit("linkprobe://progress", p);
    });
    let mut opts = probe_opts();
    opts.choice = transport.unwrap_or_else(linkprobe::profiles::default_transport);
    let r = linkprobe::list_methods(opts, progress, cancel).await;
    Ok(ListResult { outcome: r.outcome, message: r.message, methods: r.methods })
}

/// The Reconnect button. `profile_id` None: the profile for the network the PC is on now.
#[tauri::command]
pub async fn reconnect(app: AppHandle, profile_id: Option<String>, transport: Option<TransportChoice>) -> Result<ReconnectOutcome, String> {
    let (_guard, cancel) = RunGuard::begin()?;
    let sink = app.clone();
    let progress = Arc::new(move |p: linkprobe::reconnect::ReconnectProgress| {
        let _ = sink.emit("reconnect://progress", p);
    });
    let target = match profile_id {
        Some(id) => ReconnectTarget::Profile { id },
        None => ReconnectTarget::Current,
    };
    let opts = ReconnectOpts { probe: probe_opts(), bluetooth: Some(Arc::new(AppBluetooth::default())), transport, ..ReconnectOpts::default() };
    Ok(linkprobe::reconnect::reconnect(&ProfileStore::system(), target, opts, progress, cancel).await)
}

/// The global transport setting: `auto` (Bluetooth when the phone is reachable, else the
/// cable; what the UI calls "Bluetooth") or `wired` ("Wired only").
#[tauri::command]
pub fn transport_default() -> TransportChoice {
    linkprobe::profiles::default_transport()
}

#[tauri::command]
pub fn transport_set_default(choice: TransportChoice) -> Result<(), String> {
    linkprobe::profiles::set_default_transport(choice)
}

/// A profile's own transport; `None` makes it follow the global setting again.
#[tauri::command]
pub fn profile_set_transport(id: String, choice: Option<TransportChoice>) -> Result<ProfileSummary, String> {
    linkprobe::profiles::set_profile_transport(&id, choice)
}

/// Stops the running `profile_create` or `reconnect`.
#[tauri::command]
pub fn profile_cancel() {
    if let Some(t) = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        t.cancel();
    }
}

/// The Bluetooth half of Reconnect, built from the existing Bluetooth functions:
/// `bluetooth::a2dp::api::{radio, devices, pair}` (the same ones the speaker feature uses),
/// `bluetooth::devices::{open_classic, classic_connected}` and
/// `phone_windows::setup::check_channel_free`. Nothing is unpaired, nothing needs administrator
/// rights, Bluetooth is never switched on, and the iPhone's lockdown pair record is not touched.
///
/// Pairing a phone Windows has not paired yet accepts the confirm and PIN-match prompts on the
/// PC; the phone's own Pair button is the real confirmation.
#[derive(Default)]
pub struct AppBluetooth {
    /// Part of the device name; default "iphone".
    pub name_hint: Option<String>,
}

impl AppBluetooth {
    fn hint(&self) -> String {
        self.name_hint.clone().unwrap_or_else(|| "iphone".into()).to_ascii_lowercase()
    }
}

fn ev(report: &dyn Fn(BluetoothEvent), id: &str, title: &str, status: StepStatus, message: impl Into<String>) {
    report(BluetoothEvent { id: id.into(), title: title.into(), status, message: message.into() });
}

fn fail(report: &dyn Fn(BluetoothEvent), id: &str, title: &str, message: String) -> BluetoothFailure {
    ev(report, id, title, StepStatus::Failed, message.clone());
    BluetoothFailure { step: id.into(), message }
}

impl BluetoothSteps for AppBluetooth {
    fn repair(&self, report: &dyn Fn(BluetoothEvent)) -> Result<String, BluetoothFailure> {
        use bluetooth::a2dp::api;
        let hint = self.hint();

        ev(report, "radio", i18n::t("probe.bt.radio.title"), StepStatus::Started, "");
        // off: switched on (rate limited), then read again
        if matches!(api::radio(), Ok(r) if r.state != api::RadioState::On) {
            bluetooth::adapter::turn_on_if_off("link profile");
        }
        match api::radio() {
            Ok(r) if r.state == api::RadioState::On => ev(report, "radio", i18n::t("probe.bt.radio.title"), StepStatus::Ok, i18n::t("probe.bt.radio.on")),
            Ok(r) => return Err(fail(report, "radio", i18n::t("probe.bt.radio.title"), i18n::tf("probe.bt.radio.state", &[("state", &format!("{:?}", r.state))]))),
            Err(e) => return Err(fail(report, "radio", i18n::t("probe.bt.radio.title"), e)),
        }

        ev(report, "find", i18n::t("probe.bt.find.title"), StepStatus::Started, "");
        let find = |h: &str| -> Result<Option<api::DeviceRecord>, String> {
            Ok(api::devices(true)?.into_iter().find(|d| d.name.to_ascii_lowercase().contains(h)))
        };
        let mut rec = find(&hint).map_err(|e| fail(report, "find", i18n::t("probe.bt.find.title"), e))?;
        ev(report, "find", i18n::t("probe.bt.find.title"), StepStatus::Ok, rec.as_ref().map_or(i18n::t("probe.bt.find.unknown").to_string(), |r| r.name.clone()));

        ev(report, "pair", i18n::t("probe.bt.pair.title"), StepStatus::Started, "");
        match &rec {
            Some(r) if r.paired => ev(report, "pair", i18n::t("probe.bt.pair.title"), StepStatus::Skipped, i18n::t("probe.bt.pair.already")),
            _ => {
                let selector = rec.as_ref().map_or(format!("name:{hint}"), |r| format!("id:{}", r.id));
                let opts = api::PairOptions { scan_secs: 15, accept: true, pin: None };
                let name = api::pair(&selector, opts).map_err(|e| fail(report, "pair", i18n::t("probe.bt.pair.title"), i18n::tf("probe.bt.pair.failed", &[("error", &e)])))?;
                ev(report, "pair", i18n::t("probe.bt.pair.title"), StepStatus::Ok, i18n::tf("probe.bt.pair.paired", &[("name", &name)]));
                rec = find(&hint).map_err(|e| fail(report, "pair", i18n::t("probe.bt.pair.title"), e))?;
            }
        }
        let Some(rec) = rec else {
            return Err(fail(report, "pair", i18n::t("probe.bt.pair.title"), i18n::t("probe.bt.pair.notListed").into()));
        };

        ev(report, "connect", i18n::t("probe.bt.connect.title"), StepStatus::Started, "");
        let id = rec.id.clone();
        let connected = bluetooth::com::on_mta_thread(move || {
            let dev = bluetooth::devices::open_classic(&windows::core::HSTRING::from(id.as_str())).ok()?;
            for _ in 0..16 {
                if bluetooth::devices::classic_connected(&dev) {
                    return Some(true);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            Some(false)
        })
        .flatten();
        match connected {
            Some(true) => ev(report, "connect", i18n::t("probe.bt.connect.title"), StepStatus::Ok, i18n::t("probe.bt.connect.ok")),
            _ => return Err(fail(report, "connect", i18n::t("probe.bt.connect.title"), i18n::t("probe.bt.connect.failed").into())),
        }

        // informational: freeing the Hands-Free channel needs administrator rights, so it is the
        // guided setup's elevated helper that does it (`--tool phone-calls setup`)
        let (free, detail) = phone_windows::setup::check_channel_free();
        ev(
            report,
            "channel",
            i18n::t("probe.bt.channel.title"),
            if free { StepStatus::Ok } else { StepStatus::Skipped },
            if free { detail } else { i18n::tf("probe.bt.channel.needsSetup", &[("detail", &detail)]) },
        );
        Ok(i18n::tf("probe.bt.done", &[("name", &rec.name)]))
    }
}
