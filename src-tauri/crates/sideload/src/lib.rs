//! Setup steps that put the Tetherly iPhone app on a phone, with Impactor's libraries linked in
//! (`plume_core`, `plume_utils`, `omnisette`, a patched `apple-codesign`, `idevice`). No helper
//! exe, no command line tool: everything runs inside tetherly.exe.
//!
//! Every call is async and cancellable (a `CancellationToken`), takes a progress sink that gets
//! [`Progress`] events (the same pattern as `linkprobe`: serde, tagged by `kind`, with the log line
//! of each event in `log_line`) and writes `%LOCALAPPDATA%\Tetherly\logs\sideload.log`.
//!
//! | Call | Does |
//! |---|---|
//! | [`account_sign_in`], [`account_list`], [`account_sign_out`] | Apple ID session, 2FA by code, SMS or voice |
//! | [`anisette_check`] | Fetches anisette from the configured servers |
//! | [`devices_list`], [`developer_mode_status`] | Phones on the cable, trust, lock, Developer Mode |
//! | [`install_app`] | Register, certificate, App IDs, profiles, sign, upload, install |
//! | [`refresh_status`], [`refresh_due`], [`refresh_app`] | The 7 day expiry |
//! | [`uninstall_app`] | Removes the app |

pub mod account;
pub mod anisette;
pub mod auth;
pub mod backend;
pub mod bundleid;
pub mod config;
pub mod devices;
pub mod ipa;
pub mod keystore;
pub mod log;
pub mod outcome;
pub mod pipeline;
pub mod progress;
pub mod records;
pub mod redact;
pub mod run;
pub mod store;
pub mod tool;

pub use account::{AskFn, Authenticator, CodeAnswer, CodeRequest, SignInReport, TwoFactorFn};
pub use bundleid::BundleIdMode;
pub use config::{Paths, SideloadConfig};
pub use devices::{DeveloperModeReport, DeviceInfo, DevicesReport, PhoneState};
pub use outcome::Outcome;
pub use pipeline::{DeviceRef, InstallReport};
pub use progress::{Event, Op, Phone, Progress, ProgressFn, StepId, StepStatus};
pub use records::{InstallRecord, RefreshState, RefreshStatus};
pub use store::{AccountSummary, SessionStore, SessionTokens};
pub use tokio_util::sync::CancellationToken;

use chrono::Utc;
use pipeline::{Backend, PushRequest};
use progress::Reporter;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// A small result for calls with nothing else to return.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpReport {
    pub outcome: Outcome,
    pub message: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallOptions {
    /// Overrides `bundle_id_mode` of sideload.json for this call.
    pub bundle_id_mode: Option<BundleIdMode>,
}

/// Everything a call needs. [`system`] is the real one; tests build their own.
#[derive(Clone)]
pub struct Sideload {
    pub paths: Paths,
    /// The signed-in Apple IDs, in memory only.
    pub store: Arc<SessionStore>,
    pub logger: Arc<log::Logger>,
    pub auth: Arc<dyn Authenticator>,
    /// The folder of tetherly.exe: the bundled IPA is in `ios\` below it.
    pub exe_dir: PathBuf,
    /// Developer builds: `resources\ios` of the source tree.
    pub dev_dir: Option<PathBuf>,
}

/// The real context.
pub fn system() -> Sideload {
    static CTX: std::sync::OnceLock<Sideload> = std::sync::OnceLock::new();
    CTX.get_or_init(|| {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_default();
        let dev_dir = if cfg!(debug_assertions) { Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("resources").join("ios")) } else { None };
        let paths = Paths::system();
        // what earlier builds kept of the Apple ID goes, before anything else reads that folder
        #[cfg(windows)]
        store::purge_legacy(&paths, &store::delete_credential);
        #[cfg(not(windows))]
        store::purge_legacy(&paths, &|_| {});
        Sideload { paths, store: Arc::new(SessionStore::default()), logger: Arc::new(log::Logger::system()), auth: Arc::new(auth::AppleAuth), exe_dir, dev_dir }
    })
    .clone()
}

fn finish(rep: &Reporter, outcome: Outcome, message: &str) {
    rep.finished(outcome, message);
}

impl Sideload {
    fn reporter(&self, op: Op, sink: ProgressFn) -> Reporter {
        Reporter::new(op, sink, self.logger.clone())
    }

    /// Reads sideload.json (writing the defaults the first time), puts the anisette source and the
    /// header overrides in place for plume_core.
    pub fn prepare(&self, rep: &Reporter) -> SideloadConfig {
        SideloadConfig::write_default_if_missing(&self.paths.config);
        let (cfg, warn) = SideloadConfig::load(&self.paths.config);
        if let Some(w) = warn {
            rep.log(format!("{w}; using the defaults"));
        }
        let r = rep.clone();
        anisette::install(&cfg.anisette, &self.paths, Arc::new(move |l| r.log(l)));
        cfg
    }

    /// Signs in with an Apple ID. `two_factor` is asked for the code (and may answer "send an SMS" or
    /// "call me" first). The password is used for this call only; the session tokens stay in memory
    /// until tetherly.exe exits or the Apple ID signs out. The Apple ID is kept out of the log.
    pub async fn account_sign_in(&self, apple_id: &str, password: &str, two_factor: TwoFactorFn, progress: ProgressFn, cancel: CancellationToken) -> SignInReport {
        let rep = self.reporter(Op::SignIn, progress);
        rep.add_secret(password);
        rep.add_secret(apple_id.trim());
        let _cfg = self.prepare(&rep);
        rep.step(StepId::Session, StepStatus::Started, "signing in");
        let r = account::run_login(self.auth.clone(), apple_id.trim().to_string(), password.to_string(), two_factor, &rep, &cancel).await;
        let report = match r {
            Ok(tokens) => {
                let acct = self.store.save(&tokens);
                rep.step(StepId::Session, StepStatus::Ok, format!("team {}", tokens.team_id));
                SignInReport { outcome: Outcome::Ok, message: "Signed in".into(), account: Some(acct) }
            }
            Err((o, m)) => {
                rep.step(StepId::Session, StepStatus::Failed, &m);
                SignInReport { outcome: o, message: m, account: None }
            }
        };
        finish(&rep, report.outcome, &report.message);
        report
    }

    pub fn account_list(&self) -> Vec<AccountSummary> {
        self.store.list()
    }

    /// Forgets the session. The signing key stays: it is only valid with that Apple ID's team.
    pub fn account_sign_out(&self, apple_id: &str, progress: ProgressFn) -> OpReport {
        let rep = self.reporter(Op::SignOut, progress);
        rep.add_secret(apple_id.trim());
        let r = if self.store.remove(apple_id) {
            OpReport { outcome: Outcome::Ok, message: "Signed out".into() }
        } else {
            OpReport { outcome: Outcome::NeedsSignIn, message: "That Apple ID was not signed in".into() }
        };
        finish(&rep, r.outcome, &r.message);
        r
    }

    /// Fetches anisette once, to see whether any configured server answers.
    pub async fn anisette_check(&self, progress: ProgressFn) -> OpReport {
        let rep = self.reporter(Op::SignIn, progress);
        let cfg = self.prepare(&rep);
        let src = anisette::ConfiguredSource { cfg: cfg.anisette, paths: self.paths.clone(), log: Arc::new({
            let r = rep.clone();
            move |l| r.log(l)
        }) };
        let r = match run::isolated(move || async move { src.headers().await }).await.and_then(|r| r) {
            Ok(h) => OpReport { outcome: Outcome::Ok, message: format!("Anisette works ({} headers)", h.len()) },
            Err(e) => OpReport { outcome: Outcome::AnisetteRejected, message: format!("{} ({e})", Outcome::AnisetteRejected.text()) },
        };
        finish(&rep, r.outcome, &r.message);
        r
    }

    pub async fn devices_list(&self, progress: ProgressFn) -> DevicesReport {
        let rep = self.reporter(Op::Devices, progress);
        let r = devices::list().await;
        rep.log(format!("{} phone(s) on the cable", r.devices.len()));
        finish(&rep, r.outcome, &r.message);
        r
    }

    pub async fn developer_mode_status(&self, udid: &str) -> DeveloperModeReport {
        devices::developer_mode(udid).await
    }

    /// The steps of the push with any backend (the real one, or a mock in the tests).
    pub async fn push_with<B, M>(&self, op: Op, req: PushRequest, make: M, progress: ProgressFn, cancel: CancellationToken) -> InstallReport
    where
        B: Backend,
        M: FnOnce() -> B + Send + 'static,
    {
        let rep = self.reporter(op, progress);
        rep.add_secret(req.account.trim());
        let Some(tokens) = self.store.load(&req.account) else {
            let o = Outcome::NeedsSignIn;
            rep.finished(o, o.text());
            return InstallReport { outcome: o, message: o.text().into(), installed: false, account: req.account, device_udid: req.device.udid, bundle_ids: vec![], app_ids_used: 0, app_ids_created: 0, expires_at: None, failed_step: None };
        };
        let records = self.paths.installs();
        let (rep2, req2) = (rep.clone(), req.clone());
        let r = run::isolated(move || async move {
            let mut b = make();
            pipeline::run_push(&mut b, &req2, &tokens, &rep2, &cancel, &records, Utc::now()).await
        })
        .await;
        let report = match r {
            Ok(r) => r,
            Err(e) => {
                let o = outcome::classify(&e);
                InstallReport { outcome: o, message: outcome::describe(o, &e), installed: false, account: req.account, device_udid: req.device.udid, bundle_ids: vec![], app_ids_used: 0, app_ids_created: 0, expires_at: None, failed_step: None }
            }
        };
        finish(&rep, report.outcome, &report.message);
        report
    }

    async fn resolve_device(&self, udid: &str) -> Result<DeviceRef, (Outcome, String)> {
        let l = devices::list().await;
        if l.outcome != Outcome::Ok {
            return Err((l.outcome, l.message));
        }
        let d = l.devices.iter().find(|d| d.udid == udid).ok_or((Outcome::NoCable, Outcome::NoCable.text().to_string()))?;
        if d.outcome != Outcome::Ok {
            return Err((d.outcome, d.outcome.text().to_string()));
        }
        Ok(DeviceRef { udid: d.udid.clone(), device_id: d.device_id, name: d.name.clone() })
    }

    fn failed_report(&self, account: &str, udid: &str, o: Outcome, m: String, rep: &Reporter) -> InstallReport {
        rep.finished(o, &m);
        InstallReport { outcome: o, message: m, installed: false, account: account.into(), device_udid: udid.into(), bundle_ids: vec![], app_ids_used: 0, app_ids_created: 0, expires_at: None, failed_step: None }
    }

    /// Installs the app: register the phone, certificate, App IDs, profiles, sign, upload, install.
    /// `ipa` None: the bundled `ios\Tetherly.ipa`.
    pub async fn install_app(&self, account: &str, udid: &str, ipa: Option<PathBuf>, options: InstallOptions, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
        self.push(Op::Install, account, udid, ipa, options, false, progress, cancel).await
    }

    /// Signs the app again with fresh profiles and installs it over the old one (the app's data
    /// stays). Run it from day 5 on, see [`refresh_due`]. `account` None: the Apple ID signed in for
    /// the team that installed it (the record does not keep the Apple ID across restarts).
    pub async fn refresh_app(&self, account: Option<&str>, udid: &str, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
        let rec = records::load(&self.paths.installs()).into_iter().find(|r| r.udid == udid);
        let Some(rec) = rec else {
            let rep = self.reporter(Op::Refresh, progress);
            let o = Outcome::NotInstalled;
            return self.failed_report(account.unwrap_or(""), udid, o, o.text().into(), &rep);
        };
        let acct = match account {
            Some(a) => a.to_string(),
            None => self.store.for_team(&rec.team_id).map(|t| t.apple_id).unwrap_or(rec.account),
        };
        self.push(Op::Refresh, &acct, udid, None, InstallOptions::default(), true, progress, cancel).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn push(&self, op: Op, account: &str, udid: &str, ipa: Option<PathBuf>, options: InstallOptions, refresh: bool, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
        let rep = self.reporter(op, progress.clone());
        let cfg = self.prepare(&rep);
        let ipa_path = match ipa::locate(ipa.as_deref(), &cfg, &self.exe_dir, self.dev_dir.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                rep.log(e);
                return self.failed_report(account, udid, Outcome::NoIpa, Outcome::NoIpa.text().into(), &rep);
            }
        };
        let device = match self.resolve_device(udid).await {
            Ok(d) => d,
            Err((o, m)) => return self.failed_report(account, udid, o, m, &rep),
        };
        let req = PushRequest { account: account.into(), device, ipa: ipa_path, bundle_id_mode: options.bundle_id_mode.unwrap_or(cfg.bundle_id_mode), refresh };
        let paths = self.paths.clone();
        self.push_with(op, req, move || backend::RealBackend::new(paths), progress, cancel).await
    }

    /// Install records with their expiry, for one phone or all. No network, no phone.
    pub fn refresh_status(&self, udid: Option<&str>) -> Vec<RefreshStatus> {
        let (cfg, _) = SideloadConfig::load(&self.paths.config);
        records::statuses(&records::load(&self.paths.installs()), udid, Utc::now(), &cfg.refresh)
    }

    /// The installs to refresh now (day 5 of 7 or later), soonest expiry first. Call it when the
    /// app starts and whenever a phone is plugged in; run [`refresh_app`] for each entry whose phone
    /// is on the cable. No network, no phone.
    pub fn refresh_due(&self) -> Vec<RefreshStatus> {
        let (cfg, _) = SideloadConfig::load(&self.paths.config);
        records::due(&records::load(&self.paths.installs()), Utc::now(), &cfg.refresh)
    }

    pub async fn uninstall_app(&self, udid: &str, progress: ProgressFn, cancel: CancellationToken) -> OpReport {
        let rep = self.reporter(Op::Uninstall, progress);
        let cfg = self.prepare(&rep);
        let bundle_id = match records::load(&self.paths.installs()).into_iter().find(|r| r.udid == udid) {
            Some(r) => r.bundle_id,
            None => match ipa::locate(None, &cfg, &self.exe_dir, self.dev_dir.as_deref()).and_then(|p| ipa::read_info(&p)) {
                Ok(i) => i.bundle_id,
                Err(_) => {
                    let o = Outcome::NotInstalled;
                    finish(&rep, o, o.text());
                    return OpReport { outcome: o, message: o.text().into() };
                }
            },
        };
        let device = match self.resolve_device(udid).await {
            Ok(d) => d,
            Err((o, m)) => {
                finish(&rep, o, &m);
                return OpReport { outcome: o, message: m };
            }
        };
        let (records_path, rep2) = (self.paths.installs(), rep.clone());
        let r = run::isolated(move || async move {
            let mut b = backend::RealBackend::default();
            pipeline::run_uninstall(&mut b, &device, &bundle_id, &rep2, &cancel, &records_path).await
        })
        .await;
        let (o, m) = r.unwrap_or_else(|e| {
            let o = outcome::classify(&e);
            (o, outcome::describe(o, &e))
        });
        finish(&rep, o, &m);
        OpReport { outcome: o, message: m }
    }
}

// the same calls on the real context, for the Tauri commands

pub async fn account_sign_in(apple_id: &str, password: &str, two_factor: TwoFactorFn, progress: ProgressFn, cancel: CancellationToken) -> SignInReport {
    system().account_sign_in(apple_id, password, two_factor, progress, cancel).await
}
pub fn account_list() -> Vec<AccountSummary> {
    system().account_list()
}
pub fn account_sign_out(apple_id: &str, progress: ProgressFn) -> OpReport {
    system().account_sign_out(apple_id, progress)
}
pub async fn anisette_check(progress: ProgressFn) -> OpReport {
    system().anisette_check(progress).await
}
pub async fn devices_list(progress: ProgressFn) -> DevicesReport {
    system().devices_list(progress).await
}
pub async fn developer_mode_status(udid: &str) -> DeveloperModeReport {
    system().developer_mode_status(udid).await
}
pub async fn install_app(account: &str, udid: &str, ipa: Option<PathBuf>, options: InstallOptions, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
    system().install_app(account, udid, ipa, options, progress, cancel).await
}
pub async fn refresh_app(account: Option<&str>, udid: &str, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
    system().refresh_app(account, udid, progress, cancel).await
}
pub fn refresh_status(udid: Option<&str>) -> Vec<RefreshStatus> {
    system().refresh_status(udid)
}
pub fn refresh_due() -> Vec<RefreshStatus> {
    system().refresh_due()
}
pub async fn uninstall_app(udid: &str, progress: ProgressFn, cancel: CancellationToken) -> OpReport {
    system().uninstall_app(udid, progress, cancel).await
}

#[cfg(test)]
mod tests {
    use super::account::mock::MockAuth;
    use super::pipeline::mock::Mock;
    use super::*;
    use crate::progress::{collect, CodeMethod};

    fn ctx(name: &str, auth: MockAuth) -> (Sideload, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sideload-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths::under(&dir);
        // no network in tests: an empty server list with local on would still try; the mock auth never asks
        (
            Sideload { paths, store: Arc::new(SessionStore::default()), logger: Arc::new(log::Logger::at(dir.join("sideload.log"), 1 << 20)), auth: Arc::new(auth), exe_dir: dir.clone(), dev_dir: None },
            dir,
        )
    }

    fn mock_auth(prompts: Vec<CodeRequest>) -> MockAuth {
        MockAuth { prompts, good_code: "123456", fail_with: None, saw_answers: Default::default() }
    }

    fn device_prompt() -> CodeRequest {
        CodeRequest { method: CodeMethod::Device, phones: vec![Phone { id: 1, last_two: "42".into() }] }
    }

    fn answers(list: Vec<CodeAnswer>) -> TwoFactorFn {
        let q = Arc::new(std::sync::Mutex::new(list.into_iter().collect::<std::collections::VecDeque<_>>()));
        Arc::new(move |_| {
            let a = q.lock().unwrap().pop_front().unwrap_or(CodeAnswer::Cancel);
            Box::pin(async move { a })
        })
    }

    #[tokio::test]
    async fn sign_in_with_sms_then_code_stores_tokens_not_the_password() {
        let (s, dir) = ctx("signin", mock_auth(vec![device_prompt(), CodeRequest { method: CodeMethod::Sms, phones: vec![] }]));
        let (sink, events) = collect();
        let r = s.account_sign_in("Sam@Example.com", "hunter2-password", answers(vec![CodeAnswer::SendSms(1), CodeAnswer::Code("123456".into())]), sink, CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        assert_eq!(r.account.as_ref().unwrap().apple_id, "sam@example.com");
        let listed = s.account_list();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].has_session);
        let ev = events.lock().unwrap();
        assert_eq!(ev.iter().filter(|p| matches!(p.event, Event::TwoFactor { .. })).count(), 2);
        let all = serde_json::to_string(&*ev).unwrap() + &std::fs::read_to_string(dir.join("sideload.log")).unwrap();
        assert!(!all.contains("hunter2-password") && !all.contains("123456"), "secret leaked");
        assert!(!all.to_lowercase().contains("sam@example.com"), "the Apple ID reached the log or the events");
        assert!(matches!(ev.last().unwrap().event, Event::Finished { outcome: Outcome::Ok, .. }));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_wrong_code_is_two_factor_failed_and_nothing_is_stored() {
        let (s, dir) = ctx("badcode", mock_auth(vec![device_prompt()]));
        let r = s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![CodeAnswer::Code("000000".into())]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::TwoFactorFailed);
        assert!(s.account_list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn dismissing_the_prompt_is_a_two_factor_failure_and_apple_errors_keep_their_outcome() {
        let (s, dir) = ctx("dismiss", mock_auth(vec![device_prompt()]));
        let r = s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![CodeAnswer::Cancel]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::TwoFactorFailed);
        let mut a = mock_auth(vec![]);
        a.fail_with = Some("Authentication SRP error -20101: Your Apple ID or password is incorrect.".into());
        let (s2, dir2) = ctx("badpw", a);
        assert_eq!(s2.account_sign_in("a@b.c", "x", answers(vec![]), progress::silent(), CancellationToken::new()).await.outcome, Outcome::BadPassword);
        let mut a = mock_auth(vec![]);
        a.fail_with = Some("Anisette source error: all 3 anisette sources failed".into());
        let (s3, dir3) = ctx("anis", a);
        assert_eq!(s3.account_sign_in("a@b.c", "x", answers(vec![]), progress::silent(), CancellationToken::new()).await.outcome, Outcome::AnisetteRejected);
        for d in [dir, dir2, dir3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test]
    async fn cancelling_while_the_code_is_awaited_ends_the_sign_in() {
        let (s, dir) = ctx("cancel", mock_auth(vec![device_prompt()]));
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let never: TwoFactorFn = Arc::new(move |_| {
            let c = c2.clone();
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                c.cancel();
                std::future::pending::<CodeAnswer>().await
            })
        });
        let r = s.account_sign_in("a@b.c", "pw-secret-1", never, progress::silent(), cancel).await;
        assert_eq!(r.outcome, Outcome::Cancelled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sign_out_removes_the_session_and_install_without_one_needs_sign_in() {
        let (s, dir) = ctx("signout", mock_auth(vec![]));
        s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(s.account_list().len(), 1);
        assert_eq!(s.account_sign_out("A@B.C", progress::silent()).outcome, Outcome::Ok);
        assert!(s.account_list().is_empty());
        assert_eq!(s.account_sign_out("a@b.c", progress::silent()).outcome, Outcome::NeedsSignIn);
        let req = PushRequest { account: "a@b.c".into(), device: DeviceRef { udid: "u".into(), device_id: 1, name: "n".into() }, ipa: PathBuf::from("x.ipa"), bundle_id_mode: BundleIdMode::Plain, refresh: false };
        let r = s.push_with(Op::Install, req, || Mock::new(&["a"]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::NeedsSignIn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn install_then_status_and_due_follow_the_records() {
        let (s, dir) = ctx("flow", mock_auth(vec![]));
        s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        let req = PushRequest { account: "a@b.c".into(), device: DeviceRef { udid: "u1".into(), device_id: 1, name: "iPhone".into() }, ipa: PathBuf::from("x.ipa"), bundle_id_mode: BundleIdMode::Plain, refresh: false };
        let ids = ["com.tetherly.dev", "com.tetherly.dev.share"];
        let r = s.push_with(Op::Install, req, move || Mock::new(&ids), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        // the mock's profiles run out on 2026-11-20: read the records the day after the install
        let (cfg, _) = SideloadConfig::load(&s.paths.config);
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z").unwrap().with_timezone(&Utc);
        let recs = records::load(&s.paths.installs());
        let st = records::statuses(&recs, Some("u1"), at, &cfg.refresh);
        assert_eq!(st.len(), 1);
        assert_eq!(st[0].state, RefreshState::Ok);
        assert!(records::due(&recs, at, &cfg.refresh).is_empty());
        assert!(s.refresh_status(Some("other")).is_empty());
        let log = std::fs::read_to_string(dir.join("sideload.log")).unwrap();
        assert!(log.contains("[install] cert: started") && log.contains("finished: ok"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every file the calls write: none of them holds the Apple ID, the tokens or the password.
    #[tokio::test]
    async fn nothing_on_disk_holds_the_apple_id_or_its_session() {
        let (s, dir) = ctx("disk", mock_auth(vec![]));
        s.account_sign_in("Sam@Example.com", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        let req = PushRequest { account: "sam@example.com".into(), device: DeviceRef { udid: "u1".into(), device_id: 1, name: "iPhone".into() }, ipa: PathBuf::from("x.ipa"), bundle_id_mode: BundleIdMode::Plain, refresh: false };
        let ids = ["com.tetherly.dev", "com.tetherly.dev.share"];
        assert_eq!(s.push_with(Op::Install, req, move || Mock::new(&ids), progress::silent(), CancellationToken::new()).await.outcome, Outcome::Ok);
        let mut files = vec![dir.clone()];
        let mut seen = 0;
        while let Some(p) = files.pop() {
            if p.is_dir() {
                files.extend(std::fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            seen += 1;
            let text = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).to_lowercase();
            for leak in ["sam@example.com", "pw-secret-1", "token-1", "adsid-1"] {
                assert!(!text.contains(leak), "{leak} is in {}", p.display());
            }
        }
        assert!(seen >= 2, "the log and installs.json were written");
        // a refresh with no Apple ID named finds the session of the record's team
        assert!(s.store.for_team("ABCDE12345").unwrap().apple_id.eq_ignore_ascii_case("sam@example.com"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refresh_without_a_record_is_not_installed() {
        let (s, dir) = ctx("norec", mock_auth(vec![]));
        let r = s.refresh_app(None, "u1", progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::NotInstalled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_missing_ipa_is_reported_before_anything_else() {
        let (s, dir) = ctx("noipa", mock_auth(vec![]));
        let r = s.install_app("a@b.c", "u1", None, InstallOptions::default(), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::NoIpa);
        assert_eq!(r.message, Outcome::NoIpa.text());
        let _ = std::fs::remove_dir_all(dir);
    }
}
