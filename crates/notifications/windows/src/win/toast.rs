//! Windows toasts for mirrored notifications: build, show, update, remove.
//! Clicks and dismissals arrive on the in-process `Activated` / `Dismissed`
//! events (no COM activator) and go back to the engine as `ToastInteraction`.

use crate::config::{OverlaySettings, Presenter};
use crate::error::AppResult;
use crate::model::{ActionKind, NotificationRecord};
use crate::win::overlay::{
    Card, ClickAction, HistoryRef, Overlay, OverlayConfig, OverlayEvent, OverlayHandle,
};
use crate::win::toast_identity::{header_name, known_name, Choice, Identities};
use crate::win::toast_stack::{
    decode_build_revision, stacking_supported, Stack, STACK_DWELL, STACK_MAX,
};
use crate::win::util::hs;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;
use windows::core::Interface;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastDismissalReason, ToastDismissedEventArgs, ToastNotification,
    ToastNotificationManager, ToastNotifier,
};

pub const TOAST_GROUP: &str = "ancs";

#[derive(Debug, Clone)]
pub enum ToastInteraction {
    Activated { uid: u32, action: ActionKind },
    Dismissed { uid: u32, reason: DismissReason },
}

/// Only `UserCanceled` may send the negative action to the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissReason {
    /// X or swipe.
    UserCanceled,
    /// Moved to Notification Center; not a user-intent signal.
    TimedOut,
    ApplicationHidden,
}

impl DismissReason {
    fn from_win(reason: ToastDismissalReason) -> Self {
        match reason {
            ToastDismissalReason::UserCanceled => DismissReason::UserCanceled,
            ToastDismissalReason::TimedOut => DismissReason::TimedOut,
            _ => DismissReason::ApplicationHidden,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToastBehavior {
    /// Land silently in Notification Center.
    pub suppress_popup: bool,
    pub scenario: Scenario,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Default,
    IncomingCall,
    Urgent,
}

impl Scenario {
    fn as_attr(&self) -> Option<&'static str> {
        match self {
            Scenario::Default => None,
            Scenario::IncomingCall => Some("incomingCall"),
            Scenario::Urgent => Some("urgent"),
        }
    }
}

/// Phone apps whose notifications only report call state.
const CALL_APPS: &[&str] = &[
    "com.apple.mobilephone",
    "com.apple.InCallService",
    "com.apple.TelephonyUtilities",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallNoise {
    /// A ringing call's notification changed (answered, now an active call).
    CallStateChanged,
    /// An "active call" notification from the phone app.
    OngoingCall,
}

/// The incoming-call toast and the Phone window cover calls; anything else about a call that
/// would pop up again on every state change is dropped. Missed calls and voicemail still show.
fn call_noise(rec: &NotificationRecord, scenario: Scenario, update: bool) -> Option<CallNoise> {
    if scenario == Scenario::IncomingCall {
        return update.then_some(CallNoise::CallStateChanged);
    }
    let other = matches!(rec.category, notifications_ios::ancs::CategoryId::Other);
    (other && CALL_APPS.contains(&rec.app_id.as_str())).then_some(CallNoise::OngoingCall)
}

/// How notification banners share the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Windows 11 22000.588+: banners are posted as `scenario="incomingCall"` toasts with no
    /// `<actions>` (they stack and look like normal toasts); the newest 3 stay, oldest out
    /// first, each taken down after [`STACK_DWELL`].
    Stack,
    /// Older builds: one toast per app, the newest replacing the last, one banner at a time.
    PerApp,
}

/// Where a notification lives in Action Center.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Placement {
    tag: String,
    group: String,
}

/// FNV-1a: stable across runs and Rust versions.
fn fnv64(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Group = the iPhone app id. Tag and group are capped at 64 chars.
fn app_group(app_id: &str) -> String {
    if app_id.is_empty() {
        TOAST_GROUP.to_string()
    } else if app_id.len() <= 64 {
        app_id.to_string()
    } else {
        format!("a{:016x}", fnv64(app_id))
    }
}

/// Stack: one tag per notification (uid), group per app.
/// PerApp: one tag per app, so each app's newest toast replaces the last.
fn placement(rec: &NotificationRecord, mode: Mode) -> Placement {
    match mode {
        Mode::Stack => Placement {
            tag: copy_tag(rec.uid),
            group: app_group(&rec.app_id),
        },
        Mode::PerApp => Placement {
            // 16 chars: the pre-1703 tag limit
            tag: format!("{:016x}", fnv64(&rec.app_id)),
            group: TOAST_GROUP.to_string(),
        },
    }
}

/// Stack: the on-screen (incomingCall) banner's tag. Its suppressed Notification Center copy is
/// [`copy_tag`], so hiding the banner never removes the copy and a startup cleanup can tell the
/// two apart. Hex has no '-', so neither can be mistaken for an older tag.
fn banner_tag(uid: u32) -> String {
    format!("b-{uid:x}")
}

fn copy_tag(uid: u32) -> String {
    format!("c-{uid:x}")
}

fn is_banner_tag(tag: &str) -> bool {
    tag.starts_with("b-")
}

/// What a stacked toast needs to leave the screen later.
#[derive(Clone)]
struct Shown {
    notifier: ToastNotifier,
    toast: ToastNotification,
    place: Placement,
    aumid: String,
}

/// A banner's suppressed Notification Center copy, posted right after the banner.
#[derive(Clone)]
struct HistoryCopy {
    /// Kept alive so its buttons and clicks still fire from Notification Center.
    #[allow(dead_code)]
    toast: ToastNotification,
    serial: u64,
    place: Placement,
    aumid: String,
}

struct StackState {
    stack: Stack<Shown>,
    /// Copies in Notification Center that are still ours: one leaves this map before Tetherly
    /// removes it, so the removal is never mistaken for the user clearing it.
    copies: HashMap<u32, HistoryCopy>,
    stop: bool,
}

/// Shared with the toast event handlers and the dwell thread.
type SharedStack = Arc<(Mutex<StackState>, Condvar)>;

/// Which part a toast plays, for its event handlers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// PerApp toasts, silent posts and urgent banners: as before stacking.
    Plain,
    /// A stacked banner; `copy`: it has a Notification Center copy.
    Banner { copy: bool },
    /// The suppressed Notification Center copy of a banner.
    Copy,
}

/// Once per process: the toaster is rebuilt on every reconnect.
static STARTUP_CLEARED: AtomicBool = AtomicBool::new(false);

fn first_toaster(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::SeqCst)
}

/// The generic identity plus every per-app one, each once.
fn leftover_ids(known: Vec<String>) -> Vec<String> {
    let mut ids = known;
    ids.push(super::AUMID.to_string());
    ids.sort();
    ids.dedup();
    ids
}

/// incomingCall toasts never leave by themselves: a run that crashed or was killed leaves its
/// banners on screen. Removes only those (banner tags); the history copies stay.
fn clear_leftovers(identities: &Identities) {
    let Ok(history) = ToastNotificationManager::History() else {
        return;
    };
    for id in leftover_ids(identities.known_aumids()) {
        let Ok(list) = history.GetHistoryWithId(&hs(&id)) else {
            continue;
        };
        for t in list {
            let (Ok(tag), Ok(group)) = (t.Tag(), t.Group()) else {
                continue;
            };
            if is_banner_tag(&tag.to_string_lossy()) {
                if let Err(e) = history.RemoveGroupedTagWithId(&tag, &group, &hs(&id)) {
                    tracing::debug!("could not clear an old banner of {id}: {e}");
                }
            }
        }
    }
}

/// One line in notifications.log.
fn nlog(what: &str, detail: &str) {
    logging::notiflog::log(what, detail);
}

/// The on-screen FIFO, oldest first, for the log.
fn fifo_line(st: &StackState) -> String {
    format!("{:?}", st.stack.uids())
}

/// Takes a stacked banner off screen; its copy stays in Notification Center. Never call with
/// the stack lock held: Hide() fires the toast's Dismissed handler, which takes it. Callers
/// hold the shell-ops lock, so a Hide and a Show never interleave.
fn take_down(uid: u32, s: &Shown, why: &str) {
    let r = s.notifier.Hide(&s.toast);
    nlog(
        "hide",
        &format!("uid={uid} tag={} why={why} ok={}", s.place.tag, r.is_ok()),
    );
    if r.is_err() {
        // fallback when Hide() does not clear it
        let _ = remove_from_history(&s.place, &s.aumid);
    }
}

/// Serialises the shell calls that change the banners on screen (Hide, Show), so a dwell Hide
/// never lands right after a push: always remove, then push.
type Ops = Arc<Mutex<()>>;

/// Removes `uid`'s copy from Notification Center (it is no longer ours first, so the removal
/// is never taken for the user's). The caller holds no stack lock.
fn drop_copy(shared: &SharedStack, uid: u32) {
    let copy = {
        let (lock, _) = &**shared;
        lock.lock().ok().and_then(|mut st| st.copies.remove(&uid))
    };
    if let Some(c) = copy {
        let _ = remove_from_history(&c.place, &c.aumid);
    }
}

/// The user cleared the copy in Notification Center, and it is still the current one: it stops
/// being ours (nothing left to remove).
fn copy_cleared_by_user(shared: &SharedStack, uid: u32, serial: u64) -> bool {
    let (lock, _) = &**shared;
    let Ok(mut st) = lock.lock() else {
        return false;
    };
    if st.copies.get(&uid).is_some_and(|c| c.serial == serial) {
        st.copies.remove(&uid);
        true
    } else {
        false
    }
}

/// The toast left the screen without us (clicked, X): drop its slot.
fn stack_forget(shared: &SharedStack, uid: u32, serial: u64) {
    let (lock, cv) = &**shared;
    if let Ok(mut st) = lock.lock() {
        st.stack.forget(uid, serial);
        cv.notify_all();
    }
}

/// Takes every banner down at its dwell.
fn spawn_dwell_thread(shared: SharedStack, ops: Ops) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("toast-stack".into())
        .spawn(move || {
            super::util::ensure_mta();
            let (lock, cv) = &*shared;
            let Ok(mut st) = lock.lock() else { return };
            loop {
                if st.stop {
                    return;
                }
                let now = Instant::now();
                if st.stack.next_deadline().is_some_and(|d| d <= now) {
                    // ops first, then the stack: the same order as a push
                    drop(st);
                    let _ops = ops.lock().unwrap_or_else(|e| e.into_inner());
                    let (due, fifo) = {
                        let Ok(mut st) = lock.lock() else { return };
                        let due = st.stack.due(Instant::now());
                        (due, fifo_line(&st))
                    };
                    for s in &due {
                        take_down(s.uid, &s.payload, "dwell");
                    }
                    if !due.is_empty() {
                        nlog("fifo", &fifo);
                    }
                    drop(_ops);
                    st = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    continue;
                }
                let next = st.stack.next_deadline();
                st = match next {
                    Some(d) => match cv.wait_timeout(st, d.saturating_duration_since(now)) {
                        Ok((g, _)) => g,
                        Err(_) => return,
                    },
                    None => match cv.wait(st) {
                        Ok(g) => g,
                        Err(_) => return,
                    },
                };
            }
        })
        .map_err(|e| tracing::warn!("toast stack thread did not start: {e}"))
        .ok()
}

#[derive(Clone)]
struct Entry {
    place: Placement,
    aumid: String,
    record: NotificationRecord,
    behavior: ToastBehavior,
    /// The digits the toast carries for Windows' Copy button; a silent re-post keeps them.
    otp: Option<String>,
}

pub struct Toaster {
    tx: tokio::sync::mpsc::UnboundedSender<ToastInteraction>,
    /// Kept alive so their Activated/Dismissed handlers keep firing.
    live: HashMap<u32, ToastNotification>,
    /// `remove` must use the tag, group and AUMID the toast was shown under.
    entries: HashMap<u32, Entry>,
    /// PerApp only: the uid each per-app tag shows now.
    slots: HashMap<String, u32>,
    /// PerApp only: (uid, serial) of the toast whose banner is on screen; its own
    /// Activated/Dismissed clears it (the serial keeps a replaced toast's late Dismissed from
    /// clearing its successor).
    on_screen: Arc<Mutex<Option<(u32, u64)>>>,
    /// Stack only: the banners on screen, oldest first.
    stack: SharedStack,
    ops: Ops,
    dwell_thread: Option<JoinHandle<()>>,
    serial: u64,
    notifiers: HashMap<String, ToastNotifier>,
    identities: Identities,
    /// `scenario="urgent"` needs Windows 11 22H2+; below that it is downgraded.
    urgent_supported: bool,
    mode: Mode,
    icons: crate::icons::IconCache,
    presenter: Presenter,
    overlay_settings: OverlaySettings,
    /// Started on first use; joined on drop.
    overlay: Option<Overlay>,
    overlay_failed: bool,
}

const OVERLAY_MAX_VISIBLE: usize = 3;

impl Toaster {
    pub fn new(
        tx: tokio::sync::mpsc::UnboundedSender<ToastInteraction>,
        icons: crate::icons::IconCache,
        identities: Identities,
        presenter: Presenter,
        overlay_settings: OverlaySettings,
    ) -> AppResult<Self> {
        // unknown build: treat the newer features as unsupported
        let build = super::util::os_build();
        let urgent_supported = build.is_some_and(|b| b >= super::util::BUILD_22H2);
        // only incomingCall toasts stack on screen (tested on build 26300); normal,
        // header, group, urgent and high-priority toasts all show one banner at a time
        let mode = match super::util::device_family_version()
            .ok()
            .as_deref()
            .and_then(decode_build_revision)
        {
            Some((b, r)) if stacking_supported(b, r) => Mode::Stack,
            _ => Mode::PerApp,
        };
        let stack: SharedStack = Arc::new((
            Mutex::new(StackState {
                stack: Stack::new(STACK_MAX, STACK_DWELL),
                copies: HashMap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let ops: Ops = Arc::new(Mutex::new(()));
        let dwell_thread = match mode {
            Mode::Stack => spawn_dwell_thread(stack.clone(), ops.clone()),
            Mode::PerApp => None,
        };
        // without the dwell thread incomingCall toasts would never leave the screen
        let mode = if dwell_thread.is_some() {
            mode
        } else {
            Mode::PerApp
        };
        tracing::debug!("toast mode: {mode:?}");
        if mode == Mode::Stack && first_toaster(&STARTUP_CLEARED) {
            clear_leftovers(&identities);
        }
        Ok(Toaster {
            tx,
            live: HashMap::new(),
            entries: HashMap::new(),
            slots: HashMap::new(),
            on_screen: Arc::new(Mutex::new(None)),
            stack,
            ops,
            dwell_thread,
            serial: 0,
            notifiers: HashMap::new(),
            identities,
            urgent_supported,
            mode,
            icons,
            presenter,
            overlay_settings,
            overlay: None,
            overlay_failed: false,
        })
    }

    /// Starts the overlay now so the first notification skips its thread and font setup.
    pub fn warm_up(&mut self) {
        if self.mode == Mode::PerApp && self.presenter == Presenter::Overlay {
            let _ = self.overlay_handle();
        }
    }

    /// `None` (logged once) if it cannot start; toasts are used then.
    fn overlay_handle(&mut self) -> Option<OverlayHandle> {
        if let Some(o) = &self.overlay {
            return Some(o.handle());
        }
        if self.overlay_failed {
            return None;
        }
        let tx = self.tx.clone();
        let cfg = OverlayConfig {
            timeout_ms: self.overlay_settings.timeout_ms,
            click_through: self.overlay_settings.click_through,
            max_visible: OVERLAY_MAX_VISIBLE,
        };
        let on_event = Box::new(move |e: OverlayEvent| {
            let _ = tx.send(overlay_interaction(e));
        });
        match Overlay::start(cfg, on_event) {
            Ok(o) => {
                let h = o.handle();
                self.overlay = Some(o);
                Some(h)
            }
            Err(e) => {
                tracing::warn!("overlay unavailable, using Windows toasts: {e}");
                self.overlay_failed = true;
                None
            }
        }
    }

    /// Stacking uses Windows' own toasts only; the overlay is for the per-app fallback.
    fn wants_overlay(&self, behavior: &ToastBehavior) -> bool {
        self.mode == Mode::PerApp
            && self.presenter == Presenter::Overlay
            && !behavior.suppress_popup
            && behavior.scenario != Scenario::IncomingCall
            && !crate::win::overlay::blocked_now(self.overlay_settings.over_fullscreen)
    }

    fn notifier_for(&mut self, aumid: &str) -> AppResult<&ToastNotifier> {
        if !self.notifiers.contains_key(aumid) {
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&hs(aumid))?;
            self.notifiers.insert(aumid.to_string(), notifier);
        }
        Ok(self.notifiers.get(aumid).expect("just inserted"))
    }

    /// A letter-tile identity gets its real icon from the fetch thread, for the app's next toast.
    fn resolve_aumid(&mut self, rec: &NotificationRecord, icon: Option<&str>) -> String {
        match self.identities.choose(&rec.app_id, known_name(rec), icon) {
            Choice::Generic => super::AUMID.to_string(),
            Choice::App { aumid, placeholder } => {
                if placeholder {
                    let (ids, app) = (self.identities.clone(), rec.app_id.clone());
                    self.icons.when_ready(
                        &rec.app_id,
                        Box::new(move |p| {
                            ids.icon_ready(&app, p.as_deref());
                        }),
                    );
                }
                aumid
            }
        }
    }

    fn tag_for(uid: u32) -> String {
        format!("{uid:x}")
    }

    /// Shows, or with `update` (ANCS NotificationModified) replaces, the toast for `rec`.
    pub fn show(
        &mut self,
        rec: &NotificationRecord,
        mut behavior: ToastBehavior,
        update: bool,
    ) -> AppResult<()> {
        if matches!(behavior.scenario, Scenario::Urgent) && !self.urgent_supported {
            behavior.scenario = Scenario::Default;
        }
        match call_noise(rec, behavior.scenario, update) {
            // the ringing toast must not ring again for an answered (active) call
            Some(CallNoise::CallStateChanged) => return self.remove(rec.uid),
            Some(CallNoise::OngoingCall) => return Ok(()),
            None => {}
        }
        let otp = otp_digits(rec, behavior.scenario);
        // the first toast from a new app waits for its icon; on timeout it gets
        // a letter tile and is not re-posted later (that would pop and sound again)
        let icon = self.icons.resolve(&rec.app_id);
        if self.wants_overlay(&behavior) {
            if let Some(h) = self.overlay_handle() {
                if h.show(overlay_card(rec, icon.clone())) {
                    if icon.is_none() && !rec.app_id.is_empty() {
                        let (h2, uid) = (h.clone(), rec.uid);
                        self.icons
                            .when_ready(&rec.app_id, Box::new(move |p| h2.set_icon(uid, p)));
                    }
                    // a silent copy keeps the notification center history and actions
                    behavior.suppress_popup = true;
                    self.post(rec, behavior, icon, update, otp)?;
                    if let Some(e) = self.entries.get(&rec.uid) {
                        h.set_history(
                            rec.uid,
                            HistoryRef {
                                tag: e.place.tag.clone(),
                                group: e.place.group.clone(),
                                aumid: e.aumid.clone(),
                            },
                        );
                    }
                    return Ok(());
                }
            }
        }
        self.post(rec, behavior, icon, update, otp)
    }

    fn post(
        &mut self,
        rec: &NotificationRecord,
        behavior: ToastBehavior,
        icon: Option<String>,
        update: bool,
        otp: Option<String>,
    ) -> AppResult<()> {
        // the header's name and icon come from the AUMID, not the toast
        let aumid = self.resolve_aumid(rec, icon.as_deref());
        let place = placement(rec, self.mode);

        // PerApp: a late update to an older notification must not replace the app's newest
        if update && self.mode == Mode::PerApp && slot_taken(&self.slots, &place.tag, rec.uid) {
            return Ok(());
        }

        // a new AUMID (letter tile -> real icon) would leave the old toast behind
        if let Some(old) = self.entries.get(&rec.uid) {
            if moved(&old.place, &old.aumid, &place, &aumid) {
                let _ = remove_from_history(&old.place, &old.aumid);
                // a banner under the old identity is not replaced by the new post
                let (lock, _) = &*self.stack;
                let banner = lock.lock().unwrap().stack.forget_uid(rec.uid);
                if let Some(b) = banner {
                    let _ = b.payload.notifier.Hide(&b.payload.toast);
                }
            }
        }

        // PerApp: only the newest banner pops; the previous one drops silently into Action Center
        if self.mode == Mode::PerApp && !behavior.suppress_popup {
            let prev = self.on_screen.lock().unwrap().take();
            if let Some((prev, _)) = prev.filter(|&(p, _)| p != rec.uid) {
                self.demote(prev, &place);
            }
        }

        self.show_toast(rec, behavior, aumid, place, otp)
    }

    /// Takes `prev`'s banner off screen and re-posts it silently under the same tag.
    fn demote(&mut self, prev: u32, next: &Placement) {
        let Some(e) = self.entries.get(&prev).cloned() else {
            return;
        };
        if !should_demote(&e.behavior, &e.place, next) {
            return;
        }
        if let Some(t) = self.live.get(&prev).cloned() {
            if let Ok(n) = self.notifier_for(&e.aumid) {
                let _ = n.Hide(&t);
            }
        }
        let mut b = e.behavior;
        b.suppress_popup = true;
        if let Err(err) = self.show_toast(&e.record, b, e.aumid, e.place, e.otp) {
            tracing::debug!("could not re-post #{prev} silently: {err}");
        }
    }

    fn show_toast(
        &mut self,
        rec: &NotificationRecord,
        behavior: ToastBehavior,
        aumid: String,
        place: Placement,
        otp: Option<String>,
    ) -> AppResult<()> {
        let stacked = stacks(self.mode, &behavior);
        let call = behavior.scenario == Scenario::IncomingCall;
        // a ringing call gets no copy
        let with_copy = stacked && !call;
        let shown_place = if stacked {
            Placement {
                tag: banner_tag(rec.uid),
                group: place.group.clone(),
            }
        } else {
            place.clone()
        };
        let code = otp.as_deref();
        let xml = build_toast_xml(rec, behavior, stacked, code)?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.SetTag(&hs(&shown_place.tag))?;
        toast.SetGroup(&hs(&shown_place.group))?;
        if behavior.suppress_popup {
            toast.SetSuppressPopup(true)?;
        }
        self.serial += 1;
        let serial = self.serial;
        let role = if stacked {
            Role::Banner { copy: with_copy }
        } else {
            Role::Plain
        };
        self.wire_handlers(&toast, rec, serial, role)?;
        let notifier = self.notifier_for(&aumid)?.clone();

        if stacked {
            // remove, then push, with no delay: the oldest leaves before the new one is posted
            let ops = self.ops.clone();
            let _ops = ops.lock().unwrap_or_else(|e| e.into_inner());
            let out = {
                let (lock, _) = &*self.stack;
                lock.lock().unwrap().stack.make_room(rec.uid)
            };
            for s in &out {
                take_down(s.uid, &s.payload, "fifo");
            }
            notifier.Show(&toast)?;
            nlog(
                "banner",
                &format!("uid={} tag={} call={call}", rec.uid, shown_place.tag),
            );
            // the banner is force-removed later and leaves no history: its copy is the history
            if with_copy {
                match self.post_copy(rec, &place, &aumid, &notifier, code) {
                    Ok(()) => nlog("copy", &format!("uid={} tag={}", rec.uid, place.tag)),
                    Err(e) => nlog("copy-failed", &format!("uid={} error={e}", rec.uid)),
                }
            }
            let shown = Shown {
                notifier: notifier.clone(),
                toast: toast.clone(),
                place: shown_place,
                aumid: aumid.clone(),
            };
            let (lock, cv) = &*self.stack;
            let mut st = lock.lock().unwrap();
            st.stack.push(rec.uid, serial, call, Instant::now(), shown);
            nlog("fifo", &fifo_line(&st));
            // the dwell thread's next wake-up moved
            cv.notify_all();
        } else {
            notifier.Show(&toast)?;
            nlog(
                "toast",
                &format!(
                    "uid={} tag={} silent={}",
                    rec.uid, shown_place.tag, behavior.suppress_popup
                ),
            );
        }

        if self.mode == Mode::Stack && !stacked {
            // a silent post under the copy tag is itself the history entry: an earlier
            // banner of it goes, and the replaced copy is no longer ours
            let ops = self.ops.clone();
            let _ops = ops.lock().unwrap_or_else(|e| e.into_inner());
            let old = {
                let (lock, _) = &*self.stack;
                let mut st = lock.lock().unwrap();
                st.copies.remove(&rec.uid);
                st.stack.forget_uid(rec.uid)
            };
            if let Some(old) = old {
                take_down(old.uid, &old.payload, "silent-update");
            }
        }

        if self.mode == Mode::PerApp {
            if let Some(old) = self.slots.insert(place.tag.clone(), rec.uid) {
                if old != rec.uid {
                    // replaced by tag; nothing of it is left to remove
                    self.entries.remove(&old);
                    self.live.remove(&old);
                }
            }
            if !behavior.suppress_popup {
                *self.on_screen.lock().unwrap() = Some((rec.uid, serial));
            }
        }
        self.live.insert(rec.uid, toast);
        self.entries.insert(
            rec.uid,
            Entry {
                place,
                aumid,
                record: rec.clone(),
                behavior,
                otp,
            },
        );
        Ok(())
    }

    /// Posts a stacked banner's suppressed Notification Center copy, right after the banner: the
    /// plain (pre-stacking) toast with the same ANCS buttons, no popup, no sound, the copy tag.
    /// It replaces an earlier copy of the same notification by tag.
    fn post_copy(
        &mut self,
        rec: &NotificationRecord,
        place: &Placement,
        aumid: &str,
        notifier: &ToastNotifier,
        otp: Option<&str>,
    ) -> AppResult<()> {
        let quiet = ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        };
        let xml = build_toast_xml(rec, quiet, false, otp)?;
        let copy = ToastNotification::CreateToastNotification(&xml)?;
        copy.SetTag(&hs(&place.tag))?;
        copy.SetGroup(&hs(&place.group))?;
        copy.SetSuppressPopup(true)?;
        self.serial += 1;
        let serial = self.serial;
        self.wire_handlers(&copy, rec, serial, Role::Copy)?;
        {
            // ours before it exists, so an early event already finds it
            let (lock, _) = &*self.stack;
            lock.lock().unwrap().copies.insert(
                rec.uid,
                HistoryCopy {
                    toast: copy.clone(),
                    serial,
                    place: place.clone(),
                    aumid: aumid.to_string(),
                },
            );
        }
        if let Err(e) = notifier.Show(&copy) {
            let (lock, _) = &*self.stack;
            lock.lock().unwrap().copies.remove(&rec.uid);
            return Err(e.into());
        }
        Ok(())
    }

    /// For an action the phone rejected (0xA3). Own tag, so it does not replace
    /// the notification's toast.
    pub fn show_failure(&mut self, uid: u32, app_name: &str, detail: &str) -> AppResult<()> {
        let xml = format!(
            "<toast>\
               <visual>\
                 <binding template=\"ToastGeneric\">\
                   <text>{}</text>\
                   <text>{}</text>\
                   <text placement=\"attribution\">{}</text>\
                 </binding>\
               </visual>\
             </toast>",
            xml_escape(i18n::t("notifications.actionFailed")),
            xml_escape(detail),
            xml_escape(app_name),
        );
        let doc = XmlDocument::new()?;
        doc.LoadXml(&hs(&xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetTag(&hs(&format!("fail-{uid:x}")))?;
        toast.SetGroup(&hs(TOAST_GROUP))?;
        self.notifier_for(super::AUMID)?.Show(&toast)?;
        Ok(())
    }

    /// ANCS NotificationRemoved: drops it from Action Center. A missing toast is not an error.
    pub fn remove(&mut self, uid: u32) -> AppResult<()> {
        if let Some(o) = &self.overlay {
            o.handle().remove(uid);
        }
        {
            let mut s = self.on_screen.lock().unwrap();
            if s.is_some_and(|(u, _)| u == uid) {
                *s = None;
            }
        }
        {
            let ops = self.ops.clone();
            let _ops = ops.lock().unwrap_or_else(|e| e.into_inner());
            let (banner, fifo) = {
                let (lock, _) = &*self.stack;
                let mut st = lock.lock().unwrap();
                // no longer ours before it is removed below (under the entry's copy tag)
                st.copies.remove(&uid);
                let b = st.stack.forget_uid(uid);
                (b, fifo_line(&st))
            };
            // the phone removed it: banner and history copy both go
            if let Some(b) = banner {
                take_down(uid, &b.payload, "ancs-removed");
                let _ = remove_from_history(&b.payload.place, &b.payload.aumid);
                nlog("fifo", &fifo);
            }
        }
        self.live.remove(&uid);
        let (place, aumid) = match self.entries.remove(&uid) {
            Some(e) => {
                if self.mode == Mode::PerApp {
                    // the app's tag may already show a newer notification
                    if slot_taken(&self.slots, &e.place.tag, uid) {
                        return Ok(());
                    }
                    self.slots.remove(&e.place.tag);
                }
                (e.place, e.aumid)
            }
            // not shown this run
            None => (
                Placement {
                    tag: Self::tag_for(uid),
                    group: TOAST_GROUP.to_string(),
                },
                super::AUMID.to_string(),
            ),
        };
        if self.mode == Mode::Stack {
            // a banner the user closed sits in Notification Center under its own tag
            let banner = Placement {
                tag: banner_tag(uid),
                group: place.group.clone(),
            };
            let _ = remove_from_history(&banner, &aumid);
        }
        let _ = remove_from_history(&place, &aumid);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn hide(&mut self, uid: u32) -> AppResult<()> {
        if let Some(toast) = self.live.get(&uid).cloned() {
            let aumid = self
                .entries
                .get(&uid)
                .map(|e| e.aumid.clone())
                .unwrap_or_else(|| super::AUMID.to_string());
            if let Ok(notifier) = self.notifier_for(&aumid) {
                let _ = notifier.Hide(&toast);
            }
        }
        self.remove(uid)
    }

    fn wire_handlers(
        &self,
        toast: &ToastNotification,
        rec: &NotificationRecord,
        serial: u64,
        role: Role,
    ) -> AppResult<()> {
        let uid = rec.uid;

        let tx_act = self.tx.clone();
        let screen_act = self.on_screen.clone();
        let stack_act = self.stack.clone();
        let activated = TypedEventHandler::<ToastNotification, windows::core::IInspectable>::new(
            move |_sender, args| {
                clear_on_screen(&screen_act, (uid, serial));
                stack_forget(&stack_act, uid, serial);
                if let Some(args) = args.as_ref() {
                    if let Ok(act_args) = args.cast::<ToastActivatedEventArgs>() {
                        if let Ok(arg) = act_args.Arguments() {
                            let arg = arg.to_string_lossy();
                            // the body (not a button, not the X): open Tetherly; never the phone
                            if let Some(target) = parse_open_arg(&arg) {
                                open_on_pc(target);
                                match role {
                                    // Windows drops a clicked toast; the copy goes with it, so
                                    // the click dismisses it on the desktop only
                                    Role::Banner { copy: true } => drop_copy(&stack_act, uid),
                                    // the clicked copy is gone: nothing of it to remove later
                                    Role::Copy => {
                                        copy_cleared_by_user(&stack_act, uid, serial);
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(action) = parse_action_arg(&arg) {
                                let _ = tx_act.send(ToastInteraction::Activated { uid, action });
                            }
                        }
                    }
                }
                Ok(())
            },
        );
        toast.Activated(&activated)?;

        let tx_dis = self.tx.clone();
        let screen_dis = self.on_screen.clone();
        let stack_dis = self.stack.clone();
        let dismissed = TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(
            move |_sender, args: windows::core::Ref<ToastDismissedEventArgs>| {
                clear_on_screen(&screen_dis, (uid, serial));
                stack_forget(&stack_dis, uid, serial);
                if let Ok(args) = args.ok() {
                    let reason = args
                        .Reason()
                        .map(DismissReason::from_win)
                        .unwrap_or(DismissReason::ApplicationHidden);
                    nlog(
                        "dismissed",
                        &format!("uid={uid} role={role:?} reason={reason:?}"),
                    );
                    match role {
                        Role::Copy => {
                            // only the user clearing the current copy; never Windows' instant
                            // TimedOut for a suppressed toast or Tetherly's own removal
                            if reason == DismissReason::UserCanceled
                                && copy_cleared_by_user(&stack_dis, uid, serial)
                            {
                                let _ = tx_dis.send(ToastInteraction::Dismissed { uid, reason });
                            }
                            return Ok(());
                        }
                        // Windows moves a banner the user closed into Notification Center:
                        // the copy would be a duplicate
                        Role::Banner { copy: true } if reason == DismissReason::UserCanceled => {
                            drop_copy(&stack_dis, uid)
                        }
                        _ => {}
                    }
                    let _ = tx_dis.send(ToastInteraction::Dismissed { uid, reason });
                }
                Ok(())
            },
        );
        toast.Dismissed(&dismissed)?;

        Ok(())
    }
}

impl Drop for Toaster {
    /// incomingCall toasts never time out, so nothing stacked may outlive the toaster (calls too).
    fn drop(&mut self) {
        let ops = self.ops.clone();
        let _ops = ops.lock().unwrap_or_else(|e| e.into_inner());
        let left = {
            let (lock, cv) = &*self.stack;
            let Ok(mut st) = lock.lock() else { return };
            st.stop = true;
            cv.notify_all();
            st.stack.drain()
        };
        for s in &left {
            take_down(s.uid, &s.payload, "quit");
        }
        drop(_ops);
        if let Some(t) = self.dwell_thread.take() {
            let _ = t.join();
        }
    }
}

/// Only if it still names this toast: a newer banner may have taken the slot.
fn clear_on_screen(slot: &Mutex<Option<(u32, u64)>>, me: (u32, u64)) {
    if let Ok(mut s) = slot.lock() {
        if *s == Some(me) {
            *s = None;
        }
    }
}

/// Fallback: the app's single tag now shows a different notification.
fn slot_taken(slots: &HashMap<String, u32>, tag: &str, uid: u32) -> bool {
    slots.get(tag).is_some_and(|&u| u != uid)
}

/// A re-post under a different identity or tag does not replace the old toast.
fn moved(old: &Placement, old_aumid: &str, new: &Placement, new_aumid: &str) -> bool {
    old_aumid != new_aumid || old.tag != new.tag || old.group != new.group
}

/// A ringing call keeps its banner; in fallback the same app's tag is replaced anyway.
fn should_demote(prev: &ToastBehavior, prev_place: &Placement, next: &Placement) -> bool {
    prev.scenario != Scenario::IncomingCall
        && !(prev_place.tag == next.tag && prev_place.group == next.group)
}

fn remove_from_history(place: &Placement, aumid: &str) -> AppResult<()> {
    let history = ToastNotificationManager::History()?;
    history.RemoveGroupedTagWithId(&hs(&place.tag), &hs(&place.group), &hs(aumid))?;
    Ok(())
}

/// A left click does what the toast body does.
fn overlay_card(rec: &NotificationRecord, icon: Option<String>) -> Card {
    let click = if rec.flags.negative_action() && rec.negative_action.non_empty().is_some() {
        ClickAction::Negative
    } else {
        ClickAction::Dismiss
    };
    Card {
        uid: rec.uid,
        app: header_name(rec),
        title: rec.title.non_empty().unwrap_or("").to_string(),
        subtitle: rec.subtitle.non_empty().unwrap_or("").to_string(),
        message: rec.message.non_empty().unwrap_or("").to_string(),
        icon,
        click,
    }
}

fn overlay_interaction(e: OverlayEvent) -> ToastInteraction {
    if let OverlayEvent::Clicked { .. } = e {
        open_on_pc(OPEN_REMOTE);
    }
    match e {
        // a click opens Tetherly and never acts on the phone
        OverlayEvent::Clicked { uid, .. } => ToastInteraction::Dismissed {
            uid,
            reason: DismissReason::ApplicationHidden,
        },
        OverlayEvent::Dismissed { uid } => ToastInteraction::Dismissed {
            uid,
            reason: DismissReason::UserCanceled,
        },
        OverlayEvent::TimedOut { uid } => ToastInteraction::Dismissed {
            uid,
            reason: DismissReason::TimedOut,
        },
    }
}

/// `action=positive&uid=42`.
fn action_arg(uid: u32, action: ActionKind) -> String {
    let a = match action {
        ActionKind::Positive => "positive",
        ActionKind::Negative => "negative",
    };
    format!("action={a}&uid={uid}")
}

const OPEN_REMOTE: &str = "remote";
const OPEN_PHONE: &str = "phone";

/// `open=remote&uid=42`: the toast body.
fn open_arg(uid: u32, target: &str) -> String {
    format!("open={target}&uid={uid}")
}

fn parse_open_arg(arg: &str) -> Option<&'static str> {
    arg.split('&').find_map(|p| match p.strip_prefix("open=")? {
        "remote" => Some(OPEN_REMOTE),
        "phone" => Some(OPEN_PHONE),
        _ => None,
    })
}

/// Tells the app (host event `open`, payload `{"target":"remote"|"phone"}`). In-process only.
fn open_on_pc(target: &str) {
    crate::console::event("open", &format!("{{\"target\":\"{target}\"}}"));
}

fn parse_action_arg(arg: &str) -> Option<ActionKind> {
    for pair in arg.split('&') {
        if let Some(v) = pair.strip_prefix("action=") {
            return match v {
                "positive" => Some(ActionKind::Positive),
                "negative" => Some(ActionKind::Negative),
                _ => None,
            };
        }
    }
    None
}

/// A notice from Tetherly itself (not a phone notification), under the generic identity. One
/// per `tag`: a newer one replaces it.
pub fn show_notice(tag: &str, title: &str, body: &str) -> AppResult<()> {
    let _ = crate::win::registry::register_aumid();
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text>{}</binding></visual></toast>",
        xml_escape(title),
        xml_escape(body),
        attribution_text(),
    );
    let doc = XmlDocument::new()?;
    doc.LoadXml(&hs(&xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(&hs(tag))?;
    toast.SetGroup(&hs("tetherly"))?;
    ToastNotificationManager::CreateToastNotifierWithId(&hs(super::AUMID))?.Show(&toast)?;
    Ok(())
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Sound for stacked toasts: Windows' normal notification sound, not a ringtone.
const STACK_AUDIO: &str = "<audio src=\"ms-winsoundevent:Notification.Default\" loop=\"false\"/>";

/// Whether this banner goes on the stack: every banner, time-sensitive ones too. Silent posts
/// have no banner.
fn stacks(mode: Mode, behavior: &ToastBehavior) -> bool {
    mode == Mode::Stack && !behavior.suppress_popup
}

/// The one exception to mirroring ANCS: a button labelled Clear or Dismiss (any case)
/// is never shown; the toast's own X already does that.
fn hidden_label(label: &str) -> bool {
    let l = label.trim();
    l.eq_ignore_ascii_case("clear") || l.eq_ignore_ascii_case("dismiss")
}

/// ANCS marks an action positive or negative; that is the only styling input.
fn button_style(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::Positive => "Success",
        ActionKind::Negative => "Critical",
    }
}

/// The pre-stacking toast: title, subtitle and message only (the app name and icon come from
/// the AUMID), no image. Buttons mirror the ANCS actions (label from ANCS, Success for the
/// positive and Critical for the negative one), except a Clear or Dismiss ([`hidden_label`]).
/// A body click opens Tetherly (a call: the Phone window) and never acts on the phone.
/// `stacked`: the same toast with `scenario="incomingCall"`, no actions and the normal
/// notification sound, so it stacks.
/// `otp`: the notification's one-time code ([`otp_digits`]), carried for Windows' Copy button
/// ([`title_text`]).
pub fn build_toast_xml(
    rec: &NotificationRecord,
    behavior: ToastBehavior,
    stacked: bool,
    otp: Option<&str>,
) -> AppResult<XmlDocument> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&hs(&toast_xml(rec, behavior, stacked, otp)))?;
    Ok(doc)
}

/// The digits of the notification's one-time code that Windows' own Copy button can copy (4 to
/// 10), found by otpnano before the toast is built. A letter code, or none, gets no carrier.
/// Never for a ringing call.
fn otp_digits(rec: &NotificationRecord, scenario: Scenario) -> Option<String> {
    if scenario == Scenario::IncomingCall {
        return None;
    }
    let title = rec.title.non_empty().unwrap_or("");
    // the subtitle (a mail's subject) and the message, as the toast shows them: two lines
    let body = match (rec.subtitle.non_empty(), rec.message.non_empty()) {
        (Some(sub), Some(msg)) => std::borrow::Cow::Owned(format!("{sub}\n{msg}")),
        (Some(one), None) | (None, Some(one)) => std::borrow::Cow::Borrowed(one),
        (None, None) => std::borrow::Cow::Borrowed(""),
    };
    let found = crate::otp::find_blocking(title, &body)?;
    let digits = found.windows_copyable().map(str::to_string);
    // never the code or the text
    nlog(
        "otp",
        &format!(
            "uid={} found=yes confidence={:.2} windows-copy={}",
            rec.uid,
            found.confidence,
            digits.is_some()
        ),
    );
    digits
}

/// The title. With `otp` it also carries a second line, "This is your code: N": the first
/// sentence Windows' code detector looks for, so it wins over any other code in the body. The
/// detector reads the first three texts and ignores `hint-*`; the renderer clamps the title to
/// its first line, so the carrier is never drawn. An empty title keeps an empty first line.
fn attribution_text() -> String {
    format!(
        "<text placement=\"attribution\">{}</text>",
        xml_escape(i18n::t("notifications.attribution"))
    )
}

fn title_text(title: &str, otp: Option<&str>) -> String {
    match otp {
        None => format!("<text>{}</text>", xml_escape(title)),
        Some(digits) => format!(
            "<text hint-maxLines=\"1\">{}&#10;This is your code: {}</text>",
            xml_escape(&one_line(title)),
            xml_escape(digits)
        ),
    }
}

/// Line breaks become spaces, so the clamp keeps the real title and cuts only the carrier.
fn one_line(s: &str) -> String {
    s.replace("\r\n", " ").replace(
        ['\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}'],
        " ",
    )
}

fn toast_xml(
    rec: &NotificationRecord,
    behavior: ToastBehavior,
    stacked: bool,
    otp: Option<&str>,
) -> String {
    let mut text_lines = String::new();

    // always emitted, even empty, so the layout is stable
    let title = rec.title.non_empty().unwrap_or("");
    text_lines.push_str(&title_text(title, otp));

    if let Some(sub) = rec.subtitle.non_empty() {
        text_lines.push_str(&format!("<text>{}</text>", xml_escape(sub)));
    }

    if let Some(msg) = rec.message.non_empty() {
        text_lines.push_str(&format!("<text>{}</text>", xml_escape(msg)));
    }

    let is_call = matches!(behavior.scenario, Scenario::IncomingCall);

    // every action ANCS offers, with its ANCS label, coloured by its ANCS kind
    let mut actions = String::new();
    for (kind, offered, label) in [
        (
            ActionKind::Positive,
            rec.flags.positive_action(),
            rec.positive_action.non_empty(),
        ),
        (
            ActionKind::Negative,
            rec.flags.negative_action(),
            rec.negative_action.non_empty(),
        ),
    ] {
        if let (true, Some(label)) = (offered, label.filter(|l| !hidden_label(l))) {
            actions.push_str(&format!(
                "<action content=\"{}\" arguments=\"{}\" activationType=\"foreground\" hint-buttonStyle=\"{}\"/>",
                xml_escape(label),
                xml_escape(&action_arg(rec.uid, kind)),
                button_style(kind),
            ));
        }
    }
    let actions_block = if actions.is_empty() {
        String::new()
    } else {
        format!("<actions>{actions}</actions>")
    };

    // the body never acts on the phone: it opens remote control (a call: the Phone window)
    let launch = open_arg(rec.uid, if is_call { OPEN_PHONE } else { OPEN_REMOTE });
    let launch_attr = format!(
        " launch=\"{}\" activationType=\"foreground\"",
        xml_escape(&launch)
    );

    // a call is already an incomingCall toast and keeps its own ringtone
    let stacked = stacked && !is_call;
    let scenario = if stacked {
        Some("incomingCall")
    } else {
        behavior.scenario.as_attr()
    };
    let scenario_attr = scenario
        .map(|s| format!(" scenario=\"{s}\""))
        .unwrap_or_default();
    let audio = if stacked {
        STACK_AUDIO
    } else if behavior.suppress_popup {
        "<audio silent=\"true\"/>"
    } else {
        ""
    };

    // hint-buttonStyle only takes effect with useButtonStyle
    let use_style = if actions_block.is_empty() {
        ""
    } else {
        " useButtonStyle=\"true\""
    };

    // Windows drops its Copy button when displayTimestamp is over 60 s old, and the ANCS date
    // is the phone's clock (sometimes the message's original time): a toast with a code leaves
    // it out and Windows stamps it on arrival
    let display_ts = crate::util_time::ancs_date_to_rfc3339(&rec.date.value)
        .filter(|_| otp.is_none())
        .map(|t| format!(" displayTimestamp=\"{t}\""))
        .unwrap_or_default();

    let attribution = attribution_text();
    format!(
        "<toast{scenario_attr}{use_style}{display_ts}{launch_attr}>\
           <visual>\
             <binding template=\"ToastGeneric\">\
               {text_lines}\
               {attribution}\
             </binding>\
           </visual>\
           {actions_block}\
           {audio}\
         </toast>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_arg_roundtrip() {
        let body = format!(
            "{}&{}",
            action_arg(9, ActionKind::Negative),
            open_arg(9, OPEN_REMOTE)
        );
        assert_eq!(parse_action_arg(&body), Some(ActionKind::Negative));
        assert_eq!(parse_open_arg(&body), Some(OPEN_REMOTE));
        assert_eq!(parse_open_arg(&open_arg(3, OPEN_PHONE)), Some(OPEN_PHONE));
        assert_eq!(parse_open_arg(&action_arg(3, ActionKind::Positive)), None);
        let a = action_arg(42, ActionKind::Positive);
        assert_eq!(parse_action_arg(&a), Some(ActionKind::Positive));
        let n = action_arg(7, ActionKind::Negative);
        assert_eq!(parse_action_arg(&n), Some(ActionKind::Negative));
        assert_eq!(parse_action_arg("garbage"), None);
    }

    #[test]
    fn escapes_xml_special_chars() {
        assert_eq!(xml_escape("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&apos;");
    }

    #[test]
    fn overlay_card_and_events_follow_the_toast_body() {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x10, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
        ])
        .unwrap();
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 1,
                value: b"Anna".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 3,
                value: b"hi".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 7,
                value: b"Clear".to_vec(),
            },
        ]);
        let c = overlay_card(&rec, None);
        assert_eq!((c.uid, c.click), (42, ClickAction::Negative));
        assert_eq!((c.title.as_str(), c.message.as_str()), ("Anna", "hi"));
        assert!(matches!(
            overlay_interaction(OverlayEvent::Clicked {
                uid: 42,
                action: ClickAction::Negative
            }),
            ToastInteraction::Dismissed {
                uid: 42,
                reason: DismissReason::ApplicationHidden
            }
        ));
        assert!(matches!(
            overlay_interaction(OverlayEvent::Dismissed { uid: 1 }),
            ToastInteraction::Dismissed {
                reason: DismissReason::UserCanceled,
                ..
            }
        ));
        assert!(matches!(
            overlay_interaction(OverlayEvent::TimedOut { uid: 1 }),
            ToastInteraction::Dismissed {
                reason: DismissReason::TimedOut,
                ..
            }
        ));
        // No negative action: a click only closes the card.
        let ev = crate::ancs::NotificationSourceEvent::parse(&[0, 0, 4, 1, 1, 0, 0, 0]).unwrap();
        let rec = NotificationRecord::from_source(&ev);
        assert_eq!(overlay_card(&rec, None).click, ClickAction::Dismiss);
    }

    #[test]
    fn tag_is_hex() {
        assert_eq!(Toaster::tag_for(255), "ff");
    }

    #[test]
    fn body_has_no_app_logo_and_says_via_tetherly() {
        let rec = rec_with(0x2a, 4, "com.apple.MobileSMS", "Anna Ho");
        for stacked in [false, true] {
            let xml = build_toast_xml(&rec, normal(), stacked, None)
                .unwrap()
                .GetXml()
                .unwrap()
                .to_string_lossy();
            assert!(!xml.contains("<image"), "no app-logo image in body: {xml}");
            assert!(xml.contains("placement=\"attribution\""), "attribution line: {xml}");
            assert!(xml.contains("Anna Ho"), "title should still show: {xml}");
        }
    }

    #[test]
    fn body_click_only_opens_tetherly_and_never_a_clear_button() {
        // only a negative action ("Clear") on a non-call
        let rec = rec_with_actions(0x10, "", "Clear");
        for stacked in [false, true] {
            let xml = build_toast_xml(&rec, normal(), stacked, None)
                .unwrap()
                .GetXml()
                .unwrap()
                .to_string_lossy();
            assert!(
                xml.contains("launch=\"open=remote&amp;uid=42\""),
                "body click opens remote control and never acts on the phone: {xml}"
            );
            assert!(!xml.contains("Clear"), "never a Clear button: {xml}");
            assert!(!xml.contains("<actions"), "no buttons at all: {xml}");
            assert!(!xml.contains("useButtonStyle"), "{xml}");
        }
    }

    #[test]
    fn incoming_call_keeps_decline_button_and_no_body_launch() {
        // flags=0x18: positive+negative; category incoming call (1); uid=7
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x18, 0x01, 0x01, 0x07, 0x00, 0x00, 0x00,
        ])
        .expect("valid source event");
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 6,
                value: b"Answer".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 7,
                value: b"Decline".to_vec(),
            },
        ]);
        let behavior = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::IncomingCall,
        };
        let doc = build_toast_xml(&rec, behavior, false, None).unwrap();
        let xml = doc.GetXml().unwrap().to_string_lossy();
        assert!(
            xml.contains("launch=\"open=phone&amp;uid=7\""),
            "a call body click opens the Phone window and never clears: {xml}"
        );
        assert!(
            xml.contains("Answer"),
            "call keeps its Answer button: {xml}"
        );
        assert!(
            xml.contains("Decline"),
            "call keeps its Decline button: {xml}"
        );
        assert!(
            xml.contains("action=negative"),
            "Decline button carries the negative arg: {xml}"
        );
        assert!(xml.contains(" useButtonStyle=\"true\""), "{xml}");
        let answer = xml.find("content=\"Answer\"").unwrap();
        let decline = xml.find("content=\"Decline\"").unwrap();
        assert!(xml[answer..decline].contains("hint-buttonStyle=\"Success\""), "{xml}");
        assert!(xml[decline..].contains("hint-buttonStyle=\"Critical\""), "{xml}");
    }

    fn rec_with(uid: u32, category: u8, app: &str, title: &str) -> NotificationRecord {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00,
            0x00,
            category,
            0x01,
            uid as u8,
            (uid >> 8) as u8,
            0x00,
            0x00,
        ])
        .expect("valid source event");
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 0,
                value: app.as_bytes().to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 1,
                value: title.as_bytes().to_vec(),
            },
        ]);
        rec
    }

    #[test]
    fn group_is_the_app_id_within_limits() {
        assert_eq!(app_group("com.google.Gmail"), "com.google.Gmail");
        assert_eq!(app_group(""), TOAST_GROUP);
        let long = "x".repeat(80);
        let g = app_group(&long);
        assert!(g.len() <= 64 && g.starts_with('a'), "{g}");
        assert_eq!(g, app_group(&long), "stable");
    }

    #[test]
    fn stack_placement_tags_by_uid_and_groups_by_app() {
        let p = placement(&rec_with(0x2a, 6, "com.google.Gmail", "Boss"), Mode::Stack);
        assert_eq!(p.tag, "c-2a");
        assert_eq!(p.group, "com.google.Gmail");
        let p2 = placement(&rec_with(0x2b, 6, "com.google.Gmail", "Other"), Mode::Stack);
        assert_eq!(p2.tag, "c-2b", "a second mail stacks with its own tag");
        assert_eq!(p2.group, p.group);
    }

    #[test]
    fn fallback_placement_is_one_tag_per_app() {
        let p1 = placement(&rec_with(1, 6, "com.google.Gmail", "a"), Mode::PerApp);
        let p2 = placement(&rec_with(2, 6, "com.google.Gmail", "b"), Mode::PerApp);
        let other = placement(&rec_with(3, 6, "com.slack", "c"), Mode::PerApp);
        assert_eq!(p1, p2, "same app replaces");
        assert_ne!(p1.tag, other.tag);
        assert_eq!(p1.tag.len(), 16, "pre-1703 tag limit");
        assert_eq!(p1.group, TOAST_GROUP);
    }

    fn normal() -> ToastBehavior {
        ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Default,
        }
    }

    /// flags 0x08 positive, 0x10 negative; uid 42, category social (4).
    fn rec_with_actions(flags: u8, positive: &str, negative: &str) -> NotificationRecord {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, flags, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
        ])
        .unwrap();
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 1,
                value: b"Anna".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 6,
                value: positive.as_bytes().to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 7,
                value: negative.as_bytes().to_vec(),
            },
        ]);
        rec
    }

    #[test]
    fn stacked_toast_is_the_labs_incoming_call_with_no_actions() {
        // scenario incomingCall, no <actions>, Notification.Default audio with loop="false"
        let rec = rec_with_actions(0x00, "", "");
        let xml = toast_xml(&rec, normal(), true, None);
        assert!(xml.contains(" scenario=\"incomingCall\""), "{xml}");
        assert!(
            xml.contains(
                "<audio src=\"ms-winsoundevent:Notification.Default\" loop=\"false\"/>"
            ),
            "{xml}"
        );
        assert!(!xml.contains("<actions"), "no actions element at all: {xml}");
        assert!(xml.contains("launch=\"open=remote&amp;uid=42\""), "{xml}");
        // and Windows accepts it
        build_toast_xml(&rec, normal(), true, None).unwrap();
    }

    #[test]
    fn non_call_toasts_mirror_ancs_actions_with_no_image_or_scenario() {
        let rec = rec_with_actions(0x18, "Reply", "Clear");
        let plain = toast_xml(&rec, normal(), false, None);
        for bad in ["<image", "scenario=", "<audio"] {
            assert!(!plain.contains(bad), "{bad} in {plain}");
        }
        assert!(
            plain.contains("content=\"Reply\"")
                && plain.contains("action=positive")
                && plain.contains("hint-buttonStyle=\"Success\""),
            "the ANCS positive action is a Success button: {plain}"
        );
        assert!(plain.contains(" useButtonStyle=\"true\""), "{plain}");
        assert!(!plain.contains("Clear"), "{plain}");
        // any other negative action is mirrored, as a Critical button
        let archive = toast_xml(&rec_with_actions(0x18, "Reply", "Archive"), normal(), false, None);
        assert!(
            archive.contains("content=\"Archive\"")
                && archive.contains("action=negative")
                && archive.contains("hint-buttonStyle=\"Critical\""),
            "{archive}"
        );
        let dismiss = toast_xml(
            &rec_with_actions(0x18, " dismiss ", "CLEAR"),
            normal(),
            false,
            None,
        );
        assert!(!dismiss.contains("<actions"), "{dismiss}");
        // the stacked banner is the same toast plus only the stacking scenario and sound
        let stacked = toast_xml(&rec, normal(), true, None);
        assert!(!stacked.contains("<image"), "{stacked}");
        assert_eq!(
            stacked
                .replace(" scenario=\"incomingCall\"", "")
                .replace(STACK_AUDIO, ""),
            plain
        );
        // nothing offered: no actions element, no styling
        let bare = toast_xml(&rec_with_actions(0x00, "", ""), normal(), true, None);
        assert!(!bare.contains("<actions") && !bare.contains("useButtonStyle"), "{bare}");
        build_toast_xml(&rec, normal(), true, None).unwrap();
    }

    #[test]
    fn urgent_toasts_stack_silent_and_per_app_ones_do_not() {
        let rec = rec_with_actions(0x00, "", "");
        let urgent = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Urgent,
        };
        let quiet = ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        };
        let call = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::IncomingCall,
        };
        assert!(stacks(Mode::Stack, &normal()));
        assert!(stacks(Mode::Stack, &call));
        assert!(stacks(Mode::Stack, &urgent), "time-sensitive ones stack too");
        assert!(!stacks(Mode::Stack, &quiet), "no banner");
        assert!(!stacks(Mode::PerApp, &normal()));
        assert!(toast_xml(&rec, urgent, false, None).contains("scenario=\"urgent\""));
        assert!(toast_xml(&rec, urgent, true, None).contains("scenario=\"incomingCall\""));
    }

    /// A burst of 5 notifications 300 ms apart through the real Toaster. Each goes on
    /// screen in order, the oldest is hidden before the 4th and 5th are posted, and every one
    /// keeps its Notification Center copy. Pops real toasts, so it is opt-in.
    #[test]
    #[ignore]
    fn live_burst_of_five_shows_each_in_order() {
        super::super::util::ensure_mta();
        let dir = std::env::temp_dir().join(format!("tetherly-burst-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut t = Toaster::new(
            tx,
            crate::icons::IconCache::new(dir.join("icons.json"), false, 0),
            Identities::new(None),
            Presenter::Toast,
            OverlaySettings::default(),
        )
        .unwrap();
        assert_eq!(t.mode, Mode::Stack, "needs Windows 11 22000.588+");
        let base = 0xB0_00u32;
        let mut screens = Vec::new();
        for i in 1..=5u32 {
            let rec = rec_with(base + i, 4, "", &format!("Burst test {i}"));
            t.show(&rec, normal(), false).unwrap();
            let (lock, _) = &*t.stack;
            screens.push(lock.lock().unwrap().stack.uids());
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        let u = |v: &[u32]| v.iter().map(|x| x - base).collect::<Vec<_>>();
        let screens: Vec<Vec<u32>> = screens.iter().map(|s| u(s)).collect();
        assert_eq!(
            screens,
            [vec![1], vec![1, 2], vec![1, 2, 3], vec![2, 3, 4], vec![3, 4, 5]]
        );
        let history: Vec<String> = ToastNotificationManager::History()
            .unwrap()
            .GetHistoryWithId(&hs(super::super::AUMID))
            .unwrap()
            .into_iter()
            .filter_map(|x| x.Tag().ok().map(|g| g.to_string_lossy()))
            .collect();
        for i in 1..=5 {
            assert!(history.contains(&copy_tag(base + i)), "copy {i}: {history:?}");
        }
        drop(t);
        let h = ToastNotificationManager::History().unwrap();
        for i in 1..=5 {
            let _ = h.RemoveGroupedTagWithId(
                &hs(&copy_tag(base + i)),
                &hs(TOAST_GROUP),
                &hs(super::super::AUMID),
            );
        }
    }

    #[test]
    fn banners_and_history_copies_have_different_tags() {
        assert_eq!(banner_tag(0x2a), "b-2a");
        assert_eq!(copy_tag(0x2a), "c-2a");
        assert!(is_banner_tag(&banner_tag(7)));
        assert!(!is_banner_tag(&copy_tag(7)), "history copy");
        assert!(!is_banner_tag("fail-2a"));
        assert!(!is_banner_tag(&Toaster::tag_for(0xb2)), "older uid tag");
        assert!(
            !is_banner_tag(&format!("{:016x}", fnv64("com.slack"))),
            "per-app tag"
        );
        assert_eq!(
            placement(&rec_with(0x2a, 6, "com.google.Gmail", "a"), Mode::Stack).tag,
            copy_tag(0x2a),
            "the entry's place is the copy"
        );
    }

    #[test]
    fn only_the_users_clearing_of_the_current_copy_counts() {
        let shared: SharedStack = Arc::new((
            Mutex::new(StackState {
                stack: Stack::new(STACK_MAX, STACK_DWELL),
                copies: HashMap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        assert!(!copy_cleared_by_user(&shared, 1, 5), "not ours (removed by Tetherly)");
        super::super::util::ensure_mta();
        let rec = rec_with_actions(0, "", "");
        let quiet = ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        };
        let toast =
            ToastNotification::CreateToastNotification(
                &build_toast_xml(&rec, quiet, false, None).unwrap(),
            )
            .unwrap();
        let copy = |serial| HistoryCopy {
            toast: toast.clone(),
            serial,
            place: Placement {
                tag: copy_tag(1),
                group: "g".into(),
            },
            aumid: super::super::AUMID.into(),
        };
        shared.0.lock().unwrap().copies.insert(1, copy(6));
        assert!(!copy_cleared_by_user(&shared, 1, 5), "a replaced copy's late event");
        assert!(copy_cleared_by_user(&shared, 1, 6));
        assert!(!copy_cleared_by_user(&shared, 1, 6), "once");
    }

    #[test]
    fn history_copies_are_the_plain_toast() {
        let rec = rec_with_actions(0x18, "Reply", "Clear");
        let quiet = ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        };
        let xml = toast_xml(&rec, quiet, false, None);
        assert_eq!(
            xml.replace("<audio silent=\"true\"/>", ""),
            toast_xml(&rec, normal(), false, None),
            "same visuals and buttons as the banner"
        );
        assert!(!xml.contains("scenario="), "{xml}");
        assert!(xml.contains("<audio silent=\"true\"/>"), "{xml}");
    }

    #[test]
    fn call_state_notifications_are_dropped() {
        let ringing = rec_with(7, 1, "com.apple.mobilephone", "Anna");
        assert_eq!(call_noise(&ringing, Scenario::IncomingCall, false), None);
        assert_eq!(
            call_noise(&ringing, Scenario::IncomingCall, true),
            Some(CallNoise::CallStateChanged),
            "an answered call does not ring again"
        );
        let active = rec_with(8, 0, "com.apple.mobilephone", "Active call");
        assert_eq!(
            call_noise(&active, Scenario::Default, false),
            Some(CallNoise::OngoingCall)
        );
        let missed = rec_with(9, 2, "com.apple.mobilephone", "Anna");
        assert_eq!(call_noise(&missed, Scenario::Default, false), None);
        let other = rec_with(10, 0, "com.example.app", "x");
        assert_eq!(call_noise(&other, Scenario::Default, true), None);
    }

    /// Posts one silent toast (no banner) under the generic identity, checks it is still in
    /// Notification Center after Windows' immediate TimedOut, then removes it.
    #[test]
    #[ignore]
    fn live_silent_copy_stays_in_history() {
        super::super::util::ensure_mta();
        let aumid = super::super::AUMID;
        let rec = rec_with_actions(0x00, "", "");
        let place = Placement {
            tag: "tetherly-copy-test".into(),
            group: "test".into(),
        };
        let quiet = ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        };
        let t = ToastNotification::CreateToastNotification(
            &build_toast_xml(&rec, quiet, false, None).unwrap(),
        )
        .unwrap();
        t.SetTag(&hs(&place.tag)).unwrap();
        t.SetGroup(&hs(&place.group)).unwrap();
        t.SetSuppressPopup(true).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        t.Dismissed(&TypedEventHandler::<
            ToastNotification,
            ToastDismissedEventArgs,
        >::new(
            move |_, a: windows::core::Ref<ToastDismissedEventArgs>| {
                if let Ok(a) = a.ok() {
                    if let Ok(r) = a.Reason() {
                        seen2.lock().unwrap().push(DismissReason::from_win(r));
                    }
                }
                Ok(())
            },
        ))
        .unwrap();
        let n = ToastNotificationManager::CreateToastNotifierWithId(&hs(aumid)).unwrap();
        n.Show(&t).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        let present = ToastNotificationManager::History()
            .unwrap()
            .GetHistoryWithId(&hs(aumid))
            .unwrap()
            .into_iter()
            .any(|x| x.Tag().is_ok_and(|g| g == "tetherly-copy-test"));
        let _ = remove_from_history(&place, aumid);
        let seen = seen.lock().unwrap().clone();
        println!("dismissed events: {seen:?}, in history: {present}");
        assert!(present, "the silent copy stays in history");
        assert!(!seen.contains(&DismissReason::UserCanceled));
    }

    #[test]
    fn dismiss_reasons_map_from_windows() {
        assert_eq!(
            DismissReason::from_win(ToastDismissalReason::UserCanceled),
            DismissReason::UserCanceled
        );
        // our own Hide() (eviction, dwell, quit) and a timeout are never the user
        assert_eq!(
            DismissReason::from_win(ToastDismissalReason::ApplicationHidden),
            DismissReason::ApplicationHidden
        );
        assert_eq!(
            DismissReason::from_win(ToastDismissalReason::TimedOut),
            DismissReason::TimedOut
        );
    }

    #[test]
    fn startup_clear_covers_every_identity_once_per_process() {
        let ids = leftover_ids(vec![
            "AncsBridge.App.v4.com.google.Gmail".into(),
            "AncsBridge.App.v4.com.google.Gmail.tile".into(),
            super::super::AUMID.into(),
        ]);
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(ids.iter().any(|i| i == super::super::AUMID));
        assert_eq!(leftover_ids(vec![]), [super::super::AUMID]);
        let flag = AtomicBool::new(false);
        assert!(first_toaster(&flag), "first toaster clears");
        assert!(!first_toaster(&flag), "a reconnect does not");
    }

    #[test]
    fn a_ringing_call_keeps_its_ringtone_when_stacked() {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x18, 0x01, 0x01, 0x07, 0x00, 0x00, 0x00,
        ])
        .unwrap();
        let rec = NotificationRecord::from_source(&ev);
        let call = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::IncomingCall,
        };
        let xml = toast_xml(&rec, call, true, None);
        assert!(xml.contains("scenario=\"incomingCall\""), "{xml}");
        assert!(!xml.contains("<audio"), "{xml}");
        assert!(xml.contains("launch=\"open=phone&amp;uid=7\""), "{xml}");
    }

    /// Made-up message: uid 0x2a, social, with a title, message and ANCS date.
    fn rec_text(title: &str, message: &str) -> NotificationRecord {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x00, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
        ])
        .unwrap();
        let mut rec = NotificationRecord::from_source(&ev);
        let mut attrs = vec![
            crate::ancs::RawAttribute {
                id: 3,
                value: message.as_bytes().to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 5,
                value: b"20261224T101500".to_vec(),
            },
        ];
        if !title.is_empty() {
            attrs.push(crate::ancs::RawAttribute {
                id: 1,
                value: title.as_bytes().to_vec(),
            });
        }
        rec.apply_attributes(&attrs);
        rec
    }

    fn quiet() -> ToastBehavior {
        ToastBehavior {
            suppress_popup: true,
            scenario: Scenario::Default,
        }
    }

    /// Every way an ANCS toast is built: plain, stacked banner, its silent Notification Center
    /// copy (also a demoted or silent update), and urgent.
    fn every_shape() -> [(ToastBehavior, bool); 4] {
        let urgent = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Urgent,
        };
        [(normal(), false), (normal(), true), (quiet(), false), (urgent, false)]
    }

    #[test]
    fn a_code_rides_on_a_hidden_second_title_line_and_nothing_else_changes() {
        let body = "Your verification code is 482913. It expires in 10 minutes.";
        let rec = rec_text("Acme", body);
        let otp = otp_digits(&rec, Scenario::Default);
        assert_eq!(otp.as_deref(), Some("482913"));
        let ts = crate::util_time::ancs_date_to_rfc3339("20261224T101500").unwrap();
        let ts_attr = format!(" displayTimestamp=\"{ts}\"");
        let carrier = "<text hint-maxLines=\"1\">Acme&#10;This is your code: 482913</text>";
        for (behavior, stacked) in every_shape() {
            let plain = toast_xml(&rec, behavior, stacked, None);
            let with = toast_xml(&rec, behavior, stacked, otp.as_deref());
            assert!(plain.contains(&ts_attr), "{plain}");
            assert!(with.contains(carrier), "{with}");
            assert!(with.contains(&format!("<text>{body}</text>")), "body untouched: {with}");
            assert!(!with.contains("displayTimestamp"), "Windows stamps it on arrival: {with}");
            // only the title and the timestamp differ
            assert_eq!(
                plain.replace(&ts_attr, "").replace("<text>Acme</text>", carrier),
                with
            );
            // and Windows loads it: the title's text is both lines, the toast has no timestamp
            let doc = build_toast_xml(&rec, behavior, stacked, otp.as_deref()).unwrap();
            let texts = doc.GetElementsByTagName(&hs("text")).unwrap();
            assert_eq!(
                texts.Item(0).unwrap().InnerText().unwrap().to_string_lossy(),
                "Acme\nThis is your code: 482913"
            );
            assert_eq!(texts.Item(1).unwrap().InnerText().unwrap().to_string_lossy(), body);
            assert_eq!(texts.Item(2).unwrap().InnerText().unwrap().to_string_lossy(), "via Tetherly");
            assert_eq!(texts.Length().unwrap(), 3);
            let toast = doc.DocumentElement().unwrap();
            assert!(toast.GetAttribute(&hs("displayTimestamp")).unwrap().is_empty());
            ToastNotification::CreateToastNotification(&doc).unwrap();
        }
    }

    #[test]
    fn no_carrier_for_a_letter_code_a_message_without_one_or_a_call() {
        let letters = rec_text(
            "Sign in",
            "Use this code to sign in:\n\nXK4F-9QPL\n\nIt expires in 10 minutes.",
        );
        let found = crate::otp::find("Sign in", &letters.message.value).map(|o| o.code);
        assert_eq!(found.as_deref(), Some("XK4F-9QPL"));
        assert_eq!(otp_digits(&letters, Scenario::Default), None, "Windows cannot copy it");
        let shipped = rec_text(
            "Order shipped",
            "Your order 482913 has shipped and arrives Tuesday.",
        );
        assert_eq!(otp_digits(&shipped, Scenario::Default), None);
        let mum = rec_text("Mum", "Dinner at 7? Bring the cake");
        assert_eq!(otp_digits(&mum, Scenario::Default), None);
        assert_eq!(otp_digits(&rec_text("", ""), Scenario::Default), None);
        for rec in [&letters, &shipped, &mum] {
            let xml = toast_xml(rec, normal(), true, otp_digits(rec, Scenario::Default).as_deref());
            assert!(!xml.contains("hint-maxLines") && !xml.contains("This is your code"), "{xml}");
            assert!(xml.contains("displayTimestamp="), "kept: {xml}");
        }
        let code = rec_text("Acme", "Your verification code is 482913.");
        assert_eq!(otp_digits(&code, Scenario::IncomingCall), None, "a ringing call");
    }

    #[test]
    fn an_untitled_code_keeps_an_empty_first_line() {
        let rec = rec_text("", "G-482913 is your Google verification code.");
        let otp = otp_digits(&rec, Scenario::Default);
        assert_eq!(otp.as_deref(), Some("482913"));
        let xml = toast_xml(&rec, normal(), false, otp.as_deref());
        let texts = concat!(
            "<text hint-maxLines=\"1\">&#10;This is your code: 482913</text>",
            "<text>G-482913 is your Google verification code.</text>",
        );
        assert!(xml.contains(texts), "{xml}");
        build_toast_xml(&rec, normal(), false, otp.as_deref()).unwrap();
    }

    #[test]
    fn the_carrier_title_is_one_line() {
        assert_eq!(
            title_text("A\nB\r\nC\rD\u{2028}E", Some("4829")),
            "<text hint-maxLines=\"1\">A B C D E&#10;This is your code: 4829</text>"
        );
        assert_eq!(
            title_text("A & <B>", Some("4829")),
            "<text hint-maxLines=\"1\">A &amp; &lt;B&gt;&#10;This is your code: 4829</text>"
        );
        assert_eq!(title_text("A\nB", None), "<text>A\nB</text>", "no code: as before");
    }

    #[test]
    fn fallback_remove_and_update_respect_the_app_slot() {
        let mut slots = HashMap::new();
        slots.insert("t".to_string(), 2u32);
        assert!(
            slot_taken(&slots, "t", 1),
            "older uid neither updates nor removes"
        );
        assert!(!slot_taken(&slots, "t", 2), "current uid does");
        assert!(!slot_taken(&slots, "other", 1));
    }

    #[test]
    fn replace_detects_identity_or_tag_change() {
        let p = placement(&rec_with(1, 6, "com.google.Gmail", "a"), Mode::Stack);
        assert!(!moved(&p, "A", &p, "A"), "same tag replaces in place");
        assert!(moved(&p, "A.tile", &p, "A"), "tile -> real icon AUMID");
        let mut q = p.clone();
        q.group = "x".into();
        assert!(moved(&p, "A", &q, "A"));
    }

    #[test]
    fn only_newest_banner_pops() {
        let gmail = placement(&rec_with(1, 6, "com.google.Gmail", "a"), Mode::Stack);
        let sms = placement(&rec_with(2, 4, "com.apple.MobileSMS", "b"), Mode::Stack);
        let normal = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Default,
        };
        let call = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::IncomingCall,
        };
        assert!(should_demote(&normal, &gmail, &sms));
        assert!(
            !should_demote(&call, &gmail, &sms),
            "a ringing call keeps its banner"
        );
        let fb = placement(&rec_with(1, 6, "com.google.Gmail", "a"), Mode::PerApp);
        let fb2 = placement(&rec_with(9, 6, "com.google.Gmail", "z"), Mode::PerApp);
        assert!(
            !should_demote(&normal, &fb, &fb2),
            "same per-app tag replaces anyway"
        );

        // a replaced toast's late Dismissed must not clear its successor's banner
        let slot = Mutex::new(Some((1u32, 2u64)));
        clear_on_screen(&slot, (1, 1));
        assert_eq!(*slot.lock().unwrap(), Some((1, 2)));
        clear_on_screen(&slot, (1, 2));
        assert_eq!(*slot.lock().unwrap(), None);
    }
}
