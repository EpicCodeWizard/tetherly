//! The helper's wire format, allowlist and request checks. No I/O here: everything is unit tested.
//!
//! A frame is `len: u32 LE`, then `body` (JSON), then `mac` (32 bytes), where `len` counts body
//! and mac and `mac = HMAC-SHA256(key, domain || body)`. Requests and replies use different
//! domains, so a reply can never be sent back as a request.

use std::path::Path;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const VERSION: u32 = 1;
pub const KEY_LEN: usize = 32;
pub const MAC_LEN: usize = 32;
/// Body plus mac of one request.
pub const MAX_REQUEST: usize = 4096;
/// Body plus mac of one reply.
pub const MAX_REPLY: usize = 8192;
/// The longest reply message (the tail of the step's log).
pub const MAX_MESSAGE: usize = 2048;

const REQUEST_DOMAIN: &[u8] = b"tetherly-elevated-helper/request/v1\0";
const REPLY_DOMAIN: &[u8] = b"tetherly-elevated-helper/reply/v1\0";

type HmacSha256 = Hmac<Sha256>;

/// Features with Set up and Uninstall (`Spec::setup_actions`). Fixed: a feature added later is
/// added here on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FeatureId {
    PhoneCalls,
    Clipboard,
    FilesWindows,
    DeviceStatus,
    ScreenMirror,
    Airplay,
    Camera,
    Microphone,
}

impl FeatureId {
    pub const ALL: [FeatureId; 8] = [
        FeatureId::PhoneCalls,
        FeatureId::Clipboard,
        FeatureId::FilesWindows,
        FeatureId::DeviceStatus,
        FeatureId::ScreenMirror,
        FeatureId::Airplay,
        FeatureId::Camera,
        FeatureId::Microphone,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FeatureId::PhoneCalls => "phone-calls",
            FeatureId::Clipboard => "clipboard",
            FeatureId::FilesWindows => "files-windows",
            FeatureId::DeviceStatus => "device-status",
            FeatureId::ScreenMirror => "screen-mirror",
            FeatureId::Airplay => "airplay",
            FeatureId::Camera => "camera",
            FeatureId::Microphone => "microphone",
        }
    }

    pub fn parse(s: &str) -> Option<FeatureId> {
        FeatureId::ALL.into_iter().find(|f| f.as_str() == s)
    }
}

/// One id of the setup batch (`setup_batch::ORDER`): a feature, the link probe's firewall, or
/// giving the phone back to Apple's driver (a libusb0 switch a crash left behind).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SetupId {
    Feature(FeatureId),
    LinkprobeFirewall,
    AppleDriver,
    /// The PC radio's power saving off.
    BluetoothPower,
}

impl SetupId {
    pub fn as_str(self) -> &'static str {
        match self {
            SetupId::Feature(f) => f.as_str(),
            SetupId::LinkprobeFirewall => crate::setup_batch::LINKPROBE,
            SetupId::AppleDriver => crate::setup_batch::APPLE_DRIVER,
            SetupId::BluetoothPower => crate::setup_batch::BT_POWER,
        }
    }

    pub fn parse(s: &str) -> Option<SetupId> {
        if s == crate::setup_batch::LINKPROBE {
            return Some(SetupId::LinkprobeFirewall);
        }
        if s == crate::setup_batch::APPLE_DRIVER {
            return Some(SetupId::AppleDriver);
        }
        if s == crate::setup_batch::BT_POWER {
            return Some(SetupId::BluetoothPower);
        }
        // only what the batch knows (camera's batch id is "camera", and so on)
        FeatureId::parse(s).filter(|_| crate::setup_batch::ORDER.contains(&s)).map(SetupId::Feature)
    }
}

/// Names the batch's log and result files: `tool-setup-batch-<tag>.log` and `.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTag {
    Startup,
    /// The libusb0 switch when the phone is plugged in (`wired`).
    Usb,
    /// The phone-calls setup during pairing.
    Pair,
    /// A Set up button.
    Feature(FeatureId),
}

impl BatchTag {
    pub fn as_str(self) -> &'static str {
        match self {
            BatchTag::Startup => "startup",
            BatchTag::Usb => "usb",
            BatchTag::Pair => "pair",
            BatchTag::Feature(f) => f.as_str(),
        }
    }

    pub fn parse(s: &str) -> Option<BatchTag> {
        match s {
            "startup" => Some(BatchTag::Startup),
            "usb" => Some(BatchTag::Usb),
            "pair" => Some(BatchTag::Pair),
            _ => FeatureId::parse(s).map(BatchTag::Feature),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolVerb {
    Setup,
    Uninstall,
}

impl ToolVerb {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolVerb::Setup => "setup",
            ToolVerb::Uninstall => "uninstall",
        }
    }

    pub fn parse(s: &str) -> Option<ToolVerb> {
        match s {
            "setup" => Some(ToolVerb::Setup),
            "uninstall" => Some(ToolVerb::Uninstall),
            _ => None,
        }
    }
}

macro_rules! serde_as_str {
    ($t:ty, $what:literal) => {
        impl Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                // borrowed or owned: a JSON string with escapes arrives owned
                let s = std::borrow::Cow::<'de, str>::deserialize(d)?;
                <$t>::parse(&s).ok_or_else(|| serde::de::Error::custom(concat!("not an allowed ", $what)))
            }
        }
    };
}

/// The hosted network's hand-over token: exactly 32 lowercase hex digits. It names a file in the
/// step's own `%LOCALAPPDATA%\Tetherly\handoff` folder (the step builds the path itself) that holds
/// the network's name and passphrase, so neither is in the request or on a command line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HandoffToken(String);

impl HandoffToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(s: &str) -> Option<HandoffToken> {
        hosted_network_windows::handoff::valid_token(s).then(|| HandoffToken(s.to_string()))
    }
}

serde_as_str!(FeatureId, "feature");
serde_as_str!(HandoffToken, "hand-over token");
serde_as_str!(SetupId, "setup id");
serde_as_str!(BatchTag, "batch tag");
serde_as_str!(ToolVerb, "verb");

/// Everything the helper does. No paths, command lines, registry keys or device ids come from
/// the client: the helper's own exe runs the step, in its own log folder, and the step finds
/// its devices itself (the iPhone's A2DP sink by Apple's vendor id, the phone's USB device by
/// VID_05AC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Action {
    /// Checks the session after connecting; runs nothing.
    Ping {},
    /// `setup-batch`: startup, the Set up buttons, the libusb0 switch, the pairing's
    /// phone-calls setup, and the firewall rules (the microphone's includes usbip-win2).
    SetupBatch { tag: BatchTag, ids: Vec<SetupId> },
    /// `<feature> setup|uninstall` (Uninstall, and the screen mirror's driver takeover at Start).
    FeatureTool { feature: FeatureId, verb: ToolVerb },
    /// `phone-calls a2dp-sink on|off`: the audio-only Screen window and calls.
    A2dpSink { on: bool },
    /// `screen-mirror apple-service-start`: starts Apple Mobile Device Service when it is
    /// installed (iTunes) but stopped.
    StartAppleService {},
    /// `screen-mirror driver-uninstall`: the phone back from libusb0 to Apple's driver when wired
    /// screen mirroring stops (Apple's service restarted if the switch stopped it).
    RestoreAppleDriver {},
    /// `hosted-network netsh-start <token>`: the netsh hosted network's elevated start (`netsh
    /// wlan set hostednetwork mode=allow ssid=..`, the passphrase through the WLAN service, `netsh
    /// wlan start hostednetwork`), when Wi-Fi Direct could not bring the network up.
    HostedNetworkStart { token: HandoffToken },
    /// `hosted-network netsh-stop`: `netsh wlan stop hostednetwork`, when the unelevated stop was
    /// refused.
    HostedNetworkStop {},
}

/// The screen mirror's verbs behind [`Action::StartAppleService`] and [`Action::RestoreAppleDriver`].
pub const APPLE_SERVICE_START: &str = "apple-service-start";
pub const DRIVER_UNINSTALL: &str = "driver-uninstall";
/// The hosted network's feature id and verbs behind [`Action::HostedNetworkStart`] and
/// [`Action::HostedNetworkStop`].
pub const HOSTED_NETWORK: &str = hosted_network_windows::FEATURE;
pub const NETSH_START: &str = hosted_network_windows::tool::VERB_NETSH_START;
pub const NETSH_STOP: &str = hosted_network_windows::tool::VERB_NETSH_STOP;

impl Action {
    /// What a well-formed, authenticated request still has to meet.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Action::SetupBatch { ids, .. } => {
                if ids.is_empty() {
                    return Err("setup-batch: no ids".into());
                }
                if ids.len() > crate::setup_batch::ORDER.len() {
                    return Err("setup-batch: too many ids".into());
                }
                for (i, a) in ids.iter().enumerate() {
                    if ids[..i].contains(a) {
                        return Err(format!("setup-batch: {} twice", a.as_str()));
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The step's log file name in the logs folder.
    pub fn log_name(&self) -> Option<String> {
        Some(match self {
            Action::Ping {} => return None,
            Action::SetupBatch { tag, .. } => format!("tool-{}-{}.log", crate::setup_batch::VERB, tag.as_str()),
            Action::FeatureTool { feature, verb } => format!("tool-{}-{}.log", feature.as_str(), verb.as_str()),
            Action::A2dpSink { on } => format!("tool-phone-calls-a2dp-sink-{}.log", on_off(*on)),
            Action::StartAppleService {} => format!("tool-screen-mirror-{APPLE_SERVICE_START}.log"),
            Action::RestoreAppleDriver {} => format!("tool-screen-mirror-{DRIVER_UNINSTALL}.log"),
            Action::HostedNetworkStart { .. } => format!("tool-{HOSTED_NETWORK}-{NETSH_START}.log"),
            Action::HostedNetworkStop {} => format!("tool-{HOSTED_NETWORK}-{NETSH_STOP}.log"),
        })
    }

    /// `tetherly.exe` arguments of the step, with its log (and result file) in `logs`. The same
    /// words the unelevated side used before the helper, so the per-action prompt fallback and
    /// the helper run one code path.
    pub fn tool_args(&self, logs: &Path) -> Option<Vec<String>> {
        let log = logs.join(self.log_name()?);
        let mut v = vec![crate::TOOL_LOG_ARG.to_string(), log.display().to_string(), crate::TOOL_ARG.to_string()];
        match self {
            Action::Ping {} => return None,
            Action::SetupBatch { ids, .. } => {
                v.push(crate::setup_batch::VERB.into());
                v.push(crate::setup_batch::RESULT_ARG.into());
                v.push(log.with_extension("json").display().to_string());
                v.extend(ids.iter().map(|i| i.as_str().to_string()));
            }
            Action::FeatureTool { feature, verb } => {
                v.push(feature.as_str().into());
                v.push(verb.as_str().into());
            }
            Action::A2dpSink { on } => {
                v.extend(["phone-calls", "a2dp-sink", on_off(*on)].map(String::from));
            }
            Action::StartAppleService {} => v.extend(["screen-mirror", APPLE_SERVICE_START].map(String::from)),
            Action::RestoreAppleDriver {} => v.extend(["screen-mirror", DRIVER_UNINSTALL].map(String::from)),
            Action::HostedNetworkStart { token } => v.extend([HOSTED_NETWORK, NETSH_START, token.as_str()].map(String::from)),
            Action::HostedNetworkStop {} => v.extend([HOSTED_NETWORK, NETSH_STOP].map(String::from)),
        }
        Some(v)
    }

    /// The unelevated side's adapter: the action whose [`Action::tool_args`] are exactly
    /// `args`, with the logs folder taken from `args` (`...\Tetherly\logs`). Anything else is
    /// not the helper's and keeps its prompt.
    pub fn from_tool_args(args: &[String]) -> Option<Action> {
        let [log_arg, log, tool_arg, rest @ ..] = args else { return None };
        if log_arg != crate::TOOL_LOG_ARG || tool_arg != crate::TOOL_ARG {
            return None;
        }
        let logs = Path::new(log).parent()?;
        if !logs.ends_with(Path::new("Tetherly").join("logs")) {
            return None;
        }
        let words: Vec<&str> = rest.iter().map(String::as_str).collect();
        let action = match words.as_slice() {
            ["phone-calls", "a2dp-sink", "on"] => Action::A2dpSink { on: true },
            ["phone-calls", "a2dp-sink", "off"] => Action::A2dpSink { on: false },
            ["screen-mirror", APPLE_SERVICE_START] => Action::StartAppleService {},
            ["screen-mirror", DRIVER_UNINSTALL] => Action::RestoreAppleDriver {},
            [HOSTED_NETWORK, NETSH_START, token] => Action::HostedNetworkStart { token: HandoffToken::parse(token)? },
            [HOSTED_NETWORK, NETSH_STOP] => Action::HostedNetworkStop {},
            [verb, result_arg, _, ids @ ..]
                if *verb == crate::setup_batch::VERB && *result_arg == crate::setup_batch::RESULT_ARG =>
            {
                let name = Path::new(log).file_name()?.to_str()?;
                let tag = name
                    .strip_prefix(&format!("tool-{}-", crate::setup_batch::VERB))?
                    .strip_suffix(".log")?;
                Action::SetupBatch {
                    tag: BatchTag::parse(tag)?,
                    ids: ids.iter().map(|i| SetupId::parse(i)).collect::<Option<Vec<_>>>()?,
                }
            }
            [feature, verb] => Action::FeatureTool { feature: FeatureId::parse(feature)?, verb: ToolVerb::parse(verb)? },
            _ => return None,
        };
        action.validate().ok()?;
        (action.tool_args(logs)?.as_slice() == args).then_some(action)
    }

    /// The longest the step may run before the helper ends it.
    pub fn timeout(&self) -> std::time::Duration {
        use std::time::Duration;
        match self {
            Action::Ping {} => Duration::ZERO,
            Action::A2dpSink { .. } => Duration::from_secs(60),
            Action::StartAppleService {} => Duration::from_secs(90),
            // two netsh runs and a WLAN call; a slow one is still recorded by the app when it lands
            Action::HostedNetworkStart { .. } => Duration::from_secs(3 * 60),
            Action::HostedNetworkStop {} => Duration::from_secs(60),
            // the package removal, a rescan and Apple's service started again
            Action::RestoreAppleDriver {} => Duration::from_secs(5 * 60),
            // driver installs and the WinFsp/usbip-win2 installers
            Action::SetupBatch { .. } | Action::FeatureTool { .. } => Duration::from_secs(20 * 60),
        }
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u32,
    pub counter: u64,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// Ran; `code` is the step's exit code.
    Ran,
    /// Authenticated but not allowed (validation); nothing ran.
    Refused,
    /// Ended at its timeout.
    TimedOut,
    /// Could not start the step.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub v: u32,
    /// The request's counter.
    pub counter: u64,
    pub status: Status,
    pub code: i32,
    pub message: String,
}

fn mac(key: &[u8; KEY_LEN], domain: &[u8], body: &[u8]) -> HmacSha256 {
    let mut m = HmacSha256::new_from_slice(key).expect("HMAC takes any key length");
    m.update(domain);
    m.update(body);
    m
}

fn seal(key: &[u8; KEY_LEN], domain: &[u8], body: &[u8]) -> Vec<u8> {
    let tag = mac(key, domain, body).finalize().into_bytes();
    let len = (body.len() + MAC_LEN) as u32;
    let mut out = Vec::with_capacity(4 + len as usize);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&tag);
    out
}

/// The body of `payload` (a frame without its length) when its mac is right; constant time.
fn open<'a>(key: &[u8; KEY_LEN], domain: &[u8], payload: &'a [u8], max: usize) -> Result<&'a [u8], Reject> {
    if payload.len() > max {
        return Err(Reject::TooLarge(payload.len()));
    }
    if payload.len() <= MAC_LEN {
        return Err(Reject::TooShort);
    }
    let (body, tag) = payload.split_at(payload.len() - MAC_LEN);
    mac(key, domain, body).verify_slice(tag).map_err(|_| Reject::BadMac)?;
    Ok(body)
}

/// The length a frame header announces, checked against `max` before anything is read.
pub fn frame_len(header: [u8; 4], max: usize) -> Result<usize, Reject> {
    let n = u32::from_le_bytes(header) as usize;
    if n > max {
        return Err(Reject::TooLarge(n));
    }
    if n <= MAC_LEN {
        return Err(Reject::TooShort);
    }
    Ok(n)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    TooLarge(usize),
    TooShort,
    BadMac,
    BadJson(String),
    BadVersion(u32),
    /// Not exactly the next counter: a replay, a reorder or a skipped request.
    Counter { got: u64, want: u64 },
    /// Authenticated, but not on the allowlist's terms.
    Invalid(String),
}

impl Reject {
    /// Everything but [`Reject::Invalid`] ends the session: the peer is not the parent, or is
    /// out of step with it.
    pub fn fatal(&self) -> bool {
        !matches!(self, Reject::Invalid(_))
    }
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reject::TooLarge(n) => write!(f, "frame of {n} bytes is over the limit"),
            Reject::TooShort => write!(f, "frame too short"),
            Reject::BadMac => write!(f, "bad MAC"),
            Reject::BadJson(e) => write!(f, "bad request: {e}"),
            Reject::BadVersion(v) => write!(f, "protocol version {v}"),
            Reject::Counter { got, want } => write!(f, "counter {got}, expected {want} (replay?)"),
            Reject::Invalid(e) => write!(f, "refused: {e}"),
        }
    }
}

/// The helper's side of one session: the key and the last counter it accepted.
pub struct ServerAuth {
    key: [u8; KEY_LEN],
    last: u64,
}

impl ServerAuth {
    pub fn new(key: [u8; KEY_LEN]) -> Self {
        ServerAuth { key, last: 0 }
    }

    /// Checks size, mac, schema, version and counter, in that order. The counter is used up
    /// once the request is authentic, also when its action is then refused.
    pub fn accept(&mut self, payload: &[u8]) -> Result<Request, (Option<u64>, Reject)> {
        let body = open(&self.key, REQUEST_DOMAIN, payload, MAX_REQUEST).map_err(|r| (None, r))?;
        let req: Request = serde_json::from_slice(body).map_err(|e| (None, Reject::BadJson(e.to_string())))?;
        if req.v != VERSION {
            return Err((None, Reject::BadVersion(req.v)));
        }
        let want = self.last + 1;
        if req.counter != want {
            return Err((None, Reject::Counter { got: req.counter, want }));
        }
        self.last = req.counter;
        req.action.validate().map_err(|e| (Some(req.counter), Reject::Invalid(e)))?;
        Ok(req)
    }

    pub fn seal_reply(&self, reply: &Reply) -> Vec<u8> {
        let mut r = reply.clone();
        r.message = clip(&r.message, MAX_MESSAGE);
        seal(&self.key, REPLY_DOMAIN, &serde_json::to_vec(&r).unwrap_or_default())
    }
}

/// The parent's side: numbers its requests and checks the helper's replies.
pub struct ClientAuth {
    key: [u8; KEY_LEN],
    next: u64,
}

impl ClientAuth {
    pub fn new(key: [u8; KEY_LEN]) -> Self {
        ClientAuth { key, next: 1 }
    }

    /// The frame for `action` and its counter.
    pub fn seal_request(&mut self, action: &Action) -> (u64, Vec<u8>) {
        let counter = self.next;
        self.next += 1;
        let req = Request { v: VERSION, counter, action: action.clone() };
        (counter, seal(&self.key, REQUEST_DOMAIN, &serde_json::to_vec(&req).unwrap_or_default()))
    }

    pub fn open_reply(&self, payload: &[u8], counter: u64) -> Result<Reply, Reject> {
        let body = open(&self.key, REPLY_DOMAIN, payload, MAX_REPLY)?;
        let r: Reply = serde_json::from_slice(body).map_err(|e| Reject::BadJson(e.to_string()))?;
        if r.v != VERSION {
            return Err(Reject::BadVersion(r.v));
        }
        if r.counter != counter {
            return Err(Reject::Counter { got: r.counter, want: counter });
        }
        Ok(r)
    }
}

/// At most `max` bytes, cut at a char boundary, keeping the end (a log's last lines).
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The pipe's random part: exactly 32 lowercase hex digits.
pub fn valid_pipe_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn pipe_name(token: &str) -> String {
    format!(r"\\.\pipe\tetherly-elevated-{token}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; KEY_LEN] = [7; KEY_LEN];

    fn payload(frame: &[u8]) -> &[u8] {
        let n = frame_len(frame[..4].try_into().unwrap(), usize::MAX).unwrap();
        assert_eq!(n, frame.len() - 4);
        &frame[4..]
    }

    fn raw(body: &str) -> Vec<u8> {
        seal(&KEY, REQUEST_DOMAIN, body.as_bytes())
    }

    fn token() -> HandoffToken {
        HandoffToken::parse(&hex(&[0x5a; 16])).unwrap()
    }

    #[test]
    fn allowlist_parses() {
        let a: Action = serde_json::from_str(r#"{"kind":"a2dp-sink","on":true}"#).unwrap();
        assert_eq!(a, Action::A2dpSink { on: true });
        let a: Action = serde_json::from_str(r#"{"kind":"feature-tool","feature":"screen-mirror","verb":"setup"}"#).unwrap();
        assert_eq!(a, Action::FeatureTool { feature: FeatureId::ScreenMirror, verb: ToolVerb::Setup });
        let a: Action =
            serde_json::from_str(r#"{"kind":"setup-batch","tag":"usb","ids":["screen-mirror","linkprobe-firewall"]}"#).unwrap();
        assert_eq!(
            a,
            Action::SetupBatch {
                tag: BatchTag::Usb,
                ids: vec![SetupId::Feature(FeatureId::ScreenMirror), SetupId::LinkprobeFirewall]
            }
        );
        assert_eq!(serde_json::from_str::<Action>(r#"{"kind":"ping"}"#).unwrap(), Action::Ping {});
        assert_eq!(serde_json::from_str::<Action>(r#"{"kind":"start-apple-service"}"#).unwrap(), Action::StartAppleService {});
        assert_eq!(serde_json::from_str::<Action>(r#"{"kind":"restore-apple-driver"}"#).unwrap(), Action::RestoreAppleDriver {});
        let a: Action = serde_json::from_str(r#"{"kind":"setup-batch","tag":"startup","ids":["apple-driver"]}"#).unwrap();
        assert_eq!(a, Action::SetupBatch { tag: BatchTag::Startup, ids: vec![SetupId::AppleDriver] });
        let a: Action = serde_json::from_str(r#"{"kind":"hosted-network-start","token":"0123456789abcdef0123456789abcdef"}"#).unwrap();
        assert_eq!(a, Action::HostedNetworkStart { token: HandoffToken::parse("0123456789abcdef0123456789abcdef").unwrap() });
        assert_eq!(serde_json::from_str::<Action>(r#"{"kind":"hosted-network-stop"}"#).unwrap(), Action::HostedNetworkStop {});
        for a in [
            Action::Ping {},
            Action::HostedNetworkStart { token: token() },
            Action::HostedNetworkStop {},
            Action::A2dpSink { on: false },
            Action::FeatureTool { feature: FeatureId::Microphone, verb: ToolVerb::Uninstall },
            Action::SetupBatch { tag: BatchTag::Feature(FeatureId::Camera), ids: vec![SetupId::Feature(FeatureId::Camera)] },
        ] {
            let s = serde_json::to_string(&a).unwrap();
            assert_eq!(serde_json::from_str::<Action>(&s).unwrap(), a, "{s}");
        }
    }

    #[test]
    fn off_list_values_are_refused() {
        for bad in [
            r#"{"kind":"run","cmd":"cmd.exe"}"#,
            r#"{"kind":"feature-tool","feature":"..\\evil","verb":"setup"}"#,
            r#"{"kind":"feature-tool","feature":"camera","verb":"devices"}"#,
            r#"{"kind":"feature-tool","feature":"Camera","verb":"setup"}"#,
            r#"{"kind":"setup-batch","tag":"..\\..\\x","ids":["camera"]}"#,
            r#"{"kind":"setup-batch","tag":"usb","ids":["camera","regedit"]}"#,
            r#"{"kind":"a2dp-sink","on":"yes"}"#,
            r#"{"kind":"a2dp-sink"}"#,
            // the hand-over token is 32 lowercase hex digits and nothing else
            r#"{"kind":"hosted-network-start"}"#,
            r#"{"kind":"hosted-network-start","token":""}"#,
            r#"{"kind":"hosted-network-start","token":"0123456789ABCDEF0123456789ABCDEF"}"#,
            r#"{"kind":"hosted-network-start","token":"0123456789abcdef0123456789abcde"}"#,
            r#"{"kind":"hosted-network-start","token":"..\\..\\..\\..\\..\\..\\..\\..\\..\\.."}"#,
            r#"{"kind":"hosted-network-start","token":"C:\\Users\\u\\AppData\\Local\\x.key"}"#,
            r#"{"kind":"hosted-network-start","token":1}"#,
        ] {
            assert!(serde_json::from_str::<Action>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        for bad in [
            r#"{"kind":"a2dp-sink","on":true,"device":"USB\\VID_05AC"}"#,
            r#"{"kind":"ping","exe":"C:\\x.exe"}"#,
            r#"{"kind":"start-apple-service","service":"Spooler"}"#,
            r#"{"kind":"restore-apple-driver","device":"USB\\VID_05AC"}"#,
            r#"{"kind":"feature-tool","feature":"camera","verb":"setup","args":["x"]}"#,
            // no network name, passphrase or path rides along with the step
            r#"{"kind":"hosted-network-start","token":"0123456789abcdef0123456789abcdef","ssid":"x"}"#,
            r#"{"kind":"hosted-network-start","token":"0123456789abcdef0123456789abcdef","password":"12345678"}"#,
            r#"{"kind":"hosted-network-start","token":"0123456789abcdef0123456789abcdef","file":"C:\\x.key"}"#,
            r#"{"kind":"hosted-network-stop","interface":"Wi-Fi"}"#,
        ] {
            assert!(serde_json::from_str::<Action>(bad).is_err(), "{bad}");
        }
        let mut s = ServerAuth::new(KEY);
        let f = raw(r#"{"v":1,"counter":1,"action":{"kind":"ping"},"extra":1}"#);
        assert!(matches!(s.accept(payload(&f)), Err((None, Reject::BadJson(_)))));
    }

    #[test]
    fn oversize_requests_are_refused() {
        assert_eq!(frame_len((MAX_REQUEST as u32 + 1).to_le_bytes(), MAX_REQUEST), Err(Reject::TooLarge(MAX_REQUEST + 1)));
        assert_eq!(frame_len(u32::MAX.to_le_bytes(), MAX_REQUEST), Err(Reject::TooLarge(u32::MAX as usize)));
        assert_eq!(frame_len(4u32.to_le_bytes(), MAX_REQUEST), Err(Reject::TooShort));
        assert_eq!(frame_len(100u32.to_le_bytes(), MAX_REQUEST), Ok(100));
        // a well-authenticated body over the limit is still refused
        let pad = "x".repeat(MAX_REQUEST);
        let f = raw(&format!(r#"{{"v":1,"counter":1,"action":{{"kind":"ping"}},"pad":"{pad}"}}"#));
        let mut s = ServerAuth::new(KEY);
        assert!(matches!(s.accept(payload(&f)), Err((None, Reject::TooLarge(_)))));
    }

    #[test]
    fn mac_and_counter() {
        let mut c = ClientAuth::new(KEY);
        let mut s = ServerAuth::new(KEY);
        let (n1, f1) = c.seal_request(&Action::Ping {});
        assert_eq!(s.accept(payload(&f1)).unwrap().counter, n1);
        // replay of the same frame
        assert!(matches!(s.accept(payload(&f1)), Err((None, Reject::Counter { got: 1, want: 2 }))));
        let (_, f2) = c.seal_request(&Action::A2dpSink { on: true });
        let (_, f3) = c.seal_request(&Action::A2dpSink { on: false });
        // skipped / reordered
        assert!(matches!(s.accept(payload(&f3)), Err((None, Reject::Counter { got: 3, want: 2 }))));
        assert!(s.accept(payload(&f2)).is_ok());
        assert!(s.accept(payload(&f3)).is_ok());
        // wrong key
        let mut other = ClientAuth::new([8; KEY_LEN]);
        other.next = 4;
        let (_, f4) = other.seal_request(&Action::Ping {});
        assert!(matches!(s.accept(payload(&f4)), Err((None, Reject::BadMac))));
        // one flipped bit in the body or the mac
        let (_, mut f4) = c.seal_request(&Action::Ping {});
        let mid = f4.len() / 2;
        f4[mid] ^= 1;
        assert!(matches!(s.accept(payload(&f4)), Err((None, Reject::BadMac))));
        let last = f4.len() - 1;
        f4[mid] ^= 1;
        f4[last] ^= 0x80;
        assert!(matches!(s.accept(payload(&f4)), Err((None, Reject::BadMac))));
        f4[last] ^= 0x80;
        assert!(s.accept(payload(&f4)).is_ok());
        // a reply sealed as a request (other domain) is not a request
        let r = s.seal_reply(&Reply { v: 1, counter: 5, status: Status::Ran, code: 0, message: String::new() });
        assert!(matches!(s.accept(payload(&r)), Err((None, Reject::BadMac))));
        assert_eq!(c.open_reply(payload(&r), 5).unwrap().code, 0);
        assert!(matches!(c.open_reply(payload(&r), 6), Err(Reject::Counter { .. })));
        // wrong version
        let f = raw(r#"{"v":2,"counter":5,"action":{"kind":"ping"}}"#);
        assert!(matches!(s.accept(payload(&f)), Err((None, Reject::BadVersion(2)))));
        assert!(Reject::BadMac.fatal() && !Reject::Invalid(String::new()).fatal());
    }

    #[test]
    fn arguments_are_validated() {
        let mut s = ServerAuth::new(KEY);
        let f = raw(r#"{"v":1,"counter":1,"action":{"kind":"setup-batch","tag":"startup","ids":[]}}"#);
        assert!(matches!(s.accept(payload(&f)), Err((Some(1), Reject::Invalid(_)))));
        // the refused request used its counter
        let f = raw(r#"{"v":1,"counter":2,"action":{"kind":"setup-batch","tag":"startup","ids":["camera","camera"]}}"#);
        assert!(matches!(s.accept(payload(&f)), Err((Some(2), Reject::Invalid(_)))));
        let f = raw(r#"{"v":1,"counter":3,"action":{"kind":"setup-batch","tag":"startup","ids":["camera","microphone"]}}"#);
        assert!(s.accept(payload(&f)).is_ok());
        assert!(valid_pipe_token(&hex(&[0xab; 16])));
        assert!(!valid_pipe_token("ABABABABABABABABABABABABABABABAB"));
        assert!(!valid_pipe_token(r"..\..\..\..\..\..\..\..\..\..\.."));
        assert!(!valid_pipe_token(&hex(&[1; 15])));
    }

    #[test]
    fn tool_args_round_trip() {
        let logs = Path::new(r"C:\Users\u\AppData\Local\Tetherly\logs");
        let all = [
            Action::A2dpSink { on: true },
            Action::A2dpSink { on: false },
            Action::FeatureTool { feature: FeatureId::ScreenMirror, verb: ToolVerb::Setup },
            Action::FeatureTool { feature: FeatureId::Airplay, verb: ToolVerb::Uninstall },
            Action::SetupBatch {
                tag: BatchTag::Startup,
                ids: vec![SetupId::Feature(FeatureId::Microphone), SetupId::LinkprobeFirewall],
            },
            Action::SetupBatch { tag: BatchTag::Pair, ids: vec![SetupId::Feature(FeatureId::PhoneCalls)] },
            Action::SetupBatch { tag: BatchTag::Startup, ids: vec![SetupId::AppleDriver, SetupId::Feature(FeatureId::Camera)] },
            Action::StartAppleService {},
            Action::RestoreAppleDriver {},
            Action::HostedNetworkStart { token: token() },
            Action::HostedNetworkStop {},
        ];
        for a in all {
            let args = a.tool_args(logs).unwrap();
            assert_eq!(Action::from_tool_args(&args), Some(a.clone()), "{args:?}");
        }
        // what host.rs and sink.rs build today
        let log = crate::host::tool_log_path("phone-calls", "a2dp-sink-on");
        let args: Vec<String> =
            ["--tool-log", &log.display().to_string(), "--tool", "phone-calls", "a2dp-sink", "on"].map(String::from).to_vec();
        if log.parent().is_some_and(|p| p.ends_with(Path::new("Tetherly").join("logs"))) {
            assert_eq!(Action::from_tool_args(&args), Some(Action::A2dpSink { on: true }));
        }
        let log = crate::host::tool_log_path(crate::setup_batch::VERB, "usb");
        let json = log.with_extension("json").display().to_string();
        let args: Vec<String> =
            ["--tool-log", &log.display().to_string(), "--tool", "setup-batch", "--result", &json, "screen-mirror"]
                .map(String::from)
                .to_vec();
        if log.parent().is_some_and(|p| p.ends_with(Path::new("Tetherly").join("logs"))) {
            assert!(Action::from_tool_args(&args).is_some());
        }
        // what the hosted network's netsh tier builds (features/hosted_network.rs)
        let log = crate::host::tool_log_path(HOSTED_NETWORK, NETSH_START);
        let t = token();
        let args: Vec<String> =
            ["--tool-log", &log.display().to_string(), "--tool", HOSTED_NETWORK, NETSH_START, t.as_str()].map(String::from).to_vec();
        if log.parent().is_some_and(|p| p.ends_with(Path::new("Tetherly").join("logs"))) {
            assert_eq!(Action::from_tool_args(&args), Some(Action::HostedNetworkStart { token: t }));
        }
        let log = crate::host::tool_log_path(HOSTED_NETWORK, NETSH_STOP);
        let args: Vec<String> = ["--tool-log", &log.display().to_string(), "--tool", HOSTED_NETWORK, NETSH_STOP].map(String::from).to_vec();
        if log.parent().is_some_and(|p| p.ends_with(Path::new("Tetherly").join("logs"))) {
            assert_eq!(Action::from_tool_args(&args), Some(Action::HostedNetworkStop {}));
        }
    }

    #[test]
    fn other_tool_args_keep_their_prompt() {
        let logs = Path::new(r"C:\Users\u\AppData\Local\Tetherly\logs");
        let log = logs.join("tool-camera-setup.log").display().to_string();
        let hn_start = logs.join("tool-hosted-network-netsh-start.log").display().to_string();
        let good = hex(&[0x5a; 16]);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        for args in [
            s(&["--tool", "camera", "setup"]),
            s(&["--tool-log", &log, "--tool", "camera", "devices"]),
            s(&["--tool-log", &log, "--tool", "linkprobe", "firewall-setup"]),
            s(&["--tool-log", &log, "--tool", "camera", "setup", "--dry-run"]),
            // the Apple steps belong to the screen mirror only, with their own log names
            s(&["--tool-log", &log, "--tool", "camera", "apple-service-start"]),
            s(&["--tool-log", &log, "--tool", "screen-mirror", "driver-uninstall"]),
            s(&["--tool-log", &logs.join("tool-screen-mirror-driver-install.log").display().to_string(), "--tool", "screen-mirror", "driver-install"]),
            // log name does not match the action
            s(&["--tool-log", &log, "--tool", "microphone", "setup"]),
            // a log outside Tetherly\logs
            s(&["--tool-log", r"C:\Windows\System32\tool-camera-setup.log", "--tool", "camera", "setup"]),
            // the hosted network: no token, a token that is not one, extra words, the wrong log
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "netsh-start"]),
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "netsh-start", "Living Room"]),
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "netsh-start", &good.to_ascii_uppercase()]),
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "netsh-start", &good, "12345678"]),
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "netsh-stop"]),
            s(&["--tool-log", &log, "--tool", "hosted-network", "netsh-start", &good]),
            s(&["--tool-log", &hn_start, "--tool", "hosted-network", "setup"]),
            s(&["--tool-log", r"C:\Windows\System32\tool-hosted-network-netsh-start.log", "--tool", "hosted-network", "netsh-start", &good]),
            // a result file the batch did not pick
            s(&[
                "--tool-log",
                &logs.join("tool-setup-batch-usb.log").display().to_string(),
                "--tool",
                "setup-batch",
                "--result",
                r"C:\Windows\x.json",
                "screen-mirror",
            ]),
        ] {
            assert_eq!(Action::from_tool_args(&args), None, "{args:?}");
        }
    }

    #[test]
    fn lists_match_the_app() {
        for id in crate::setup_batch::ORDER {
            assert!(SetupId::parse(id).is_some(), "{id}");
        }
        for f in crate::features::registry() {
            let spec = f.spec();
            if spec.actions.iter().any(|a| matches!(a.kind, crate::feature::ActionKind::Tool { .. })) {
                assert!(FeatureId::parse(spec.id).is_some(), "{}", spec.id);
            }
        }
    }
}
