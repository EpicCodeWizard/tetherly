//! The install step's state, kept pure so tests drive it. The screen is
//! `install.rs`; the calls are core's `sideloadcmds`. `reduce` returns whether anything changed,
//! so a poll that changes nothing redraws nothing.

use gpui_kit::SharedString;
use serde::Deserialize;

use crate::i18n::{t, tf};

/// `sideload::Outcome`; an outcome added later reads as `Other`.
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    NeedsSignIn,
    BadPassword,
    TwoFactorFailed,
    TooManyAttempts,
    AnisetteRejected,
    AccountBanned,
    NeedsDeveloperMode,
    AppIdLimit,
    ThreeAppLimit,
    BundleIdUnavailable,
    NoCable,
    PhoneLocked,
    AppleServiceMissing,
    NoIpa,
    NotInstalled,
    Cancelled,
    #[default]
    #[serde(other)]
    Failed,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Ready,
    Locked,
    NotTrusted,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: String,
    pub state: DeviceState,
    pub outcome: Outcome,
    pub developer_mode: Option<bool>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct DevicesReport {
    pub outcome: Outcome,
    pub message: String,
    pub devices: Vec<DeviceInfo>,
}

/// An Apple ID saved on this PC; no session: Apple ended it and only the email is left.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Account {
    pub apple_id: String,
    pub has_session: bool,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct SignInReport {
    pub outcome: Outcome,
    pub message: String,
    pub account: Option<Account>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct InstallReport {
    pub outcome: Outcome,
    pub message: String,
    pub installed: bool,
    pub failed_step: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Phone {
    pub id: u32,
    pub last_two: String,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodeMethod {
    #[default]
    Device,
    Sms,
    Voice,
}

/// `sideload://progress`, the kinds this screen reads.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgressKind {
    Step {
        #[serde(default)]
        step: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        status: String,
    },
    Upload {
        #[serde(default)]
        sent: f64,
        #[serde(default)]
        total: f64,
    },
    Install {
        #[serde(default)]
        percent: f64,
    },
    TwoFactor {
        #[serde(default)]
        method: CodeMethod,
        #[serde(default)]
        phones: Vec<Phone>,
        /// Apple refused the previous code and asks again
        #[serde(default)]
        retry: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Progress {
    #[serde(default)]
    pub op: String,
    #[serde(flatten)]
    pub kind: ProgressKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Cable,
    SignIn,
    Code,
    Ready,
    Installing,
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cable {
    /// the phone the install uses: on the cable and trusted
    pub device: Option<DeviceInfo>,
    pub text: SharedString,
    /// locked or not trusted: the Trust This Computer hint shows
    pub trust: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Code {
    pub method: CodeMethod,
    pub phones: Vec<Phone>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Flow {
    pub stage: Stage,
    pub cable: Cable,
    /// the Apple ID with a saved session
    pub account: Option<String>,
    /// the email for the sign-in form: a saved Apple ID whose session Apple ended
    pub prefill: String,
    pub signing_in: bool,
    pub code: Option<Code>,
    pub percent: u32,
    pub step_title: String,
    pub error: SharedString,
    /// installed, and iOS wants Developer Mode before it opens
    pub dev_mode: bool,
}

impl Default for Flow {
    fn default() -> Self {
        Flow {
            stage: Stage::Cable,
            cable: Cable { device: None, text: t("install.cable.looking"), trust: false },
            account: None,
            prefill: String::new(),
            signing_in: false,
            code: None,
            percent: 0,
            step_title: String::new(),
            error: SharedString::default(),
            dev_mode: false,
        }
    }
}

pub enum Action {
    Devices(DevicesReport),
    Accounts(Vec<Account>),
    SignInStart,
    Progress(Progress),
    SignInDone(SignInReport, String),
    InstallStart,
    InstallDone(InstallReport),
    UseOtherId,
    Error(SharedString),
}

pub fn cable_of(r: &DevicesReport) -> Cable {
    if r.outcome == Outcome::AppleServiceMissing {
        return Cable { device: None, text: t("install.cable.serviceMissing"), trust: false };
    }
    if r.outcome != Outcome::Ok || r.devices.is_empty() {
        return Cable { device: None, text: t("install.cable.plugIn"), trust: false };
    }
    let d = r.devices.iter().find(|x| x.outcome == Outcome::Ok).unwrap_or(&r.devices[0]);
    let name: SharedString = if d.name.is_empty() { t("install.cable.defaultName") } else { d.name.clone().into() };
    match d.state {
        DeviceState::Locked => Cable { device: None, text: tf("install.cable.unlock", &[("name", &name)]), trust: true },
        DeviceState::NotTrusted => Cable { device: None, text: tf("install.cable.unlockTrust", &[("name", &name)]), trust: true },
        _ => Cable { device: Some(d.clone()), text: tf("install.cable.connected", &[("name", &name)]), trust: false },
    }
}

/// Short, actionable text for how a call ended.
pub fn error_text(o: Outcome, message: &str, failed_step: Option<&str>) -> SharedString {
    match o {
        Outcome::BadPassword => t("install.error.badPassword"),
        Outcome::TwoFactorFailed => t("install.error.twoFactorFailed"),
        Outcome::TooManyAttempts => t("install.error.tooManyAttempts"),
        Outcome::AnisetteRejected => t("install.error.anisetteRejected"),
        Outcome::NeedsSignIn => t("install.error.needsSignIn"),
        Outcome::PhoneLocked => t("install.error.phoneLocked"),
        Outcome::NoCable => t("install.error.noCable"),
        Outcome::AppIdLimit => t("install.error.appIdLimit"),
        Outcome::ThreeAppLimit => t("install.error.threeAppLimit"),
        Outcome::AccountBanned => t("install.error.accountBanned"),
        Outcome::Cancelled => SharedString::default(),
        _ if failed_step == Some("sign") => tf("install.error.signingFailed", &[("message", &message)]),
        _ => message.to_string().into(),
    }
}

// how much of the bar each install step fills (upload and install take the time)
const WEIGHTS: [(&str, f64); 7] = [("device", 3.), ("cert", 4.), ("app_ids", 4.), ("profiles", 4.), ("sign", 15.), ("upload", 40.), ("install", 30.)];

fn before(step: &str) -> Option<f64> {
    let mut sum = 0.;
    for (id, w) in WEIGHTS {
        if id == step {
            return Some(sum);
        }
        sum += w;
    }
    None
}

fn weight(step: &str) -> f64 {
    WEIGHTS.iter().find(|(id, _)| *id == step).map(|(_, w)| *w).unwrap_or(0.)
}

/// The bar after one install event: it never goes back.
pub fn percent_after(p: u32, e: &ProgressKind) -> u32 {
    let mut next = p as f64;
    match e {
        ProgressKind::Step { step, status, .. } => {
            if let Some(b) = before(step) {
                next = b + if status == "started" { 0. } else { weight(step) };
            }
        }
        ProgressKind::Upload { sent, total } if *total > 0. => next = before("upload").unwrap_or(0.) + weight("upload") * sent / total,
        ProgressKind::Install { percent } => next = before("install").unwrap_or(0.) + weight("install") * percent / 100.,
        _ => {}
    }
    p.max(next.round().clamp(0., 100.) as u32)
}

impl Flow {
    /// One action; true when anything the screen shows changed.
    pub fn reduce(&mut self, a: Action) -> bool {
        let before_state = self.clone();
        match a {
            Action::Devices(report) => {
                let cable = cable_of(&report);
                if self.stage == Stage::Cable && cable.device.is_some() {
                    self.stage = if self.account.is_some() { Stage::Ready } else { Stage::SignIn };
                    self.cable = cable;
                    self.error = SharedString::default();
                } else if self.stage == Stage::Ready && cable.device.is_none() {
                    // the phone went away before the install started
                    self.cable = cable;
                    self.stage = Stage::Cable;
                } else if self.cable != cable {
                    self.cable = cable;
                }
            }
            Action::Accounts(list) => {
                if self.account.is_some() {
                    return false;
                }
                match list.iter().find(|x| x.has_session) {
                    Some(acct) => {
                        self.account = Some(acct.apple_id.clone());
                        if self.stage == Stage::SignIn {
                            self.stage = Stage::Ready;
                        }
                    }
                    None => {
                        if let Some(first) = list.first()
                            && self.prefill.is_empty()
                        {
                            self.prefill = first.apple_id.clone();
                        }
                    }
                }
            }
            Action::SignInStart => {
                self.signing_in = true;
                self.error = SharedString::default();
            }
            Action::Progress(e) => {
                if let ProgressKind::TwoFactor { method, phones, retry } = &e.kind
                    && e.op == "sign_in"
                {
                    self.stage = Stage::Code;
                    self.code = Some(Code { method: *method, phones: phones.clone() });
                    self.signing_in = false;
                    self.error = if *retry { t("install.error.codeWrong") } else { SharedString::default() };
                } else if self.stage == Stage::Installing && (e.op == "install" || e.op == "refresh") {
                    if let ProgressKind::Step { step, title, status } = &e.kind
                        && status == "started"
                        && before(step).is_some()
                    {
                        self.step_title = title.clone();
                    }
                    self.percent = percent_after(self.percent, &e.kind);
                }
            }
            Action::SignInDone(r, apple_id) => {
                self.signing_in = false;
                self.code = None;
                if r.outcome == Outcome::Ok {
                    self.account = Some(r.account.map(|a| a.apple_id).unwrap_or(apple_id));
                    self.error = SharedString::default();
                    self.stage = if self.cable.device.is_some() { Stage::Ready } else { Stage::Cable };
                } else {
                    self.stage = Stage::SignIn;
                    self.error = error_text(r.outcome, &r.message, None);
                }
            }
            Action::InstallStart => {
                self.stage = Stage::Installing;
                self.percent = 0;
                self.step_title.clear();
                self.error = SharedString::default();
            }
            Action::InstallDone(r) => {
                if r.installed || r.outcome == Outcome::Ok {
                    self.stage = Stage::Done;
                    self.percent = 100;
                    self.dev_mode = r.outcome == Outcome::NeedsDeveloperMode;
                    self.error = SharedString::default();
                } else {
                    let error = error_text(r.outcome, &r.message, r.failed_step.as_deref());
                    match r.outcome {
                        // Apple refused the saved session: core deleted it and kept the email
                        Outcome::NeedsSignIn => {
                            self.stage = Stage::SignIn;
                            self.error = if self.account.is_some() { t("install.error.sessionExpired") } else { error };
                            if let Some(a) = self.account.take() {
                                self.prefill = a;
                            }
                        }
                        Outcome::BadPassword => {
                            self.stage = Stage::SignIn;
                            if let Some(a) = self.account.take() {
                                self.prefill = a;
                            }
                            self.error = error;
                        }
                        Outcome::NoCable | Outcome::PhoneLocked => {
                            self.stage = Stage::Cable;
                            self.cable.device = None;
                            self.error = error;
                        }
                        _ => {
                            self.stage = if self.cable.device.is_some() { Stage::Ready } else { Stage::Cable };
                            self.error = error;
                        }
                    }
                }
            }
            // signs out too: the saved email and session are deleted
            Action::UseOtherId => {
                self.account = None;
                self.prefill.clear();
                if self.stage == Stage::Ready {
                    self.stage = Stage::SignIn;
                }
                self.error = SharedString::default();
            }
            Action::Error(text) => {
                self.signing_in = false;
                self.error = text;
            }
        }
        *self != before_state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(actions: Vec<Action>) -> Flow {
        let mut f = Flow::default();
        for a in actions {
            f.reduce(a);
        }
        f
    }

    fn phone(state: DeviceState) -> DevicesReport {
        DevicesReport {
            outcome: Outcome::Ok,
            message: String::new(),
            devices: vec![DeviceInfo {
                udid: "u1".into(),
                name: "Sam's iPhone".into(),
                state,
                outcome: if state == DeviceState::Ready { Outcome::Ok } else { Outcome::PhoneLocked },
                developer_mode: Some(true),
            }],
        }
    }

    fn none() -> DevicesReport {
        DevicesReport { outcome: Outcome::NoCable, ..Default::default() }
    }

    fn session(id: &str, has: bool) -> Action {
        Action::Accounts(vec![Account { apple_id: id.into(), has_session: has }])
    }

    fn ev(op: &str, kind: ProgressKind) -> Action {
        Action::Progress(Progress { op: op.into(), kind })
    }

    fn step(step: &str, title: &str, status: &str) -> ProgressKind {
        ProgressKind::Step { step: step.into(), title: title.into(), status: status.into() }
    }

    fn done(outcome: Outcome, installed: bool, failed: Option<&str>, message: &str) -> Action {
        Action::InstallDone(InstallReport { outcome, message: message.into(), installed, failed_step: failed.map(Into::into) })
    }

    #[test]
    fn cable_first_and_trust() {
        let mut s = run(vec![Action::Devices(none())]);
        assert_eq!(s.stage, Stage::Cable);
        s.reduce(Action::Devices(phone(DeviceState::NotTrusted)));
        assert_eq!(s.stage, Stage::Cable);
        assert!(s.cable.trust && s.cable.text.contains("Trust"));
        s.reduce(Action::Devices(phone(DeviceState::Ready)));
        assert_eq!(s.stage, Stage::SignIn);
        assert_eq!(s.cable.device.as_ref().map(|d| d.udid.as_str()), Some("u1"));
    }

    #[test]
    fn stored_session_and_other_id() {
        let mut s = run(vec![session("a@b.c", true), Action::Devices(phone(DeviceState::Ready))]);
        assert_eq!(s.stage, Stage::Ready);
        assert_eq!(s.account.as_deref(), Some("a@b.c"));
        s.reduce(Action::UseOtherId);
        assert_eq!(s.stage, Stage::SignIn);
        assert_eq!(s.account, None);
        assert_eq!(run(vec![session("x", false)]).account, None);
    }

    #[test]
    fn sign_in_with_code_and_failures() {
        let s = run(vec![
            Action::Devices(phone(DeviceState::Ready)),
            Action::SignInStart,
            ev("sign_in", ProgressKind::TwoFactor { method: CodeMethod::Device, phones: vec![Phone { id: 1, last_two: "42".into() }], retry: false }),
        ]);
        assert_eq!(s.stage, Stage::Code);
        assert_eq!(s.code.as_ref().unwrap().phones[0].last_two, "42");
        let mut ok = s.clone();
        ok.reduce(Action::SignInDone(
            SignInReport { outcome: Outcome::Ok, message: String::new(), account: Some(Account { apple_id: "a@b.c".into(), has_session: true }) },
            "A@b.c".into(),
        ));
        assert_eq!(ok.stage, Stage::Ready);
        assert_eq!(ok.account.as_deref(), Some("a@b.c"));
        assert_eq!(ok.code, None);
        let mut bad = s.clone();
        bad.reduce(Action::SignInDone(SignInReport { outcome: Outcome::TwoFactorFailed, ..Default::default() }, "a@b.c".into()));
        assert_eq!(bad.stage, Stage::SignIn);
        assert!(bad.error.contains("code"));
        let mut pw = s;
        pw.reduce(Action::SignInDone(SignInReport { outcome: Outcome::BadPassword, ..Default::default() }, "a@b.c".into()));
        assert!(pw.error.contains("password"));
    }

    #[test]
    fn bar_follows_and_never_goes_back() {
        let mut s = run(vec![session("a", true), Action::Devices(phone(DeviceState::Ready)), Action::InstallStart]);
        assert_eq!(s.stage, Stage::Installing);
        s.reduce(ev("install", step("sign", "Sign the app", "started")));
        assert_eq!(s.percent, 15);
        assert_eq!(s.step_title, "Sign the app");
        s.reduce(ev("install", ProgressKind::Upload { sent: 50., total: 100. }));
        assert_eq!(s.percent, 50);
        s.reduce(ev("install", step("device", "Register the iPhone", "ok")));
        assert_eq!(s.percent, 50);
        s.reduce(ev("install", ProgressKind::Install { percent: 100. }));
        assert_eq!(s.percent, 100);
        s.reduce(Action::Devices(none()));
        assert_eq!(s.stage, Stage::Installing);
        assert_eq!(percent_after(10, &ProgressKind::Other), 10);
    }

    #[test]
    fn install_ends() {
        let base = run(vec![session("a", true), Action::Devices(phone(DeviceState::Ready)), Action::InstallStart]);
        let after = |a: Action| {
            let mut s = base.clone();
            s.reduce(a);
            s
        };
        let d = after(done(Outcome::NeedsDeveloperMode, true, None, ""));
        assert_eq!(d.stage, Stage::Done);
        assert!(d.dev_mode);
        let limit = after(done(Outcome::AppIdLimit, false, Some("app_ids"), ""));
        assert_eq!(limit.stage, Stage::Ready);
        assert!(limit.error.contains("app IDs"));
        let sess = after(done(Outcome::NeedsSignIn, false, None, ""));
        assert_eq!(sess.stage, Stage::SignIn);
        assert_eq!(sess.account, None);
        assert_eq!(after(done(Outcome::PhoneLocked, false, None, "")).stage, Stage::Cable);
        assert_eq!(after(done(Outcome::Failed, false, Some("sign"), "bad entitlement")).error.as_ref(), "Signing failed: bad entitlement");
        assert_eq!(after(done(Outcome::Cancelled, false, None, "Cancelled")).error.as_ref(), "");
    }

    #[test]
    fn phone_leaving_and_service() {
        let s = run(vec![session("a", true), Action::Devices(phone(DeviceState::Ready)), Action::Devices(none())]);
        assert_eq!(s.stage, Stage::Cable);
        assert!(cable_of(&DevicesReport { outcome: Outcome::AppleServiceMissing, ..Default::default() }).text.contains("iPhone service"));
    }

    #[test]
    fn no_change_is_reported() {
        let mut s = run(vec![Action::Devices(phone(DeviceState::Ready))]);
        assert!(!s.reduce(Action::Devices(phone(DeviceState::Ready))));
        let mut w = run(vec![Action::Devices(none())]);
        assert!(!w.reduce(Action::Devices(none())));
        assert!(w.reduce(Action::Devices(phone(DeviceState::Locked))));
        let mut i = run(vec![session("a", true), Action::Devices(phone(DeviceState::Ready)), Action::InstallStart]);
        i.reduce(ev("install", step("sign", "Sign the app", "started")));
        assert!(!i.reduce(ev("install", ProgressKind::Other)));
        assert!(!i.reduce(ev("install", step("sign", "Sign the app", "started"))));
    }

    #[test]
    fn prefill_and_expired_session() {
        let ended = run(vec![session("a@b.c", false), Action::Devices(phone(DeviceState::Ready))]);
        assert_eq!(ended.account, None);
        assert_eq!(ended.prefill, "a@b.c");
        assert_eq!(ended.stage, Stage::SignIn);
        let mut s = run(vec![session("a@b.c", true), Action::Devices(phone(DeviceState::Ready)), Action::InstallStart]);
        s.reduce(done(Outcome::NeedsSignIn, false, None, ""));
        assert_eq!(s.stage, Stage::SignIn);
        assert_eq!(s.account, None);
        assert_eq!(s.prefill, "a@b.c");
        assert!(s.error.contains("password"));
        s.reduce(Action::SignInDone(
            SignInReport { outcome: Outcome::Ok, message: String::new(), account: Some(Account { apple_id: "a@b.c".into(), has_session: true }) },
            "a@b.c".into(),
        ));
        assert_eq!(s.stage, Stage::Ready);
        s.reduce(Action::UseOtherId);
        assert_eq!(s.prefill, "");
    }

    #[test]
    fn progress_events_parse() {
        let p: Progress = serde_json::from_str(r#"{"op":"sign_in","kind":"two_factor","method":"sms","phones":[{"id":3,"last_two":"07"}],"log_line":"x"}"#).unwrap();
        assert_eq!(p.kind, ProgressKind::TwoFactor { method: CodeMethod::Sms, phones: vec![Phone { id: 3, last_two: "07".into() }], retry: false });
        let again: Progress = serde_json::from_str(r#"{"op":"sign_in","kind":"two_factor","method":"device","phones":[],"retry":true,"log_line":"x"}"#).unwrap();
        let mut s = Flow::default();
        s.reduce(Action::Progress(again));
        assert_eq!(s.stage, Stage::Code);
        assert_eq!(s.error.as_ref(), t("install.error.codeWrong").as_ref());
        let p: Progress = serde_json::from_str(r#"{"op":"install","kind":"log","line":"x"}"#).unwrap();
        assert_eq!(p.kind, ProgressKind::Other);
    }
}
