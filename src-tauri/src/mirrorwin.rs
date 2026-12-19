//! The mirror and remote control window (card 1): a native phone-shaped window from the
//! `mirror-window` crate, no webview. This module wires it to the host:
//!
//! - Picture: AirPlay mode every time the window opens, and never anything else by itself:
//!   the `airplay` row runs while Wi-Fi is up (the phone picks this PC in Screen Mirroring),
//!   and the window shows those steps while it is not. "Use wired mode" (over the screen, only
//!   while the cable is up) switches to wired mode for this window: it shows why AirPlay is
//!   better (the cable mirror moves the phone to Tetherly's driver, starts slower, and the Apple
//!   Devices app loses the phone meanwhile), the steps, and "Use AirPlay mode" (only while Wi-Fi is up), and runs the
//!   `screen-mirror` row while the cable is up. "Use AirPlay mode" goes back (the cable mirror
//!   stops and Apple's driver comes back as before); closing the window does too. Bluetooth
//!   alone (no cable, no Wi-Fi) in AirPlay mode runs the `bluetooth-speaker` row and shows
//!   "Audio only" (`crate::speakerpolicy`, never during a call). Either row's presenter draws
//!   into the window (`presenter::set_embed`). Rechecked on every gate change.
//! - Audio: off when the window opens, and the toggle applies live on both paths, never a
//!   restart. The cable mirror always asks the phone for audio while the window is open (the
//!   QuickTime protocol sends HPA1 once, against the CWPA clock of the session's start) and
//!   plays it or drops it here (`screen_mirror_windows::api::set_play_audio`). AirPlay always
//!   takes the phone's audio stream (iOS needs it); the toggle
//!   (`airplay_windows::server::set_audio_override`) plays it here or drops it. Either way the
//!   phone's own speaker stays quiet while mirroring.
//! - Remote control: the `remote-control` row's `lock` command takes the PC's keyboard and
//!   mouse exclusively, every key included; holding Escape for a second lets go (in
//!   the capture layer, so it works with the phone gone). The window hides and clips the cursor
//!   while it is on, and lets it go by itself if a click ever reaches it. Keys that reach it are
//!   eaten (the capture layer forwards keys its hook missed). `TETHERLY_HID_DIAG=1` logs why the
//!   lock starts and ends to `hid-diag.log` (`bluetooth::hid::diag`). Without the phone on
//!   Bluetooth the picture still runs, but the button is dimmed ("Remote control needs
//!   Bluetooth") until it connects; every gate change rechecks it. The side bar's keyboard
//!   button turns Windows shortcuts on the iPhone (`ios_shortcuts`) on or off, saved through
//!   the remote control settings and applied to the next key.
//!
//! Rows the window started are stopped when it closes; rows it found running are left alone.

use std::sync::{Arc, Mutex};

use mirror_window::outline;
use mirror_window::{Events, Handle, Remote, Route};
use screen_mirror_windows::presenter::{self, EmbedKind};
use tauri::{AppHandle, Manager};

use crate::host::{Event, Host, State};

const MIRROR_ROW: &str = "screen-mirror";
const AIRPLAY_ROW: &str = "airplay";
const REMOTE_ROW: &str = "remote-control";
fn airplay_prompt() -> &'static str {
    i18n::t("screen.airplayPrompt")
}
fn airplay_no_wifi() -> &'static str {
    i18n::t("screen.airplayNoWifi")
}
/// Wired mode's instructions: discouraging first, then the steps.
fn wired_note() -> &'static str {
    i18n::t("screen.wiredNote")
}
fn wired_steps() -> &'static str {
    i18n::t("screen.wiredSteps")
}
fn wired_no_cable() -> &'static str {
    i18n::t("screen.wiredNoCable")
}
fn phone_locked() -> &'static str {
    i18n::t("screen.phoneLocked")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Video {
    Cable,
    /// Wired mode, the cable down: its steps, no row.
    CableWaiting,
    Airplay,
    /// AirPlay mode, Wi-Fi down: its steps, no row.
    AirplayWaiting,
    BluetoothOnly,
}

struct Session {
    win: Handle,
    /// Rows this window started (stopped on close).
    started: Vec<&'static str>,
    video: Option<Video>,
    /// The user picked "Use wired mode" (until "Use AirPlay mode" or the window closes).
    wired: bool,
    audio: bool,
    remote: Remote,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
/// Serializes the transport choice (it may wait on a row's start).
static APPLY: Mutex<()> = Mutex::new(());
/// Serializes opening; never held across a row's start, since the main thread opens.
static OPENING: Mutex<()> = Mutex::new(());
/// The phone's model from general info, kept while the window is closed too.
static MODEL: Mutex<Option<String>> = Mutex::new(None);
/// For the screen mirror row: the window's Audio button while it is open (None: closed, the
/// row's Play audio setting applies).
pub fn audio() -> Option<bool> {
    session(|s| s.audio)
}

/// What the window says when the phone never subscribed to the keyboard (`lock-timeout`).
fn no_keyboard() -> &'static str {
    i18n::t("screen.noKeyboard")
}

fn session<R>(f: impl FnOnce(&mut Session) -> R) -> Option<R> {
    SESSION.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(f)
}

fn host(app: &AppHandle) -> Option<Host> {
    app.try_state::<Host>().map(|h| h.inner().clone())
}

/// A child window's flip-model swap chain: measured, it stays in a hardware overlay plane with
/// the chrome above it, like the standalone mirror. `TETHERLY_MIRROR_EMBED=composition` uses a
/// composition swap chain instead (DXGI gives it no flip statistics, so it cannot be measured).
fn embed_kind() -> EmbedKind {
    match std::env::var("TETHERLY_MIRROR_EMBED").as_deref() {
        Ok("composition") => EmbedKind::Composition,
        _ => EmbedKind::ChildHwnd,
    }
}

struct Ev(AppHandle);

impl Events for Ev {
    fn remote(&self) {
        let app = self.0.clone();
        spawn("mirror-remote", move || toggle_remote(&app));
    }
    fn lock_lost(&self) {
        bluetooth::hid_diag!("lock: off, a click or the wheel reached the mirror window (the mouse hook is gone)");
        // at once, without waiting on the row's command queue
        remote_control_windows::api::release_now();
        let app = self.0.clone();
        spawn("mirror-unlock", move || {
            set_remote(Remote::Off);
            if let Some(h) = host(&app) {
                let _ = h.send_command(REMOTE_ROW, "stop", None);
            }
        });
    }
    fn key_reached(&self, msg: u32, vk: usize) {
        bluetooth::hid_diag!("lock: key message {msg:#06x} vk {vk:#04x} reached the locked mirror window; eaten, lock kept");
    }
    fn refocused(&self) {
        remote_control_windows::api::resync_now();
    }
    fn audio(&self) {
        toggle_audio(&self.0);
    }
    fn mode(&self, wired: bool) {
        let app = self.0.clone();
        spawn("mirror-mode", move || set_mode(&app, wired));
    }
    fn shortcuts(&self, on: bool) {
        spawn("mirror-shortcuts", move || {
            if let Err(e) = crate::features::remote_control::set_ios_shortcuts(on) {
                if let Some(w) = session(|s| s.win.clone()) {
                    w.set_shortcuts(!on);
                    w.hint(&i18n::tf("screen.shortcutsError", &[("error", &short(&e))]));
                }
            }
        });
    }
    fn closed(&self) {
        // the input goes back now, not when the remote control row has stopped
        if session(|s| s.remote).is_some_and(|r| r != Remote::Off) {
            bluetooth::hid_diag!("lock: off, the mirror window closed");
            remote_control_windows::api::release_now();
        }
        let app = self.0.clone();
        spawn("mirror-close", move || on_closed(&app));
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(f);
}

/// Opens the window, or focuses it. Any thread.
pub fn open(app: &AppHandle) -> Result<(), String> {
    let _g = OPENING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = session(|s| s.win.clone()) {
        if h.alive() {
            h.focus();
            return Ok(());
        }
    }
    // general info may not have spoken since this run started: the model it saved last time
    let model = MODEL.lock().unwrap_or_else(|e| e.into_inner()).clone().or_else(crate::uiwin::known_model);
    let model = model.as_deref().map_or(&outline::GENERIC, outline::find);
    let win = mirror_window::open(
        mirror_window::Options { kind: embed_kind(), model, title: crate::uiwin::phone_name() },
        Arc::new(Ev(app.clone())),
    )?;
    presenter::set_embed(Some(win.embed_host()));
    airplay_windows::server::set_audio_override(Some(false));
    screen_mirror_windows::api::set_play_audio(false);
    let w2 = win.clone();
    remote_control_windows::api::set_listener(Some(Arc::new(move |v: &serde_json::Value| on_hid(&w2, v))));
    win.set_remote_blocked(remote_blocked());
    win.set_shortcuts(remote_control_windows::config::Config::load().ios_shortcuts);
    *SESSION.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Session { win, started: Vec::new(), video: None, wired: false, audio: false, remote: Remote::Off });
    crate::uiwin::set_open(app, crate::uiwin::MIRROR, true);
    crate::speakerpolicy::set_window(app, true);
    let app = app.clone();
    spawn("mirror-apply", move || apply(&app));
    Ok(())
}

/// A notification body was clicked: open (or focus) the window with remote control engaged.
/// Called off the main thread.
pub fn open_remote(app: &AppHandle) -> Result<(), String> {
    open(app)?;
    if session(|s| s.remote) == Some(Remote::Off) {
        start_remote(app);
    }
    Ok(())
}

pub fn close(app: &AppHandle) {
    match session(|s| s.win.clone()) {
        Some(w) if w.alive() => w.close(),
        _ => {
            crate::uiwin::set_open(app, crate::uiwin::MIRROR, false);
            crate::speakerpolicy::set_window(app, false);
        }
    }
}

fn on_closed(app: &AppHandle) {
    let s = {
        let _g = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        SESSION.lock().unwrap_or_else(|e| e.into_inner()).take()
    };
    presenter::set_embed(None);
    remote_control_windows::api::set_listener(None);
    airplay_windows::server::set_audio_override(None);
    screen_mirror_windows::api::set_play_audio(true);
    crate::uiwin::set_open(app, crate::uiwin::MIRROR, false);
    // stops the Bluetooth speaker: it runs only with this window open
    crate::speakerpolicy::set_window(app, false);
    let Some(s) = s else { return };
    let Some(host) = host(app) else { return };
    if s.remote != Remote::Off && !s.started.contains(&REMOTE_ROW) {
        let _ = host.send_command(REMOTE_ROW, "stop", None);
    }
    for row in s.started {
        if let Err(e) = host.stop(row) {
            eprintln!("mirror window: stop {row}: {e}");
        }
    }
}

fn live(host: &Host, row: &str) -> bool {
    host.status(row).is_ok_and(|s| matches!(s.state, State::Starting | State::Running))
}

fn feature_live(host: &Host, feature: &str) -> bool {
    host.live().iter().any(|f| f == feature)
}

/// What the gates and the link allow now.
#[derive(Clone, Copy, Default)]
struct Routes {
    cable: bool,
    airplay: bool,
    bluetooth: bool,
}

fn routes() -> Routes {
    let st = datalink::Link::global().status();
    let bluetooth = st.transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == datalink::Kind::Bluetooth));
    Routes {
        cable: crate::featuregate::check(MIRROR_ROW).allowed,
        airplay: crate::featuregate::check(AIRPLAY_ROW).allowed,
        bluetooth,
    }
}

/// The picture in the window's mode (`wired`: the user picked "Use wired mode"). AirPlay mode
/// never turns to the cable by itself, whatever is up.
fn pick(r: Routes, wired: bool) -> Video {
    match () {
        _ if wired && r.cable => Video::Cable,
        _ if wired => Video::CableWaiting,
        _ if r.airplay => Video::Airplay,
        // Bluetooth the only link: the PC as the phone's speaker
        _ if r.bluetooth && !r.cable => Video::BluetoothOnly,
        _ => Video::AirplayWaiting,
    }
}

/// "Use wired mode" or "Use AirPlay mode", from the window.
fn set_mode(app: &AppHandle, wired: bool) {
    if session(|s| s.wired = wired).is_some() {
        apply(app);
    }
}

/// Starts the row for the picture this transport allows, stops the one the window started for
/// the other, and says what is going on.
fn apply(app: &AppHandle) {
    let _g = APPLY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = host(app) else { return };
    let Some((win, prev, wired)) = session(|s| (s.win.clone(), s.video, s.wired)) else { return };
    let r = routes();
    let want = pick(r, wired);
    // the mode button over the screen offers only a mode that can run now
    win.set_links(r.cable, r.airplay);
    win.set_route(Some(if wired { Route::Wired } else { Route::Airplay }));
    // Bluetooth only: the PC becomes the phone's speaker (A2DP), audio only, never on a call
    // never with no link at all: Bluetooth has to be the link
    crate::speakerpolicy::on_window(&host, &win, want == Video::BluetoothOnly);
    if prev == Some(want) && (win.showing() || want != Video::Cable || live(&host, MIRROR_ROW)) {
        return;
    }
    session(|s| s.video = Some(want));
    let (row, other) = match want {
        Video::Cable => (Some(MIRROR_ROW), AIRPLAY_ROW),
        Video::Airplay => (Some(AIRPLAY_ROW), MIRROR_ROW),
        _ => (None, ""),
    };
    // the picture's rows the window started that no longer fit
    for r in [MIRROR_ROW, AIRPLAY_ROW] {
        if Some(r) != row && (r == other || row.is_none()) && session(|s| s.started.contains(&r)) == Some(true) {
            let _ = host.stop(r);
            session(|s| s.started.retain(|x| *x != r));
        }
    }
    match want {
        // the "Audio only" placeholder is the speaker's (above)
        Video::BluetoothOnly => return,
        Video::AirplayWaiting => return win.set_status(Some(airplay_no_wifi().into())),
        Video::CableWaiting => return win.set_status(Some(format!("{}\n\n{}", wired_note(), wired_no_cable()))),
        Video::Cable => win.set_status(Some(format!("{}\n\n{}", wired_note(), wired_steps()))),
        Video::Airplay => win.set_status(Some(airplay_prompt().into())),
    }
    let row = row.unwrap();
    let feature = if row == MIRROR_ROW { "screen-mirror" } else { "airplay" };
    if live(&host, row) {
        if win.showing() {
            return;
        }
        // running with its own window from before: restart it into this one
        let _ = host.stop(row);
    } else if feature_live(&host, feature) {
        // the audio-only row of the same feature holds the capture
        let _ = host.stop(if row == MIRROR_ROW { "screen-audio" } else { "airplay-audio" });
    }
    match host.start(row) {
        Ok(_) => {
            let kept = session(|s| {
                if !s.started.contains(&row) {
                    s.started.push(row);
                }
            });
            // closed while it started
            if kept.is_none() {
                let _ = host.stop(row);
            }
        }
        Err(e) => {
            session(|s| s.video = None);
            win.set_status(Some(short(&e)));
        }
    }
}

fn short(e: &str) -> String {
    let e = e.trim();
    let mut s: String = e.chars().take(140).collect();
    if s.len() < e.len() {
        s.push_str("...");
    }
    s
}

/// Why remote control cannot start: the phone is not on Bluetooth (the HID keyboard and mouse
/// are Bluetooth). None when it can.
fn remote_blocked() -> Option<String> {
    let g = crate::featuregate::check(REMOTE_ROW);
    (!g.phone_bt && !g.ready).then(|| crate::featuregate::REMOTE_NEEDS_BT.to_string())
}

/// From the gate watcher: a link came or went.
pub fn on_gates(app: &AppHandle) {
    if let Some(w) = session(|s| s.win.clone()) {
        // live both ways: Bluetooth coming up enables remote control at once
        w.set_remote_blocked(remote_blocked());
    }
    if session(|_| ()).is_some() {
        let app = app.clone();
        spawn("mirror-apply", move || apply(&app));
    }
}

/// A short line at the bottom of the open window; nothing when it is closed.
pub fn hint(text: &str) {
    if let Some(w) = session(|s| s.win.clone()) {
        w.hint(text);
    }
}

/// The `ios_shortcuts` setting was saved (the window's toggle or the settings form).
pub fn shortcuts_changed(on: bool) {
    if let Some(w) = session(|s| s.win.clone()) {
        w.set_shortcuts(on);
    }
}

/// On the window's thread: never blocks. Live on both paths: the running cable mirror and
/// AirPlay stream read their flag for every packet, so nothing restarts.
fn toggle_audio(_app: &AppHandle) {
    let Some((win, on)) = session(|s| {
        s.audio = !s.audio;
        (s.win.clone(), s.audio)
    }) else {
        return;
    };
    airplay_windows::server::set_audio_override(Some(on));
    screen_mirror_windows::api::set_play_audio(on);
    win.set_audio(on);
}

fn toggle_remote(app: &AppHandle) {
    match session(|s| s.remote) {
        Some(Remote::Off) => start_remote(app),
        Some(_) => {
            bluetooth::hid_diag!("lock: off, the remote control button");
            if let Some(h) = host(app) {
                let _ = h.send_command(REMOTE_ROW, "stop", None);
            }
            set_remote(Remote::Off);
        }
        None => {}
    }
}

fn set_remote(r: Remote) {
    if let Some(w) = session(|s| {
        s.remote = r;
        s.win.clone()
    }) {
        w.set_remote(r);
    }
}

/// Starts the remote control row if needed and asks it to take the PC's input.
fn start_remote(app: &AppHandle) {
    let Some(host) = host(app) else { return };
    let Some(win) = session(|s| s.win.clone()) else { return };
    if let Some(why) = remote_blocked() {
        bluetooth::hid_diag!("lock: refused, the phone is not on Bluetooth");
        win.hint(&why);
        return;
    }
    // a black window must never trap the cursor
    if !win.has_video() {
        bluetooth::hid_diag!("lock: refused, no picture from the phone yet");
        win.hint(i18n::t("screen.remoteWaitsForPicture"));
        return;
    }
    set_remote(Remote::Pending);
    if !live(&host, REMOTE_ROW) {
        match host.start(REMOTE_ROW) {
            Ok(_) => {
                session(|s| s.started.push(REMOTE_ROW));
            }
            Err(e) => {
                set_remote(Remote::Off);
                win.hint(&i18n::tf("screen.remoteError", &[("error", &short(&e))]));
                return;
            }
        }
    }
    if let Err(e) = host.send_command(REMOTE_ROW, "lock", None) {
        set_remote(Remote::Off);
        win.hint(&i18n::tf("screen.remoteError", &[("error", &short(&e))]));
    }
}

/// The remote control loop's events, unbatched, on its thread.
fn on_hid(win: &Handle, v: &serde_json::Value) {
    match v.get("event").and_then(|e| e.as_str()) {
        Some("forwarding") => {
            let on = v.get("on").and_then(|o| o.as_bool()).unwrap_or(false);
            let exclusive = v.get("exclusive").and_then(|o| o.as_bool()).unwrap_or(false);
            // a lock that started (the phone connected late) with no picture: let go at once
            if on && exclusive && !win.has_video() {
                bluetooth::hid_diag!("lock: off, no picture from the phone");
                remote_control_windows::api::release_now();
                set_remote(Remote::Off);
                win.hint(i18n::t("screen.remoteWaitsForPicture"));
                return;
            }
            // shared forwarding (another start) is not the window's pointer lock
            set_remote(if on && exclusive { Remote::Locked } else { Remote::Off });
        }
        Some("lock-pending") => {
            set_remote(Remote::Pending);
            win.hint(i18n::t("screen.remoteWaitingBluetooth"));
        }
        Some("lock-timeout") => {
            bluetooth::hid_diag!("lock: off, the phone never subscribed to the keyboard");
            set_remote(Remote::Off);
            win.hint(no_keyboard());
        }
        Some("disconnected") => set_remote(Remote::Off),
        _ => {}
    }
}

/// From the host's event sink: the phone's model, and rows that ended on their own.
pub fn observe(ev: &Event) {
    match ev {
        Event::Batch(v) => v.iter().for_each(observe),
        Event::Feature { id, kind, json } if id == "device-status" && kind == "status" => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return };
            let Some(m) = v.get("model").and_then(|m| m.as_str()).filter(|m| !m.is_empty()) else { return };
            let changed = {
                let mut cur = MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let c = cur.as_deref() != Some(m);
                *cur = Some(m.to_string());
                c
            };
            if changed && let Some(w) = session(|s| s.win.clone()) {
                w.set_model(outline::find(m));
            }
        }
        // the phone locked (screen off, then the mirroring torn down): say why the picture went,
        // until video comes back
        Event::Feature { id, kind, json } if id == AIRPLAY_ROW && kind == airplay_windows::api::PHONE_LOCKED_EVENT => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return };
            let locked = v.get("locked").and_then(|l| l.as_bool()).unwrap_or(false);
            if let Some((w, Some(Video::Airplay))) = session(|s| (s.win.clone(), s.video)) {
                w.set_status(Some(if locked { phone_locked() } else { airplay_prompt() }.into()));
            }
        }
        Event::State { id, state } => {
            let ended = match state {
                State::Exited { code, note } => Some(note.clone().unwrap_or_else(|| format!("stopped (code {code})"))),
                State::Crashed { message } => Some(message.clone()),
                _ => None,
            };
            let Some(why) = ended else { return };
            if id == REMOTE_ROW {
                bluetooth::hid_diag!("remote control row ended: {why}");
                if let Some(w) = session(|s| {
                    s.started.retain(|r| *r != REMOTE_ROW);
                    s.win.clone()
                }) {
                    set_remote(Remote::Off);
                    w.hint(&i18n::tf("screen.remoteError", &[("error", &short(&why))]));
                }
            } else if id == MIRROR_ROW || id == AIRPLAY_ROW {
                if let Some(w) = session(|s| {
                    s.started.retain(|r| r != id);
                    s.video = None;
                    s.win.clone()
                }) && !w.showing()
                {
                    w.set_status(Some(i18n::tf("screen.stopped", &[("error", &short(&why))])));
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(cable: bool, airplay: bool, bluetooth: bool) -> Routes {
        Routes { cable, airplay, bluetooth }
    }

    fn every() -> Vec<Routes> {
        (0..8).map(|i| r(i & 1 != 0, i & 2 != 0, i & 4 != 0)).collect()
    }

    #[test]
    fn airplay_mode_never_turns_to_the_cable() {
        for x in every() {
            let v = pick(x, false);
            assert!(!matches!(v, Video::Cable | Video::CableWaiting), "{v:?}");
        }
        // the cable the only route still waits for AirPlay
        assert_eq!(pick(r(true, false, false), false), Video::AirplayWaiting);
        assert_eq!(pick(r(true, false, true), false), Video::AirplayWaiting);
        assert_eq!(pick(r(true, true, true), false), Video::Airplay);
        assert_eq!(pick(r(false, false, true), false), Video::BluetoothOnly);
        assert_eq!(pick(r(false, false, false), false), Video::AirplayWaiting);
    }

    #[test]
    fn wired_mode_only_when_picked() {
        for x in every() {
            let v = pick(x, true);
            assert!(matches!(v, Video::Cable | Video::CableWaiting), "{v:?}");
        }
        assert_eq!(pick(r(true, true, false), true), Video::Cable);
        assert_eq!(pick(r(false, true, false), true), Video::CableWaiting);
    }

    #[test]
    fn the_wired_note_is_plain() {
        for t in [wired_note(), wired_steps(), wired_no_cable(), airplay_no_wifi(), airplay_prompt()] {
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}') && !t.contains(" - "), "{t}");
        }
    }
}
