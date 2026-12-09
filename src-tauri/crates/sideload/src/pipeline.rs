//! The push, as steps: what `install_app`, `refresh_app` and `uninstall_app` do in order, with
//! progress, cancellation, error mapping and the install record. It talks to Apple and to the
//! phone only through [`Backend`], so the order and the outcomes are tested with a mock; the real
//! backend is `backend::RealBackend` (Impactor and idevice).
//!
//! No step is ever retried: a retry can burn App IDs, and Apple counts them per week.

use crate::bundleid::BundleIdMode;
use crate::ipa::IpaInfo;
use crate::outcome::{classify, describe, Outcome};
use crate::progress::{Reporter, StepId, StepStatus};
use crate::records::{self, InstallRecord};
use crate::store::SessionTokens;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// A phone on the cable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceRef {
    pub udid: String,
    /// The usbmux id of this connection.
    pub device_id: u32,
    pub name: String,
}

/// What the phone says before anything is changed.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceStatus {
    pub name: String,
    pub ios_version: Option<String>,
    /// None: the phone would not say (it needs the pair record and an unlocked screen).
    pub developer_mode: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CertInfo {
    pub serial: Option<String>,
    /// The key from an earlier run was still good (no new certificate).
    pub reused: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppIds {
    pub bundle_ids: Vec<String>,
    /// App IDs created now. 0 on a refresh: the existing ones are reused and no new one is spent.
    pub created: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProfileInfo {
    pub count: usize,
    /// The earliest expiry of the profiles.
    pub expires: DateTime<Utc>,
}

/// Apple and the phone, as the pipeline needs them. Errors are the texts of the underlying errors:
/// [`classify`] turns them into outcomes.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Reads the IPA, unpacks it, and remembers the bundle id mode.
    async fn prepare_package(&mut self, ipa: &Path, tokens: &SessionTokens, mode: BundleIdMode) -> Result<IpaInfo, String>;
    /// Opens the Apple developer session from the stored tokens and checks that Apple accepts it.
    async fn open_session(&mut self, tokens: &SessionTokens) -> Result<(), String>;
    async fn device_status(&mut self, d: &DeviceRef) -> Result<DeviceStatus, String>;
    /// Registers the UDID with the team; true when it was added now.
    async fn register_device(&mut self, d: &DeviceRef) -> Result<bool, String>;
    async fn ensure_certificate(&mut self) -> Result<CertInfo, String>;
    async fn ensure_app_ids(&mut self) -> Result<AppIds, String>;
    async fn fetch_profiles(&mut self) -> Result<ProfileInfo, String>;
    async fn sign(&mut self) -> Result<(), String>;
    async fn upload(&mut self, d: &DeviceRef, on_bytes: &mut dyn FnMut(u64, u64)) -> Result<(), String>;
    async fn install(&mut self, d: &DeviceRef, on_percent: &mut dyn FnMut(u8)) -> Result<(), String>;
    async fn uninstall(&mut self, d: &DeviceRef, bundle_id: &str) -> Result<(), String>;
    /// Makes the Developer Mode switch appear in Settings (best effort).
    async fn reveal_developer_mode(&mut self, d: &DeviceRef) -> Result<(), String>;
    /// Removes the temporary files. Called once at the end, whatever happened.
    fn cleanup(&mut self);
}

#[derive(Clone, Debug)]
pub struct PushRequest {
    pub account: String,
    pub device: DeviceRef,
    pub ipa: PathBuf,
    pub bundle_id_mode: BundleIdMode,
    /// A refresh of an install this PC made: the same steps, and the record keeps its install date.
    pub refresh: bool,
}

/// The result of `install_app` and `refresh_app`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstallReport {
    pub outcome: Outcome,
    /// UI text for the outcome.
    pub message: String,
    /// The app is on the phone (also true with `needs_developer_mode`).
    pub installed: bool,
    pub account: String,
    pub device_udid: String,
    pub bundle_ids: Vec<String>,
    /// App IDs this install uses: the app and each extension.
    pub app_ids_used: usize,
    /// App IDs created by this run (0 when they already existed).
    pub app_ids_created: usize,
    /// Profile expiry, RFC 3339.
    pub expires_at: Option<String>,
    /// The step that failed.
    pub failed_step: Option<StepId>,
}

impl InstallReport {
    fn new(req: &PushRequest) -> InstallReport {
        InstallReport {
            outcome: Outcome::Failed,
            message: String::new(),
            installed: false,
            account: req.account.clone(),
            device_udid: req.device.udid.clone(),
            bundle_ids: Vec::new(),
            app_ids_used: 0,
            app_ids_created: 0,
            expires_at: None,
            failed_step: None,
        }
    }

    fn fail(mut self, step: Option<StepId>, outcome: Outcome, error_text: &str) -> InstallReport {
        self.outcome = outcome;
        self.message = describe(outcome, error_text);
        self.failed_step = step;
        self
    }
}

enum Stop {
    Cancelled,
    Failed(String),
}

/// Runs one backend call as a step: reports it, honours the cancel token, maps the error.
async fn step<T, F>(rep: &Reporter, cancel: &CancellationToken, id: StepId, fut: F) -> Result<T, Stop>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    if cancel.is_cancelled() {
        return Err(Stop::Cancelled);
    }
    rep.step(id, StepStatus::Started, "");
    let r = tokio::select! {
        r = fut => r,
        _ = cancel.cancelled() => return Err(Stop::Cancelled),
    };
    match r {
        Ok(v) => Ok(v),
        Err(e) => {
            rep.step(id, StepStatus::Failed, &e);
            Err(Stop::Failed(e))
        }
    }
}

fn stop_to_report(rep: &Reporter, base: InstallReport, id: StepId, s: Stop) -> InstallReport {
    match s {
        Stop::Cancelled => {
            rep.log("cancelled");
            base.fail(Some(id), Outcome::Cancelled, "")
        }
        Stop::Failed(e) => {
            let o = classify(&e);
            base.fail(Some(id), o, &e)
        }
    }
}

/// `install_app` and `refresh_app`: the steps from the owner's list, in order.
pub async fn run_push<B: Backend>(
    b: &mut B,
    req: &PushRequest,
    tokens: &SessionTokens,
    rep: &Reporter,
    cancel: &CancellationToken,
    records_path: &Path,
    now: DateTime<Utc>,
) -> InstallReport {
    let r = push_inner(b, req, tokens, rep, cancel, records_path, now).await;
    b.cleanup();
    r
}

async fn push_inner<B: Backend>(
    b: &mut B,
    req: &PushRequest,
    tokens: &SessionTokens,
    rep: &Reporter,
    cancel: &CancellationToken,
    records_path: &Path,
    now: DateTime<Utc>,
) -> InstallReport {
    let mut report = InstallReport::new(req);

    // the package: what is in it decides how many App IDs this install uses
    let info = match step(rep, cancel, StepId::Package, b.prepare_package(&req.ipa, tokens, req.bundle_id_mode)).await {
        Ok(i) => i,
        Err(s) => return stop_to_report(rep, report, StepId::Package, s),
    };
    report.bundle_ids = info.bundle_ids();
    report.app_ids_used = info.app_id_count();
    rep.step(StepId::Package, StepStatus::Ok, format!("{} with {} app identifiers", info.bundle_id, report.app_ids_used));

    if let Err(s) = step(rep, cancel, StepId::Session, b.open_session(tokens)).await {
        return stop_to_report(rep, report, StepId::Session, s);
    }
    rep.step(StepId::Session, StepStatus::Ok, format!("team {}", tokens.team_id));

    let status = match step(rep, cancel, StepId::DeviceCheck, b.device_status(&req.device)).await {
        Ok(s) => s,
        Err(s) => return stop_to_report(rep, report, StepId::DeviceCheck, s),
    };
    let dev_mode_off = status.developer_mode == Some(false);
    rep.step(
        StepId::DeviceCheck,
        StepStatus::Ok,
        format!(
            "{}, iOS {}, Developer Mode {}",
            status.name,
            status.ios_version.as_deref().unwrap_or("unknown"),
            match status.developer_mode {
                Some(true) => "on",
                Some(false) => "off",
                None => "not readable",
            }
        ),
    );
    let device = DeviceRef { name: if status.name.is_empty() { req.device.name.clone() } else { status.name.clone() }, ..req.device.clone() };

    // 1. register device
    match step(rep, cancel, StepId::Device, b.register_device(&device)).await {
        Ok(added) => rep.step(StepId::Device, StepStatus::Ok, if added { "registered" } else { "already registered" }),
        Err(s) => return stop_to_report(rep, report, StepId::Device, s),
    }
    // 2. certificate
    match step(rep, cancel, StepId::Cert, b.ensure_certificate()).await {
        Ok(c) => rep.step(StepId::Cert, StepStatus::Ok, if c.reused { "reused the certificate from an earlier run" } else { "new certificate" }),
        Err(s) => return stop_to_report(rep, report, StepId::Cert, s),
    }
    // 3. App IDs
    match step(rep, cancel, StepId::AppIds, b.ensure_app_ids()).await {
        Ok(a) => {
            report.app_ids_created = a.created;
            // with a team suffix the final ids differ from the ones in the IPA
            report.bundle_ids = a.bundle_ids.clone();
            rep.step(StepId::AppIds, StepStatus::Ok, format!("{} used, {} created now", a.bundle_ids.len(), a.created));
        }
        Err(s) => return stop_to_report(rep, report, StepId::AppIds, s),
    }
    // 4. profiles
    let profiles = match step(rep, cancel, StepId::Profiles, b.fetch_profiles()).await {
        Ok(p) => p,
        Err(s) => return stop_to_report(rep, report, StepId::Profiles, s),
    };
    report.expires_at = Some(profiles.expires.to_rfc3339());
    rep.step(StepId::Profiles, StepStatus::Ok, format!("{} profiles, valid until {}", profiles.count, profiles.expires.format("%Y-%m-%d %H:%M UTC")));
    // 5. sign
    match step(rep, cancel, StepId::Sign, b.sign()).await {
        Ok(()) => rep.step(StepId::Sign, StepStatus::Ok, ""),
        Err(s) => return stop_to_report(rep, report, StepId::Sign, s),
    }
    // 6. upload, with byte progress: the sink sees every megabyte, the file every 8 MB
    {
        let (mut last_sink, mut last_file) = (0u64, 0u64);
        let mut cb = |sent: u64, total: u64| {
            let done = sent >= total;
            if done || sent.saturating_sub(last_sink) >= (1 << 20) || last_sink == 0 {
                rep.upload(sent, total, done || sent.saturating_sub(last_file) >= (8 << 20));
                if done || sent.saturating_sub(last_file) >= (8 << 20) {
                    last_file = sent;
                }
                last_sink = sent.max(1);
            }
        };
        match step(rep, cancel, StepId::Upload, b.upload(&device, &mut cb)).await {
            Ok(()) => rep.step(StepId::Upload, StepStatus::Ok, ""),
            Err(s) => return stop_to_report(rep, report, StepId::Upload, s),
        }
    }
    // 7. install, with percent progress
    {
        let mut last = 255u8;
        let mut cb = |p: u8| {
            if p != last {
                rep.install_percent(p, p.is_multiple_of(10) || p == 100);
                last = p;
            }
        };
        match step(rep, cancel, StepId::Install, b.install(&device, &mut cb)).await {
            Ok(()) => rep.step(StepId::Install, StepStatus::Ok, ""),
            Err(s) => return stop_to_report(rep, report, StepId::Install, s),
        }
    }
    report.installed = true;

    // the record: it gives refresh_status and refresh_due their dates without asking Apple
    let main_id = report.bundle_ids.first().cloned().unwrap_or_else(|| info.bundle_id.clone());
    let old = records::load(records_path).into_iter().find(|r| r.udid == device.udid && r.bundle_id == main_id);
    let record = InstallRecord {
        udid: device.udid.clone(),
        device_name: device.name.clone(),
        bundle_id: main_id,
        bundle_ids: report.bundle_ids.clone(),
        account: req.account.clone(),
        team_id: tokens.team_id.clone(),
        installed_at: if req.refresh { old.map(|o| o.installed_at).unwrap_or(now) } else { now },
        expires_at: profiles.expires,
        refreshed_at: now,
        app_ids: report.app_ids_used,
        app_version: info.version.clone(),
    };
    if let Err(e) = records::upsert(records_path, record) {
        rep.log(format!("could not save the install record: {e}"));
    }

    if dev_mode_off {
        // the app is there, but iOS will not open it until Developer Mode is on and the phone restarted
        if let Err(e) = b.reveal_developer_mode(&device).await {
            rep.log(format!("could not reveal the Developer Mode switch: {e}"));
        }
        report.outcome = Outcome::NeedsDeveloperMode;
        report.message = Outcome::NeedsDeveloperMode.text().to_string();
        return report;
    }
    report.outcome = Outcome::Ok;
    report.message = if req.refresh { "Refreshed".into() } else { "Installed".into() };
    report
}

/// `uninstall_app`.
pub async fn run_uninstall<B: Backend>(
    b: &mut B,
    device: &DeviceRef,
    bundle_id: &str,
    rep: &Reporter,
    cancel: &CancellationToken,
    records_path: &Path,
) -> (Outcome, String) {
    let r = step(rep, cancel, StepId::Remove, b.uninstall(device, bundle_id)).await;
    b.cleanup();
    match r {
        Ok(()) => {
            let _ = records::remove(records_path, &device.udid, bundle_id);
            rep.step(StepId::Remove, StepStatus::Ok, bundle_id);
            (Outcome::Ok, "Removed. The app identifiers stay registered until Apple expires them after 7 days".into())
        }
        Err(Stop::Cancelled) => (Outcome::Cancelled, Outcome::Cancelled.text().into()),
        Err(Stop::Failed(e)) => {
            let o = classify(&e);
            (o, describe(o, &e))
        }
    }
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;
    use std::collections::HashSet;

    /// Fakes Apple and the phone. `fail_at` makes one step return that error text.
    pub struct Mock {
        pub calls: Vec<&'static str>,
        pub fail_at: Option<(&'static str, String)>,
        pub dev_mode: Option<bool>,
        pub known_app_ids: HashSet<String>,
        pub ids: Vec<String>,
        pub created_total: usize,
        pub cleaned: bool,
        pub hang_at: Option<&'static str>,
    }

    impl Mock {
        pub fn new(ids: &[&str]) -> Mock {
            Mock {
                calls: Vec::new(),
                fail_at: None,
                dev_mode: Some(true),
                known_app_ids: HashSet::new(),
                ids: ids.iter().map(|s| s.to_string()).collect(),
                created_total: 0,
                cleaned: false,
                hang_at: None,
            }
        }

        async fn hit(&mut self, name: &'static str) -> Result<(), String> {
            self.calls.push(name);
            if self.hang_at == Some(name) {
                std::future::pending::<()>().await;
            }
            match &self.fail_at {
                Some((n, e)) if *n == name => Err(e.clone()),
                _ => Ok(()),
            }
        }
    }

    impl Backend for Mock {
        async fn prepare_package(&mut self, _ipa: &Path, _t: &SessionTokens, _mode: BundleIdMode) -> Result<IpaInfo, String> {
            self.hit("package").await?;
            Ok(IpaInfo {
                app_dir: "Tetherly.app".into(),
                bundle_id: self.ids[0].clone(),
                display_name: "Tetherly".into(),
                version: Some("1.0".into()),
                extension_ids: self.ids[1..].to_vec(),
            })
        }
        async fn open_session(&mut self, _t: &SessionTokens) -> Result<(), String> {
            self.hit("session").await
        }
        async fn device_status(&mut self, d: &DeviceRef) -> Result<DeviceStatus, String> {
            self.hit("device_check").await?;
            Ok(DeviceStatus { name: d.name.clone(), ios_version: Some("26.4.2".into()), developer_mode: self.dev_mode })
        }
        async fn register_device(&mut self, _d: &DeviceRef) -> Result<bool, String> {
            self.hit("device").await?;
            Ok(true)
        }
        async fn ensure_certificate(&mut self) -> Result<CertInfo, String> {
            self.hit("cert").await?;
            Ok(CertInfo { serial: Some("01".into()), reused: false })
        }
        async fn ensure_app_ids(&mut self) -> Result<AppIds, String> {
            self.hit("app_ids").await?;
            let mut created = 0;
            for id in self.ids.clone() {
                if self.known_app_ids.insert(id) {
                    created += 1;
                }
            }
            self.created_total += created;
            Ok(AppIds { bundle_ids: self.ids.clone(), created })
        }
        async fn fetch_profiles(&mut self) -> Result<ProfileInfo, String> {
            self.hit("profiles").await?;
            Ok(ProfileInfo { count: self.ids.len(), expires: chrono::DateTime::parse_from_rfc3339("2026-11-20T12:00:00Z").unwrap().with_timezone(&Utc) })
        }
        async fn sign(&mut self) -> Result<(), String> {
            self.hit("sign").await
        }
        async fn upload(&mut self, _d: &DeviceRef, on_bytes: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
            self.hit("upload").await?;
            for i in 1..=4u64 {
                on_bytes(i * 3_000_000, 12_000_000);
            }
            Ok(())
        }
        async fn install(&mut self, _d: &DeviceRef, on_percent: &mut dyn FnMut(u8)) -> Result<(), String> {
            self.hit("install").await?;
            for p in [0u8, 20, 20, 60, 100] {
                on_percent(p);
            }
            Ok(())
        }
        async fn uninstall(&mut self, _d: &DeviceRef, _id: &str) -> Result<(), String> {
            self.hit("uninstall").await
        }
        async fn reveal_developer_mode(&mut self, _d: &DeviceRef) -> Result<(), String> {
            self.hit("reveal").await
        }
        fn cleanup(&mut self) {
            self.cleaned = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::Mock;
    use super::*;
    use crate::progress::{collect, Event, Op, Progress};
    use std::sync::{Arc, Mutex};

    const IDS: [&str; 2] = ["com.epiccodewizard.clipbridge.dev", "com.epiccodewizard.clipbridge.dev.share"];

    fn tokens() -> SessionTokens {
        SessionTokens {
            apple_id: "a@b.c".into(),
            adsid: "x".into(),
            xcode_gs_token: "y".into(),
            team_id: "ABCDE12345".into(),
            team_name: "Personal Team".into(),
            first_name: "Sam".into(),
        }
    }

    fn req(refresh: bool) -> PushRequest {
        PushRequest {
            account: "a@b.c".into(),
            device: DeviceRef { udid: "00008110-0012".into(), device_id: 3, name: "Sam's iPhone".into() },
            ipa: PathBuf::from("Tetherly.ipa"),
            bundle_id_mode: BundleIdMode::Plain,
            refresh,
        }
    }

    struct Env {
        rep: Reporter,
        events: Arc<Mutex<Vec<Progress>>>,
        dir: PathBuf,
    }

    fn env(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("sideload-pipeline-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (sink, events) = collect();
        let rep = Reporter::new(Op::Install, sink, Arc::new(crate::log::Logger::at(dir.join("sideload.log"), 1 << 20)));
        Env { rep, events, dir }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-13T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    async fn push(m: &mut Mock, e: &Env, refresh: bool) -> InstallReport {
        run_push(m, &req(refresh), &tokens(), &e.rep, &CancellationToken::new(), &e.dir.join("installs.json"), now()).await
    }

    fn steps(e: &Env) -> Vec<(StepId, StepStatus)> {
        e.events.lock().unwrap().iter().filter_map(|p| if let Event::Step { step, status, .. } = &p.event { Some((*step, *status)) } else { None }).collect()
    }

    #[tokio::test]
    async fn the_seven_steps_run_in_the_owners_order_and_the_app_is_recorded() {
        let e = env("order");
        let mut m = Mock::new(&IDS);
        let r = push(&mut m, &e, false).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        assert!(r.installed);
        assert_eq!(m.calls, ["package", "session", "device_check", "device", "cert", "app_ids", "profiles", "sign", "upload", "install"]);
        assert!(m.cleaned);
        let ok: Vec<StepId> = steps(&e).into_iter().filter(|(_, s)| *s == StepStatus::Ok).map(|(i, _)| i).collect();
        assert_eq!(&ok[3..], &StepId::PUSH);
        assert_eq!(r.app_ids_used, 2);
        assert_eq!(r.app_ids_created, 2);
        assert_eq!(r.bundle_ids, IDS);
        assert_eq!(r.expires_at.as_deref(), Some("2026-11-20T12:00:00+00:00"));
        let rec = records::load(&e.dir.join("installs.json"));
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].bundle_id, IDS[0]);
        assert_eq!(rec[0].installed_at, now());
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn upload_reports_bytes_and_install_reports_percent_without_repeats() {
        let e = env("progress");
        let mut m = Mock::new(&IDS);
        push(&mut m, &e, false).await;
        let ev = e.events.lock().unwrap();
        let bytes: Vec<(u64, u64)> = ev.iter().filter_map(|p| if let Event::Upload { sent, total } = p.event { Some((sent, total)) } else { None }).collect();
        assert_eq!(bytes.last(), Some(&(12_000_000, 12_000_000)));
        assert!(bytes.windows(2).all(|w| w[0].0 < w[1].0));
        let pct: Vec<u8> = ev.iter().filter_map(|p| if let Event::Install { percent } = p.event { Some(percent) } else { None }).collect();
        assert_eq!(pct, vec![0, 20, 60, 100]);
        assert!(ev.iter().all(|p| !p.log_line.is_empty()));
        drop(ev);
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn a_refresh_creates_no_new_app_id_and_keeps_the_install_date() {
        let e = env("refresh");
        let mut m = Mock::new(&IDS);
        let first = push(&mut m, &e, false).await;
        assert_eq!(first.app_ids_created, 2);
        let later = DateTime::parse_from_rfc3339("2026-11-18T12:00:00Z").unwrap().with_timezone(&Utc);
        let r = run_push(&mut m, &req(true), &tokens(), &e.rep, &CancellationToken::new(), &e.dir.join("installs.json"), later).await;
        assert_eq!(r.outcome, Outcome::Ok);
        assert_eq!(r.app_ids_created, 0, "a second run must not spend App IDs");
        assert_eq!(m.created_total, 2);
        assert_eq!(r.message, "Refreshed");
        let rec = &records::load(&e.dir.join("installs.json"))[0];
        assert_eq!(rec.installed_at, now());
        assert_eq!(rec.refreshed_at, later);
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn each_failure_maps_to_its_outcome_and_stops_at_that_step() {
        let cases: [(&str, &str, Outcome); 9] = [
            ("device_check", "PasswordProtected", Outcome::PhoneLocked),
            ("device_check", "Device is not connected via USB", Outcome::NoCable),
            ("device_check", "Socket(Os { code: 10061, kind: ConnectionRefused })", Outcome::AppleServiceMissing),
            ("session", "Authentication SRP error -80046: x", Outcome::AnisetteRejected),
            ("session", "Developer API error 1100: Your session has expired. Please log in.", Outcome::NeedsSignIn),
            ("app_ids", "Developer API error 35 (HTTP None): Your maximum App ID limit has been reached.", Outcome::AppIdLimit),
            ("install", "installation proxy operation failed: This device has reached the maximum number of apps for free development profiles", Outcome::ThreeAppLimit),
            ("install", "installation proxy operation failed: 0xe8008018 (The identity used to sign the executable is no longer valid.)", Outcome::AccountBanned),
            ("app_ids", "An App ID with Identifier 'com.x' is not available. Please enter a different string.", Outcome::BundleIdUnavailable),
        ];
        for (i, (at, text, want)) in cases.iter().enumerate() {
            let e = env(&format!("fail{i}"));
            let mut m = Mock::new(&IDS);
            m.fail_at = Some((at, text.to_string()));
            let r = push(&mut m, &e, false).await;
            assert_eq!(r.outcome, *want, "{at}: {text}");
            assert!(!r.installed);
            assert!(m.cleaned);
            assert_eq!(*m.calls.last().unwrap(), *at, "nothing runs after the failing step");
            assert!(steps(&e).iter().any(|(_, s)| *s == StepStatus::Failed));
            assert_eq!(r.message, want.text());
            assert!(records::load(&e.dir.join("installs.json")).is_empty());
            std::fs::remove_dir_all(&e.dir).unwrap();
        }
    }

    #[tokio::test]
    async fn an_unknown_error_keeps_its_own_text() {
        let e = env("unknown");
        let mut m = Mock::new(&IDS);
        m.fail_at = Some(("sign", "bundle Foo.appex has no executable".into()));
        let r = push(&mut m, &e, false).await;
        assert_eq!(r.outcome, Outcome::Failed);
        assert_eq!(r.message, "bundle Foo.appex has no executable");
        assert_eq!(r.failed_step, Some(StepId::Sign));
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn developer_mode_off_still_installs_and_asks_for_the_switch() {
        let e = env("devmode");
        let mut m = Mock::new(&IDS);
        m.dev_mode = Some(false);
        let r = push(&mut m, &e, false).await;
        assert_eq!(r.outcome, Outcome::NeedsDeveloperMode);
        assert!(r.installed);
        assert!(m.calls.contains(&"reveal"));
        assert_eq!(records::load(&e.dir.join("installs.json")).len(), 1);
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn cancel_stops_a_hanging_step_and_cleans_up() {
        let e = env("cancel");
        let mut m = Mock::new(&IDS);
        m.hang_at = Some("cert");
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            c2.cancel();
        });
        let r = run_push(&mut m, &req(false), &tokens(), &e.rep, &cancel, &e.dir.join("installs.json"), now()).await;
        assert_eq!(r.outcome, Outcome::Cancelled);
        assert_eq!(r.failed_step, Some(StepId::Cert));
        assert!(m.cleaned);
        assert!(!m.calls.contains(&"app_ids"));
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[tokio::test]
    async fn a_token_cancelled_before_the_start_runs_nothing() {
        let e = env("precancel");
        let mut m = Mock::new(&IDS);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let r = run_push(&mut m, &req(false), &tokens(), &e.rep, &cancel, &e.dir.join("installs.json"), now()).await;
        assert_eq!(r.outcome, Outcome::Cancelled);
        assert!(m.calls.is_empty());
    }

    #[tokio::test]
    async fn uninstall_removes_the_record_and_maps_errors() {
        let e = env("uninstall");
        let mut m = Mock::new(&IDS);
        push(&mut m, &e, false).await;
        let d = req(false).device;
        let (o, msg) = run_uninstall(&mut m, &d, IDS[0], &e.rep, &CancellationToken::new(), &e.dir.join("installs.json")).await;
        assert_eq!(o, Outcome::Ok);
        assert!(msg.starts_with("Removed"));
        assert!(records::load(&e.dir.join("installs.json")).is_empty());
        m.fail_at = Some(("uninstall", "PasswordProtected".into()));
        let (o, _) = run_uninstall(&mut m, &d, IDS[0], &e.rep, &CancellationToken::new(), &e.dir.join("installs.json")).await;
        assert_eq!(o, Outcome::PhoneLocked);
        std::fs::remove_dir_all(&e.dir).unwrap();
    }

    #[test]
    fn app_ids_per_install_is_the_app_plus_each_extension() {
        let i = IpaInfo { app_dir: "T.app".into(), bundle_id: "a".into(), display_name: "T".into(), version: None, extension_ids: vec!["a.b".into(), "a.c".into()] };
        assert_eq!(i.app_id_count(), 3);
    }
}
