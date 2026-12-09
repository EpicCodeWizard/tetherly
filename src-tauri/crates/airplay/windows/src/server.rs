//! The receiver: RTSP control connections, the session (one at a time; a new phone takes over),
//! NTP timing, the audio sink and the mirror read loop.
//!
//! Latency: the mirror read thread does `read header -> read payload -> decrypt in place ->
//! Annex B in place -> decoder`, with no queue between and no lock on the way; the decoder
//! submits to the GPU and hands the picture to the present thread. The socket is drained
//! continuously, because iOS treats backpressure as a slow display and lowers the frame rate.

use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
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
/// How long a fixed port is retried while the previous session lets go of it.
const REBIND_WAIT: Duration = Duration::from_millis(400);
const STATS_EVERY: Duration = Duration::from_secs(5);
/// Keys of SETUP we use or know to be harmless; others are logged once (iOS drift warning).
const KNOWN_SETUP_KEYS: &[&str] = &[
    "ekey", "eiv", "et", "timingProtocol", "timingPort", "isScreenMirroringSession", "sessionUUID", "deviceID", "model", "name",
    "osVersion", "osBuildVersion", "osName", "macAddress", "sourceVersion", "streams", "timingPeerInfo", "timingPeerList",
    "groupUUID", "groupContainsGroupLeader", "isMultiSelectAirPlay", "senderSupportsRelay", "statsCollectionEnabled",
    "combinedGetInfoWithControlSetup", "keepAliveLowPower", "keepAliveSendStatsAsBody",
];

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
        Ports { rtsp: 7000, data: 7100, timing: 7011, audio: 6000 }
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
    /// Decode and play the audio stream (else it is drained).
    pub play_audio: bool,
    /// Accept screen mirroring (stream 110). Off for the audio-only receiver: no video, no GPU.
    pub mirroring: bool,
}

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
    unknown_logged: AtomicBool,
    seq: AtomicU64,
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

/// The identity, TXT records and advertised services for a config.
pub fn identity(cfg: &Config) -> (Identity, pairing::Identity) {
    let signing = pairing::Identity::from_seed(cfg.key_seed);
    let name = crate::settings::clean_name(&cfg.name, crate::settings::NAME_MAX_BYTES);
    let id = Identity {
        device_id: cfg.mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"),
        features: info::features(cfg.hevc),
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
        raop_name: crate::settings::clean_name(&id.name, crate::settings::NAME_MAX_BYTES - 13),
        name: id.name.clone(),
        host_base: format!("Tetherly-{}", &mac_hex[6..]),
        mac_hex,
        port: rtsp_port,
        airplay_txt: info::airplay_txt(&id),
        raop_txt: info::raop_txt(&id),
    }
}

fn bind_tcp(ip: IpAddr, port: u16) -> io::Result<TcpListener> {
    let end = Instant::now() + REBIND_WAIT;
    loop {
        match TcpListener::bind((ip, port)) {
            Ok(l) => return Ok(l),
            Err(_) if port != 0 && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return TcpListener::bind((ip, 0)),
        }
    }
}

fn bind_udp(ip: IpAddr, port: u16) -> io::Result<UdpSocket> {
    let end = Instant::now() + REBIND_WAIT;
    loop {
        match UdpSocket::bind((ip, port)) {
            Ok(s) => return Ok(s),
            Err(_) if port != 0 && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return UdpSocket::bind((ip, 0)),
        }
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
        unknown_logged: AtomicBool::new(false),
        seq: AtomicU64::new(0),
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
    /// A FLUSH's sequence number for the audio thread.
    flush: Arc<Mutex<Option<u16>>>,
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
        flush: Arc::new(Mutex::new(None)),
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
        ("GET_PARAMETER", _) => {
            if req.header("Content-Type").is_none() {
                Response::error(451, "Parameter Not Understood")
            } else if String::from_utf8_lossy(&req.body).contains("volume") {
                Response::ok().with_body("text/parameters", b"volume: 0.000000\r\n".to_vec())
            } else {
                Response::ok()
            }
        }
        ("TEARDOWN", _) => teardown(sh, conn, req),
        ("SET_PARAMETER", _) => {
            let body = String::from_utf8_lossy(&req.body);
            if req.header("Content-Type").is_some_and(|c| c.starts_with("text/parameters"))
                && let Some(g) = crate::audio::parse_volume(&body)
            {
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
    r.header("Audio-Jack-Status", "connected; type=digital")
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
                Some(96) => match start_audio_sink(s, sh, conn, crate::audio::Format::from_setup(plistv::get_int(d, "ct"), plistv::get_int(d, "spf"))) {
                    Ok((data, control)) => out.push(Value::Dictionary(plistv::dict(vec![
                        ("type", uint(96)),
                        ("dataPort", uint(data as u64)),
                        ("controlPort", uint(control as u64)),
                    ]))),
                    Err(e) => return warn(sh, format!("audio socket: {e}"), Response::error(500, "Internal Server Error")),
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
fn teardown(sh: &Shared, conn: &mut Conn, req: &Request) -> Response {
    let types = if req.body.is_empty() {
        Vec::new()
    } else {
        match plistv::parse_dict(&req.body) {
            Ok(d) => plistv::stream_types(&d),
            Err(e) => {
                sh.emit(Event::Warning(format!("TEARDOWN: {e}; ending the session")));
                Vec::new()
            }
        }
    };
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
    Response::ok()
}

fn start_timing<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, remote_port: u16) -> io::Result<u16> {
    let sock = bind_udp(sh.cfg.bind, sh.cfg.ports.timing)?;
    let port = sock.local_addr()?.port();
    if sh.cfg.ports.timing != 0 && port != sh.cfg.ports.timing {
        sh.emit(Event::Warning(format!("UDP port {} is taken; timing uses {port}, which the firewall rules do not cover", sh.cfg.ports.timing)));
    }
    conn.timing_port = Some(port);
    let peer = SocketAddr::new(conn.peer.ip(), remote_port);
    let done = conn.done.clone();
    let offset = conn.offset.clone();
    s.spawn(move || {
        timing::run_client(&sock, peer, &|| sh.stopping() || done.load(Ordering::Relaxed), &mut |t| {
            offset.store(t.offset_us, Ordering::Relaxed);
            sh.emit(Event::Timing(t));
        });
    });
    Ok(port)
}

/// `latency_ms`: the stream's `latencyMs`. Video timestamps are presentation times that far
/// after capture (inferred: the stat read -90 ms with latencyMs 100).
fn start_mirror<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, session_key: &[u8; 16], id: u64, latency_ms: i64) -> io::Result<u16> {
    // a second SETUP 110 replaces the stream
    conn.mirror_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    let listener = bind_tcp(sh.cfg.bind, sh.cfg.ports.data)?;
    listener.set_nonblocking(true)?;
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
        sh.emit(Event::MirroringStarted { peer, data_port: port });
        let mut st = StreamStats::new(offset, latency_ms * 1000);
        let r = serve_stream(stream, &key, &iv, sh, &ended, &mut st);
        if let Err(e) = r {
            sh.emit(Event::Warning(format!("video stream: {e}")));
        }
        sh.emit(Event::MirroringStopped { frames: st.frames });
    });
    Ok(port)
}

/// The phone also sets up an audio stream while mirroring. Its packets are drained and
/// dropped (no audio output yet), which keeps the session alive; UDP never pushes back.
fn start_audio_sink<'scope, 'env>(s: &'scope Scope<'scope, 'env>, sh: &'env Shared<'env>, conn: &mut Conn, format: Option<crate::audio::Format>) -> io::Result<(u16, u16)> {
    conn.audio_done.drain(..).for_each(|f| f.store(true, Ordering::Relaxed));
    let data = bind_udp(sh.cfg.bind, sh.cfg.ports.audio)?;
    let control = bind_udp(sh.cfg.bind, sh.cfg.ports.audio_control())?;
    let ports = (data.local_addr()?.port(), control.local_addr()?.port());
    let done = Arc::new(AtomicBool::new(false));
    conn.audio_done.push(done.clone());
    let conn_done = conn.done.clone();
    // play only with a key, a format we decode and an output
    let play = match (sh.cfg.play_audio, &sh.audio, format, conn.session_key, conn.eiv) {
        (true, Some(f), Some(fmt), Some(k), Some(iv)) => Some((f.clone(), fmt, k, iv)),
        (true, Some(_), None, _, _) => {
            sh.emit(Event::Warning("the phone sent an audio format this receiver cannot decode; audio is off".into()));
            None
        }
        _ => None,
    };
    let (volume, flush, offset) = (conn.volume.clone(), conn.flush.clone(), conn.offset.clone());
    s.spawn(move || {
        let ended = || sh.stopping() || done.load(Ordering::Relaxed) || conn_done.load(Ordering::Relaxed);
        let _ = data.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = control.set_nonblocking(true);
        let mut buf = [0u8; 4096];
        let mut player = play.and_then(|(factory, fmt, k, iv)| match crate::audio::Decoder::new(fmt) {
            Ok(d) => {
                sh.emit(Event::Log(format!("audio: {}", fmt.name())));
                Some((factory(), crate::audio::Stream::new(k, iv, d)))
            }
            Err(e) => {
                sh.emit(Event::Warning(e));
                None
            }
        });
        // receive, decrypt and decode run here; under load a normal priority thread waits
        // behind other work and the output's cushion pays for it (MMCSS Pro Audio at HIGH, as
        // the render thread)
        let _hot = (player.is_some() && std::env::var_os("AP_NO_HOT").is_none()).then(|| tetherly_windows::thread::hot(&tetherly_windows::thread::HotThread { critical: false, ..tetherly_windows::thread::HotThread::pro_audio() }));
        let mut sync: Option<crate::audio::Sync> = None;
        let mut described = false;
        let mut window = Instant::now();
        let (mut age_sum, mut age_n) = (0f64, 0u64);
        while !ended() {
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
    read_full_with(r, buf, stop, &mut |_| {})
}

/// [`read_full`] that hands each newly read range to `chunk` as it lands, so a video payload is
/// decrypted while the rest is still on the wire and only the last read is left after its
/// last byte.
fn read_full_with(r: &mut impl Read, buf: &mut [u8], stop: &dyn Fn() -> bool, chunk: &mut dyn FnMut(&mut [u8])) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                chunk(&mut buf[got..got + n]);
                got += n;
            }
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

thread_local! { static AB_INC: bool = std::env::var_os("AP_NO_INC").is_none(); } // AB-TEMP

/// The mirror read loop for one data connection. The video sink lives on this thread.
fn serve_stream(mut r: impl Read, key: &[u8; 16], iv: &[u8; 16], sh: &Shared, ended: &dyn Fn() -> bool, st: &mut StreamStats) -> io::Result<()> {
    let mut sink = (sh.video)();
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
        // video is decrypted as it arrives, always, so the keystream stays in step even for
        // dropped packets
        let video = h.payload_type == mirror::TYPE_VIDEO;
        if n > 0 && !read_full_with(&mut r, p, &|| ended() || sink.closed(), &mut |c| if video && AB_INC.with(|x| *x) { cipher.apply(c) })? {
            return Ok(());
        }
        if video && !AB_INC.with(|x| *x) { cipher.apply(p); } // AB-TEMP
        let t_last_byte = tetherly_windows::qpc::qpc();
        match h.payload_type {
            mirror::TYPE_VIDEO => {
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
