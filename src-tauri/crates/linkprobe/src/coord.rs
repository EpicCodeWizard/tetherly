//! The coordination protocol over the USB link: newline-delimited JSON objects on the
//! phone app's usbmux port 47130 (a plain TCP socket in tests). The contract text is in
//! app\docs\setup-architecture.md, section "Network link (P2P) probe".

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::Mutex;

/// 2: each set's details come in their own `blob` the moment that set is ready, and the WebRTC
/// offer and answer in `rtc` messages, so no side waits for the slowest set before probing.
pub const VERSION: u32 = 2;
/// The `profiles` capability the hello messages carry.
pub const PROFILES_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum Msg {
    Hello {
        v: u32,
        role: String,
        /// Profiles support (1): the sender understands `profile`, `profiles`, `profile_ack` and
        /// `forget_profile`. Absent from older builds; the PC then sends none of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profiles: Option<u32>,
        /// PC only: "reconnect" asks the phone to take profiles without starting a probe.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Blob {
        side: String,
        /// `{"same": <info>, "diff": <info>}`; a flat info object counts for both sets.
        data: Value,
    },
    /// A WebRTC offer (phone) or answer (PC) for `set`, sent once gathered; off the blob's path.
    Rtc {
        set: String,
        sdp: String,
    },
    Clock {
        pc_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phone_ms: Option<u64>,
    },
    Run {
        id: u64,
        set: String,
        secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<u64>,
    },
    Result {
        method: String,
        #[serde(default)]
        set: String,
        dir: String,
        ok: bool,
        #[serde(default)]
        detail: String,
        #[serde(rename = "if", default, skip_serializing_if = "Option::is_none")]
        iface: Option<String>,
        /// "OK", "FAIL", "n/a" or "RELAY".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay: Option<bool>,
    },
    Done {
        id: u64,
    },
    Measure {
        method: String,
        #[serde(default)]
        set: String,
        secs: u64,
        /// Who the PC expects to send first ("phone"); informational.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        client: String,
        /// Measurement v2: run one matched-load round (idle, audio, saturation, video) and answer
        /// with `round` data instead of a single blast. Older phones ignore it and blast for `secs`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round: Option<u32>,
    },
    Metrics {
        method: String,
        #[serde(default)]
        set: String,
        #[serde(default)]
        side: String,
        #[serde(flatten)]
        m: crate::measure::Measured,
    },
    Choose {
        method: Option<String>,
        #[serde(default)]
        set: Option<String>,
        addr: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<Value>,
    },
    Ack {
        of: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// PC to phone: one connection profile with its stored link (tokens, no private key).
    /// The phone answers `profile_ack`.
    Profile(WireProfile),
    #[serde(rename = "profile_ack")]
    ProfileAck {
        id: String,
        ok: bool,
        #[serde(default)]
        detail: String,
    },
    /// PC to phone: the whole list (the phone replaces its own). The phone answers
    /// `{"t":"ack","of":"profiles"}`.
    Profiles {
        list: Vec<WireProfile>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<String>,
    },
    /// PC to phone: drop one profile. The phone answers `{"t":"ack","of":"forget_profile"}`.
    #[serde(rename = "forget_profile")]
    ForgetProfile {
        id: String,
    },
    Error {
        msg: String,
    },
    Bye,
    /// Any other "t": ignored by both sides.
    #[serde(other)]
    Unknown,
}

/// A connection profile as it goes to the phone: what the phone needs to find the link again,
/// without the PC's private key. The network is only for display (the phone cannot read the
/// SSID or the gateway MAC and has its own way to recognise a network).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub active: bool,
    /// `{"label":..,"kind":"wifi"|"wired"|"hotspot"|"unknown"}`
    #[serde(default)]
    pub network: Value,
    /// `StoredLink` without `cert_der` and `cert_key`; null when no wireless method worked there.
    #[serde(default)]
    pub link: Option<Value>,
    /// "auto" or "wired" (or "bluetooth"): the PC's transport preference for this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub updated_ms: u64,
    #[serde(default)]
    pub last_used_ms: u64,
}

pub fn encode(m: &Msg) -> String {
    let mut s = serde_json::to_string(m).unwrap_or_default();
    s.push('\n');
    s
}

/// Unknown or malformed lines decode as `Unknown`, not as an error.
pub fn decode(line: &str) -> Msg {
    serde_json::from_str(line.trim()).unwrap_or(Msg::Unknown)
}

/// Wall clock in ms with microsecond resolution.
pub fn unix_ms_f64() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// One coordination connection: a reader and a shared writer.
pub struct Conn<S> {
    rd: Mutex<BufReader<ReadHalf<S>>>,
    wr: Mutex<WriteHalf<S>>,
}

impl<S: AsyncRead + AsyncWrite + Send> Conn<S> {
    pub fn new(s: S) -> Conn<S> {
        let (r, w) = tokio::io::split(s);
        Conn { rd: Mutex::new(BufReader::new(r)), wr: Mutex::new(w) }
    }

    pub async fn send(&self, m: &Msg) -> io::Result<()> {
        let mut w = self.wr.lock().await;
        w.write_all(encode(m).as_bytes()).await?;
        w.flush().await
    }

    /// The next message; Ok(None) when the other side closed.
    pub async fn recv(&self) -> io::Result<Option<Msg>> {
        let mut r = self.rd.lock().await;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).await? == 0 {
                return Ok(None);
            }
            if line.trim().is_empty() {
                continue;
            }
            return Ok(Some(decode(&line)));
        }
    }

    pub async fn recv_timeout(&self, t: Duration) -> io::Result<Option<Msg>> {
        tokio::time::timeout(t, self.recv()).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the phone did not answer in time"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shapes() {
        assert_eq!(encode(&Msg::Hello { v: 1, role: "pc".into(), profiles: None, mode: None }), "{\"t\":\"hello\",\"v\":1,\"role\":\"pc\"}\n");
        assert_eq!(
            encode(&Msg::Hello { v: 1, role: "pc".into(), profiles: Some(1), mode: Some("reconnect".into()) }),
            "{\"t\":\"hello\",\"v\":1,\"role\":\"pc\",\"profiles\":1,\"mode\":\"reconnect\"}\n"
        );
        // an older phone's hello has no profiles field
        assert_eq!(decode(r#"{"t":"hello","v":1,"role":"phone"}"#), Msg::Hello { v: 1, role: "phone".into(), profiles: None, mode: None });
        let r = decode(r#"{"t":"result","method":"tcp6","dir":"out","ok":true,"detail":"x","if":"en0","extra":1}"#);
        assert_eq!(
            r,
            Msg::Result { method: "tcp6".into(), set: String::new(), dir: "out".into(), ok: true, detail: "x".into(), iface: Some("en0".into()), status: None, relay: None }
        );
        assert_eq!(decode(r#"{"t":"something-new","x":1}"#), Msg::Unknown);
        assert_eq!(decode("not json"), Msg::Unknown);
        let m = decode(r#"{"t":"metrics","method":"udp","set":"same","ok":true,"side":"phone","out":{"throughput_mbps":12.5},"rtt":{"p99_ms":9},"in":null}"#);
        match m {
            Msg::Metrics { m, set, .. } => assert_eq!((m.out.unwrap().throughput_mbps, m.rtt.unwrap().p99_ms, set.as_str()), (Some(12.5), Some(9.0), "same")),
            _ => panic!("{m:?}"),
        }
        let a = decode(r#"{"t":"ack","of":"choose","method":"tcp","ok":true,"detail":"stored"}"#);
        assert!(matches!(a, Msg::Ack { ok: Some(true), .. }));
        let b = decode(r#"{"t":"blob","side":"phone","data":{"same":{"t":"info"},"diff":{"t":"info"}}}"#);
        assert!(matches!(b, Msg::Blob { .. }));
        assert_eq!(encode(&Msg::Bye), "{\"t\":\"bye\"}\n");
        // profile messages
        let p = WireProfile {
            id: "7b0f".into(),
            name: "Home".into(),
            active: true,
            network: serde_json::json!({"label": "Home", "kind": "wifi"}),
            link: Some(serde_json::json!({"method": {"set": "same", "name": "tcp"}})),
            transport: Some("wired".into()),
            created_ms: 1,
            updated_ms: 2,
            last_used_ms: 3,
        };
        let line = encode(&Msg::Profile(p.clone()));
        assert!(line.starts_with("{\"t\":\"profile\",\"id\":\"7b0f\",\"name\":\"Home\",\"active\":true"), "{line}");
        assert_eq!(decode(&line), Msg::Profile(p.clone()));
        assert_eq!(encode(&Msg::ProfileAck { id: "7b0f".into(), ok: true, detail: "stored".into() }), "{\"t\":\"profile_ack\",\"id\":\"7b0f\",\"ok\":true,\"detail\":\"stored\"}\n");
        assert_eq!(decode(r#"{"t":"profile_ack","id":"a","ok":false}"#), Msg::ProfileAck { id: "a".into(), ok: false, detail: String::new() });
        assert_eq!(encode(&Msg::ForgetProfile { id: "a".into() }), "{\"t\":\"forget_profile\",\"id\":\"a\"}\n");
        let list = encode(&Msg::Profiles { list: vec![p.clone()], active: Some("7b0f".into()) });
        assert_eq!(decode(&list), Msg::Profiles { list: vec![p], active: Some("7b0f".into()) });
        let c = decode(r#"{"t":"choose","method":null,"addr":null}"#);
        assert!(matches!(c, Msg::Choose { method: None, .. }));
    }
}
