//! The receiver: RTSP control connections, the session (one at a time; a new phone takes over),
//! NTP timing, the audio sink and the mirror read loop.
//!
//! Latency: the mirror read thread does `read header -> read payload -> decrypt in place ->
//! Annex B in place -> decoder`, with no queue between and no lock on the way; the decoder
//! submits to the GPU and hands the picture to the present thread. The socket is drained
//! continuously, because iOS treats backpressure as a slow display and lowers the frame rate.

use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::Scope;
use std::time::{Duration, Instant};

use plist::{Dictionary, Value};

use crate::protocol::fairplay::{self, FpError, PlayFair};
use crate::protocol::info::{self, Display, Identity, InfoQuery};
use crate::protocol::mirror::{self, Codec, CodecConfig, Header, StreamCipherState, StreamFormat};
use crate::protocol::pairing::{self, PairVerify};
use crate::protocol::plistv::{self, uint};
use crate::protocol::rtsp::{self, Request, Response};
use crate::protocol::{keys, timing};

const POLL: Duration = Duration::from_millis(100);
const BPLIST: &str = "application/x-apple-binary-plist";
/// How long a new stream waits for the previous one's thread to hand back a fixed port.
const REBIND_WAIT: Duration = Duration::from_millis(400);
const STATS_EVERY: Duration = Duration::from_secs(5);
/// Keys of SETUP we use or know to be harmless; others are logged once (iOS drift warning).
const KNOWN_SETUP_KEYS: &[&str] = &[
    "ekey", "eiv", "et", "timingProtocol", "timingPort", "isScreenMirroringSession", "sessionUUID", "deviceID", "model", "name",
    "osVersion", "osBuildVersion", "osName", "macAddress", "sourceVersion", "streams", "timingPeerInfo", "timingPeerList",
    "groupUUID", "groupContainsGroupLeader", "isMultiSelectAirPlay", "senderSupportsRelay", "statsCollectionEnabled",
    "combinedGetInfoWithControlSetup", "keepAliveLowPower", "keepAliveSendStatsAsBody", "updateSessionRequest",
    "sessionCorrelationUUID",
];
/// A TEARDOWN this soon after the phone paused the stream (screen off) means it locked.
const LOCK_TEARDOWN_WINDOW: Duration = Duration::from_secs(15);

/// Fixed ports, so firewall rules can name them. 0 lets the OS pick (tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ports {
    /// TCP, RTSP control (advertised).
    pub rtsp: u16,
    /// TCP, mirroring data (type 110 dataPort).
    pub data: u16,
    /// UDP, our end of the NTP exchange.
    pub timing: u16,
    /// UDP, audio data; audio control is `audio + 1`. Received and dropped.
    pub audio: u16,
}

impl Default for Ports {
    fn default() -> Ports {
        // a side-by-side test copy (TETHERLY_INSTANCE) takes free ones
        use tetherly_windows::instance::port;
        Ports { rtsp: port(7000), data: port(7100), timing: port(7011), audio: port(6000) }
    }
}

impl Ports {
    pub fn audio_control(&self) -> u16 {
        if self.audio == 0 { 0 } else { self.audio + 1 }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub name: String,
    pub model: String,
    /// TXT `at` (icon class).
    pub device_type: Option<u8>,
    pub display: Display,
    pub hevc: bool,
    pub mac: [u8; 6],
    pub key_seed: [u8; 32],
    pub bind: IpAddr,
    pub ports: Ports,
    /// Advertise over mDNS (off for loopback tests).
    pub advertise: bool,
    /// Try DnsServiceRegister before the built-in responder.
    pub windows_mdns: bool,
    /// No request (feedback comes every 1 to 3 s) for this long while mirroring ends the session.
    pub feedback_timeout: Duration,
    /// Decode and play the audio stream. Off while mirroring: dropped, or not taken (see
    /// [`NoAudio`]). [`set_audio_override`] wins over it, live.
    pub play_audio: bool,
    /// Accept screen mirroring (stream 110). Off for the audio-only receiver: no video, no GPU.
    pub mirroring: bool,
    /// How a mirroring receiver with audio off keeps the phone's sound on the phone.
    pub no_audio: NoAudio,
}

/// iOS moves the phone's sound to the receiver as soon as the mirroring audio stream (SETUP
/// type 96) is set up; draining it silences the phone (what UxPlay and RPiPlay do with audio
/// off). With audio off the stream is not taken.
///
/// On iOS 26, Refuse ends the whole session within half a second (TEARDOWN right after the 453),
/// so the default is Omit: the phone re-sends SETUP 96 now and then (each answered the same way,
/// no stream is started) and keeps mirroring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoAudio {
    /// SETUP 96 answered 453 Not Enough Bandwidth (as stream 110 is in audio-only mode).
    Refuse,
    /// SETUP 96 answered 200 with no type 96 entry in `streams`. iOS still moves its sound to
    /// the receiver (its volume follows the receiver), so the phone goes quiet.
    Omit,
    /// While audio is off at start, no audio feature bits (9, 11, 30) and no RAOP
    /// service are advertised, so iOS never asks for audio; a SETUP 96 that comes anyway is
    /// answered as in Omit (a 453 ends the whole mirroring session).
    Features,
    /// The default: take the stream and drop it (the phone goes silent while mirroring). iOS
    /// 26 activates a mirror for Screen, Audio and Playback together and does not allow screen
    /// without audio ("Allowing seperate audio / screen on iOS = NO"): with audio missing its
    /// routing manager ends the session at its 64 s activation timeout.
    Drain,
}

impl NoAudio {
    /// `TETHERLY_AIRPLAY_NO_AUDIO=refuse|omit|features|drain`, for trying each on the phone.
    pub fn from_env() -> NoAudio {
        NoAudio::parse(&std::env::var("TETHERLY_AIRPLAY_NO_AUDIO").unwrap_or_default())
    }
    pub fn parse(v: &str) -> NoAudio {
        match v.trim().to_ascii_lowercase().as_str() {
            "refuse" => NoAudio::Refuse,
            "omit" => NoAudio::Omit,
            "features" => NoAudio::Features,
            _ => NoAudio::Drain,
        }
    }
}

/// 0: none, 1: off, 2: on. Set by the mirror window, which owns the audio choice while open.
static AUDIO_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// The mirror window's audio choice (None: the row's Play audio setting). Read at each SETUP
/// 96 and for every packet of the audio stream: with [`NoAudio::Drain`] (the default) the
/// stream is always taken, so a change plays or drops the sound at once, mid-session.
pub fn set_audio_override(on: Option<bool>) {
    AUDIO_OVERRIDE.store(match on { None => 0, Some(false) => 1, Some(true) => 2 }, Ordering::SeqCst);
}

pub fn wants_audio(cfg: &Config) -> bool {
    match AUDIO_OVERRIDE.load(Ordering::SeqCst) {
        1 => false,
        2 => true,
        _ => cfg.play_audio,
    }
}

/// What a SETUP of stream 96 gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSetup {
    Play,
    Drain,
    Refuse,
    Omit,
}

/// The audio-only receiver always plays: the phone picked it as its audio output.
pub fn audio_setup(mirroring: bool, want: bool, no_audio: NoAudio) -> AudioSetup {
    match (mirroring && !want, no_audio) {
        (false, _) => AudioSetup::Play,
        (true, NoAudio::Drain) => AudioSetup::Drain,
        (true, NoAudio::Omit | NoAudio::Features) => AudioSetup::Omit,
        (true, NoAudio::Refuse) => AudioSetup::Refuse,
    }
}

/// Feature bits 9 (Audio), 11 (AudioRedundant) and 30 (RAOP).
pub const AUDIO_FEATURE_BITS: u64 = (1 << 9) | (1 << 11) | (1 << 30);

impl Default for Config {
    fn default() -> Config {
        let s = crate::settings::Settings::default();
        Config {
            name: s.name.clone(),
            model: s.model(),
            device_type: s.device_type(),
            display: Display { width: s.width, height: s.height, max_fps: s.max_fps, refresh_hz: s.refresh_hz, overscanned: false },
            hevc: s.hevc,
            mac: [2, 0x11, 0x22, 0x33, 0x44, 0x55],
            key_seed: [7; 32],
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            ports: Ports::default(),
            advertise: true,
            windows_mdns: true,
            feedback_timeout: Duration::from_secs(30),
            play_audio: true,
            mirroring: true,
            no_audio: NoAudio::Drain,
        }
    }
}

/// Per frame facts for the video sink.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameInfo {
    pub seq: u64,
    pub keyframe: bool,
    pub bytes: usize,
    pub ntp_raw: u64,
    /// QPC when the last byte was read and when the Annex B rewrite was done.
    pub t_last_byte: u64,
    pub t_annexb: u64,
}

/// Where decrypted video goes. Created on, used on and dropped on the mirror read thread.
pub trait VideoSink {
    /// Mirroring was set up and the phone is about to connect: build what does not depend on
    /// the codec now. Called once, before the first codec packet.
    fn prepare(&mut self) {}
    /// Every codec packet (start, rotation, resolution change, wake): reconfigure.
    fn codec(&mut self, cfg: &CodecConfig, fmt: StreamFormat) -> Result<(), String>;
    /// One access unit, Annex B, parameter sets not repeated; `starts` holds the offset of each
    /// `00 00 01`.
    fn frame(&mut self, annexb: &[u8], starts: &[u32], info: &FrameInfo);
    fn paused(&mut self, _paused: bool) {}
    /// The user closed the window: end the stream.
    fn closed(&self) -> bool {
        false
    }
    /// A short description for the log (decoder and presenter).
    fn describe(&self) -> String {
        String::new()
    }
}

pub type VideoFactory = Arc<dyn Fn() -> Box<dyn VideoSink> + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Listening { rtsp_port: u16 },
    Log(String),
    /// Diagnostics for the log file only (every request and response).
    Debug(String),
    Warning(String),
    ClientConnected { peer: SocketAddr },
    SessionStarted { peer: SocketAddr },
    MirroringStarted { peer: SocketAddr, data_port: u16 },
    StreamFormat { codec: Codec, format: StreamFormat },
    Paused(bool),
    /// The phone locked (auto-lock): its screen went off and it tore the mirroring down right
    /// after. The mirror window says so until video returns.
    PhoneLocked,
    Timing(timing::TimingSample),
    Stats { fps: f64, frames: u64, age_ms: Option<f64>, bad_packets: u64 },
    MirroringStopped { frames: u64 },
    /// SET_PARAMETER now-playing metadata (DMAP) from the phone.
    NowPlaying(crate::audio::meta::NowPlaying),
    ClientDisconnected { peer: SocketAddr },
    Stopped,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub connections: u32,
    pub sessions: u32,
    pub mirror_streams: u32,
    pub frames: u64,
    pub keyframes: u64,
    pub bytes: u64,
    pub bad_packets: u64,
    pub codec: Option<Codec>,
    pub format: StreamFormat,
    pub fairplay_failures: u32,
}

type Events<'a> = &'a (dyn Fn(Event) + Sync);

struct Shared<'a> {
    cfg: &'a Config,
    stop: &'a AtomicBool,
    events: Events<'a>,
    video: VideoFactory,
    audio: Option<crate::audio::AudioFactory>,
    signing: pairing::Identity,
    id: Identity,
    txt_airplay: Vec<u8>,
    txt_raop: Vec<u8>,
    summary: Mutex<Summary>,
    /// The `done` flag of the session in progress; a new one ends it.
    active: Mutex<Option<Arc<AtomicBool>>>,
    /// The fixed-port sockets, held for the whole run and lent to one stream at a time.
    video_port: Pool<TcpListener>,
    timing_port: Pool<UdpSocket>,
    audio_ports: Pool<(UdpSocket, UdpSocket)>,
    unknown_logged: AtomicBool,
    seq: AtomicU64,
    /// When the phone last paused the mirror stream (screen off); None while video runs.
    paused_at: Mutex<Option<Instant>>,
}

impl Shared<'_> {
    fn emit(&self, e: Event) {
        (self.events)(e);
    }
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    fn stat(&self, f: impl FnOnce(&mut Summary)) {
        f(&mut self.summary.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

fn uuid_from(seed: &[u8], tag: &str) -> String {
    let x = info::hex(&keys::sha512_16(&[tag.as_bytes(), seed]));
    format!("{}-{}-{}-{}-{}", &x[0..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32])
}

/// Audio is off and the receiver says so up front (the Features mode).
pub fn audio_hidden(cfg: &Config) -> bool {
    cfg.mirroring && cfg.no_audio == NoAudio::Features && !wants_audio(cfg)
}

/// What the Features mode hides: `TETHERLY_AIRPLAY_HIDE=bits|raop|both` (default bits). With
/// both, iOS 26 left the receiver out of the Screen Mirroring list.
fn hide_what() -> (bool, bool) {
    match std::env::var("TETHERLY_AIRPLAY_HIDE").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "raop" => (false, true),
        "both" => (true, true),
        _ => (true, false),
    }
}

fn hide_bits(cfg: &Config) -> bool {
    audio_hidden(cfg) && hide_what().0
}

fn hide_raop(cfg: &Config) -> bool {
    audio_hidden(cfg) && hide_what().1
}

/// The identity, TXT records and advertised services for a config.
pub fn identity(cfg: &Config) -> (Identity, pairing::Identity) {
    let signing = pairing::Identity::from_seed(cfg.key_seed);
    let name = crate::settings::fit_name(&cfg.name, crate::settings::NAME_MAX_BYTES);
    let id = Identity {
        device_id: cfg.mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
        features: if hide_bits(cfg) {
            info::features(cfg.hevc) & !AUDIO_FEATURE_BITS
        } else {
            info::features(cfg.hevc)
        },
        pk: signing.public(),
        pi: uuid_from(&cfg.mac, "pi"),
        source_version: info::source_version(&cfg.model).to_string(),
        model: cfg.model.clone(),
        device_type: cfg.device_type,
        name,
    };
    (id, signing)
}

pub fn service_set(cfg: &Config, rtsp_port: u16) -> crate::mdns::ServiceSet {
    let (id, _) = identity(cfg);
    let mac_hex: String = cfg.mac.iter().map(|b| format!("{b:02X}")).collect();
    crate::mdns::ServiceSet {
        // the RAOP label `<12 hex>@<name>` must fit 63 bytes too
        raop_name: crate::settings::fit_name(&id.name, crate::settings::RAOP_NAME_MAX_BYTES),
        name: id.name.clone(),
        host_base: format!("Tetherly-{}", &mac_hex[6..]),
        mac_hex,
        port: rtsp_port,
        airplay_txt: info::airplay_txt(&id),
        raop_txt: info::raop_txt(&id),
        raop: !hide_raop(cfg),
    }
}

/// A fixed-port socket the receiver binds at start and keeps for its whole run, lent to one
/// stream thread at a time; the [`Lease`] puts it back when that thread lets go. Binding per
/// SETUP lost TCP 7100: the TCP dynamic port range may start at 1024, so any outgoing
/// connection can take a fixed port as its ephemeral one (the phone then never reaches the
/// fallback port, which the firewall rules do not cover, and mirroring stays black).
struct Pool<T> {
    slot: Mutex<Slot<T>>,
}

enum Slot<T> {
    /// The fixed port was busy at start; each take tries it again.
    Unbound,
    Here(T),
    /// Lent to a stream thread.
    Out,
}

impl<T> Pool<T> {
    fn new(bound: Option<T>) -> Pool<T> {
        Pool { slot: Mutex::new(bound.map_or(Slot::Unbound, Slot::Here)) }
    }

    /// The pooled socket, waiting up to `wait` for the previous stream's thread to hand it back
    /// (it polls its done flag every 2 to 50 ms). `fixed` binds the configured port when the pool
    /// has none yet; after `wait`, `any` binds an OS-picked port that is not pooled.
    fn take(&self, wait: Duration, fixed: impl Fn() -> io::Result<T>, any: impl FnOnce() -> io::Result<T>) -> io::Result<Lease<'_, T>> {
        let end = Instant::now() + wait;
        loop {
            {
                let mut g = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                match std::mem::replace(&mut *g, Slot::Out) {
                    Slot::Here(x) => return Ok(Lease { pool: Some(self), item: Some(x) }),
                    Slot::Unbound => match fixed() {
                        Ok(x) => return Ok(Lease { pool: Some(self), item: Some(x) }),
                        Err(_) => *g = Slot::Unbound,
                    },
                    Slot::Out => {}
                }
            }
            if Instant::now() >= end {
                return any().map(|x| Lease { pool: None, item: Some(x) });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A socket lent by a [`Pool`] (returned on drop) or one of its own (closed on drop).
struct Lease<'a, T> {
    pool: Option<&'a Pool<T>>,
    item: Option<T>,
}

impl<T> std::ops::Deref for Lease<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.item.as_ref().expect("lease holds its socket until dropped")
    }
}

impl<T> Drop for Lease<'_, T> {
    fn drop(&mut self) {
        if let (Some(p), Some(x)) = (self.pool, self.item.take()) {
            *p.slot.lock().unwrap_or_else(|e| e.into_inner()) = Slot::Here(x);
        }
    }
}

fn listen_video(ip: IpAddr, port: u16) -> io::Result<TcpListener> {
    let l = TcpListener::bind((ip, port))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

fn audio_pair(ip: IpAddr, ports: &Ports) -> io::Result<(UdpSocket, UdpSocket)> {
    Ok((UdpSocket::bind((ip, ports.audio))?, UdpSocket::bind((ip, ports.audio_control()))?))
}

/// Drops datagrams a previous session left in the socket.
fn drain_udp(sock: &UdpSocket) {
    if sock.set_nonblocking(true).is_ok() {
        let mut buf = [0u8; 2048];
        while sock.recv_from(&mut buf).is_ok() {}
        let _ = sock.set_nonblocking(false);
    }
}

/// Runs the receiver until `stop`. Blocks; every worker thread ends before it returns.
/// `audio`: where decoded audio goes (None: drained, as with `play_audio` off).
pub fn run(cfg: &Config, stop: &AtomicBool, video: VideoFactory, audio: Option<crate::audio::AudioFactory>, events: Events<'_>) -> Result<Summary, String> {
    let listener = TcpListener::bind((cfg.bind, cfg.ports.rtsp)).map_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            format!("TCP port {} is in use (another AirPlay receiver?)", cfg.ports.rtsp)
        } else {
            format!("cannot listen on TCP port {}: {e}", cfg.ports.rtsp)
        }
    })?;
    // RTSP replies are small writes; Nagle would hold them back
    let _ = socket2::SockRef::from(&listener).set_tcp_nodelay(true);
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let rtsp_port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let (id, signing) = identity(cfg);
    let sh = Shared {
        cfg,
        stop,
        events,
        video,
        audio,
        txt_airplay: info::txt_rdata(&info::airplay_txt(&id)),
        txt_raop: info::txt_rdata(&info::raop_txt(&id)),
        signing,
        id,
        summary: Mutex::new(Summary::default()),
        active: Mutex::new(None),
        // bound now, while nothing else of ours holds them; a busy one is retried at SETUP
        video_port: Pool::new(cfg.mirroring.then(|| listen_video(cfg.bind, cfg.ports.data).ok()).flatten()),
        timing_port: Pool::new(UdpSocket::bind((cfg.bind, cfg.ports.timing)).ok()),
        audio_ports: Pool::new(audio_pair(cfg.bind, &cfg.ports).ok()),
        unknown_logged: AtomicBool::new(false),
        seq: AtomicU64::new(0),
        paused_at: Mutex::new(None),
    };
    sh.emit(Event::Listening { rtsp_port });

    // the advertiser's lines are passed on from this thread, which owns `events`
    let adv_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let advertiser = cfg.advertise.then(|| {
        let l2 = adv_lines.clone();
        crate::mdns::Advertiser::start(service_set(cfg, rtsp_port), cfg.windows_mdns, Arc::new(move |s: &str| {
            l2.lock().unwrap_or_else(|e| e.into_inner()).push(s.to_string());
        }))
    });
    let flush_adv = || {
        for l in std::mem::take(&mut *adv_lines.lock().unwrap_or_else(|e| e.into_inner())) {
            events(Event::Log(l));
        }
    };

    std::thread::scope(|s| {
        let sh = &sh;
        while !sh.stopping() {
            flush_adv();
            match listener.accept() {
                Ok((sock, peer)) => {
                    s.spawn(move || handle_conn(s, sh, sock, peer));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    sh.emit(Event::Warning(format!("accept failed: {e}")));
                    std::thread::sleep(POLL);
                }
            }
        }
        if let Some(d) = sh.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
            d.store(true, Ordering::Relaxed);
        }
    });
    drop(advertiser);
    flush_adv();
    sh.emit(Event::Stopped);
    Ok(std::mem::take(&mut *sh.summary.lock().unwrap_or_else(|e| e.into_inner())))
}

/// Per control connection state.
struct Conn {
    peer: SocketAddr,
    fairplay: PlayFair,
    verify: PairVerify,
    session_key: Option<[u8; 16]>,
    /// Ends this session's threads (set by TEARDOWN, a takeover, or the connection closing).
    done: Arc<AtomicBool>,
    timing_port: Option<u16>,
    offset: Arc<AtomicI64>,
    mirror_done: Vec<Arc<AtomicBool>>,
    audio_done: Vec<Arc<AtomicBool>>,
    last_request: Instant,
    session: bool,
    /// fp-setup, SETUP or a pairing request was seen.
    setup_started: bool,
    /// The phone opened the video connection.
    video_started: Arc<AtomicBool>,
    eiv: Option<[u8; 16]>,
    volume: Arc<crate::audio::Volume>,
    /// The sender's volume in dB from its last SET_PARAMETER, for GET_PARAMETER.
    volume_db: Option<f32>,
    /// A FLUSH's sequence number for the audio thread.
    flush: Arc<Mutex<Option<u16>>>,
    /// SETUP 96 was declined once (logged once).
    audio_refused: bool,
}

impl Conn {
    fn mirroring(&self) -> bool {
        !self.mirror_done.is_empty()
    }
}

fn handle_conn<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, mut sock: TcpStream, peer: SocketAddr) {
    sh.stat(|x| x.connections += 1);
    sh.emit(Event::ClientConnected { peer });
    // accepted sockets inherit non-blocking mode on Windows
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_nodelay(true);
    let _ = sock.set_read_timeout(Some(POLL));
    let mut conn = Conn {
        peer,
        fairplay: PlayFair::default(),
        verify: PairVerify::default(),
        session_key: None,
        done: Arc::new(AtomicBool::new(false)),
        timing_port: None,
        offset: Arc::new(AtomicI64::new(i64::MIN)),
        mirror_done: Vec::new(),
        audio_done: Vec::new(),
        last_request: Instant::now(),
        session: false,
        setup_started: false,
        video_started: Arc::new(AtomicBool::new(false)),
        eiv: None,
        volume: Arc::new(crate::audio::Volume::default()),
        volume_db: None,
        flush: Arc::new(Mutex::new(None)),
        audio_refused: false,
    };
    let mut buf = Vec::new();
    let server = sh.id.source_version.clone();
    loop {
        let done = conn.done.clone();
        let mirroring = conn.mirroring();
        let last = conn.last_request;
        let mut silent = false;
        let r = rtsp::read_request(&mut sock, &mut buf, &mut || {
            if mirroring && last.elapsed() > sh.cfg.feedback_timeout {
                silent = true;
            }
            sh.stopping() || done.load(Ordering::Relaxed) || silent
        });
        match r {
            Ok(Some(req)) => {
                // replaced by another phone's session: close without answering
                if conn.done.load(Ordering::Relaxed) {
                    break;
                }
                conn.last_request = Instant::now();
                let resp = handle_request(s, sh, &mut conn, &req);
                sh.emit(Event::Debug(format!("{} {} {} [{}] {}B -> {}", peer, req.method, req.uri, header_summary(&req), req.body.len(), resp.status)));
                if resp.status >= 400 && conn.setup_started {
                    third_party_hint(sh, &format!("{} {} was answered with {}", req.method, req.path(), resp.status));
                }
                if rtsp::write_response(&mut sock, &req, &resp, &server).is_err() || resp.close {
                    break;
                }
            }
            Ok(None) => {
                if silent {
                    sh.emit(Event::Warning(format!("no feedback from the phone for {:.0} s; ending the session", sh.cfg.feedback_timeout.as_secs_f64())));
                }
                break;
            }
            Err(e) => {
                sh.emit(Event::Warning(format!("control connection: {e}")));
                break;
            }
        }
    }
    if conn.setup_started && !conn.video_started.load(Ordering::Relaxed) {
        third_party_hint(sh, "the phone left during setup, before video started");
    }
    end_session(sh, &mut conn);
    sh.emit(Event::ClientDisconnected { peer });
}

fn end_session(sh: &Shared, conn: &mut Conn) {
    conn.done.store(true, Ordering::Relaxed);
    conn.mirror_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    conn.audio_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    let mut a = sh.active.lock().unwrap_or_else(|e| e.into_inner());
    if a.as_ref().is_some_and(|d| Arc::ptr_eq(d, &conn.done)) {
        *a = None;
    }
}

fn header_summary(req: &Request) -> String {
    req.headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("content-length"))
        .map(|(k, v)| format!("{k}={}", v.chars().take(60).collect::<String>()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Requests a mirroring sender makes on this path; anything else is worth a note.
const KNOWN_PATHS: &[&str] = &["/info", "/fp-setup", "/pair-setup", "/pair-verify", "/feedback", "/audioMode", "/command"];

/// With a third-party icon class (`at` 1 to 3) iOS may expect authentication this receiver does
/// not do. No automatic switch: the log says what to change.
fn third_party_hint(sh: &Shared, what: &str) {
    if info::third_party_class(sh.id.device_type) {
        sh.emit(Event::Warning(format!(
            "{what} with the {} icon class (at={}); if mirroring keeps failing, set Icon to Apple TV in the AirPlay settings",
            match sh.id.device_type { Some(1) => "TV", Some(2) => "TV with box", _ => "streaming stick" },
            sh.id.device_type.unwrap_or(0)
        )));
    }
}

fn warn(sh: &Shared, msg: String, r: Response) -> Response {
    sh.emit(Event::Warning(msg));
    r
}

fn handle_request<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, req: &Request) -> Response {
    let path = req.path();
    if req.method == "SETUP" || path == "/fp-setup" || path.starts_with("/pair") || path.starts_with("/auth") {
        conn.setup_started = true;
    }
    if req.method == "POST" && !KNOWN_PATHS.contains(&path) {
        third_party_hint(sh, &format!("the phone asked for POST {path}, which this receiver does not implement"));
    }
    let r = match (req.method.as_str(), req.path()) {
        ("OPTIONS", _) => Response::ok().header("Public", "SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET"),
        ("GET", "/info") => {
            let q = InfoQuery::from_request(&req.uri, &req.body, req.header("CSeq").is_some());
            Response::ok().with_body(BPLIST, info::info_reply(&sh.id, &sh.cfg.display, &sh.txt_airplay, &sh.txt_raop, q))
        }
        ("POST", "/pair-setup") => match pairing::pair_setup(&sh.signing, &req.body) {
            Ok(b) => Response::ok().with_body("application/octet-stream", b),
            Err(e) => warn(sh, e, Response::error(400, "Bad Request")),
        },
        ("POST", "/pair-verify") => match conn.verify.handle(&sh.signing, &req.body) {
            Ok(b) => Response::ok().with_body("application/octet-stream", b),
            Err(e) => warn(sh, e, Response::error(470, "Connection Authorization Required")).closing(),
        },
        ("POST", "/fp-setup") => match conn.fairplay.setup(&req.body) {
            Ok(b) => Response::ok().with_body("application/octet-stream", b),
            Err(e @ FpError::Version(_)) => {
                sh.stat(|x| x.fairplay_failures += 1);
                warn(sh, e.to_string(), Response::error(501, "Not Implemented"))
            }
            Err(e) => {
                sh.stat(|x| x.fairplay_failures += 1);
                warn(sh, e.to_string(), Response::error(400, "Bad Request"))
            }
        },
        ("SETUP", _) => setup(s, sh, conn, req),
        // only steers audio playout; video is shown as it arrives
        ("RECORD", _) => return Response::ok().header("Audio-Latency", "0").header("Audio-Jack-Status", "connected; type=analog"),
        ("GET_PARAMETER", _) => get_parameter(req, conn.volume_db),
        ("TEARDOWN", _) => teardown(sh, conn, req),
        ("SET_PARAMETER", _) => {
            let body = String::from_utf8_lossy(&req.body);
            if req.header("Content-Type").is_some_and(|c| c.starts_with("text/parameters"))
                && let Some(db) = crate::audio::meta::parse_volume(&body)
            {
                let g = crate::audio::meta::gain_of_db(db);
                conn.volume_db = Some(db);
                conn.volume.set(g);
                sh.emit(Event::Debug(format!("volume {} (gain {g:.3})", body.trim())));
            } else if req.header("Content-Type").is_some_and(|c| c.starts_with("application/x-dmap-tagged")) {
                let np = crate::audio::meta::parse_dmap(&req.body);
                if !np.is_empty() {
                    sh.emit(Event::NowPlaying(np));
                }
            }
            Response::ok()
        }
        ("FLUSH", _) => {
            if let Some(seq) = req.header("RTP-Info").and_then(crate::audio::parse_flush_seq) {
                *conn.flush.lock().unwrap_or_else(|e| e.into_inner()) = Some(seq);
            }
            Response::ok()
        }
        ("POST", "/audioMode") => {
            if let Ok(d) = plistv::parse_dict(&req.body) {
                sh.emit(Event::Debug(format!("audio mode {}", plistv::get_str(&d, "audioMode").unwrap_or("?"))));
            }
            Response::ok()
        }
        // SET_PARAMETER, FLUSH, POST /feedback, /audioMode, /command: nothing to do but answer
        _ => Response::ok(),
    };
    if (200..300).contains(&r.status) { r.header("Audio-Jack-Status", "connected; type=digital") } else { r }
}

/// As UxPlay's raop_handler_get_parameter: a `text/parameters` body of `volume\r\n` gets the
/// connection's volume in dB (0.0 before the phone set one); anything else an empty 200.
fn get_parameter(req: &Request, volume_db: Option<f32>) -> Response {
    let Some(ct) = req.header("Content-Type") else {
        return Response::error(451, "Parameter Not Understood");
    };
    if ct.starts_with("text/parameters") && req.body.starts_with(b"volume\r\n") {
        let body = format!("volume: {:9.6}\r\n", volume_db.unwrap_or(0.0));
        return Response::ok().with_body("text/parameters", body.into_bytes());
    }
    Response::ok()
}

fn setup<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, req: &Request) -> Response {
    let body = match plistv::parse_dict(&req.body) {
        Ok(d) => d,
        Err(e) => return warn(sh, format!("SETUP: {e}"), Response::error(400, "Bad Request")),
    };
    sh.emit(Event::Debug(format!("SETUP keys: {}", body.keys().map(String::as_str).collect::<Vec<_>>().join(", "))));
    if !sh.unknown_logged.load(Ordering::Relaxed) {
        let unknown: Vec<&str> = body.keys().map(String::as_str).filter(|k| !KNOWN_SETUP_KEYS.contains(k)).collect();
        if !unknown.is_empty() && !sh.unknown_logged.swap(true, Ordering::Relaxed) {
            sh.emit(Event::Log(format!("SETUP has keys this receiver does not use: {}", unknown.join(", "))));
        }
    }
    let mut reply = Dictionary::new();

    let ekey = plistv::get_data(&body, "ekey");
    let eiv = plistv::get_data(&body, "eiv");
    if ekey.is_some() || eiv.is_some() {
        let (Some(ekey), Some(eiv)) = (ekey, eiv) else {
            return warn(sh, "SETUP with only one of ekey and eiv".into(), Response::error(400, "Bad Request"));
        };
        if ekey.len() != fairplay::EKEY_LEN || eiv.len() != fairplay::EIV_LEN {
            return warn(sh, format!("SETUP ekey of {} bytes and eiv of {}", ekey.len(), eiv.len()), Response::error(400, "Bad Request"));
        }
        conn.eiv = eiv.try_into().ok();
        match conn.fairplay.decrypt_key(ekey) {
            Ok(k) => conn.session_key = Some(keys::session_key(&k, conn.verify.secret.as_ref())),
            Err(e) => {
                sh.stat(|x| x.fairplay_failures += 1);
                return warn(sh, format!("FairPlay: {e}"), Response::error(400, "Bad Request"));
            }
        }
        start_session(sh, conn);
        if let Some(p) = plistv::get_str(&body, "timingProtocol")
            && p != "NTP"
        {
            sh.emit(Event::Warning(format!("the phone asked for {p} timing; only NTP is supported")));
        }
    }

    if let Some(remote) = plistv::get_int(&body, "timingPort") {
        let port = match conn.timing_port {
            Some(p) => p,
            None => match start_timing(s, sh, conn, remote.clamp(0, 65535) as u16) {
                Ok(p) => p,
                Err(e) => return warn(sh, format!("timing socket: {e}"), Response::error(500, "Internal Server Error")),
            },
        };
        reply.insert("timingPort".into(), uint(port as u64));
        reply.insert("eventPort".into(), uint(0));
    }

    if let Some(streams) = body.get("streams").and_then(Value::as_array) {
        let mut out = Vec::new();
        // a SETUP that also carries the video must not fail for the audio
        let with_video = streams.iter().any(|st| st.as_dictionary().and_then(|d| plistv::get_int(d, "type")) == Some(110));
        for st in streams {
            let Some(d) = st.as_dictionary() else { continue };
            match plistv::get_int(d, "type") {
                Some(110) if !sh.cfg.mirroring => {
                    return warn(sh, "the phone asked for screen mirroring; this receiver plays audio only (start the AirPlay row to mirror)".into(), Response::error(453, "Not Enough Bandwidth"));
                }
                Some(110) => {
                    let Some(sk) = conn.session_key else {
                        return warn(sh, "mirroring SETUP before the key".into(), Response::error(400, "Bad Request"));
                    };
                    let Some(id) = plistv::get_u64_bits(d, "streamConnectionID") else {
                        return warn(sh, "mirroring SETUP without streamConnectionID".into(), Response::error(400, "Bad Request"));
                    };
                    let latency_ms = plistv::get_int(d, "latencyMs").unwrap_or(0).clamp(0, 2000) as i64;
                    match start_mirror(s, sh, conn, &sk, id, latency_ms) {
                        Ok(port) => out.push(Value::Dictionary(plistv::dict(vec![("type", uint(110)), ("dataPort", uint(port as u64))]))),
                        Err(e) => return warn(sh, format!("data socket: {e}"), Response::error(500, "Internal Server Error")),
                    }
                }
                Some(96) => match audio_setup(sh.cfg.mirroring, wants_audio(sh.cfg), sh.cfg.no_audio) {
                    AudioSetup::Refuse if !with_video => {
                        if !conn.audio_refused {
                            conn.audio_refused = true;
                            sh.emit(Event::Log("audio is off: the phone keeps its sound (audio stream declined)".into()));
                        }
                        return Response::error(453, "Not Enough Bandwidth");
                    }
                    AudioSetup::Omit | AudioSetup::Refuse => {
                        if !conn.audio_refused {
                            conn.audio_refused = true;
                            sh.emit(Event::Log("audio is off: the phone keeps its sound (audio stream left out)".into()));
                        }
                    }
                    AudioSetup::Play | AudioSetup::Drain => match start_audio_sink(s, sh, conn, crate::audio::Format::from_setup(plistv::get_int(d, "ct"), plistv::get_int(d, "spf"))) {
                    Ok((data, control)) => out.push(Value::Dictionary(plistv::dict(vec![
                        ("type", uint(96)),
                        ("dataPort", uint(data as u64)),
                        ("controlPort", uint(control as u64)),
                    ]))),
                    Err(e) => return warn(sh, format!("audio socket: {e}"), Response::error(500, "Internal Server Error")),
                    },
                },
                t => sh.emit(Event::Warning(format!("SETUP of stream type {t:?} is not supported"))),
            }
        }
        reply.insert("streams".into(), Value::Array(out));
    } else if reply.is_empty() {
        reply.insert("eventPort".into(), uint(0));
    }
    Response::ok().with_body(BPLIST, plistv::dict_binary(reply))
}

/// This connection's session becomes the active one; any other ends.
fn start_session(sh: &Shared, conn: &mut Conn) {
    if conn.session {
        return;
    }
    conn.session = true;
    let prev = sh.active.lock().unwrap_or_else(|e| e.into_inner()).replace(conn.done.clone());
    if let Some(p) = prev {
        p.store(true, Ordering::Relaxed);
        sh.emit(Event::Log("a new mirroring session replaces the previous one".into()));
    }
    sh.stat(|x| x.sessions += 1);
    sh.emit(Event::SessionStarted { peer: conn.peer });
}

/// TEARDOWN with `streams` of type 96 and/or 110 stops those; with no streams (iOS 27 omits
/// TEARDOWN 110) or a body that does not parse, the whole session ends.
///
/// Every reply carries `Connection: close`, as UxPlay's raop_handler_teardown adds it to every
/// TEARDOWN; like UxPlay, only the typeless one makes this side close the connection, so a
/// TEARDOWN of the audio stream alone leaves the session and its video running.
fn teardown(sh: &Shared, conn: &mut Conn, req: &Request) -> Response {
    let types = if req.body.is_empty() {
        Vec::new()
    } else {
        match plistv::parse_dict(&req.body) {
            Ok(d) => {
                // what the phone said when it ended: the only clue to why a mirror stops
                sh.emit(Event::Log(format!("TEARDOWN from the phone: {d:?}")));
                plistv::stream_types(&d)
            }
            Err(e) => {
                sh.emit(Event::Warning(format!("TEARDOWN: {e}; ending the session")));
                Vec::new()
            }
        }
    };
    let ends_video = types.is_empty() || types.contains(&110);
    let paused = *sh.paused_at.lock().unwrap_or_else(|e| e.into_inner());
    let since_pause = paused.map(|t| t.elapsed());
    sh.emit(Event::Log(match since_pause {
        Some(d) => format!("TEARDOWN {}: the phone paused the stream (screen off) {:.1} s before", teardown_kind(&types), d.as_secs_f64()),
        None => format!("TEARDOWN {}: the stream was not paused (screen on)", teardown_kind(&types)),
    }));
    if ends_video && conn.mirroring() && locked_teardown(since_pause) {
        sh.emit(Event::PhoneLocked);
    }
    if types.is_empty() {
        end_session(sh, conn);
        return Response::ok().closing();
    }
    if types.contains(&110) {
        conn.mirror_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    }
    if types.contains(&96) {
        conn.audio_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    }
    Response::ok().header("Connection", "close")
}

fn teardown_kind(types: &[i128]) -> String {
    if types.is_empty() {
        "of the session".into()
    } else {
        format!("of stream {}", types.iter().map(i128::to_string).collect::<Vec<_>>().join(" and "))
    }
}

/// A TEARDOWN that ends the video this soon after a pause is the phone locking.
fn locked_teardown(since_pause: Option<Duration>) -> bool {
    since_pause.is_some_and(|d| d <= LOCK_TEARDOWN_WINDOW)
}

fn start_timing<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, remote_port: u16) -> io::Result<u16> {
    let (ip, fixed) = (sh.cfg.bind, sh.cfg.ports.timing);
    let sock = sh.timing_port.take(REBIND_WAIT, || UdpSocket::bind((ip, fixed)), || UdpSocket::bind((ip, 0)))?;
    drain_udp(&sock);
    let port = sock.local_addr()?.port();
    if sh.cfg.ports.timing != 0 && port != sh.cfg.ports.timing {
        sh.emit(Event::Warning(format!("UDP port {} is taken; timing uses {port}, which the firewall rules do not cover", sh.cfg.ports.timing)));
    }
    conn.timing_port = Some(port);
    let peer = SocketAddr::new(conn.peer.ip(), remote_port);
    let done = conn.done.clone();
    let offset = conn.offset.clone();
    s.spawn(move || {
        let end = timing::run_client(&sock, peer, &|| sh.stopping() || done.load(Ordering::Relaxed), &mut |t| {
            offset.store(t.offset_us, Ordering::Relaxed);
            sh.emit(Event::Timing(t));
        });
        if let timing::ClientEnd::NoReplies(n) = end {
            sh.emit(Event::Warning(format!("the phone answered none of the last {n} timing requests; ending the session (the phone is gone)")));
            // the control loop sees it within a poll and ends the session
            done.store(true, Ordering::Relaxed);
        }
    });
    Ok(port)
}

/// `latency_ms`: the stream's `latencyMs`. Video timestamps are presentation times that far
/// after capture (inferred: the stat read -90 ms with latencyMs 100).
fn start_mirror<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, session_key: &[u8; 16], id: u64, latency_ms: i64) -> io::Result<u16> {
    // a second SETUP 110 replaces the stream
    conn.mirror_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    let (ip, fixed) = (sh.cfg.bind, sh.cfg.ports.data);
    let listener = sh.video_port.take(REBIND_WAIT, || listen_video(ip, fixed), || listen_video(ip, 0))?;
    // the phone connects only after this SETUP's reply: anything queued now is stale
    while listener.accept().is_ok() {}
    let port = listener.local_addr()?.port();
    if sh.cfg.ports.data != 0 && port != sh.cfg.ports.data {
        sh.emit(Event::Warning(format!("TCP port {} is taken; video uses {port}, which the firewall rules do not cover", sh.cfg.ports.data)));
    }
    let (key, iv) = keys::stream_key_iv(session_key, id);
    let done = Arc::new(AtomicBool::new(false));
    conn.mirror_done.push(done.clone());
    let conn_done = conn.done.clone();
    let offset = conn.offset.clone();
    let video_started = conn.video_started.clone();
    s.spawn(move || {
        let ended = || sh.stopping() || done.load(Ordering::Relaxed) || conn_done.load(Ordering::Relaxed);
        // the sink lives on this thread; its window and presenter come up while the phone connects
        let mut sink = (sh.video)();
        sink.prepare();
        let (stream, peer) = loop {
            if ended() {
                return;
            }
            match listener.accept() {
                Ok(x) => break x,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => {
                    sh.emit(Event::Warning(format!("video accept failed: {e}")));
                    return;
                }
            }
        };
        // back to the pool for the next stream
        drop(listener);
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let sr = socket2::SockRef::from(&stream);
        // a large window lets a keyframe burst in without waiting for window updates
        let _ = sr.set_recv_buffer_size(4 << 20);
        let _ = sr.set_tcp_keepalive(&socket2::TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(10)));
        let _ = stream.set_read_timeout(Some(POLL));
        sh.stat(|x| x.mirror_streams += 1);
        video_started.store(true, Ordering::Relaxed);
        *sh.paused_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
        sh.emit(Event::MirroringStarted { peer, data_port: port });
        let mut st = StreamStats::new(offset, latency_ms * 1000);
        let r = serve_stream(stream, sink, &key, &iv, sh, &ended, &mut st);
        if let Err(e) = r {
            sh.emit(Event::Warning(format!("video stream: {e}")));
        }
        sh.emit(Event::MirroringStopped { frames: st.frames });
    });
    Ok(port)
}

/// The audio stream (type 96): played, or drained and dropped when there is no player
/// (UDP never pushes back).
fn start_audio_sink<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, format: Option<crate::audio::Format>) -> io::Result<(u16, u16)> {
    conn.audio_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    let (ip, fixed) = (sh.cfg.bind, &sh.cfg.ports);
    let socks = sh.audio_ports.take(REBIND_WAIT, || audio_pair(ip, fixed), || audio_pair(ip, &Ports { rtsp: 0, data: 0, timing: 0, audio: 0 }))?;
    drain_udp(&socks.0);
    drain_udp(&socks.1);
    let ports = (socks.0.local_addr()?.port(), socks.1.local_addr()?.port());
    if sh.cfg.ports.audio != 0 && ports.0 != sh.cfg.ports.audio {
        sh.emit(Event::Warning(format!("UDP ports {} and {} are taken; audio uses {} and {}, which the firewall rules do not cover", sh.cfg.ports.audio, sh.cfg.ports.audio_control(), ports.0, ports.1)));
    }
    let done = Arc::new(AtomicBool::new(false));
    conn.audio_done.push(done.clone());
    let conn_done = conn.done.clone();
    // playable with a key, a format we decode and an output; whether it plays is decided per
    // packet ([`wants_audio`]), so the mirror window's Audio button applies live both ways
    let play = match (&sh.audio, format, conn.session_key, conn.eiv) {
        (Some(f), Some(fmt), Some(k), Some(iv)) => Some((f.clone(), fmt, k, iv)),
        (Some(_), None, _, _) => {
            sh.emit(Event::Warning("the phone sent an audio format this receiver cannot decode; audio is off".into()));
            None
        }
        _ => None,
    };
    let (volume, flush, offset) = (conn.volume.clone(), conn.flush.clone(), conn.offset.clone());
    s.spawn(move || {
        let (data, control) = &*socks;
        let ended = || sh.stopping() || done.load(Ordering::Relaxed) || conn_done.load(Ordering::Relaxed);
        let _ = data.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = control.set_nonblocking(true);
        let mut buf = [0u8; 4096];
        let open_player = || {
            let (factory, fmt, k, iv) = play.clone()?;
            match crate::audio::Decoder::new(fmt) {
                Ok(d) => {
                    sh.emit(Event::Log(format!("audio: {}", fmt.name())));
                    let mut sink = factory();
                    sink.prepare();
                    Some((sink, crate::audio::Stream::new(k, iv, d)))
                }
                Err(e) => {
                    sh.emit(Event::Warning(e));
                    None
                }
            }
        };
        let mut player = None;
        // a decoder that failed is not retried on every packet
        let mut failed = false;
        let mut sync: Option<crate::audio::Sync> = None;
        let mut described = false;
        let mut window = Instant::now();
        let (mut age_sum, mut age_n) = (0f64, 0u64);
        while !ended() {
            // the stream is always taken (iOS needs it); audio off drains it, audio on plays it.
            // Off closes the output at once, on opens it again mid-session.
            let on = !sh.cfg.mirroring || wants_audio(sh.cfg);
            if !on && player.is_some() {
                player = None;
                described = false;
                sh.emit(Event::Log("audio: off, the stream is drained".into()));
            } else if on && player.is_none() && !failed {
                // a FLUSH while drained is stale
                flush.lock().unwrap_or_else(|e| e.into_inner()).take();
                player = open_player();
                failed = player.is_none() && play.is_some();
            }
            if let Ok((n, _)) = data.recv_from(&mut buf)
                && let Some((sink, st)) = player.as_mut()
            {
                if let Some(seq) = flush.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    st.flush(seq, &mut **sink);
                }
                if let Some(ts) = st.packet(&buf[..n], volume.get(), &mut **sink)
                    && let Some(y) = sync
                {
                    // the sync's NTP time belongs to the RTP time being sent now
                    let sent = timing::ntp_to_us(y.ntp) + ts.wrapping_sub(y.rtp_sending) as i32 as i64 * 1_000_000 / crate::audio::RATE as i64;
                    if let Some(a) = age_of(offset.load(Ordering::Relaxed), sent, timing::now_us()) {
                        age_sum += a as f64;
                        age_n += 1;
                    }
                }
                if !described {
                    let d = sink.describe();
                    if !d.is_empty() {
                        sh.emit(Event::Log(d));
                        described = true;
                    }
                }
            }
            while let Ok((n, _)) = control.recv_from(&mut buf) {
                if let Some(y) = crate::audio::parse_sync(&buf[..n]) {
                    sync = Some(y);
                }
            }
            if let Some((sink, st)) = player.as_ref()
                && window.elapsed() >= STATS_EVERY
                && st.counts.packets > 0
            {
                let c = st.counts;
                let age = if age_n > 0 { format!(", phone to PC {:.1} ms", age_sum / age_n as f64 / 1000.0) } else { String::new() };
                sh.emit(Event::Log(format!(
                    "audio: {} packets, lost {}, late {}, duplicates {} ({} identical), errors {}{age}, {}",
                    c.packets, c.lost, c.late, c.duplicates, c.duplicates_identical, c.errors, sink.status()
                )));
                window = Instant::now();
                (age_sum, age_n) = (0.0, 0);
            }
        }
    });
    Ok(ports)
}

/// Our clock minus the sender's (mapped with the timing offset) for a sender time in µs,
/// trying both epochs (video timestamps lack the 1900 to 1970 offset); None until timing
/// answered or when neither gives a plausible age.
pub fn age_of(offset_us: i64, sent_us: i64, now_us: i64) -> Option<i64> {
    if offset_us == i64::MIN {
        return None;
    }
    [0, NTP_UNIX_US].into_iter().map(|e| now_us - (sent_us + e - offset_us)).find(|a| (-1_000_000..10_000_000).contains(a))
}

/// Frame counting and the sender-to-PC age of each frame (encode plus network).
pub struct StreamStats {
    offset: Arc<AtomicI64>,
    latency_us: i64,
    pub frames: u64,
    window_frames: u64,
    window_start: Instant,
    age_sum_us: f64,
    age_n: u64,
    bad: u64,
}

/// Video timestamps lack the 1900 to 1970 offset the timing packets carry.
const NTP_UNIX_US: i64 = 2_208_988_800 * 1_000_000;

impl StreamStats {
    pub fn new(offset: Arc<AtomicI64>, latency_us: i64) -> StreamStats {
        StreamStats { offset, latency_us, frames: 0, window_frames: 0, window_start: Instant::now(), age_sum_us: 0.0, age_n: 0, bad: 0 }
    }

    /// Sender time to PC time with the latest timing offset; None until timing answered or
    /// when neither epoch gives a plausible age.
    /// Capture to arrival: the timestamp is the presentation time, `latency_us` after capture.
    pub fn age_us(offset_us: i64, ntp_raw: u64, now_us: i64, latency_us: i64) -> Option<i64> {
        age_of(offset_us, timing::ntp_to_us(ntp_raw) - latency_us, now_us)
    }

    fn frame(&mut self, ntp_raw: u64) {
        self.frames += 1;
        self.window_frames += 1;
        if let Some(a) = Self::age_us(self.offset.load(Ordering::Relaxed), ntp_raw, timing::now_us(), self.latency_us) {
            self.age_sum_us += a as f64;
            self.age_n += 1;
        }
    }

    fn report(&mut self, sh: &Shared) {
        let dt = self.window_start.elapsed();
        if dt < STATS_EVERY {
            return;
        }
        let fps = self.window_frames as f64 / dt.as_secs_f64();
        let age_ms = (self.age_n > 0).then(|| self.age_sum_us / self.age_n as f64 / 1000.0);
        sh.emit(Event::Stats { fps, frames: self.frames, age_ms, bad_packets: self.bad });
        self.window_frames = 0;
        self.age_sum_us = 0.0;
        self.age_n = 0;
        self.window_start = Instant::now();
    }
}

/// Reads until `buf` is full. Ok(false) on a clean end before the first byte or when `stop`
/// turns true; partial reads survive read timeouts.
fn read_full(r: &mut impl Read, buf: &mut [u8], stop: &dyn Fn() -> bool) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                if stop() {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// The mirror read loop for one data connection. The video sink lives on this thread.
fn serve_stream(mut r: impl Read, mut sink: Box<dyn VideoSink>, key: &[u8; 16], iv: &[u8; 16], sh: &Shared, ended: &dyn Fn() -> bool, st: &mut StreamStats) -> io::Result<()> {
    let d = sink.describe();
    if !d.is_empty() {
        sh.emit(Event::Log(d));
    }
    let mut cipher = StreamCipherState::new(key, iv);
    let mut cfg: Option<CodecConfig> = None;
    let mut last_format: Option<StreamFormat> = None;
    let mut paused = false;
    let mut warned_bad = false;
    let mut hb = [0u8; mirror::HEADER_LEN];
    let mut payload: Vec<u8> = vec![0; 1 << 20];
    let mut scratch = Vec::new();
    let mut starts: Vec<u32> = Vec::with_capacity(64);
    loop {
        if !read_full(&mut r, &mut hb, &|| ended() || sink.closed())? {
            return Ok(());
        }
        let h = Header::parse(&hb);
        let n = h.payload_size as usize;
        if n > mirror::MAX_PAYLOAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("payload of {n} bytes")));
        }
        // grows to the largest payload once; no fill per packet after that
        if payload.len() < n {
            payload.resize(n, 0);
        }
        let p = &mut payload[..n];
        if n > 0 && !read_full(&mut r, p, &|| ended() || sink.closed())? {
            return Ok(());
        }
        let t_last_byte = tetherly_windows::qpc::qpc();
        match h.payload_type {
            mirror::TYPE_VIDEO => {
                // decrypt first, always, so the keystream stays in step even for dropped packets
                cipher.apply(p);
                let Some(c) = &cfg else {
                    st.bad += 1;
                    continue;
                };
                let res = if c.nal_len_size == 4 {
                    mirror::annexb_in_place(p, c.codec, &mut starts).map(|x| (x, &p[..]))
                } else {
                    mirror::annexb_copy(p, c.nal_len_size, c.codec, &mut scratch, &mut starts).map(|x| (x, &scratch[..]))
                };
                match res {
                    Ok((nals, data)) => {
                        let info = FrameInfo {
                            seq: sh.seq.fetch_add(1, Ordering::Relaxed),
                            keyframe: nals.keyframe,
                            bytes: data.len(),
                            ntp_raw: h.ntp_raw,
                            t_last_byte,
                            t_annexb: tetherly_windows::qpc::qpc(),
                        };
                        sink.frame(data, &starts, &info);
                        st.frame(h.ntp_raw);
                        sh.stat(|x| {
                            x.frames += 1;
                            x.keyframes += nals.keyframe as u64;
                            x.bytes += data.len() as u64;
                        });
                    }
                    Err(e) => {
                        st.bad += 1;
                        sh.stat(|x| x.bad_packets += 1);
                        if !std::mem::replace(&mut warned_bad, true) {
                            sh.emit(Event::Warning(format!("dropped a video packet: {e}")));
                        }
                    }
                }
            }
            mirror::TYPE_CODEC => {
                if h.pausing() != paused {
                    paused = h.pausing();
                    *sh.paused_at.lock().unwrap_or_else(|e| e.into_inner()) = paused.then(Instant::now);
                    sink.paused(paused);
                    sh.emit(Event::Paused(paused));
                }
                match mirror::parse_codec_payload(p) {
                    Ok(c) => {
                        let format = h.format();
                        if cfg.as_ref() != Some(&c) || last_format != Some(format) {
                            sh.emit(Event::StreamFormat { codec: c.codec, format });
                            last_format = Some(format);
                        }
                        sh.stat(|x| {
                            x.codec = Some(c.codec);
                            x.format = format;
                        });
                        // every codec packet: rotation, new size, wake
                        if let Err(e) = sink.codec(&c, format) {
                            sh.emit(Event::Warning(format!("decoder: {e}")));
                        }
                        cfg = Some(c);
                    }
                    Err(e) => sh.emit(Event::Warning(format!("codec packet: {e}"))),
                }
            }
            // heartbeats and the once a second streaming report need nothing
            _ => {}
        }
        st.report(sh);
    }
}

#[cfg(test)]
mod audio_tests {
    use super::*;

    #[test]
    fn audio_off_never_takes_the_stream_while_mirroring() {
        assert_eq!(audio_setup(true, false, NoAudio::Refuse), AudioSetup::Refuse);
        assert_eq!(audio_setup(true, false, NoAudio::Features), AudioSetup::Omit);
        assert_eq!(audio_setup(true, false, NoAudio::Omit), AudioSetup::Omit);
        assert_eq!(audio_setup(true, false, NoAudio::Drain), AudioSetup::Drain);
        assert_eq!(audio_setup(true, true, NoAudio::Refuse), AudioSetup::Play);
        // the audio-only receiver: the phone chose it as its output
        assert_eq!(audio_setup(false, false, NoAudio::Refuse), AudioSetup::Play);
        assert_eq!(NoAudio::parse(""), NoAudio::Drain);
        assert_eq!(Config::default().no_audio, NoAudio::Drain);
        assert_eq!(NoAudio::parse(" Refuse "), NoAudio::Refuse);
        assert_eq!(NoAudio::parse(" Omit "), NoAudio::Omit);
        assert_eq!(NoAudio::parse("features"), NoAudio::Features);
        assert_eq!(NoAudio::parse("drain"), NoAudio::Drain);
    }

    #[test]
    fn features_mode_drops_audio_bits_only() {
        let mut cfg = Config { play_audio: false, no_audio: NoAudio::Features, ..Config::default() };
        let f = identity(&cfg).0.features;
        assert_eq!(f, info::features(cfg.hevc) & !AUDIO_FEATURE_BITS);
        assert_ne!(f & (1 << 7), 0, "screen bit kept");
        cfg.no_audio = NoAudio::Refuse;
        assert_eq!(identity(&cfg).0.features, info::features(cfg.hevc));
    }
}

#[cfg(test)]
mod rtsp_tests {
    use super::*;

    fn get(ct: Option<&str>, body: &[u8]) -> Request {
        let mut headers = vec![("CSeq".to_string(), "5".to_string())];
        if let Some(c) = ct {
            headers.push(("Content-Type".into(), c.into()));
        }
        Request { method: "GET_PARAMETER".into(), uri: "rtsp://x/1".into(), proto: "RTSP/1.0".into(), headers, body: body.to_vec() }
    }

    #[test]
    fn get_parameter_answers_the_stored_volume() {
        let r = get_parameter(&get(Some("text/parameters"), b"volume\r\n"), Some(-12.5));
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"volume: -12.500000\r\n");
        let r = get_parameter(&get(Some("text/parameters"), b"volume\r\n"), None);
        assert_eq!(r.body, b"volume:  0.000000\r\n");
        let r = get_parameter(&get(Some("text/parameters"), b"progress\r\n"), Some(-3.0));
        assert_eq!((r.status, r.body.len()), (200, 0));
        assert_eq!(get_parameter(&get(None, b"volume\r\n"), None).status, 451);
    }

    #[test]
    fn teardown_after_pause_is_a_lock() {
        assert!(locked_teardown(Some(Duration::from_millis(400))));
        assert!(locked_teardown(Some(LOCK_TEARDOWN_WINDOW)));
        assert!(!locked_teardown(Some(LOCK_TEARDOWN_WINDOW + Duration::from_millis(1))));
        assert!(!locked_teardown(None));
        assert_eq!(teardown_kind(&[]), "of the session");
        assert_eq!(teardown_kind(&[96, 110]), "of stream 96 and 110");
    }

    #[test]
    fn known_setup_keys_cover_ios_26() {
        assert!(KNOWN_SETUP_KEYS.contains(&"updateSessionRequest"));
        assert!(KNOWN_SETUP_KEYS.contains(&"sessionCorrelationUUID"));
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn take(pool: &Pool<TcpListener>, port: u16, wait: Duration) -> Lease<'_, TcpListener> {
        pool.take(wait, || listen_video(LO, port), || listen_video(LO, 0)).unwrap()
    }

    /// A second stream replacing the first gets the same fixed port once the first thread lets
    /// go, never a fallback.
    #[test]
    fn replacing_stream_gets_the_same_port() {
        let first = listen_video(LO, 0).unwrap();
        let port = first.local_addr().unwrap().port();
        let pool = Pool::new(Some(first));
        let a = take(&pool, port, REBIND_WAIT);
        assert_eq!(a.local_addr().unwrap().port(), port);
        std::thread::scope(|s| {
            let b = s.spawn(|| take(&pool, port, Duration::from_secs(2)).local_addr().unwrap().port());
            std::thread::sleep(Duration::from_millis(60));
            drop(a);
            assert_eq!(b.join().unwrap(), port);
        });
        // and again after that one ended
        assert_eq!(take(&pool, port, REBIND_WAIT).local_addr().unwrap().port(), port);
    }

    /// The previous holder never lets go: fall back to another port without losing the pooled one.
    #[test]
    fn stuck_holder_falls_back_and_keeps_the_pooled_port() {
        let pool = Pool::new(Some(listen_video(LO, 0).unwrap()));
        let a = take(&pool, 0, REBIND_WAIT);
        let port = a.local_addr().unwrap().port();
        let b = take(&pool, 0, Duration::from_millis(30));
        assert_ne!(b.local_addr().unwrap().port(), port);
        drop(b);
        drop(a);
        assert_eq!(take(&pool, 0, REBIND_WAIT).local_addr().unwrap().port(), port);
    }

    /// The fixed port was busy at start (an outgoing connection had it as its ephemeral port):
    /// it is taken as soon as it is free and kept from then on.
    #[test]
    fn busy_at_start_binds_the_fixed_port_once_free() {
        let squatter = TcpListener::bind((LO, 0)).unwrap();
        let port = squatter.local_addr().unwrap().port();
        let pool: Pool<TcpListener> = Pool::new(listen_video(LO, port).ok());
        let fallback = take(&pool, port, Duration::from_millis(30));
        assert_ne!(fallback.local_addr().unwrap().port(), port);
        drop(fallback);
        drop(squatter);
        let l = take(&pool, port, REBIND_WAIT);
        assert_eq!(l.local_addr().unwrap().port(), port);
        drop(l);
        assert!(matches!(*pool.slot.lock().unwrap(), Slot::Here(_)));
    }

    /// A connection queued while no stream waited is not handed to the next stream.
    #[test]
    fn video_listener_survives_and_accepts_the_next_phone() {
        let pool = Pool::new(Some(listen_video(LO, 0).unwrap()));
        let port = take(&pool, 0, REBIND_WAIT).local_addr().unwrap().port();
        let stale = TcpStream::connect((LO, port)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let l = take(&pool, 0, REBIND_WAIT);
        while l.accept().is_ok() {}
        let fresh = TcpStream::connect((LO, port)).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        let got = loop {
            match l.accept() {
                Ok((_, peer)) => break peer,
                Err(_) if Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(got, fresh.local_addr().unwrap());
        drop(stale);
    }
}
