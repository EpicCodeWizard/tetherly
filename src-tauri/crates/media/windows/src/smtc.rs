//! Publishes AMS state to the Windows media flyout (SMTC) from an `ams-smtc`
//! thread: a control window for messages, and one surface window per identity.
//! Windows must be top-level: `GetForWindow` rejects HWND_MESSAGE.

use crate::ams::client::AmsHub;
use crate::ams::latency::Metric;
use crate::ams::protocol::RemoteCommand;
use crate::ams::seek::{SeekChase, SeekEnd, SeekStep, StepBook};
use crate::ams::smtc_plan::{
    button_command, optimistic_status, timeline_refresh, view, Button, ChaseStep, ModeChase,
    Repeat, SmtcView, Status, Timeline,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, Ref, HSTRING};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::{
    AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode, MediaPlaybackStatus,
    MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    ShuffleEnabledChangeRequestedEventArgs, SystemMediaTransportControls,
    SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsDisplayUpdater, SystemMediaTransportControlsTimelineProperties,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostMessageW, PostQuitMessage, RegisterClassW, SetTimer, TranslateMessage, MSG, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

const WM_APP_STATE: u32 = WM_APP + 1;
const WM_APP_OPTIMISTIC: u32 = WM_APP + 2;
const WM_APP_SHUFFLE: u32 = WM_APP + 3;
const WM_APP_REPEAT: u32 = WM_APP + 4;
const WM_APP_SEEK: u32 = WM_APP + 5;
const WM_APP_IDENTITY: u32 = WM_APP + 6;
const TICK_TIMER: usize = 1;
const TICK_MS: u32 = 250;
const OPTIMISTIC_HOLD: Duration = Duration::from_secs(1);
const CLASS: windows::core::PCWSTR = w!("AncsBridgeMediaWindow");

const AUMID_PREFIX: &str = "AncsBridge.Media.";

/// Only the control window's WM_DESTROY ends the message loop.
static CONTROL_HWND: AtomicUsize = AtomicUsize::new(0);

/// Blocking; called off the UI thread.
pub type IconResolver = Arc<dyn Fn(&str) -> Option<std::path::PathBuf> + Send + Sync>;

#[derive(Clone)]
pub struct SmtcOptions {
    /// Closed-loop skip seek on timeline drags (otherwise snap back).
    pub seek: bool,
    /// `None` always uses the apple silhouette.
    pub icon: Option<IconResolver>,
}

pub struct SmtcHandle {
    hwnd: usize,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SmtcHandle {
    pub fn stop(mut self) {
        post(self.hwnd, WM_CLOSE, 0, 0);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn post(hwnd: usize, msg: u32, w: usize, l: isize) -> bool {
    // SAFETY: posting to a window we created; a stale HWND only fails.
    unsafe {
        PostMessageW(
            Some(HWND(hwnd as *mut core::ffi::c_void)),
            msg,
            WPARAM(w),
            LPARAM(l),
        )
    }
    .is_ok()
}

/// The icon kind is in the id: Windows caches an AUMID's icon at first sight.
pub fn aumid_for(name: &str, app_icon: bool) -> String {
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(64)
        .collect();
    let kind = if app_icon { "app" } else { "apple" };
    format!("{AUMID_PREFIX}{safe}.{kind}")
}

type Ready = Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>;

/// `None` (logged) if SMTC is unavailable.
pub fn spawn(hub: AmsHub, opts: SmtcOptions) -> Option<SmtcHandle> {
    let (tx, rx) = std::sync::mpsc::channel::<Option<usize>>();
    let thread = std::thread::Builder::new()
        .name("ams-smtc".into())
        .spawn(move || run(hub, opts, tx))
        .ok()?;
    match rx.recv() {
        Ok(Some(hwnd)) => Some(SmtcHandle {
            hwnd,
            thread: Some(thread),
        }),
        _ => {
            let _ = thread.join();
            None
        }
    }
}

/// A window and SMTC object under one identity; no name means Windows' default identity.
struct Surface {
    hwnd: usize,
    name: Option<String>,
    smtc: SystemMediaTransportControls,
    updater: SystemMediaTransportControlsDisplayUpdater,
    tokens: Vec<(&'static str, i64)>,
}

impl Surface {
    fn close(mut self) {
        for (name, t) in self.tokens.drain(..) {
            let _ = match name {
                "button" => self.smtc.RemoveButtonPressed(t),
                "shuffle" => self.smtc.RemoveShuffleEnabledChangeRequested(t),
                "repeat" => self.smtc.RemoveAutoRepeatModeChangeRequested(t),
                _ => self.smtc.RemovePlaybackPositionChangeRequested(t),
            };
        }
        let _ = self.smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        let _ = self.smtc.SetIsEnabled(false);
        // SAFETY: a window this thread created.
        let _ = unsafe { DestroyWindow(HWND(self.hwnd as *mut core::ffi::c_void)) };
    }
}

struct Ctx {
    hub: AmsHub,
    opts: SmtcOptions,
    control: usize,
    surface: Option<Surface>,
    pending: Arc<AtomicBool>,
    applied: Option<SmtcView>,
    shown_status: Option<Status>,
    applied_seq: u64,
    last_timeline: Option<(Timeline, Instant)>,
    optimistic: Option<(Status, Instant)>,
    shuffle_chase: Option<ModeChase<bool>>,
    repeat_chase: Option<ModeChase<Repeat>>,
    seek: Option<SeekChase>,
    steps: StepBook,
    /// name -> prepared AUMID
    ready: Ready,
    resolving: Option<String>,
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

fn run(hub: AmsHub, opts: SmtcOptions, ready: std::sync::mpsc::Sender<Option<usize>>) {
    // SAFETY: per-thread COM init for this UI thread; balanced below.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    crate::ams::raise_thread_priority();
    let ctx = match setup(hub, opts) {
        Ok(ctx) => ctx,
        Err(e) => {
            tracing::warn!("Windows media controls unavailable: {e}");
            let _ = ready.send(None);
            if com.is_ok() {
                unsafe { CoUninitialize() };
            }
            return;
        }
    };
    let hwnd = ctx.control;
    CTX.with(|c| *c.borrow_mut() = Some(ctx));
    let _ = ready.send(Some(hwnd));
    post(hwnd, WM_APP_STATE, 0, 0);
    // SAFETY: standard message loop on the thread that owns the windows.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    CTX.with(|c| c.borrow_mut().take());
    CONTROL_HWND.store(0, Ordering::SeqCst);
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
}

fn create_window(title: &HSTRING) -> windows::core::Result<HWND> {
    // SAFETY: plain Win32 window creation on this thread.
    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // fails harmlessly once the class exists
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            title,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    }
}

fn setup(hub: AmsHub, opts: SmtcOptions) -> windows::core::Result<Ctx> {
    let control = create_window(&HSTRING::from("ancs-bridge media control"))?;
    let control_u = control.0 as usize;
    CONTROL_HWND.store(control_u, Ordering::SeqCst);

    let pending = Arc::new(AtomicBool::new(false));
    let p = pending.clone();
    hub.add_waker(move || {
        if !p.swap(true, Ordering::AcqRel) {
            post(control_u, WM_APP_STATE, 0, 0);
        }
    });
    // SAFETY: timer on our own window.
    unsafe { SetTimer(Some(control), TICK_TIMER, TICK_MS, None) };

    Ok(Ctx {
        hub,
        opts,
        control: control_u,
        surface: None,
        pending,
        applied: None,
        shown_status: None,
        applied_seq: 0,
        last_timeline: None,
        optimistic: None,
        shuffle_chase: None,
        repeat_chase: None,
        seek: None,
        steps: StepBook::default(),
        ready: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        resolving: None,
    })
}

fn create_surface(
    hub: &AmsHub,
    control: usize,
    name: Option<&str>,
    aumid: Option<&str>,
) -> windows::core::Result<Surface> {
    let aumid = aumid.map(str::to_string);
    let hwnd = create_window(&HSTRING::from(name.unwrap_or("ancs-bridge media")))?;
    let made = (|| {
        if let Some(aumid) = &aumid {
            set_window_aumid(hwnd, aumid)?;
        }
        let interop = windows::core::factory::<
            SystemMediaTransportControls,
            ISystemMediaTransportControlsInterop,
        >()?;
        // SAFETY: hwnd is a live top-level window owned by this thread.
        let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        let updater = smtc.DisplayUpdater()?;
        updater.SetType(MediaPlaybackType::Music)?;
        smtc.SetIsEnabled(false)?;
        smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        let tokens = hook_events(hub, control, &smtc)?;
        Ok(Surface {
            hwnd: hwnd.0 as usize,
            name: name.map(str::to_string),
            smtc,
            updater,
            tokens,
        })
    })();
    if made.is_err() {
        // SAFETY: our own window.
        let _ = unsafe { DestroyWindow(hwnd) };
    } else if let (Some(name), Some(aumid)) = (name, &aumid) {
        tracing::info!("media flyout identity: {name} ({aumid})");
    }
    made
}

fn hook_events(
    hub: &AmsHub,
    control: usize,
    smtc: &SystemMediaTransportControls,
) -> windows::core::Result<Vec<(&'static str, i64)>> {
    let mut tokens = Vec::new();
    let h = hub.clone();
    tokens.push((
        "button",
        smtc.ButtonPressed(&TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            let t_btn = Instant::now();
            if let Ok(args) = args.ok() {
                if let Some(b) = args.Button().ok().and_then(map_button) {
                    on_button(&h, control, b, t_btn);
                }
            }
            Ok(())
        }))?,
    ));
    tokens.push((
        "shuffle",
        smtc.ShuffleEnabledChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            ShuffleEnabledChangeRequestedEventArgs,
        >::new(
            move |_, args: Ref<ShuffleEnabledChangeRequestedEventArgs>| {
                if let Ok(v) = args.ok().and_then(|a| a.RequestedShuffleEnabled()) {
                    post(control, WM_APP_SHUFFLE, v as usize, 0);
                }
                Ok(())
            },
        ))?,
    ));
    tokens.push((
        "repeat",
        smtc.AutoRepeatModeChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            AutoRepeatModeChangeRequestedEventArgs,
        >::new(
            move |_, args: Ref<AutoRepeatModeChangeRequestedEventArgs>| {
                if let Ok(m) = args.ok().and_then(|a| a.RequestedAutoRepeatMode()) {
                    post(control, WM_APP_REPEAT, m.0 as usize, 0);
                }
                Ok(())
            },
        ))?,
    ));
    tokens.push((
        "seek",
        smtc.PlaybackPositionChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        >::new(
            move |_, args: Ref<PlaybackPositionChangeRequestedEventArgs>| {
                if let Ok(ts) = args.ok().and_then(|a| a.RequestedPlaybackPosition()) {
                    post(control, WM_APP_SEEK, 0, (ts.Duration / 10_000) as isize);
                }
                Ok(())
            },
        ))?,
    ));
    Ok(tokens)
}

fn map_button(b: SystemMediaTransportControlsButton) -> Option<Button> {
    Some(match b {
        SystemMediaTransportControlsButton::Play => Button::Play,
        SystemMediaTransportControlsButton::Pause => Button::Pause,
        SystemMediaTransportControlsButton::Stop => Button::Stop,
        SystemMediaTransportControlsButton::Next => Button::Next,
        SystemMediaTransportControlsButton::Previous => Button::Previous,
        SystemMediaTransportControlsButton::FastForward => Button::FastForward,
        SystemMediaTransportControlsButton::Rewind => Button::Rewind,
        _ => return None,
    })
}

/// Runs on a WinRT thread: send at once, the UI thread shows the optimistic status.
fn on_button(hub: &AmsHub, control: usize, b: Button, t_btn: Instant) {
    let snap = hub.snapshot();
    let Some(cmd) = button_command(b, &snap) else {
        tracing::debug!(?b, "SMTC button has no supported AMS command");
        return;
    };
    match hub.send_at(cmd, t_btn) {
        Ok(_) => {
            if let Some(st) = optimistic_status(b) {
                post(
                    control,
                    WM_APP_OPTIMISTIC,
                    (st == Status::Playing) as usize,
                    0,
                );
            }
        }
        Err(e) => tracing::debug!(command = %cmd, "SMTC button not sent: {e}"),
    }
}

/// The flyout attributes the window's SMTC session to this AUMID.
fn set_window_aumid(hwnd: HWND, aumid: &str) -> windows::core::Result<()> {
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::CoTaskMemAlloc;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyStore, SHGetPropertyStoreForWindow,
    };
    // SAFETY: the PROPVARIANT owns a CoTaskMem string that PropVariantClear
    // frees; the store belongs to our live window.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        let wide: Vec<u16> = aumid.encode_utf16().chain(Some(0)).collect();
        let p = CoTaskMemAlloc(wide.len() * 2) as *mut u16;
        if p.is_null() {
            return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        let mut pv = PROPVARIANT::default();
        (*pv.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*pv.Anonymous.Anonymous).Anonymous.pwszVal = windows::core::PWSTR(p);
        let r = store
            .SetValue(&PKEY_AppUserModel_ID, &pv)
            .and_then(|_| store.Commit());
        let _ = PropVariantClear(&mut pv);
        r
    }
}

fn timespan(secs: f64) -> TimeSpan {
    TimeSpan {
        Duration: (secs.max(0.0) * 10_000_000.0) as i64,
    }
}

impl Ctx {
    fn want_identity(&mut self, name: Option<&str>) {
        if self
            .surface
            .as_ref()
            .is_some_and(|s| s.name.as_deref() == name)
        {
            return;
        }
        let Some(name) = name else {
            self.ensure_surface(None, None);
            return;
        };
        let ready = self.ready.lock().ok().and_then(|m| m.get(name).cloned());
        if let Some(aumid) = ready {
            self.ensure_surface(Some(name), Some(&aumid));
            return;
        }
        if self.resolving.as_deref() == Some(name) {
            return;
        }
        self.resolving = Some(name.to_string());
        let (name, ready, resolver, control) = (
            name.to_string(),
            self.ready.clone(),
            self.opts.icon.clone(),
            self.control,
        );
        let _ = std::thread::Builder::new()
            .name("ams-identity".into())
            .spawn(move || {
                let _ = bluetooth::com::init_mta();
                let icon = resolver.and_then(|r| r(&name));
                let aumid = aumid_for(&name, icon.is_some());
                crate::media_identity::prepare(&name, &aumid, icon.as_deref());
                tracing::info!(
                    icon = if icon.is_some() { "app icon" } else { "apple" },
                    "media flyout identity ready: {name}"
                );
                if let Ok(mut m) = ready.lock() {
                    m.insert(name, aumid);
                }
                post(control, WM_APP_IDENTITY, 0, 0);
            });
    }

    fn ensure_surface(&mut self, name: Option<&str>, aumid: Option<&str>) {
        if self
            .surface
            .as_ref()
            .is_some_and(|s| s.name.as_deref() == name)
        {
            return;
        }
        if let Some(old) = self.surface.take() {
            tracing::info!(
                "phone name changed ({:?} → {:?}); rebuilding media flyout identity",
                old.name,
                name
            );
            old.close();
        }
        match create_surface(&self.hub, self.control, name, aumid) {
            Ok(s) => {
                self.surface = Some(s);
                // a new SMTC object needs everything re-sent
                self.applied = None;
                self.shown_status = None;
                self.last_timeline = None;
            }
            Err(e) => tracing::warn!("Windows media controls unavailable: {e}"),
        }
    }

    fn update(&mut self) {
        self.pending.store(false, Ordering::Release);
        let snap = self.hub.snapshot();
        // only with an active player, so the flyout never shows an empty card
        if snap.link.state == crate::ams::model::LinkState::Ready && snap.has_player() {
            let name = snap
                .player
                .name
                .clone()
                .or_else(|| snap.link.phone_name.clone())
                .filter(|n| !n.trim().is_empty());
            self.want_identity(name.as_deref());
        }
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        let smtc = surface.smtc.clone();
        let v = view(&snap);
        let now = Instant::now();
        let prev = self.applied.take();
        let first = prev.is_none();
        let changed = |f: &dyn Fn(&SmtcView) -> bool| prev.as_ref().is_none_or(f);

        if changed(&|p| p.enabled != v.enabled) {
            let _ = smtc.SetIsEnabled(v.enabled);
        }

        if let Some((_, pressed)) = self.optimistic {
            let confirmed = snap.player.elapsed_received_at.is_some_and(|t| t > pressed)
                || changed(&|p| p.status != v.status);
            if confirmed || now.duration_since(pressed) > OPTIMISTIC_HOLD {
                self.optimistic = None;
            }
        }
        let status = self.optimistic.map(|(s, _)| s).unwrap_or(v.status);
        if self.shown_status != Some(status) {
            let _ = smtc.SetPlaybackStatus(match status {
                Status::Closed => MediaPlaybackStatus::Closed,
                Status::Paused => MediaPlaybackStatus::Paused,
                Status::Playing => MediaPlaybackStatus::Playing,
            });
            self.shown_status = Some(status);
        }

        let meta_changed = changed(&|p| p.metadata != v.metadata);
        if meta_changed {
            self.set_metadata(&v);
        }
        if changed(&|p| p.shuffle != v.shuffle) || first {
            if let Some(s) = v.shuffle {
                let _ = smtc.SetShuffleEnabled(s);
            }
        }
        if changed(&|p| p.repeat != v.repeat) || first {
            if let Some(r) = v.repeat {
                let _ = smtc.SetAutoRepeatMode(map_repeat(r));
            }
        }
        if changed(&|p| p.rate != v.rate) {
            if let Some(r) = v.rate.filter(|r| *r != 0.0) {
                let _ = smtc.SetPlaybackRate(r);
            }
        }
        if changed(&|p| p.buttons != v.buttons) {
            let b = v.buttons;
            let _ = smtc.SetIsPlayEnabled(b.play);
            let _ = smtc.SetIsPauseEnabled(b.pause);
            let _ = smtc.SetIsStopEnabled(b.stop);
            let _ = smtc.SetIsNextEnabled(b.next);
            let _ = smtc.SetIsPreviousEnabled(b.previous);
            let _ = smtc.SetIsFastForwardEnabled(b.fast_forward);
            let _ = smtc.SetIsRewindEnabled(b.rewind);
        }
        if meta_changed || self.last_timeline.is_none_or(|(t, _)| t != v.timeline) {
            self.publish_timeline(v.timeline, now);
        }

        let shuffle_changed = changed(&|p| p.shuffle != v.shuffle);
        let repeat_changed = changed(&|p| p.repeat != v.repeat);
        self.applied = Some(v);
        self.drive_chases(shuffle_changed, repeat_changed, now);
        if let Some(mut c) = self.seek.take() {
            let steps = self.steps.for_player(&snap);
            let step = c.on_update(&snap, steps, now);
            self.seek_step(c, step);
        }

        if snap.seq != self.applied_seq {
            self.applied_seq = snap.seq;
            // the first publish measures start-up, not the path
            if let Some(rx) = snap.rx_at.filter(|_| !first) {
                self.hub.latency().record(Metric::RxToSmtc, rx.elapsed());
            }
        }
    }

    fn set_metadata(&self, v: &SmtcView) {
        let Some(s) = self.surface.as_ref() else {
            return;
        };
        let u = &s.updater;
        let _ = u.SetType(MediaPlaybackType::Music);
        if let Ok(m) = u.MusicProperties() {
            let _ = m.SetTitle(&v.metadata.title.as_str().into());
            let _ = m.SetArtist(&v.metadata.artist.as_str().into());
            let _ = m.SetAlbumTitle(&v.metadata.album.as_str().into());
            let _ = m.SetTrackNumber(v.metadata.track_number);
            let _ = m.SetAlbumTrackCount(v.metadata.track_count);
        }
        let _ = u.Update();
    }

    fn publish_timeline(&mut self, t: Timeline, now: Instant) {
        let Some(s) = self.surface.as_ref() else {
            return;
        };
        let Ok(p) = SystemMediaTransportControlsTimelineProperties::new() else {
            return;
        };
        let zero = timespan(0.0);
        let end = timespan(t.duration);
        let _ = p.SetStartTime(zero);
        let _ = p.SetMinSeekTime(zero);
        let _ = p.SetEndTime(end);
        let _ = p.SetMaxSeekTime(end);
        let _ = p.SetPosition(timespan(t.position_at(now)));
        let _ = s.smtc.UpdateTimelineProperties(&p);
        self.last_timeline = Some((t, now));
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let Some(v) = self.applied.clone() else {
            return;
        };
        if let (Some(every), Some((t, at))) = (timeline_refresh(&v), self.last_timeline) {
            if now.duration_since(at) >= every {
                self.publish_timeline(t, now);
            }
        }
        if let Some(step) = self.seek.as_ref().and_then(|c| c.on_tick(now)) {
            if let Some(c) = self.seek.take() {
                self.seek_step(c, step);
            }
        }
        if self
            .optimistic
            .is_some_and(|(_, p)| now.duration_since(p) > OPTIMISTIC_HOLD)
            || self.shuffle_chase.is_some_and(|c| now >= c.deadline)
            || self.repeat_chase.is_some_and(|c| now >= c.deadline)
        {
            self.update();
        }
    }

    fn drive_chases(&mut self, shuffle_changed: bool, repeat_changed: bool, now: Instant) {
        let Some(v) = self.applied.clone() else {
            return;
        };
        let Some(smtc) = self.surface.as_ref().map(|s| s.smtc.clone()) else {
            return;
        };
        if let Some(mut c) = self.shuffle_chase.take() {
            match c.step(v.shuffle, shuffle_changed, now) {
                ChaseStep::Send => {
                    if self.hub.send(RemoteCommand::AdvanceShuffleMode).is_ok() {
                        self.shuffle_chase = Some(c);
                    } else if let Some(s) = v.shuffle {
                        let _ = smtc.SetShuffleEnabled(s);
                    }
                }
                ChaseStep::Wait => self.shuffle_chase = Some(c),
                ChaseStep::Finish => {
                    if let Some(s) = v.shuffle {
                        let _ = smtc.SetShuffleEnabled(s);
                    }
                }
            }
        }
        if let Some(mut c) = self.repeat_chase.take() {
            match c.step(v.repeat, repeat_changed, now) {
                ChaseStep::Send => {
                    if self.hub.send(RemoteCommand::AdvanceRepeatMode).is_ok() {
                        self.repeat_chase = Some(c);
                    } else if let Some(r) = v.repeat {
                        let _ = smtc.SetAutoRepeatMode(map_repeat(r));
                    }
                }
                ChaseStep::Wait => self.repeat_chase = Some(c),
                ChaseStep::Finish => {
                    if let Some(r) = v.repeat {
                        let _ = smtc.SetAutoRepeatMode(map_repeat(r));
                    }
                }
            }
        }
    }

    fn on_seek(&mut self, requested_ms: isize) {
        let now = Instant::now();
        if self.opts.seek {
            let snap = self.hub.snapshot();
            let target = requested_ms as f64 / 1000.0;
            if self.seek.take().is_some() {
                tracing::debug!("seek replaced by a new request");
            }
            let steps = self.steps.for_player(&snap);
            let (c, step) = SeekChase::start(target, &snap, steps, now);
            tracing::debug!(target, "seek requested");
            self.seek_step(c, step);
        }
        // show the phone's real position until it actually moves
        if let Some((t, _)) = self.last_timeline {
            self.publish_timeline(t, now);
        }
    }

    fn seek_step(&mut self, c: SeekChase, step: SeekStep) {
        match step {
            SeekStep::Send(cmd) => match self.hub.send(cmd) {
                Ok(_) => self.seek = Some(c),
                Err(e) => tracing::info!("seek stopped: {e}"),
            },
            SeekStep::Wait => self.seek = Some(c),
            SeekStep::Done(end) => {
                let pos = self.hub.snapshot().position_at(Instant::now());
                match end {
                    SeekEnd::Reached => tracing::debug!(
                        target = c.target,
                        position = ?pos,
                        skips = c.skips,
                        "seek done"
                    ),
                    SeekEnd::Unsupported => {
                        tracing::info!(
                            "seek not possible: this app does not offer skip forward/back"
                        )
                    }
                    SeekEnd::NoEffect => tracing::info!("seek stopped: the app ignored the skip"),
                    other => tracing::debug!(?other, skips = c.skips, "seek stopped"),
                }
                let now = Instant::now();
                if let Some((t, _)) = self.last_timeline {
                    self.publish_timeline(t, now);
                }
            }
        }
    }

    fn shutdown(&mut self) {
        // SAFETY: our own window and timer.
        unsafe {
            let _ = KillTimer(
                Some(HWND(self.control as *mut core::ffi::c_void)),
                TICK_TIMER,
            );
        }
        if let Some(s) = self.surface.take() {
            s.close();
        }
    }
}

fn map_repeat(r: Repeat) -> MediaPlaybackAutoRepeatMode {
    match r {
        Repeat::None => MediaPlaybackAutoRepeatMode::None,
        Repeat::Track => MediaPlaybackAutoRepeatMode::Track,
        Repeat::List => MediaPlaybackAutoRepeatMode::List,
    }
}

fn unmap_repeat(v: usize) -> Repeat {
    match v as i32 {
        x if x == MediaPlaybackAutoRepeatMode::Track.0 => Repeat::Track,
        x if x == MediaPlaybackAutoRepeatMode::List.0 => Repeat::List,
        _ => Repeat::None,
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let is_control = hwnd.0 as usize == CONTROL_HWND.load(Ordering::SeqCst);
    let handled = is_control
        && CTX.with(|cell| {
            // a WinRT call from this STA can pump messages and re-enter: defer
            let Ok(mut guard) = cell.try_borrow_mut() else {
                if (WM_APP..WM_APP + 0x100).contains(&msg) {
                    post(hwnd.0 as usize, msg, wparam.0, lparam.0);
                    return true;
                }
                return false;
            };
            let Some(ctx) = guard.as_mut() else {
                return false;
            };
            match msg {
                WM_APP_STATE => ctx.update(),
                WM_APP_OPTIMISTIC => {
                    let st = if wparam.0 != 0 {
                        Status::Playing
                    } else {
                        Status::Paused
                    };
                    ctx.optimistic = Some((st, Instant::now()));
                    ctx.update();
                }
                WM_APP_SHUFFLE => {
                    ctx.shuffle_chase = Some(ModeChase::start(wparam.0 != 0, Instant::now()));
                    ctx.update();
                }
                WM_APP_REPEAT => {
                    ctx.repeat_chase =
                        Some(ModeChase::start(unmap_repeat(wparam.0), Instant::now()));
                    ctx.update();
                }
                WM_APP_SEEK => ctx.on_seek(lparam.0),
                WM_APP_IDENTITY => {
                    ctx.resolving = None;
                    ctx.update();
                }
                WM_TIMER if wparam.0 == TICK_TIMER => ctx.tick(),
                WM_CLOSE => {
                    ctx.shutdown();
                    // SAFETY: destroying our own window.
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                _ => return false,
            }
            true
        });
    if handled {
        return LRESULT(0);
    }
    if msg == WM_DESTROY && is_control {
        // SAFETY: ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::aumid_for;

    #[test]
    fn aumid_is_registry_safe() {
        assert_eq!(
            aumid_for("Phone-1", false),
            "AncsBridge.Media.Phone_1.apple"
        );
        assert_eq!(
            aumid_for("Sam’s phone", true),
            "AncsBridge.Media.Sam_s_phone.app"
        );
        assert!(aumid_for(&"x".repeat(200), true).len() < 100);
    }
}

#[cfg(test)]
mod live {
    //! Opt-in check against the real Windows media session manager, no phone:
    //! `cargo test smtc_live -- --ignored --nocapture`
    use super::*;
    use crate::ams::client::{AmsChar, Characteristics, HubConfig, WriteMode};
    use crate::ams::fake::{FakeTransport, Op};
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PS,
    };

    fn eu(hub: &AmsHub, e: u8, a: u8, v: &str) {
        let mut p = vec![e, a, 0];
        p.extend_from_slice(v.as_bytes());
        hub.on_notify(AmsChar::EntityUpdate, &p, Instant::now());
    }

    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn find_session(title: &str) -> Session {
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let mut found = None;
        wait_for("our SMTC session", || {
            let sessions = mgr.GetSessions().unwrap();
            for i in 0..sessions.Size().unwrap() {
                let s = sessions.GetAt(i).unwrap();
                if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|o| o.join()) {
                    if p.Title().map(|t| t.to_string_lossy()) == Ok(title.to_string()) {
                        found = Some(s);
                        return true;
                    }
                }
            }
            false
        });
        found.unwrap()
    }

    fn rc_writes(fake: &FakeTransport) -> Vec<u8> {
        fake.ops()
            .into_iter()
            .filter_map(|o| match o {
                Op::Write(AmsChar::RemoteCommand, v, _) => Some(v[0]),
                _ => None,
            })
            .collect()
    }

    #[test]
    #[ignore = "drives the real Windows media flyout; run manually"]
    fn smtc_live_round_trip() {
        bluetooth::com::init_mta().unwrap();
        let hub = AmsHub::new(HubConfig::default());
        let mut chars = Characteristics::all();
        chars.remote_command.write_without_response = true;
        let fake = Arc::new(FakeTransport::new(chars));

        // simulated phone: 30 s skips, position reported after each
        let pos = Arc::new(std::sync::Mutex::new(42.0f64));
        let (h2, p2) = (hub.clone(), pos.clone());
        *fake.on_write.lock().unwrap() = Some(Box::new(move |ch, data| {
            if ch != AmsChar::RemoteCommand {
                return;
            }
            let mut p = p2.lock().unwrap();
            match data[0] {
                9 => *p = (*p + 30.0).min(200.0),
                10 => *p = (*p - 30.0).max(0.0),
                _ => return,
            }
            let mut pdu = vec![0, 1, 0];
            pdu.extend_from_slice(format!("0,0.0,{}", *p).as_bytes());
            let h = h2.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                h.on_notify(AmsChar::EntityUpdate, &pdu, Instant::now());
            });
        }));

        let phone = format!("Test Phone {}", std::process::id());
        hub.set_phone_name(Some(phone.clone()));
        let epoch = hub.begin_connection();
        hub.attach(fake.clone(), None, epoch).unwrap();
        hub.on_notify(
            AmsChar::RemoteCommand,
            &[0, 1, 2, 3, 4, 7, 8, 9, 10],
            Instant::now(),
        );
        let title = format!("AMS live test {}", std::process::id());
        let player = format!("Test Player {}", std::process::id());
        eu(&hub, 0, 0, &player);
        eu(&hub, 2, 0, "Test Artist");
        eu(&hub, 2, 1, "Test Album");
        eu(&hub, 2, 2, &title);
        eu(&hub, 2, 3, "200");
        eu(&hub, 1, 2, "0");
        eu(&hub, 1, 3, "0");
        eu(&hub, 1, 0, "2");
        eu(&hub, 1, 1, "9");
        eu(&hub, 0, 1, "0,0.0,42.0");

        let handle = spawn(
            hub.clone(),
            SmtcOptions {
                seek: true,
                icon: None,
            },
        )
        .expect("SMTC thread");
        let session = find_session(&title);
        assert_eq!(
            session.SourceAppUserModelId().unwrap().to_string_lossy(),
            aumid_for(&player, false)
        );
        assert!(crate::media_identity::shortcut_path(&player).is_file());
        let props = session
            .TryGetMediaPropertiesAsync()
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(props.Artist().unwrap().to_string_lossy(), "Test Artist");
        assert_eq!(props.AlbumTitle().unwrap().to_string_lossy(), "Test Album");
        // queue index 2 is zero-based
        assert_eq!(props.TrackNumber().unwrap(), 3);
        assert_eq!(props.AlbumTrackCount().unwrap(), 9);
        let tl = session.GetTimelineProperties().unwrap();
        assert_eq!(tl.EndTime().unwrap().Duration, 200 * 10_000_000);
        assert_eq!(tl.Position().unwrap().Duration, 42 * 10_000_000);
        let status = || session.GetPlaybackInfo().unwrap().PlaybackStatus().unwrap();
        wait_for("Paused", || status() == PS::Paused);

        // unknown skip size (30 s here)
        fake.clear_ops();
        assert!(session
            .TryChangePlaybackPositionAsync(150 * 10_000_000)
            .unwrap()
            .join()
            .unwrap());
        wait_for("seek to settle near 150", || {
            (*pos.lock().unwrap() - 150.0).abs() <= 15.0
        });
        std::thread::sleep(Duration::from_millis(500));
        let landed = *pos.lock().unwrap();
        println!(
            "seek 42 → 150 landed at {landed} with {:?}",
            rc_writes(&fake)
        );
        assert!((landed - 150.0).abs() <= 15.0);
        wait_for("flyout shows the new position", || {
            let p = session.GetTimelineProperties().unwrap().Position().unwrap();
            (p.Duration / 10_000_000) as f64 == landed
        });

        eu(&hub, 0, 1, &format!("1,1.0,{landed}"));
        wait_for("Playing", || status() == PS::Playing);
        fake.clear_ops();
        assert!(session.TrySkipNextAsync().unwrap().join().unwrap());
        wait_for("NextTrack write", || rc_writes(&fake).contains(&3));
        assert!(session.TryPauseAsync().unwrap().join().unwrap());
        wait_for("Pause write", || rc_writes(&fake).contains(&1));
        wait_for("optimistic Paused", || status() == PS::Paused);
        assert!(fake.ops().iter().any(|o| matches!(
            o,
            Op::Write(AmsChar::RemoteCommand, _, WriteMode::WithoutResponse)
        )));

        assert!(session
            .TryChangeShuffleActiveAsync(true)
            .unwrap()
            .join()
            .unwrap());
        wait_for("AdvanceShuffleMode write", || rc_writes(&fake).contains(&8));
        eu(&hub, 1, 2, "2");
        wait_for("shuffle active", || {
            session
                .GetPlaybackInfo()
                .and_then(|p| p.IsShuffleActive())
                .and_then(|r| r.Value())
                .unwrap_or(false)
        });

        let renamed = format!("{player} B");
        eu(&hub, 0, 0, &renamed);
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        wait_for("session under the new name", || {
            let ss = mgr.GetSessions().unwrap();
            (0..ss.Size().unwrap()).any(|i| {
                ss.GetAt(i)
                    .and_then(|s| s.SourceAppUserModelId())
                    .map(|a| a.to_string_lossy() == aumid_for(&renamed, false))
                    .unwrap_or(false)
            })
        });

        println!("{}", hub.latency().format_report());
        handle.stop();
        hub.shutdown();
        for name in [&player, &renamed] {
            crate::media_identity::remove(name);
            // registry API, not reg.exe off PATH
            let key = HSTRING::from(format!(
                r"Software\Classes\AppUserModelId\{}",
                aumid_for(name, false)
            ));
            unsafe {
                let _ = windows::Win32::System::Registry::RegDeleteTreeW(
                    windows::Win32::System::Registry::HKEY_CURRENT_USER,
                    &key,
                );
            }
        }
    }
}
