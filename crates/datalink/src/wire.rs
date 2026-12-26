//! The data link's wire format: the preamble, the phone's one-byte answer and the
//! control frames. Same bytes on every transport.

use serde::{Deserialize, Serialize};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: [u8; 4] = *b"TDL1";
/// The phone's data port: over usbmux and on the phone's network addresses.
pub const DATA_PORT: u16 = 47140;
pub const VERSION: u32 = 1;
pub const PREAMBLE_LEN: usize = 4 + 1 + 32 + 8 + 4;
pub const INITIAL_WINDOW: u32 = 256 * 1024;
pub const MAX_FRAME_HIGH: usize = 16 * 1024;
pub const MAX_FRAME_LOW: usize = 4 * 1024;
/// Largest payload accepted; anything bigger is a broken peer.
pub const MAX_PAYLOAD: u32 = 1 << 20;
pub const SPEED_SERVICE: &str = "_speed";
/// The link probe's coordination (newline JSON, as on the phone's port 47130) carried on the data
/// link: the phone hands each channel to its probe host. Lets the probe run with only Wi-Fi up.
pub const PROBE_SERVICE: &str = "_probe";

pub const KIND_CONTROL: u8 = 0;
pub const KIND_STREAM: u8 = 1;

pub mod ty {
    pub const HELLO: u8 = 1;
    pub const HELLO_ACK: u8 = 2;
    pub const PING: u8 = 3;
    pub const PONG: u8 = 4;
    pub const BYE: u8 = 5;
    pub const OPEN: u8 = 6;
    pub const OPEN_OK: u8 = 7;
    pub const OPEN_ERR: u8 = 8;
    pub const DATA: u8 = 9;
    pub const CLOSE: u8 = 10;
    pub const CREDIT: u8 = 11;
    pub const SPEED: u8 = 12;
    /// phone to PC: its service list changed after `hello_ack`
    pub const SERVICES: u8 = 13;
    /// PC to phone: the transport's speed figure, at session start and on every change
    pub const LINK: u8 = 14;
    /// phone to PC: its own Wi-Fi, cellular, wired or Bluetooth state, at session start and on
    /// every change
    pub const NET: u8 = 15;
    /// PC to phone: the Bluetooth link is down; get it up (frame
    /// [`super::PairBluetooth`])
    pub const PAIR_BT: u8 = 16;
    /// phone to PC: how that request goes (frame [`super::PairBluetoothState`])
    pub const PAIR_BT_STATE: u8 = 17;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Realtime,
    Interactive,
    Bulk,
}

impl Priority {
    /// Scheduler lane; 0 is control.
    pub fn lane(self) -> usize {
        match self {
            Priority::Realtime => 1,
            Priority::Interactive => 2,
            Priority::Bulk => 3,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub v: u32,
    pub pc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_id: Option<String>,
    pub transport: String,
    pub session: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HelloAck {
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub phone_id: String,
    #[serde(default)]
    pub services: Vec<String>,
}

/// Frame 13: the phone's whole service list, as in `hello_ack`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Services {
    #[serde(default)]
    pub services: Vec<String>,
}

/// Frame 14: what the PC rates the session's transport at.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkFigure {
    pub bytes_per_sec: u64,
    /// false: the saved figure or the class guess, before this session's speed test
    #[serde(default)]
    pub measured: bool,
}

/// Frame 15: which of the phone's own interfaces are there. A change runs the workflow of what
/// changed: `wired` the wired one, `bluetooth` the Bluetooth one, `wifi`, `cellular` or `wifi_net`
/// the Wi-Fi one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneNet {
    #[serde(default)]
    pub wifi: bool,
    #[serde(default)]
    pub cellular: bool,
    /// a wired network interface (Ethernet adapter); the cable itself shows as the wired transport
    #[serde(default)]
    pub wired: bool,
    /// the phone's Bluetooth is powered on (and the data side is enabled)
    #[serde(default)]
    pub bluetooth: bool,
    /// The phone's Wi-Fi network (its IPv4 subnet, `192.168.1.0/24`), so a move from one Wi-Fi to
    /// another is a change too. None: no Wi-Fi address, or a phone build from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_net: Option<String>,
    /// The phone's Bluetooth manager state: `on`, `off`, `resetting`, `unauthorized`,
    /// `unsupported` or `unknown`. None: a phone build from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble: Option<String>,
    /// A PC is subscribed to the phone's Tetherly service (coordination or data).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble_central: Option<bool>,
    /// Bumped on every Bluetooth change the phone sees (state, a central connecting,
    /// subscribing, unsubscribing), so the PC never misses one between two equal reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble_seq: Option<u64>,
    /// The phone app is in front (informational: a short trip to Settings keeps it listening).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<bool>,
    /// The phone app's listeners are live. False: it is in the background past its keep-alive,
    /// iOS suspends it, and a probe now finds nothing (void, not a failure). None: an older build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listening: Option<bool>,
    /// The phone's Wi-Fi network's public IPv4 (STUN over Wi-Fi): with `wifi_net` the network's
    /// identity, since two routers often number their LANs alike (one router's two bands share
    /// it, and so share a cache). None: no answer, or an older build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_id: Option<String>,
}

/// Frame 16: the PC asks for the Bluetooth link, on its own while that link is down (sent over
/// the cable or Wi-Fi, the last link that worked). The phone turns Bluetooth on (asks the
/// user), then connects the Bluetooth link; it pairs with the PC's setup service (0xFFF0, this
/// `token`) only when `pair` says the PC has no bond and opened its pairing window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairBluetooth {
    /// tags the phone's answers to this request
    pub seq: u64,
    /// the PC has no bond with the phone and its setup service is advertising for one pairing
    #[serde(default)]
    pub pair: bool,
    /// the setup service's code (32 hex digits) to write, as setup's QR code carries it; empty
    /// when `pair` is false
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pc_name: String,
}

/// What the phone is doing about a [`PairBluetooth`] request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairBluetoothStep {
    /// Bluetooth is off on the phone: iOS's own alert (with its Settings button) asks the user
    /// to turn it on; the phone goes on by itself once it is on
    BluetoothOffPrompted,
    /// the phone connects the Bluetooth link with the bond it has
    Connecting,
    /// the phone runs setup's one pairing with the PC's setup service
    Pairing,
    Failed,
    /// a step from a newer phone build
    #[serde(other)]
    Unknown,
}

/// Frame 17: the phone's answer to [`PairBluetooth`], on every step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairBluetoothState {
    pub seq: u64,
    pub state: PairBluetoothStep,
    /// why it failed, in plain words for the PC's window
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bye {
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Open {
    pub service: String,
    pub priority: Priority,
    pub stream: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenErr {
    pub code: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Speed {
    pub dir: SpeedDir,
    pub bytes: u64,
    pub ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpeedDir {
    Up,
    Down,
}

pub struct Frame {
    pub ty: u8,
    pub channel: u32,
    pub payload: Vec<u8>,
}

pub fn encode(ty: u8, channel: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(9 + payload.len());
    b.push(ty);
    b.extend_from_slice(&channel.to_be_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    b.extend_from_slice(payload);
    b
}

pub fn encode_json<T: Serialize>(ty: u8, channel: u32, v: &T) -> Vec<u8> {
    encode(ty, channel, &serde_json::to_vec(v).unwrap_or_default())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Frame> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h).await?;
    let channel = u32::from_be_bytes([h[1], h[2], h[3], h[4]]);
    let len = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame of {len} bytes")));
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload).await?;
    Ok(Frame { ty: h[0], channel, payload })
}

pub fn preamble(kind: u8, token: &[u8; 32], session: u64, channel: u32) -> [u8; PREAMBLE_LEN] {
    let mut b = [0u8; PREAMBLE_LEN];
    b[..4].copy_from_slice(&MAGIC);
    b[4] = kind;
    b[5..37].copy_from_slice(token);
    b[37..45].copy_from_slice(&session.to_be_bytes());
    b[45..49].copy_from_slice(&channel.to_be_bytes());
    b
}

/// Sends the preamble and reads the phone's answer byte.
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, kind: u8, token: &[u8; 32], session: u64, channel: u32) -> io::Result<()> {
    s.write_all(&preamble(kind, token, session, channel)).await?;
    s.flush().await?;
    answer(s).await
}

/// The phone does not hold the token: it lost its copy of this network's profile (the app was
/// reinstalled or its data cleared), so the saved link can never come up again.
pub const TOKEN_REFUSED: &str = "the phone refused the token";

/// Reads the phone's one-byte answer to a preamble.
pub async fn answer<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<()> {
    let mut a = [0u8; 1];
    s.read_exact(&mut a).await?;
    let why = match a[0] {
        0 => return Ok(()),
        1 => TOKEN_REFUSED,
        2 => "the phone does not know this session",
        3 => "the phone is busy",
        _ => "the phone gave an unknown answer",
    };
    Err(io::Error::new(io::ErrorKind::ConnectionRefused, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        let p = preamble(KIND_STREAM, &[7; 32], 0x0102030405060708, 9);
        assert_eq!(&p[..5], b"TDL1\x01");
        assert_eq!(&p[37..45], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&p[45..], &[0, 0, 0, 9]);
        assert_eq!(encode(ty::PING, 0, &[1, 2]), vec![3, 0, 0, 0, 0, 0, 0, 0, 2, 1, 2]);
        assert_eq!(serde_json::to_string(&Priority::Realtime).unwrap(), "\"realtime\"");
    }

    #[test]
    fn pair_bluetooth_request_round_trips() {
        let r = PairBluetooth { seq: 7, pair: true, token: "0123456789abcdef0123456789abcdef".into(), pc_name: "DESK".into() };
        let f = encode_json(ty::PAIR_BT, 0, &r);
        assert_eq!(f[0], 16);
        let back: PairBluetooth = serde_json::from_slice(&f[9..]).unwrap();
        assert_eq!(back, r);
        // a reconnect only: no code on the wire
        let plain = serde_json::to_string(&PairBluetooth { seq: 1, ..Default::default() }).unwrap();
        assert_eq!(plain, r#"{"seq":1,"pair":false}"#);
    }

    #[test]
    fn pair_bluetooth_states_decode() {
        let s: PairBluetoothState = serde_json::from_str(r#"{"seq":3,"state":"bluetooth_off_prompted"}"#).unwrap();
        assert_eq!(s, PairBluetoothState { seq: 3, state: PairBluetoothStep::BluetoothOffPrompted, reason: None });
        let s: PairBluetoothState = serde_json::from_str(r#"{"seq":3,"state":"failed","reason":"no"}"#).unwrap();
        assert_eq!((s.state, s.reason.as_deref()), (PairBluetoothStep::Failed, Some("no")));
        for (w, st) in [("connecting", PairBluetoothStep::Connecting), ("pairing", PairBluetoothStep::Pairing), ("later", PairBluetoothStep::Unknown)] {
            let s: PairBluetoothState = serde_json::from_str(&format!(r#"{{"seq":1,"state":"{w}"}}"#)).unwrap();
            assert_eq!(s.state, st);
        }
        assert_eq!(
            serde_json::to_string(&PairBluetoothState { seq: 2, state: PairBluetoothStep::Pairing, reason: None }).unwrap(),
            r#"{"seq":2,"state":"pairing"}"#
        );
    }
}
