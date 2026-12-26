//! In-process API for the Tetherly host: [`run`] (mirroring, audio per the Play audio setting
//! or the mirror window's choice, [`server::set_audio_override`])
//! or [`run_audio`] (audio only) until stopped, plus the settings form.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tetherly_windows::Ctx;

use crate::protocol::info::Display;
use crate::audio::{AudioFactory, AudioSink};
use crate::protocol::mirror::{CodecConfig, StreamFormat};
use crate::server::{self, Config, Event, FrameInfo, Ports, VideoFactory, VideoSink};
use crate::settings::Settings;
use crate::logfile;
use crate::video::{GpuVideo, VideoOptions};

pub const EXIT_NO_DECODER: i32 = 2;
pub const EXIT_PORT_IN_USE: i32 = 3;
pub const EXIT_ALREADY_RUNNING: i32 = 9;

static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy;
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub settings: Settings,
    pub video: VideoOptions,
    pub ports: Ports,
}

impl Default for Options {
    fn default() -> Options {
        Options { settings: crate::settings::load(), video: VideoOptions::default(), ports: Ports::default() }
    }
}

pub fn config(s: &Settings, ports: Ports) -> Config {
    Config {
        // a side-by-side test copy (TETHERLY_INSTANCE) advertises its own name
        name: match tetherly_windows::instance::id() {
            Some(id) => format!("{}-{id}", s.name),
            None => s.name.clone(),
        },
        model: s.model(),
        device_type: s.device_type(),
        display: Display { width: s.width, height: s.height, max_fps: s.max_fps, refresh_hz: s.refresh_hz, overscanned: s.overscanned },
        hevc: s.hevc,
        mac: s.mac(),
        key_seed: s.seed(),
        bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ports,
        advertise: true,
        windows_mdns: true,
        feedback_timeout: std::time::Duration::from_secs(30),
        play_audio: s.play_audio,
        mirroring: true,
        no_audio: server::NoAudio::from_env(),
    }
}

/// One line per event, short, for the feature's log.
pub fn describe(e: &Event) -> Option<String> {
    Some(match e {
        Event::Listening { rtsp_port } => format!("waiting for a phone on TCP {rtsp_port}"),
        Event::Log(s) | Event::Debug(s) => s.clone(),
        Event::Warning(s) => format!("warning: {s}"),
        Event::SessionStarted { peer } => format!("phone connected from {}", peer.ip()),
        Event::MirroringStarted { .. } => "mirroring started".into(),
        Event::StreamFormat { codec, format: f } => {
            format!("{} {}x{} (screen {}x{}, offset {},{})", codec.name(), f.width, f.height, f.source_width, f.source_height, f.x_offset, f.y_offset)
        }
        Event::Paused(true) => "the phone paused the stream".into(),
        Event::Paused(false) => "the phone resumed the stream".into(),
        Event::PhoneLocked => "the phone locked, so mirroring stopped".into(),
        Event::Stats { fps, frames, age_ms, bad_packets } => {
            let age = age_ms.map_or(String::new(), |a| format!(", phone to PC {a:.1} ms"));
            let bad = if *bad_packets > 0 { format!(", {bad_packets} bad packets") } else { String::new() };
            format!("{fps:.1} fps, {frames} frames{age}{bad}")
        }
        Event::MirroringStopped { frames } => format!("mirroring stopped after {frames} frames"),
        Event::NowPlaying(np) => {
            let who = [np.artist.as_str(), np.album.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
            if who.is_empty() { format!("now playing: {}", np.title) } else { format!("now playing: {} ({who})", np.title) }
        }
        Event::Timing(_) | Event::ClientConnected { .. } | Event::ClientDisconnected { .. } | Event::Stopped => return None,
    })
}

/// Feature event kind for the mirror window: `{"locked": true}` when the phone locked (screen
/// off, then the mirroring torn down), `{"locked": false}` when video comes back.
pub const PHONE_LOCKED_EVENT: &str = "phone_locked";

/// The screen-off pause and the TEARDOWN after it both mean locked; video back means not.
pub fn phone_locked(e: &Event) -> Option<bool> {
    match e {
        Event::Paused(true) | Event::PhoneLocked => Some(true),
        Event::Paused(false) | Event::MirroringStarted { .. } => Some(false),
        _ => None,
    }
}

/// The row's notice in the window (event kind `status`).
fn status(ctx: &Ctx, text: &str) {
    ctx.event("status", &serde_json::json!({ "text": text }).to_string());
}

/// A line for the feature log, the log file and the window.
fn say(ctx: &Ctx, text: &str, err: bool) {
    logfile::line(text);
    if err { ctx.err(text) } else { ctx.out(text) }
    status(ctx, text);
}

/// Runs the receiver until `ctx.stop`; returns the exit code.
pub fn run(o: Options, ctx: Ctx) -> i32 {
    if BUSY.swap(true, Ordering::SeqCst) {
        say(&ctx, "AirPlay is already running in this process", true);
        return EXIT_ALREADY_RUNNING;
    }
    let _busy = Busy;
    if let Err(e) = crate::video::decoder_available() {
        say(&ctx, &format!("no video decoder for AirPlay: {e}"), true);
        return EXIT_NO_DECODER;
    }
    let fw = crate::setup::check();
    if !fw.is_ok("firewall-tcp") || !fw.is_ok("firewall-udp") {
        say(&ctx, "the AirPlay firewall rules are missing: press Set up, or the phone may not find this PC", true);
    }
    let s = &o.settings;
    say(&ctx, &format!(
        "AirPlay as \"{}\" (icon {}, model {}{}), display {}x{}, {} fps, HEVC {}, audio {}",
        s.name,
        s.icon().label,
        s.model(),
        s.device_type().map_or(String::new(), |t| format!(", at={t}")),
        s.width,
        s.height,
        s.max_fps,
        if s.hevc { "on" } else { "off" },
        if server::wants_audio(&config(s, o.ports.clone())) { "on" } else { "off (the stream is taken and dropped)" }
    ), false);
    let cfg = config(s, o.ports.clone());
    let vlog_ctx = ctx.clone();
    let vlog: crate::video::LogFn = Arc::new(move |l: &str| {
        logfile::line(l);
        vlog_ctx.out(l);
    });
    let vopts = o.video;
    let video: VideoFactory = Arc::new(move || Box::new(GpuVideo::new(vopts, vlog.clone())));
    let ectx = ctx.clone();
    let events = move |e: Event| {
        if let Event::Listening { .. } = e {
            ectx.ready("");
        }
        match &e {
            Event::ClientConnected { peer } => logfile::line(&format!("connection from {peer}")),
            Event::ClientDisconnected { peer } => logfile::line(&format!("connection from {peer} closed")),
            Event::Timing(t) => logfile::line(&format!("timing: offset {} us, round trip {} us", t.offset_us, t.rtt_us)),
            _ => {}
        }
        if let Some(locked) = phone_locked(&e) {
            ectx.event(PHONE_LOCKED_EVENT, &serde_json::json!({ "locked": locked }).to_string());
        }
        let Some(l) = describe(&e) else { return };
        logfile::line(&l);
        if matches!(e, Event::Debug(_)) {
            return;
        }
        if matches!(e, Event::Warning(_)) { ectx.err(&l) } else { ectx.out(&l) }
        // the window shows feature events, not log lines: the latest line goes there
        status(&ectx, &l);
    };
    let audio: crate::audio::AudioFactory = Arc::new(|| Box::new(crate::speaker::Speaker::default()));
    // always offered: the mirror window turns audio on and off mid-session
    match server::run(&cfg, ctx.stop.flag(), video, Some(audio), &events) {
        Ok(sum) => {
            if sum.fairplay_failures > 0 {
                say(&ctx, &format!("FairPlay failed {} time(s)", sum.fairplay_failures), true);
            }
            0
        }
        Err(e) => {
            say(&ctx, &e, true);
            if e.contains("in use") { EXIT_PORT_IN_USE } else { 1 }
        }
    }
}

/// Plays a stream's PCM through the screen mirror's low-latency output, on the output and at the
/// volume of `screen_mirror_windows::audio_settings` (both apply while playing).
struct PlayerSink(screen_mirror_windows::audio_player::Player);

impl AudioSink for PlayerSink {
    fn prepare(&mut self) {
        self.0.open();
    }
    fn pcm(&mut self, samples: &[i16], gain: f32) {
        self.0.set_sender_gain(gain);
        self.0.play_i16(samples, 2);
    }
}

/// The audio-only receiver refuses stream 110, so this is never fed.
struct NoVideo;

impl VideoSink for NoVideo {
    fn codec(&mut self, _: &CodecConfig, _: StreamFormat) -> Result<(), String> {
        Err("audio only".into())
    }
    fn frame(&mut self, _: &[u8], _: &[u32], _: &FrameInfo) {}
}

/// The audio-only receiver until `ctx.stop`: the phone's audio (its audio output picker, an
/// app's AirPlay button) always plays, whatever the Play audio setting; screen mirroring is
/// refused, so no video decoder or GPU is created. Same name, ports and firewall rules as [`run`];
/// one of the two runs at a time.
pub fn run_audio(o: Options, ctx: Ctx) -> i32 {
    if BUSY.swap(true, Ordering::SeqCst) {
        say(&ctx, "AirPlay is already running in this process", true);
        return EXIT_ALREADY_RUNNING;
    }
    let _busy = Busy;
    let fw = crate::setup::check();
    if !fw.is_ok("firewall-tcp") || !fw.is_ok("firewall-udp") {
        say(&ctx, "the AirPlay firewall rules are missing: press Set up, or the phone may not find this PC", true);
    }
    let s = &o.settings;
    say(&ctx, &format!("AirPlay audio as \"{}\": on the phone, pick it as the audio output", s.name), false);
    let mut cfg = config(s, o.ports.clone());
    cfg.mirroring = false;
    cfg.play_audio = true;
    // a speaker in the phone's AirPlay list, not an Apple TV
    cfg.model = crate::protocol::info::SPEAKER_MODEL.into();
    cfg.device_type = None;
    let video: VideoFactory = Arc::new(|| Box::new(NoVideo));
    screen_mirror_windows::audio_settings::load();
    let actx = ctx.clone();
    let audio: AudioFactory = Arc::new(move || {
        let c = actx.clone();
        let log = Box::new(move |l: &str| {
            logfile::line(l);
            c.out(l);
        });
        Box::new(PlayerSink(screen_mirror_windows::audio_player::Player::new(crate::audio::RATE, log)))
    });
    let ectx = ctx.clone();
    let events = move |e: Event| {
        if let Event::Listening { .. } = e {
            ectx.ready("");
        }
        if let Event::NowPlaying(np) = &e {
            ectx.event("now_playing", &serde_json::json!({ "title": np.title, "artist": np.artist, "album": np.album }).to_string());
        }
        let Some(l) = describe(&e) else { return };
        logfile::line(&l);
        if matches!(e, Event::Debug(_)) {
            return;
        }
        if matches!(e, Event::Warning(_)) { ectx.err(&l) } else { ectx.out(&l) }
        status(&ectx, &l);
    };
    match server::run(&cfg, ctx.stop.flag(), video, Some(audio), &events) {
        Ok(_) => 0,
        Err(e) => {
            say(&ctx, &e, true);
            if e.contains("in use") { EXIT_PORT_IN_USE } else { 1 }
        }
    }
}
