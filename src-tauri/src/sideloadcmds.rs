//! Tauri commands for installing the iPhone app (crate `sideload`). The UI is the owner's: these
//! are the functions it binds to. Documented in `app\docs\setup-architecture.md`, section
//! "Installing the iPhone app (sideload)".
//!
//! Event: `sideload://progress`, payload `sideload::Progress` (tagged by `kind`, every event has
//! `log_line`). Only one long call (sign in, install, refresh, uninstall, devices) runs at a
//! time; `sideload_cancel` stops it. A sign-in that needs a code emits a `two_factor` event and
//! waits for `sideload_two_factor_answer`.
//!
//! Every call that talks to the phone goes through Apple's usbmux (Apple Mobile Device Service,
//! 127.0.0.1:27015), never Tetherly's csmuxd or libusb0 driver: [`apple_usbmux_ready`] first gives
//! the phone back to Apple's driver when it is on Tetherly's (`wired::sideload_prepare`) and
//! waits until Apple's usbmux lists it.

use serde::Deserialize;
use sideload::{AccountSummary, CodeAnswer, DeveloperModeReport, DevicesReport, InstallOptions, InstallReport, OpReport, Outcome, Progress, RefreshStatus, SignInReport, TwoFactorFn};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

static RUNNING: Mutex<Option<CancellationToken>> = Mutex::new(None);
static ANSWERS: Mutex<Option<tokio::sync::mpsc::UnboundedSender<CodeAnswer>>> = Mutex::new(None);

struct Guard;

impl Guard {
    fn begin() -> Result<(Guard, CancellationToken), String> {
        let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            return Err(i18n::t("install.backend.jobRunning").into());
        }
        let t = CancellationToken::new();
        *g = Some(t.clone());
        Ok((Guard, t))
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *ANSWERS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn sink(app: &AppHandle) -> sideload::ProgressFn {
    let app = app.clone();
    Arc::new(move |p: Progress| {
        let _ = app.emit("sideload://progress", p);
    })
}

/// The code prompt: answers arrive through `sideload_two_factor_answer`.
fn two_factor() -> TwoFactorFn {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    *ANSWERS.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    Arc::new(move |_req| {
        let rx = rx.clone();
        Box::pin(async move { rx.lock().await.recv().await.unwrap_or(CodeAnswer::Cancel) })
    })
}

/// The phone on Apple's driver and listed by Apple's usbmux (`udid`, or any phone) before a
/// sideload call. `stop_mirror`: a wired screen mirror holding the phone is stopped (an explicit
/// install, refresh or uninstall), else that is an error. No phone on USB is not an error here:
/// the call itself reports `no_cable`.
async fn apple_usbmux_ready(udid: Option<&str>, stop_mirror: bool) -> Result<(), String> {
    let phone = tauri::async_runtime::spawn_blocking(move || crate::wired::sideload_prepare(stop_mirror)).await.map_err(|e| e.to_string())??;
    if phone && !sideload::devices::wait_listed(udid, std::time::Duration::from_secs(20)).await {
        return Err("Apple's iPhone service does not see the iPhone yet. Unplug it, plug it in again and retry".into());
    }
    Ok(())
}

fn not_ready_install(account: &str, udid: &str, message: String) -> InstallReport {
    InstallReport {
        outcome: Outcome::AppleServiceMissing,
        message,
        installed: false,
        account: account.into(),
        device_udid: udid.into(),
        bundle_ids: vec![],
        app_ids_used: 0,
        app_ids_created: 0,
        expires_at: None,
        failed_step: None,
    }
}

#[derive(Deserialize)]
pub struct Answer {
    /// `code`, `sms`, `voice` or `cancel`
    pub kind: String,
    pub code: Option<String>,
    /// The phone number id for `sms` and `voice` (from the `two_factor` event's `phones`).
    pub phone_id: Option<u32>,
}

#[tauri::command]
pub async fn sideload_account_sign_in(app: AppHandle, apple_id: String, password: String) -> Result<SignInReport, String> {
    let (_g, cancel) = Guard::begin()?;
    Ok(sideload::account_sign_in(&apple_id, &password, two_factor(), sink(&app), cancel).await)
}

/// Answers the `two_factor` event.
#[tauri::command]
pub fn sideload_two_factor_answer(answer: Answer) -> Result<(), String> {
    let a = match (answer.kind.as_str(), answer.code, answer.phone_id) {
        ("code", Some(c), _) => CodeAnswer::Code(c),
        ("sms", _, Some(id)) => CodeAnswer::SendSms(id),
        ("voice", _, Some(id)) => CodeAnswer::SendVoice(id),
        ("cancel", _, _) => CodeAnswer::Cancel,
        _ => return Err("answer needs kind code with code, sms or voice with phone_id, or cancel".into()),
    };
    let g = ANSWERS.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().ok_or(i18n::t("install.backend.noSignInWaiting"))?.send(a).map_err(|_| i18n::t("install.backend.signInEnded").to_string())
}

#[tauri::command]
pub fn sideload_account_list() -> Vec<AccountSummary> {
    sideload::account_list()
}

#[tauri::command]
pub fn sideload_account_sign_out(app: AppHandle, apple_id: String) -> OpReport {
    sideload::account_sign_out(&apple_id, sink(&app))
}

#[tauri::command]
pub async fn sideload_anisette_check(app: AppHandle) -> Result<OpReport, String> {
    let (_g, _c) = Guard::begin()?;
    Ok(sideload::anisette_check(sink(&app)).await)
}

#[tauri::command]
pub async fn sideload_devices_list(app: AppHandle) -> DevicesReport {
    if let Err(message) = apple_usbmux_ready(None, false).await {
        return DevicesReport { outcome: Outcome::AppleServiceMissing, message, devices: vec![] };
    }
    sideload::devices_list(sink(&app)).await
}

/// The same list for a screen that polls while it waits for the cable: no events, no log lines.
/// A phone left on Tetherly's driver is given back to Apple's in the background, so it shows up.
#[tauri::command]
pub async fn sideload_devices_watch() -> DevicesReport {
    let _ = tauri::async_runtime::spawn_blocking(crate::wired::sideload_nudge).await;
    sideload::devices::list().await
}

#[tauri::command]
pub async fn sideload_developer_mode_status(udid: String) -> DeveloperModeReport {
    if let Err(message) = apple_usbmux_ready(Some(&udid), false).await {
        return DeveloperModeReport { outcome: Outcome::AppleServiceMissing, message, enabled: None };
    }
    sideload::developer_mode_status(&udid).await
}

/// `ipa` None: the bundled one.
#[tauri::command]
pub async fn sideload_install_app(app: AppHandle, account: String, udid: String, ipa: Option<PathBuf>, options: Option<InstallOptions>) -> Result<InstallReport, String> {
    let (_g, cancel) = Guard::begin()?;
    if let Err(m) = apple_usbmux_ready(Some(&udid), true).await {
        return Ok(not_ready_install(&account, &udid, m));
    }
    Ok(sideload::install_app(&account, &udid, ipa, options.unwrap_or_default(), sink(&app), cancel).await)
}

#[tauri::command]
pub async fn sideload_refresh_app(app: AppHandle, account: Option<String>, udid: String) -> Result<InstallReport, String> {
    let (_g, cancel) = Guard::begin()?;
    // a refresh may start by itself (refresh_due): it never stops a running screen mirror
    if let Err(m) = apple_usbmux_ready(Some(&udid), false).await {
        return Ok(not_ready_install(account.as_deref().unwrap_or(""), &udid, m));
    }
    Ok(sideload::refresh_app(account.as_deref(), &udid, sink(&app), cancel).await)
}

#[tauri::command]
pub fn sideload_refresh_status(udid: Option<String>) -> Vec<RefreshStatus> {
    sideload::refresh_status(udid.as_deref())
}

/// Installs that need a refresh now (day 5 or later). Call it at start and when a phone is plugged in.
#[tauri::command]
pub fn sideload_refresh_due() -> Vec<RefreshStatus> {
    sideload::refresh_due()
}

#[tauri::command]
pub async fn sideload_uninstall_app(app: AppHandle, udid: String) -> Result<OpReport, String> {
    let (_g, cancel) = Guard::begin()?;
    if let Err(message) = apple_usbmux_ready(Some(&udid), true).await {
        return Ok(OpReport { outcome: Outcome::AppleServiceMissing, message });
    }
    Ok(sideload::uninstall_app(&udid, sink(&app), cancel).await)
}

/// Stops the running sign-in, install, refresh or uninstall.
#[tauri::command]
pub fn sideload_cancel() {
    if let Some(t) = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        t.cancel();
    }
}
