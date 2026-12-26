//! Setup steps that put the Tetherly iPhone app on a phone, with Impactor's libraries linked in
//! (`plume_core`, `plume_utils`, a patched `apple-codesign`, `idevice`; anisette v3 is our own client). No helper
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
//! | [`reset_sign_in_data`] | Deletes the device registrations and saved sessions |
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
    /// The signed-in Apple IDs, saved DPAPI encrypted (`store.rs`).
    pub store: Arc<SessionStore>,
    pub logger: Arc<log::Logger>,
    pub auth: Arc<dyn Authenticator>,
    /// The folder of tetherly.exe: the bundled IPA is in `ios\` below it.
    pub exe_dir: PathBuf,
    /// Developer builds: `resources\ios` of the source tree.
    pub dev_dir: Option<PathBuf>,
    /// Failed sign-ins of this run; too many refuse the next ones for a while.
    pub failures: Arc<account::FailureLimit>,
}

/// The real context.
pub fn system() -> Sideload {
    static CTX: std::sync::OnceLock<Sideload> = std::sync::OnceLock::new();
    CTX.get_or_init(|| {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_default();
        let dev_dir = if cfg!(debug_assertions) { Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("resources").join("ios")) } else { None };
        let paths = Paths::system();
        // the plaintext copies earlier builds kept of the Apple ID go, before anything else reads that folder
        #[cfg(windows)]
        store::purge_legacy(&paths, &store::delete_credential);
        #[cfg(not(windows))]
        store::purge_legacy(&paths, &|_| {});
        #[cfg(windows)]
        let store = SessionStore::system(&paths);
        #[cfg(not(windows))]
        let store = SessionStore::default();
        Sideload { paths, store: Arc::new(store), logger: Arc::new(log::Logger::system()), auth: Arc::new(auth::AppleAuth), exe_dir, dev_dir, failures: Default::default() }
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
    /// "call me" first). The password and the codes are used for this call only; the Apple ID and
    /// Apple's session are saved on this PC, DPAPI encrypted, until the Apple ID signs out or Apple
    /// ends the session. The Apple ID is kept out of the log.
    pub async fn account_sign_in(&self, apple_id: &str, password: &str, two_factor: TwoFactorFn, progress: ProgressFn, cancel: CancellationToken) -> SignInReport {
        let rep = self.reporter(Op::SignIn, progress);
        rep.add_secret(password);
        rep.add_secret(apple_id.trim());
        if let Some(wait) = self.failures.blocked(std::time::Instant::now()) {
            let m = Outcome::TooManyAttempts.text().to_string();
            rep.log(format!("sign-in refused: too many failed sign-ins, {} s left", wait.as_secs()));
            finish(&rep, Outcome::TooManyAttempts, &m);
            return SignInReport { outcome: Outcome::TooManyAttempts, message: m, account: None };
        }
        let cfg = self.prepare(&rep);
        rep.log(format!("sign-in: anisette {}, client info {}", cfg.anisette.servers.join(", "), cfg.anisette.client_info.as_deref().unwrap_or(anisette::DEFAULT_CLIENT_INFO)));
        rep.step(StepId::Session, StepStatus::Started, "signing in");
        let r = account::run_login(self.auth.clone(), apple_id.trim().to_string(), password.to_string(), two_factor, &rep, &cancel).await;
        match &r {
            Ok(_) => self.failures.record(std::time::Instant::now(), Outcome::Ok, ""),
            Err((o, m)) => self.failures.record(std::time::Instant::now(), *o, m),
        }
        let report = match r {
            Ok(tokens) => {
                let acct = self.store.save(&tokens);
                if let Some(e) = self.store.take_disk_error() {
                    rep.log(e);
                }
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

    /// Deletes what is saved of the Apple ID: the email and the session. The signing key stays: it
    /// is only valid with that Apple ID's team.
    pub fn account_sign_out(&self, apple_id: &str, progress: ProgressFn) -> OpReport {
        let rep = self.reporter(Op::SignOut, progress);
        rep.add_secret(apple_id.trim());
        let removed = self.store.remove(apple_id);
        if let Some(e) = self.store.take_disk_error() {
            rep.log(e);
        }
        let r = if removed {
            OpReport { outcome: Outcome::Ok, message: "Signed out".into() }
        } else {
            OpReport { outcome: Outcome::NeedsSignIn, message: "That Apple ID was not signed in".into() }
        };
        finish(&rep, r.outcome, &r.message);
        r
    }

    /// "Reset sign-in data": deletes every anisette device registration and the saved Apple ID
    /// sessions (the emails stay, for the form). The next sign-in registers a new device, and
    /// Apple will likely ask for a new code because it sees a new Mac.
    pub fn reset_sign_in_data(&self, progress: ProgressFn) -> OpReport {
        let rep = self.reporter(Op::SignOut, progress);
        let regs = anisette::reset_all(&self.paths);
        let mut sessions = 0;
        for a in self.store.list() {
            rep.add_secret(&a.apple_id);
            if self.store.drop_session(&a.apple_id) {
                sessions += 1;
            }
        }
        if let Some(e) = self.store.take_disk_error() {
            rep.log(e);
        }
        rep.log(format!("reset sign-in data: {regs} device registration(s), {sessions} session(s) removed"));
        let r = OpReport { outcome: Outcome::Ok, message: "Sign-in data reset. Sign in again".into() };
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
    ///
    /// The saved session is used as it is, after a renewal of the Xcode token when its expiry has
    /// passed. When Apple refuses it, the token is renewed once from the saved GrandSlam session and
    /// the push runs once more; when that is refused too, the session is deleted (the email stays
    /// for the sign-in form) and the answer is `NeedsSignIn`. At most one renewal per call.
    pub async fn push_with<B, M>(&self, op: Op, req: PushRequest, make: M, progress: ProgressFn, cancel: CancellationToken) -> InstallReport
    where
        B: Backend,
        M: Fn() -> B + Send + Sync + 'static,
    {
        let rep = self.reporter(op, progress);
        rep.add_secret(req.account.trim());
        let fail = |o: Outcome, m: String| InstallReport { outcome: o, message: m, installed: false, account: req.account.clone(), device_udid: req.device.udid.clone(), bundle_ids: vec![], app_ids_used: 0, app_ids_created: 0, expires_at: None, failed_step: None };
        let Some(mut tokens) = self.store.load(&req.account) else {
            let o = Outcome::NeedsSignIn;
            rep.finished(o, o.text());
            return fail(o, o.text().into());
        };
        let make = Arc::new(make);
        let mut renewed = false;
        if tokens.xcode_expired(Utc::now().timestamp_millis()) {
            rep.log("the saved Xcode token has run out; renewing it");
            renewed = true;
            match self.renew(&tokens, &rep).await {
                Ok(t) => tokens = t,
                Err((o, m)) => {
                    finish(&rep, o, &m);
                    return fail(o, m);
                }
            }
        }
        let mut report = self.run_push(&req, &tokens, make.clone(), &rep, &cancel).await;
        if report.outcome == Outcome::NeedsSignIn && !renewed && !cancel.is_cancelled() {
            rep.log("Apple refused the saved session; renewing it once");
            match self.renew(&tokens, &rep).await {
                Ok(t) => report = self.run_push(&req, &t, make, &rep, &cancel).await,
                Err((o, m)) => report = fail(o, m),
            }
        }
        if report.outcome == Outcome::NeedsSignIn {
            self.forget_session(&req.account, &rep);
        }
        finish(&rep, report.outcome, &report.message);
        report
    }

    async fn run_push<B, M>(&self, req: &PushRequest, tokens: &SessionTokens, make: Arc<M>, rep: &Reporter, cancel: &CancellationToken) -> InstallReport
    where
        B: Backend,
        M: Fn() -> B + Send + Sync + 'static,
    {
        let records = self.paths.installs();
        let (rep2, req2, tokens, cancel) = (rep.clone(), req.clone(), tokens.clone(), cancel.clone());
        let r = run::isolated(move || async move {
            let mut b = make();
            pipeline::run_push(&mut b, &req2, &tokens, &rep2, &cancel, &records, Utc::now()).await
        })
        .await;
        match r {
            Ok(r) => r,
            Err(e) => {
                let o = outcome::classify(&e);
                InstallReport { outcome: o, message: outcome::describe(o, &e), installed: false, account: req.account.clone(), device_udid: req.device.udid.clone(), bundle_ids: vec![], app_ids_used: 0, app_ids_created: 0, expires_at: None, failed_step: None }
            }
        }
    }

    /// A new Xcode token from the saved session, saved in place of the old one. A refusal is
    /// `NeedsSignIn` (the caller deletes the session); anything else keeps the session.
    async fn renew(&self, tokens: &SessionTokens, rep: &Reporter) -> Result<SessionTokens, (Outcome, String)> {
        let (auth, t) = (self.auth.clone(), tokens.clone());
        match run::blocking(move || auth.renew(&t)).await {
            Ok(t) => {
                self.store.update_session(&t);
                if let Some(e) = self.store.take_disk_error() {
                    rep.log(e);
                }
                rep.log("renewed the Xcode token from the saved session");
                Ok(t)
            }
            Err(e) => {
                let o = outcome::classify(&e);
                rep.log(format!("renewing the saved session failed: {e}"));
                Err((o, outcome::describe(o, &e)))
            }
        }
    }

    /// Apple no longer accepts the saved session: delete it, keep the email.
    fn forget_session(&self, account: &str, rep: &Reporter) {
        if self.store.drop_session(account) {
            rep.log("deleted the saved session Apple refused; the next install asks for the password");
        }
        if let Some(e) = self.store.take_disk_error() {
            rep.log(e);
        }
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
    /// stays). Run it from day 5 on, see [`refresh_due`]. `account` None: the Apple ID saved for the
    /// team that installed it (the record does not keep the Apple ID).
    pub async fn refresh_app(&self, account: Option<&str>, udid: &str, progress: ProgressFn, cancel: CancellationToken) -> InstallReport {
        let rec = records::load(&self.paths.installs()).into_iter().find(|r| r.udid == udid);
        let Some(rec) = rec else {
            let rep = self.reporter(Op::Refresh, progress);
            let o = Outcome::NotInstalled;
            return self.failed_report(account.unwrap_or(""), udid, o, o.text().into(), &rep);
        };
        let acct = match account {
            Some(a) => a.to_string(),
            None => self.store.for_team(&rec.team_id).unwrap_or(rec.account),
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
        self.push_with(op, req, move || backend::RealBackend::new(paths.clone()), progress, cancel).await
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

// the same calls on the real context, for the app

pub async fn account_sign_in(apple_id: &str, password: &str, two_factor: TwoFactorFn, progress: ProgressFn, cancel: CancellationToken) -> SignInReport {
    system().account_sign_in(apple_id, password, two_factor, progress, cancel).await
}
pub fn account_list() -> Vec<AccountSummary> {
    system().account_list()
}
pub fn account_sign_out(apple_id: &str, progress: ProgressFn) -> OpReport {
    system().account_sign_out(apple_id, progress)
}
pub fn reset_sign_in_data(progress: ProgressFn) -> OpReport {
    system().reset_sign_in_data(progress)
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
    use crate::keystore::test_crypto::{Clear, Xor};
    use crate::progress::{collect, CodeMethod};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ctx(name: &str, auth: MockAuth) -> (Sideload, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sideload-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (at(&dir, Arc::new(auth), Box::new(Xor)), dir)
    }

    /// A context on `dir` whose store saves to `account.dpapi` with `crypto` in place of DPAPI.
    /// Building it again on the same folder is a restart of tetherly.exe.
    fn at(dir: &std::path::Path, auth: Arc<MockAuth>, crypto: Box<dyn crate::keystore::Protect>) -> Sideload {
        let paths = Paths::under(dir);
        let store = SessionStore::persistent(paths.account(), crypto);
        // no network in tests: the mock auth never asks Apple
        Sideload { paths, store: Arc::new(store), logger: Arc::new(log::Logger::at(dir.join("sideload.log"), 1 << 20)), auth, exe_dir: dir.to_path_buf(), dev_dir: None, failures: Default::default() }
    }

    fn install_req(account: &str) -> PushRequest {
        PushRequest { account: account.into(), device: DeviceRef { udid: "u1".into(), device_id: 1, name: "iPhone".into() }, ipa: PathBuf::from("x.ipa"), bundle_id_mode: BundleIdMode::Plain, refresh: false }
    }

    const IDS: [&str; 2] = ["com.tetherly.dev", "com.tetherly.dev.share"];
    const EXPIRED: &str = "Developer API error 1100: Your session has expired. Please log in.";

    fn mock_auth(prompts: Vec<CodeRequest>) -> MockAuth {
        MockAuth::new(prompts)
    }

    fn device_prompt() -> CodeRequest {
        CodeRequest { method: CodeMethod::Device, phones: vec![Phone { id: 1, last_two: "42".into() }], retry: false }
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
        let (s, dir) = ctx("signin", mock_auth(vec![device_prompt(), CodeRequest { method: CodeMethod::Sms, phones: vec![], retry: false }]));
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
    async fn three_failed_sign_ins_refuse_the_fourth_without_asking_apple() {
        let mut a = mock_auth(vec![]);
        a.fail_with = Some("Authentication SRP error -20101: Your Apple ID or password is incorrect.".into());
        let calls = Arc::new(a);
        let dir = std::env::temp_dir().join(format!("sideload-lib-limit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = at(&dir, calls.clone(), Box::new(Xor));
        for _ in 0..account::MAX_FAILED_SIGN_INS {
            assert_eq!(s.account_sign_in("a@b.c", "wrong", answers(vec![]), progress::silent(), CancellationToken::new()).await.outcome, Outcome::BadPassword);
        }
        let (sink, events) = collect();
        let r = s.account_sign_in("a@b.c", "wrong", answers(vec![]), sink, CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::TooManyAttempts);
        assert!(!events.lock().unwrap().iter().any(|p| matches!(p.event, Event::Step { .. })), "the login never started");
        // a cancel or a network error does not count; a success clears the count
        let limit = account::FailureLimit::default();
        let t0 = std::time::Instant::now();
        limit.record(t0, Outcome::Cancelled, "Cancelled");
        limit.record(t0, Outcome::Failed, "error sending request");
        assert!(limit.blocked(t0).is_none());
        for _ in 0..3 {
            limit.record(t0, Outcome::Failed, "Authentication SRP error -20209: locked");
        }
        assert!(limit.blocked(t0).is_some());
        assert!(limit.blocked(t0 + account::FailureLimit::WINDOW).is_none(), "the window passes");
        limit.record(t0, Outcome::TwoFactorFailed, "");
        limit.record(t0, Outcome::Ok, "");
        assert!(limit.blocked(t0).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reset_sign_in_data_removes_registrations_and_sessions_but_keeps_the_email() {
        let (s, dir) = ctx("reset", mock_auth(vec![]));
        assert_eq!(s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await.outcome, Outcome::Ok);
        let reg = s.paths.anisette_state("https://mac-ani.jkcoxson.com");
        std::fs::create_dir_all(&reg).unwrap();
        std::fs::write(reg.join("registration.dpapi"), b"x").unwrap();
        let r = s.reset_sign_in_data(progress::silent());
        assert_eq!(r.outcome, Outcome::Ok);
        assert!(!anisette::has_registration(&reg));
        let l = s.account_list();
        assert_eq!(l.len(), 1);
        assert!(!l[0].has_session, "the session is gone, the email stays for the form");
        let _ = std::fs::remove_dir_all(dir);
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

    /// Every file the calls write: none of them holds the Apple ID, the tokens or the password in
    /// clear (the saved sign-in is encrypted; `Xor` stands in for DPAPI).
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
        assert!(s.store.for_team("ABCDE12345").unwrap().eq_ignore_ascii_case("sam@example.com"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_saved_sign_in_survives_a_restart_and_installs_without_the_password() {
        let (s, dir) = ctx("restart", mock_auth(vec![device_prompt()]));
        let r = s.account_sign_in("Sam@Example.com", "pw-secret-1", answers(vec![CodeAnswer::Code("123456".into())]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok);
        drop(s);
        let auth = Arc::new(mock_auth(vec![]));
        let s = at(&dir, auth.clone(), Box::new(Xor));
        let list = s.account_list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].apple_id, "sam@example.com");
        assert!(list[0].has_session);
        let r = s.push_with(Op::Install, install_req("sam@example.com"), || Mock::new(&IDS), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        assert_eq!(auth.renewals.load(Ordering::SeqCst), 0, "a good session is used as it is");
        // sign out deletes the email and the session from the disk too
        assert_eq!(s.account_sign_out("sam@example.com", progress::silent()).outcome, Outcome::Ok);
        assert!(!s.paths.account().exists());
        assert!(at(&dir, auth, Box::new(Xor)).account_list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refused_session_is_renewed_once_and_the_push_runs_again() {
        let (s, dir) = ctx("renew", mock_auth(vec![]));
        s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        let made = Arc::new(AtomicUsize::new(0));
        let m2 = made.clone();
        let make = move || {
            let mut m = Mock::new(&IDS);
            if m2.fetch_add(1, Ordering::SeqCst) == 0 {
                m.fail_at = Some(("session", EXPIRED.to_string()));
            }
            m
        };
        let r = s.push_with(Op::Install, install_req("a@b.c"), make, progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(s.store.load("a@b.c").unwrap().xcode_gs_token, "token-2", "the renewed token is saved");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_expired_session_falls_back_to_sign_in_with_the_email_kept_and_never_loops() {
        let mut a = mock_auth(vec![]);
        a.renew_fail = Some("Authentication SRP error -22406: Unauthorized (the saved session has expired)".into());
        let auth = Arc::new(a);
        let dir = std::env::temp_dir().join(format!("sideload-lib-expired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = at(&dir, auth.clone(), Box::new(Xor));
        s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        let made = Arc::new(AtomicUsize::new(0));
        let m2 = made.clone();
        let make = move || {
            m2.fetch_add(1, Ordering::SeqCst);
            let mut m = Mock::new(&IDS);
            m.fail_at = Some(("session", EXPIRED.to_string()));
            m
        };
        let r = s.push_with(Op::Install, install_req("a@b.c"), make.clone(), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::NeedsSignIn);
        assert_eq!(auth.renewals.load(Ordering::SeqCst), 1);
        assert_eq!(made.load(Ordering::SeqCst), 1, "no second push after a refused renewal");
        // the session is gone, on disk too; the email stays for the form
        let after = at(&dir, auth.clone(), Box::new(Xor));
        let list = after.account_list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].apple_id, "a@b.c");
        assert!(!list[0].has_session);
        // the next install asks for the sign-in straight away: no renewal, no push
        let r = after.push_with(Op::Install, install_req("a@b.c"), make, progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::NeedsSignIn);
        assert_eq!(auth.renewals.load(Ordering::SeqCst), 1);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        // signing in again brings the session back
        after.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        assert!(after.account_list()[0].has_session);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_token_past_its_expiry_is_renewed_first_and_a_network_error_keeps_the_session() {
        let (s, dir) = ctx("pastexpiry", mock_auth(vec![]));
        s.account_sign_in("a@b.c", "pw-secret-1", answers(vec![]), progress::silent(), CancellationToken::new()).await;
        let mut t = s.store.load("a@b.c").unwrap();
        t.xcode_expires_ms = 1_000;
        s.store.update_session(&t);
        let r = s.push_with(Op::Install, install_req("a@b.c"), || Mock::new(&IDS), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok, "{r:?}");
        assert_eq!(s.store.load("a@b.c").unwrap().xcode_gs_token, "token-2");

        let mut a = mock_auth(vec![]);
        a.renew_fail = Some("HTTP request error 503 attempting to connect to https://gsa.apple.com/grandslam/GsService2".into());
        let auth = Arc::new(a);
        let s = at(&dir, auth.clone(), Box::new(Xor));
        s.store.update_session(&t);
        let r = s.push_with(Op::Install, install_req("a@b.c"), || Mock::new(&IDS), progress::silent(), CancellationToken::new()).await;
        assert_ne!(r.outcome, Outcome::NeedsSignIn);
        assert!(s.store.load("a@b.c").is_some(), "a network error is not a refused session");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every file the calls write, read as bytes before any encryption: the email and the session
    /// are there, the password and the code never are.
    #[tokio::test]
    async fn no_stored_file_holds_the_password_or_the_code() {
        let dir = std::env::temp_dir().join(format!("sideload-lib-nopw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = at(&dir, Arc::new(mock_auth(vec![device_prompt()])), Box::new(Clear));
        let r = s.account_sign_in("sam@example.com", "hunter2-password", answers(vec![CodeAnswer::Code("123456".into())]), progress::silent(), CancellationToken::new()).await;
        assert_eq!(r.outcome, Outcome::Ok);
        assert_eq!(s.push_with(Op::Install, install_req("sam@example.com"), || Mock::new(&IDS), progress::silent(), CancellationToken::new()).await.outcome, Outcome::Ok);
        let saved = std::fs::read(s.paths.account()).unwrap();
        assert!(String::from_utf8_lossy(&saved).contains("sam@example.com"), "the clear stand-in shows what DPAPI encrypts");
        let mut files = vec![dir.clone()];
        while let Some(p) = files.pop() {
            if p.is_dir() {
                files.extend(std::fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            let bytes = std::fs::read(&p).unwrap();
            for leak in [&b"hunter2-password"[..], b"123456"] {
                assert!(!bytes.windows(leak.len()).any(|w| w == leak), "{} is in {}", String::from_utf8_lossy(leak), p.display());
            }
        }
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
