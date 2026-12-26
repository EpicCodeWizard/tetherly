//! Progress events, in the style of `linkprobe::Progress` and `reconnect::ReconnectProgress`:
//! every event serializes as `{"op": ..., "kind": ..., ..., "log_line": ...}` and is meant to be an
//! event payload (`sideload://progress`, sent through `App::emit`).
//!
//! Every event also carries `log_line`, the same text that went to `sideload.log` (redacted, with
//! a local time stamp), so a UI can show a live log without reading the file.

use crate::outcome::Outcome;
use crate::redact::redact;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// Which call the events belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    SignIn,
    SignOut,
    Devices,
    Install,
    Refresh,
    Uninstall,
}

/// The steps of `install_app` and `refresh_app`, in order. `session` and `device_check` come
/// first and are quick; the seven push steps follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepId {
    /// Find the IPA, read its bundle ids.
    Package,
    /// Load the stored Apple ID session and check Apple still accepts it.
    Session,
    /// Find the phone and read its state (trust, lock, Developer Mode).
    DeviceCheck,
    /// 1. Register the phone's UDID with the team.
    Device,
    /// 2. The development certificate (reused when its key is still here).
    Cert,
    /// 3. App IDs for the app and its extensions.
    AppIds,
    /// 4. One 7 day provisioning profile per bundle.
    Profiles,
    /// 5. Sign every bundle.
    Sign,
    /// 6. Copy the signed app to the phone (byte progress).
    Upload,
    /// 7. installd installs it (percent progress).
    Install,
    /// Uninstall.
    Remove,
}

impl StepId {
    /// The seven steps of the push, for a step list in the UI.
    pub const PUSH: [StepId; 7] = [
        StepId::Device,
        StepId::Cert,
        StepId::AppIds,
        StepId::Profiles,
        StepId::Sign,
        StepId::Upload,
        StepId::Install,
    ];

    pub fn title(self) -> &'static str {
        match self {
            StepId::Package => "Prepare the app",
            StepId::Session => "Check the Apple ID session",
            StepId::DeviceCheck => "Check the iPhone",
            StepId::Device => "Register the iPhone",
            StepId::Cert => "Get the signing certificate",
            StepId::AppIds => "Register the app identifiers",
            StepId::Profiles => "Get the provisioning profiles",
            StepId::Sign => "Sign the app",
            StepId::Upload => "Copy the app to the iPhone",
            StepId::Install => "Install the app",
            StepId::Remove => "Remove the app",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Started,
    Ok,
    Skipped,
    Failed,
}

/// A phone number Apple can send a code to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Phone {
    pub id: u32,
    /// Last two digits, as Apple shows them ("**").
    pub last_two: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeMethod {
    /// The code is on the account's trusted devices.
    Device,
    /// The code was sent by SMS.
    Sms,
    /// The code is read out by a call.
    Voice,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A step started, finished, was skipped or failed.
    Step { step: StepId, title: String, status: StepStatus, message: String },
    /// Upload progress in bytes (every file of the signed app counts).
    Upload { sent: u64, total: u64 },
    /// Install progress as installd reports it, 0 to 100.
    Install { percent: u8 },
    /// Apple wants a code: the UI shows a field and answers with the `two_factor` callback.
    /// `phones` lists the numbers a code can also be sent to (SMS or voice).
    /// `retry`: Apple refused the previous code and asks for it again.
    TwoFactor {
        method: CodeMethod,
        phones: Vec<Phone>,
        #[serde(default)]
        retry: bool,
    },
    /// A line of the log with no other meaning.
    Log { message: String },
    /// The call ended. `message` is the UI text.
    Finished { outcome: Outcome, message: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub op: Op,
    #[serde(flatten)]
    pub event: Event,
    /// What was written to `sideload.log` for this event, without the date.
    pub log_line: String,
}

pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

/// A sink that drops everything (tests, callers that only want the result).
pub fn silent() -> ProgressFn {
    Arc::new(|_| {})
}

/// A sink that keeps every event (tests).
pub fn collect() -> (ProgressFn, Arc<Mutex<Vec<Progress>>>) {
    let store = Arc::new(Mutex::new(Vec::new()));
    let s = store.clone();
    (Arc::new(move |p| s.lock().unwrap_or_else(|e| e.into_inner()).push(p)), store)
}

/// What one call uses to report: redacts, writes the log file, calls the sink.
#[derive(Clone)]
pub struct Reporter {
    op: Op,
    sink: ProgressFn,
    logger: Arc<crate::log::Logger>,
    secrets: Arc<Mutex<Vec<String>>>,
}

impl Reporter {
    pub fn new(op: Op, sink: ProgressFn, logger: Arc<crate::log::Logger>) -> Reporter {
        Reporter { op, sink, logger, secrets: Arc::new(Mutex::new(Vec::new())) }
    }

    /// Text that must never reach the log or an event (the password, a code).
    pub fn add_secret(&self, secret: &str) {
        if !secret.is_empty() {
            self.secrets.lock().unwrap_or_else(|e| e.into_inner()).push(secret.to_string());
        }
    }

    pub fn op(&self) -> Op {
        self.op
    }

    fn clean(&self, text: &str) -> String {
        let secrets = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        redact(text, &secrets)
    }

    fn op_name(&self) -> String {
        serde_json::to_value(self.op).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
    }

    /// The text of an event as the log shows it.
    fn text_of(&self, event: &Event) -> String {
        match event {
            Event::Step { step, title, status, message } => {
                let st = match status {
                    StepStatus::Started => "started",
                    StepStatus::Ok => "ok",
                    StepStatus::Skipped => "skipped",
                    StepStatus::Failed => "FAILED",
                };
                let id = serde_json::to_value(step).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                if message.is_empty() { format!("{id}: {st} ({title})") } else { format!("{id}: {st}: {message}") }
            }
            Event::Upload { sent, total } => format!("upload: {sent} of {total} bytes"),
            Event::Install { percent } => format!("install: {percent}%"),
            Event::TwoFactor { method, phones, .. } => {
                let m = serde_json::to_value(method).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                format!("two_factor: code needed by {m}, {} phone numbers on file", phones.len())
            }
            Event::Log { message } => message.clone(),
            Event::Finished { outcome, message } => {
                let o = serde_json::to_value(outcome).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                format!("finished: {o}: {message}")
            }
        }
    }

    /// Sends one event. Byte and percent events are thinned for the file (every 5 percent, every
    /// 8 MB) but always reach the sink.
    pub fn emit(&self, event: Event, to_file: bool) {
        let event = match event {
            Event::Step { step, title, status, message } => Event::Step { step, title, status, message: self.clean(&message) },
            Event::Log { message } => Event::Log { message: self.clean(&message) },
            Event::Finished { outcome, message } => Event::Finished { outcome, message: self.clean(&message) },
            other => other,
        };
        let line = format!("[{}] {}", self.op_name(), self.clean(&self.text_of(&event)));
        if to_file {
            self.logger.write_line(&line);
        }
        let stamped = format!("{} {}", crate::log::stamp().split_once(' ').map(|x| x.1).unwrap_or(""), line);
        (self.sink)(Progress { op: self.op, event, log_line: stamped });
    }

    pub fn step(&self, step: StepId, status: StepStatus, message: impl Into<String>) {
        self.emit(Event::Step { step, title: step.title().to_string(), status, message: message.into() }, true);
    }

    pub fn log(&self, message: impl Into<String>) {
        self.emit(Event::Log { message: message.into() }, true);
    }

    pub fn finished(&self, outcome: Outcome, message: impl Into<String>) {
        self.emit(Event::Finished { outcome, message: message.into() }, true);
    }

    pub fn upload(&self, sent: u64, total: u64, to_file: bool) {
        self.emit(Event::Upload { sent, total }, to_file);
    }

    pub fn install_percent(&self, percent: u8, to_file: bool) {
        self.emit(Event::Install { percent }, to_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reporter() -> (Reporter, Arc<Mutex<Vec<Progress>>>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("sideload-progress-{}-{}", std::process::id(), rand_tag()));
        let (sink, store) = collect();
        let logger = Arc::new(crate::log::Logger::at(dir.join("sideload.log"), 1 << 20));
        (Reporter::new(Op::Install, sink, logger), store, dir)
    }

    fn rand_tag() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    #[test]
    fn events_serialize_flat_with_op_kind_and_log_line() {
        let (r, store, dir) = reporter();
        r.step(StepId::Cert, StepStatus::Started, "");
        let v = serde_json::to_value(&store.lock().unwrap()[0]).unwrap();
        assert_eq!(v["op"], "install");
        assert_eq!(v["kind"], "step");
        assert_eq!(v["step"], "cert");
        assert_eq!(v["status"], "started");
        assert!(v["log_line"].as_str().unwrap().contains("[install] cert: started"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_and_percent_events_have_their_numbers() {
        let (r, store, dir) = reporter();
        r.upload(1024, 4096, false);
        r.install_percent(45, false);
        let s = store.lock().unwrap();
        let u = serde_json::to_value(&s[0]).unwrap();
        assert_eq!((u["kind"].as_str(), u["sent"].as_u64(), u["total"].as_u64()), (Some("upload"), Some(1024), Some(4096)));
        let i = serde_json::to_value(&s[1]).unwrap();
        assert_eq!((i["kind"].as_str(), i["percent"].as_u64()), (Some("install"), Some(45)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn secrets_and_tokens_never_reach_the_event_or_the_file() {
        let (r, store, dir) = reporter();
        r.add_secret("correct horse battery");
        r.log("password is correct horse battery and X-Apple-GS-Token: abcDEF123456");
        r.step(StepId::Session, StepStatus::Failed, "token=zzz999 rejected");
        let all = serde_json::to_string(&*store.lock().unwrap()).unwrap();
        let file = std::fs::read_to_string(dir.join("sideload.log")).unwrap();
        for text in [all, file] {
            for leak in ["correct horse", "abcDEF123456", "zzz999"] {
                assert!(!text.contains(leak), "{leak} leaked: {text}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_events_can_skip_the_file() {
        let (r, _store, dir) = reporter();
        r.upload(1, 2, false);
        assert!(!dir.join("sideload.log").exists());
        r.upload(2, 2, true);
        assert!(std::fs::read_to_string(dir.join("sideload.log")).unwrap().contains("upload: 2 of 2 bytes"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
