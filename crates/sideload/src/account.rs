//! Apple ID sign-in, with the 2FA code asked of the UI.
//!
//! The login itself is blocking from the outside: it runs on its own thread (see `run`) and, when
//! Apple wants a code, sends a prompt to the async side and waits for the answer. The async side
//! emits the `two_factor` progress event, asks the host's callback, and hands the answer back.
//! Trusted-device, SMS and voice codes are supported: the answer can be a code, "send an SMS to
//! phone N" or "call phone N".

use crate::outcome::{classify, describe, Outcome};
use crate::progress::{CodeMethod, Event, Phone, Reporter};
use crate::store::SessionTokens;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What Apple asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeRequest {
    pub method: CodeMethod,
    pub phones: Vec<Phone>,
    /// Apple refused the previous code; the prompt asks again.
    pub retry: bool,
}

/// What the user answered.
#[derive(Clone, Debug, PartialEq)]
pub enum CodeAnswer {
    Code(String),
    /// Send a code by SMS to this phone number id.
    SendSms(u32),
    /// Call this phone number id and read the code out.
    SendVoice(u32),
    Cancel,
}

/// The host's way to ask the user (a dialog). Called once per prompt.
pub type TwoFactorFn = Arc<dyn Fn(CodeRequest) -> Pin<Box<dyn Future<Output = CodeAnswer> + Send>> + Send + Sync>;

/// The blocking side the worker thread calls.
pub type AskFn = dyn Fn(CodeRequest) -> Result<CodeAnswer, String> + Send + Sync;

/// Apple's login. [`crate::auth::AppleAuth`] is the real one; tests use a mock.
pub trait Authenticator: Send + Sync + 'static {
    /// Blocks until signed in. Runs on its own thread. `ask` waits for the user.
    fn login(&self, apple_id: &str, password: &str, ask: &AskFn) -> Result<SessionTokens, String>;
    /// Asks Apple for a new Xcode token with the saved GrandSlam session, no password. Blocks.
    /// An error whose text [`classify`]s as `NeedsSignIn` means Apple no longer accepts the session.
    fn renew(&self, tokens: &SessionTokens) -> Result<SessionTokens, String>;
}

/// The result of `account_sign_in`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SignInReport {
    pub outcome: Outcome,
    pub message: String,
    pub account: Option<crate::store::AccountSummary>,
}

/// Failed sign-ins allowed in [`FailureLimit::WINDOW`] before more are refused without asking
/// Apple. Failed attempts can lock an Apple ID (xtool #538); the guide used three.
pub const MAX_FAILED_SIGN_INS: usize = 3;

/// Counts failed sign-ins that reached Apple and refuses new ones for a while after
/// [`MAX_FAILED_SIGN_INS`]. Nothing here retries anything: it only says no.
#[derive(Default)]
pub struct FailureLimit {
    fails: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
}

impl FailureLimit {
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

    /// How long until a sign-in may run again; None: it may run now.
    pub fn blocked(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        let mut f = self.fails.lock().unwrap_or_else(|e| e.into_inner());
        while f.front().is_some_and(|t| now.duration_since(*t) >= Self::WINDOW) {
            f.pop_front();
        }
        (f.len() >= MAX_FAILED_SIGN_INS).then(|| Self::WINDOW - now.duration_since(f[0]))
    }

    /// Notes how a sign-in ended: a success clears the count.
    pub fn record(&self, now: std::time::Instant, outcome: Outcome, message: &str) {
        let mut f = self.fails.lock().unwrap_or_else(|e| e.into_inner());
        if outcome == Outcome::Ok {
            f.clear();
        } else if counts_as_failure(outcome, message) {
            f.push_back(now);
        }
    }
}

/// A failure Apple saw and counts against the Apple ID: a wrong password or code, or any
/// GrandSlam error. Cancelling, network errors and anisette server failures do not count.
pub fn counts_as_failure(outcome: Outcome, message: &str) -> bool {
    matches!(outcome, Outcome::BadPassword | Outcome::TwoFactorFailed) || message.contains("Authentication SRP error") || message.contains("Bad 2FA code")
}

pub(crate) struct Prompt {
    pub request: CodeRequest,
    pub reply: std::sync::mpsc::Sender<CodeAnswer>,
}

/// Runs the login and serves its prompts until it ends.
pub(crate) async fn run_login(
    auth: Arc<dyn Authenticator>,
    apple_id: String,
    password: String,
    two_factor: TwoFactorFn,
    rep: &Reporter,
    cancel: &CancellationToken,
) -> Result<SessionTokens, (Outcome, String)> {
    let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<Prompt>();
    let (dtx, mut drx) = tokio::sync::oneshot::channel();
    let c2 = cancel.clone();
    let spawned = std::thread::Builder::new().name("sideload-login".into()).stack_size(16 << 20).spawn(move || {
        let ask = move |request: CodeRequest| -> Result<CodeAnswer, String> {
            let (tx, rx) = std::sync::mpsc::channel();
            ptx.send(Prompt { request, reply: tx }).map_err(|_| "cancelled".to_string())?;
            loop {
                match rx.recv_timeout(std::time::Duration::from_millis(300)) {
                    Ok(a) => return Ok(a),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !c2.is_cancelled() => {}
                    Err(_) => return Err("cancelled".into()),
                }
            }
        };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| auth.login(&apple_id, &password, &ask)));
        let _ = dtx.send(r.unwrap_or_else(|p| Err(crate::run::panic_text(p))));
    });
    if let Err(e) = spawned {
        return Err((Outcome::Failed, format!("cannot start a thread: {e}")));
    }
    let result = loop {
        tokio::select! {
            r = &mut drx => break r.unwrap_or_else(|_| Err("the sign-in thread ended without a result".into())),
            Some(p) = prx.recv() => {
                rep.emit(Event::TwoFactor { method: p.request.method, phones: p.request.phones.clone(), retry: p.request.retry }, true);
                let answer = tokio::select! {
                    a = two_factor(p.request) => a,
                    _ = cancel.cancelled() => CodeAnswer::Cancel,
                };
                match &answer {
                    CodeAnswer::Code(c) => rep.add_secret(c),
                    CodeAnswer::SendSms(id) => rep.log(format!("asked Apple to send an SMS to phone {id}")),
                    CodeAnswer::SendVoice(id) => rep.log(format!("asked Apple to call phone {id}")),
                    CodeAnswer::Cancel => {}
                }
                let _ = p.reply.send(answer);
            }
            _ = cancel.cancelled() => return Err((Outcome::Cancelled, Outcome::Cancelled.text().into())),
        }
    };
    result.map_err(|e| {
        if cancel.is_cancelled() {
            return (Outcome::Cancelled, Outcome::Cancelled.text().to_string());
        }
        let o = classify(&e);
        // a prompt that got "cancel" or no code at all is a 2FA failure, not a mystery
        let o = if o == Outcome::Failed && e.to_ascii_lowercase().contains("cancelled") { Outcome::TwoFactorFailed } else { o };
        (o, describe(o, &e))
    })
}

#[cfg(test)]
pub(crate) mod mock {
    use super::*;

    /// Asks the given prompts in order (as Apple would) and returns canned tokens when the last
    /// answer is a code equal to `good_code`.
    pub struct MockAuth {
        pub prompts: Vec<CodeRequest>,
        pub good_code: &'static str,
        pub fail_with: Option<String>,
        pub saw_answers: std::sync::Mutex<Vec<CodeAnswer>>,
        /// `renew` fails with this; None: it hands out `token-2`.
        pub renew_fail: Option<String>,
        pub renewals: std::sync::atomic::AtomicUsize,
    }

    impl MockAuth {
        pub fn new(prompts: Vec<CodeRequest>) -> MockAuth {
            MockAuth { prompts, good_code: "123456", fail_with: None, saw_answers: Default::default(), renew_fail: None, renewals: Default::default() }
        }
    }

    impl Authenticator for MockAuth {
        fn login(&self, apple_id: &str, _password: &str, ask: &AskFn) -> Result<SessionTokens, String> {
            if let Some(e) = &self.fail_with {
                return Err(e.clone());
            }
            for p in &self.prompts {
                let a = ask(p.clone())?;
                self.saw_answers.lock().unwrap().push(a.clone());
                match a {
                    CodeAnswer::Code(c) if c == self.good_code => {}
                    CodeAnswer::Code(_) => return Err("Bad 2FA code".into()),
                    CodeAnswer::SendSms(_) | CodeAnswer::SendVoice(_) => {}
                    CodeAnswer::Cancel => return Err("Failed to get 2FA code: cancelled".into()),
                }
            }
            Ok(SessionTokens {
                apple_id: apple_id.into(),
                adsid: "adsid-1".into(),
                xcode_gs_token: "token-1".into(),
                xcode_expires_ms: 0,
                gs_idms_token: "idms-1".into(),
                sk: vec![1; 32],
                c: vec![2; 16],
                team_id: "ABCDE12345".into(),
                team_name: "Personal Team".into(),
                first_name: "Sam".into(),
            })
        }

        fn renew(&self, t: &SessionTokens) -> Result<SessionTokens, String> {
            self.renewals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.renew_fail {
                Some(e) => Err(e.clone()),
                None => Ok(SessionTokens { xcode_gs_token: "token-2".into(), xcode_expires_ms: 0, ..t.clone() }),
            }
        }
    }
}
