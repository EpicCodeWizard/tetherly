//! The main window: the blue title bar, the feature cards, the banners, the
//! Wi-Fi probe panel, the status bar and every dialog the window opens. Owner `main`.
//!
//! - `cards`: the card table, what each card shows and how it draws.
//! - `statusbar`: the phone's name, the link chips.
//! - `dialogs`: repair, Apple's service, Repair Bluetooth, admin, the speaker's AirPlay note.
//! - `settings`: the Settings dialog with the hosted network row and its join dialog.
//! - `probe`: the Wi-Fi probe side panel.
//!
//! The view keeps a snapshot of what it shows from the shared store and redraws only when that
//! snapshot changed, so the link's frequent status batches redraw the probe panel alone.

mod cards;
mod dialogs;
mod probe;
mod settings;
mod statusbar;
mod types;

use std::future::Future;

use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::uiwin::MAIN;

use cards::CardView;
use crate::ui::css::{self, Css};
use statusbar::{Chip, Who};
use types::{shows_loader, AdminState, DriverView, Grants, NetDetails, Needed, On, PairStatus, Progress, RemoveProgress};

use crate::core::bus::{self, Sub};
use crate::core::store::{self, Store};
use crate::core::types::{BatchItem, mirror};
use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::{Button, Icon, Look, TitleBar};
use crate::ui::motion;
use crate::ui::tooltip::Tip;
use crate::{core, fonts, windows};

pub fn register() {
    windows::register(MAIN, |window, cx| cx.new(|cx| MainView::new(window, cx)).into());
}

/// What the window shows from the shared store; a store change redraws only when this changed.
#[derive(Clone, Debug, Default, PartialEq)]
struct Snapshot {
    cards: Vec<CardView>,
    who: Option<Who>,
    chips: Option<[Chip; 3]>,
    name: Option<String>,
    speaker_airplay: bool,
    /// bumped on every store change while Settings is open: its rows read the store directly
    settings_rev: u64,
}

/// `GRANT_NOTES`: an off grant iOS never answers gets a dismissible banner.
const GRANT_NOTES: [(&str, &str, &str); 2] = [
    ("notifications", "main.grants.notifications", "main.grants.notificationsToggle"),
    ("contacts", "main.grants.contacts", "main.grants.contactsToggle"),
];

pub struct MainView {
    snap: Snapshot,
    probe: Entity<probe::ProbePanel>,
    probe_w: f32,

    err: SharedString,
    grants: Option<Grants>,
    dismissed: Vec<&'static str>,
    phone_link: bool,
    /// setup shows when Windows lacks the iPhone's pairings, and from "Pair a New iPhone"
    pairing_open: bool,
    pairing_asked: bool,
    reinstall: bool,
    /// setup's screens (owner setup), built when they first show; the bool is `closable`
    setup_screen: Option<(Entity<super::setup::SetupScreen>, bool, Subscription)>,
    install_screen: Option<(Entity<super::setup::InstallScreen>, Subscription)>,
    /// setup's progress: the wired mode, the forgotten bond, Repair Bluetooth's run
    progress: Option<Progress>,
    admin: Option<AdminState>,
    driver: Option<DriverView>,
    driver_err: SharedString,

    settings: bool,
    settings_scroll: ScrollHandle,
    body_scroll: ScrollHandle,
    /// chromium adds the gutter when the content overflows without it, and keeps it for that
    /// layout; `None` while the gutterless look is pending for the current size and cards
    body_gutter: Option<bool>,
    body_gutter_key: (i32, i32, usize),
    hosted: Option<NetDetails>,
    hosted_qr: Option<std::sync::Arc<Image>>,
    hosted_modal: bool,
    hosted_err: SharedString,
    hosted_busy: bool,
    rename: Option<Entity<settings::RowInput>>,
    copied: Option<&'static str>,
    copied_task: Option<Task<()>>,
    signin_on: Option<bool>,
    signin_err: SharedString,
    // the newer version from the once-per-load check, and the install's step
    update_version: Option<String>,
    update_step: UpdateStep,

    airplay_note: bool,
    /// the help popup of a switch card just turned on
    card_help: Option<CardHelp>,
    repair: bool,
    repair_busy: bool,
    repair_err: SharedString,
    repair_prog: Option<RemoveProgress>,
    apple_busy: bool,
    apple_err: SharedString,
    bt_dialog: bool,
    bt_started: bool,
    bt_err: SharedString,
    bt_close_task: Option<Task<()>>,

    /// core's startup checks are done (`startup://ready`)
    ready: bool,
    /// the loader gave way to the cards once (`shows_loader`)
    cards_shown: bool,
    loader: Option<Entity<super::setup::SpinView>>,


    f_settings: FocusHandle,
    f_hosted: FocusHandle,
    f_repair: FocusHandle,
    f_apple: FocusHandle,
    f_bt: FocusHandle,
    f_admin: FocusHandle,
    f_loader: FocusHandle,
    f_airplay: FocusHandle,
    f_card_help: FocusHandle,
    focus_next: Option<FocusHandle>,
    fullscreen_checked: bool,
    width: f32,
    /// a screenshot's made-up dialog state stays (TETHERLY_GPUI_MAIN)
    pinned: bool,

    _subs: Vec<Sub>,
    _obs: Vec<Subscription>,
}

impl MainView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // text is drawn grayscale, never cleartype; every window follows (app-wide)
        cx.set_text_rendering_mode(TextRenderingMode::Grayscale);
        let s = store::get(cx);
        let probe = cx.new(probe::ProbePanel::new);
        let e = cx.entity();
        let subs = vec![
            bus::on_entity(&e, "pair://grants", |this: &mut Self, g: Grants, cx| {
                this.grants = Some(g);
                this.resnap(cx);
                cx.notify();
            }),
            // a bond that went missing makes setup incomplete again: setup instead of the cards
            bus::on_entity(&e, "pair://needed", |this: &mut Self, n: Needed, cx| {
                if n.needed {
                    this.pairing_open = true;
                    this.pairing_asked = false;
                    cx.notify();
                }
            }),
            bus::on_entity(&e, "pair://progress", |this: &mut Self, p: Progress, cx| {
                if this.progress.as_ref() != Some(&p) {
                    this.progress = Some(p);
                    this.bt_progress_changed(cx);
                    cx.notify();
                }
            }),
            bus::on_entity(&e, "pair://remove-progress", |this: &mut Self, p: RemoveProgress, cx| {
                this.repair_prog = Some(p);
                cx.notify();
            }),
            bus::on_entity(&e, "phonelink://status", |this: &mut Self, p: On, cx| {
                if this.phone_link != p.on {
                    this.phone_link = p.on;
                    cx.notify();
                }
            }),
            bus::on_entity(&e, "usb-driver://status", |this: &mut Self, v: DriverView, cx| this.set_driver(v, cx)),
            bus::on_entity(&e, "admin://status", |this: &mut Self, a: AdminState, cx| this.set_admin(a, cx)),
            bus::on_signal(&e, tetherly_core::app::READY_EVENT, |this: &mut Self, cx| this.set_ready(cx)),
            bus::on_entity(&e, "update://progress", |this: &mut Self, pct: Option<u8>, cx| {
                this.update_step = if pct == Some(100) { UpdateStep::Installing } else { UpdateStep::Downloading(pct) };
                cx.notify();
            }),
            bus::on_entity(&e, "feature-batch", |this: &mut Self, items: Vec<BatchItem>, cx| {
                if this.settings && items.iter().any(|i| i.kind == "hosted-network") {
                    this.refresh_hosted(cx);
                }
            }),
        ];
        let obs = vec![
            cx.observe(&s, |this: &mut Self, _, cx| this.resnap(cx)),
            cx.subscribe(&probe, |this: &mut Self, _, e: &probe::WidthChanged, cx| {
                if this.probe_w != e.0 {
                    this.probe_w = e.0;
                    cx.notify();
                }
            }),
            cx.observe_window_bounds(window, |this: &mut Self, window, cx| {
                let w = f32::from(window.viewport_size().width);
                if (w - this.width).abs() > 0.1 {
                    this.width = w;
                    cx.notify();
                }
            }),
        ];
        let mut view = MainView {
            snap: Snapshot::default(),
            probe,
            probe_w: 0.,
            err: SharedString::default(),
            grants: None,
            dismissed: Vec::new(),
            phone_link: false,
            pairing_open: false,
            pairing_asked: false,
            reinstall: false,
            setup_screen: None,
            install_screen: None,
            progress: None,
            admin: None,
            driver: None,
            driver_err: SharedString::default(),
            settings: false,
            settings_scroll: ScrollHandle::new(),
            body_scroll: ScrollHandle::new(),
            body_gutter: None,
            body_gutter_key: (0, 0, 0),
            hosted: None,
            hosted_qr: None,
            hosted_modal: false,
            hosted_err: SharedString::default(),
            hosted_busy: false,
            rename: None,
            copied: None,
            copied_task: None,
            signin_on: None,
            signin_err: SharedString::default(),
            update_version: None,
            update_step: UpdateStep::Ready,
            airplay_note: false,
            card_help: None,
            repair: false,
            repair_busy: false,
            repair_err: SharedString::default(),
            repair_prog: None,
            apple_busy: false,
            apple_err: SharedString::default(),
            bt_dialog: false,
            bt_started: false,
            bt_err: SharedString::default(),
            bt_close_task: None,
            ready: tetherly_core::app::startup_ready(),
            cards_shown: tetherly_core::app::startup_ready(),
            loader: None,
            f_settings: cx.focus_handle(),
            f_hosted: cx.focus_handle(),
            f_repair: cx.focus_handle(),
            f_apple: cx.focus_handle(),
            f_bt: cx.focus_handle(),
            f_admin: cx.focus_handle(),
            f_loader: cx.focus_handle(),
            f_airplay: cx.focus_handle(),
            f_card_help: cx.focus_handle(),
            focus_next: None,
            fullscreen_checked: false,
            pinned: false,
            width: f32::from(window.viewport_size().width),
            _subs: subs,
            _obs: obs,
        };
        view.resnap(cx);
        view.load(cx);
        view.debug_open(window, cx);
        view
    }

    /// Screenshots of the dialogs without a pointer: `TETHERLY_GPUI_MAIN=settings|repair|bt|admin|apple|airplay|probe`,
    /// or `cardhelp:<card id>` for a switch card's help.
    /// The admin and Apple service dialogs keep their made-up state against core's answers.
    fn debug_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let which = std::env::var("TETHERLY_GPUI_MAIN").unwrap_or_default();
        if let Some(id) = which.strip_prefix("cardhelp:") {
            if let Some(index) = cards::CARDS.iter().position(|d| d.id == id && cards::shows_help(d)) {
                self.card_help = Some(CardHelp { index, hide: false });
                self.focus_next = Some(self.f_card_help.clone());
            }
            return;
        }
        match which.as_str() {
            "settings" => self.open_settings(window, cx),
            "hosted" => {
                self.open_settings(window, cx);
                self.hosted_modal = true;
            }
            "repair" => {
                self.repair = true;
                self.focus_next = Some(self.f_repair.clone());
            }
            "bt" => self.open_bt_dialog(window, cx),
            "airplay" => self.airplay_note = true,
            "admin" => {
                self.admin = Some(AdminState {
                    missing: vec!["microphone".into(), "airplay".into(), "files-windows".into()],
                    blocked: vec!["microphone".into()],
                    outcome: "declined".into(),
                    ask: true,
                    ..Default::default()
                });
                self.pinned = true;
            }
            "apple" => {
                self.driver = Some(DriverView { ask: true, store_app: true, note: String::new(), ..Default::default() });
                self.pinned = true;
            }
            "probe" => self.probe.update(cx, |p, cx| p.open(cx)),
            _ => {}
        }
    }

    /// The first values of the window's own state, off the UI thread.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.check_update(cx);
        self.run(cx, core::call(|_| mirror::<Grants, _>(&tetherly_core::pairflow::pair_grants())), |this, r, cx| {
            if let Ok(Ok(g)) = r {
                this.grants = Some(g);
                this.resnap(cx);
                cx.notify();
            }
        });
        self.run(
            cx,
            core::call_async(|_, _| async { tetherly_core::pairflow::pair_status().await.and_then(|s| mirror::<PairStatus, _>(&s)) }),
            |this, r, cx| {
                match r {
                    Ok(s) => {
                        this.pairing_open = s.needed;
                        this.pairing_asked = !s.needed;
                        if this.progress.is_none() {
                            this.progress = Some(s.progress);
                        }
                    }
                    Err(_) => {
                        this.pairing_open = false;
                        this.pairing_asked = true;
                    }
                }
                cx.notify();
            },
        );
        self.run(cx, core::call(|_| tetherly_core::phonelink::phonelink_status().on), |this, r, cx| {
            if let Ok(on) = r {
                this.phone_link = on;
                cx.notify();
            }
        });
        self.run(
            cx,
            core::call_async(|_, _| async { tetherly_core::wired::usb_driver_status().await.and_then(|v| mirror::<DriverView, _>(&v)) }),
            |this, r, cx| {
                if let Ok(v) = r {
                    this.set_driver(v, cx);
                }
            },
        );
        self.run(cx, core::call(|_| mirror::<AdminState, _>(&tetherly_core::app::admin_status())), |this, r, cx| {
            // read before the checks: an event that came first is newer
            if let Ok(Ok(a)) = r
                && this.admin.is_none()
            {
                this.set_admin(a, cx);
            }
        });
    }

    /// Awaits `fut` (a core call) and hands its result to `done` on the UI thread.
    fn run<R: 'static>(&mut self, cx: &mut Context<Self>, fut: impl Future<Output = R> + 'static, done: impl FnOnce(&mut Self, R, &mut Context<Self>) + 'static) {
        cx.spawn(async move |this, cx| {
            let r = fut.await;
            let _ = this.update(cx, |this, cx| done(this, r, cx));
        })
        .detach();
    }

    /// The startup checks are done: the cards replace the loader, unless the startup prompt is
    /// still under way.
    fn set_ready(&mut self, cx: &mut Context<Self>) {
        if !self.ready {
            self.ready = true;
            self.settle_loader();
            cx.notify();
        }
    }

    fn settle_loader(&mut self) {
        if !self.cards_shown && !shows_loader(self.ready, self.admin.as_ref(), false) {
            self.cards_shown = true;
        }
    }

    /// While core's startup checks and the startup prompt run: the window as it is, dimmed by
    /// the modal scrim below the title bar, with the loader on a small card. It takes every
    /// press and key so nothing under it reacts, and fades out once the cards are ready.
    fn loader_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let showing = shows_loader(self.ready, self.admin.as_ref(), self.cards_shown);
        let fade = motion::toggle(window, cx, "main-loader", showing, motion::ms(140), motion::ease::out);
        if !showing && fade <= 0.01 {
            self.loader = None;
            return None;
        }
        if showing && !self.f_loader.is_focused(window) {
            window.focus(&self.f_loader, cx);
        }
        let c = theme::colors(window, cx).clone();
        let spin = self.loader.get_or_insert_with(|| cx.new(|cx| super::setup::SpinView::new(px(28.), cx))).clone();
        let card = div()
            .id("main-loading")
            .flex()
            .flex_col()
            .items_center()
            .gap(px(12.))
            .px(px(28.))
            .py(px(22.))
            .rounded(theme::metrics::R_LG)
            .bg(c.surface)
            .shadow(c.float_shadow.clone())
            .child(spin)
            .child(div().css_text(13., 13. * 1.45).text_color(c.fg).child(t("startup.loading")))
            .when(self.admin.as_ref().is_some_and(|a| a.pending), |d| {
                d.child(div().mt(px(-8.)).css_text(12., 12. * 1.45).text_color(c.muted).child(t("startup.waitingAdmin")))
            });
        Some(
            div()
                .id("main-loader")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(c.scrim)
                .opacity(fade.max(0.01))
                .when(showing, |d| {
                    d.occlude()
                        .track_focus(&self.f_loader)
                        // Tab, Enter and the rest stay here, never reach the window under it
                        .on_key_down(|_, _, cx| cx.stop_propagation())
                })
                .child(card)
                .into_any_element(),
        )
    }

    fn set_driver(&mut self, v: DriverView, cx: &mut Context<Self>) {
        if self.pinned {
            return;
        }
        let ask = v.ask && !v.own_driver;
        let was = self.driver.as_ref().is_some_and(|d| d.ask && !d.own_driver);
        if self.driver.as_ref() != Some(&v) {
            self.driver = Some(v);
            if ask && !was {
                self.apple_err = SharedString::default();
                self.focus_next = Some(self.f_apple.clone());
            }
            cx.notify();
        }
    }

    fn set_admin(&mut self, a: AdminState, cx: &mut Context<Self>) {
        if self.pinned {
            return;
        }
        let show = a.modal();
        let was = self.admin.as_ref().is_some_and(|a| a.modal());
        if self.admin.as_ref() != Some(&a) {
            self.admin = Some(a);
            self.settle_loader();
            if show && !was {
                self.focus_next = Some(self.f_admin.clone());
            }
            self.resnap(cx);
            cx.notify();
        }
    }

    /// Reads what the window shows from the store; redraws when that changed.
    fn resnap(&mut self, cx: &mut Context<Self>) {
        let st = store::get(cx);
        let s: &Store = st.read(cx);
        let mut snap = Snapshot {
            cards: cards::derive(s, self.admin.as_ref(), self.grants.as_ref()),
            who: Some(statusbar::who(s)),
            chips: Some(statusbar::LINKS.map(|(k, _, _)| statusbar::chip_state(s, k))),
            name: s.name.clone(),
            speaker_airplay: cards::speaker_on_airplay(s),
            settings_rev: self.snap.settings_rev,
        };
        if self.settings {
            snap.settings_rev = snap.settings_rev.wrapping_add(1);
        }
        if snap.speaker_airplay != self.snap.speaker_airplay {
            // once each time the speaker moves to AirPlay
            self.airplay_note = snap.speaker_airplay;
            if snap.speaker_airplay {
                self.focus_next = Some(self.f_airplay.clone());
            }
        }
        if snap != self.snap {
            self.snap = snap;
            cx.notify();
        }
    }

    fn activate(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(v) = self.snap.cards.iter().find(|v| v.index == index).cloned() else { return };
        if !v.available {
            return;
        }
        self.err = SharedString::default();
        let d = v.def();
        if let Some(label) = d.window {
            self.open_window(label, cx);
        } else if let Some(k) = d.card {
            let on = !v.on;
            if on && cards::shows_help(d) && !self.help_hidden(d.id, cx) {
                self.card_help = Some(CardHelp { index, hide: false });
                self.focus_next = Some(self.f_card_help.clone());
            }
            self.run(cx, core::call_async(move |app, host| tetherly_core::uiwin::cards_set(app, host, k.id().to_string(), on)), |this, r, cx| {
                // ui://cards brings the new set to the store
                if let Err(e) = r {
                    this.err = e.into();
                    cx.notify();
                }
            });
        }
        cx.notify();
    }

    fn help_hidden(&self, id: &str, cx: &App) -> bool {
        store::get(cx).read(cx).cards.as_ref().is_some_and(|c| c.help_hidden.iter().any(|h| h == id))
    }

    /// OK, Escape or the scrim: the popup goes, and "Don't show again" is kept for its card.
    fn close_card_help(&mut self, cx: &mut Context<Self>) {
        let Some(h) = self.card_help.take() else { return };
        if h.hide {
            let id = cards::CARDS[h.index].id;
            // ui://cards brings the new list to the store
            self.run(cx, core::call(move |_| tetherly_core::uiwin::card_help_hide(core::app(), id)), |this, r, cx| {
                if let Err(e) = r.and_then(|r| r) {
                    this.err = e.into();
                    cx.notify();
                }
            });
        }
        cx.notify();
    }

    /// Opens a window, or brings the open one to the front.
    fn open_window(&mut self, label: &'static str, cx: &mut Context<Self>) {
        self.run(cx, core::call_async(move |app, _| tetherly_core::uiwin::window_open(app, label.to_string())), |this, r, cx| {
            if let Err(e) = r {
                this.err = e.into();
                cx.notify();
            }
        });
    }

    /// Once per window load; a failed check only logs.
    fn check_update(&mut self, cx: &mut Context<Self>) {
        self.run(cx, crate::update::check(), |this, r, cx| {
            if let Ok(u) = r {
                this.update_version = u.available;
                cx.notify();
            }
        });
    }

    fn install_update(&mut self, cx: &mut Context<Self>) {
        self.update_step = UpdateStep::Downloading(None);
        // on success the process exits into the installer; resolving means nothing newer after all
        self.run(cx, crate::update::install(), |this, r, cx| {
            match r {
                Ok(_) => {
                    this.update_version = None;
                    this.update_step = UpdateStep::Ready;
                }
                Err(e) => this.update_step = UpdateStep::Failed(e),
            }
            cx.notify();
        });
        cx.notify();
    }

    fn retry_admin(&mut self, cx: &mut Context<Self>) {
        // the backend emits the new state as well; the reply covers a missed event
        self.run(
            cx,
            core::call_async(|app, host| async move { tetherly_core::app::admin_retry(app, host).await.and_then(|a| mirror::<AdminState, _>(&a)) }),
            |this, r, cx| {
                if let Ok(a) = r {
                    this.set_admin(a, cx);
                }
            },
        );
    }

    fn dismiss_admin(&mut self, cx: &mut Context<Self>) {
        if let Some(a) = self.admin.as_mut() {
            // closes at once; the reply confirms
            a.ask = false;
            cx.notify();
        }
        self.run(cx, core::call(|_| mirror::<AdminState, _>(&tetherly_core::app::admin_dismiss(core::app()))), |this, r, cx| {
            if let Ok(Ok(a)) = r {
                this.set_admin(a, cx);
            }
        });
    }

    fn use_apple_driver(&mut self, cx: &mut Context<Self>) {
        self.driver_err = SharedString::default();
        self.run(
            cx,
            core::call_async(|_, _| async { tetherly_core::wired::usb_driver_use_apple().await.and_then(|v| mirror::<DriverView, _>(&v)) }),
            |this, r, cx| match r {
                Ok(v) => this.set_driver(v, cx),
                Err(e) => {
                    this.driver_err = e.into();
                    cx.notify();
                }
            },
        );
    }

    fn phone(&self) -> SharedString {
        self.snap.name.clone().map(Into::into).unwrap_or_else(|| t("main.phoneFallback"))
    }

    fn pc_name(&self) -> SharedString {
        self.grants.as_ref().map(|g| g.pc_name.clone()).filter(|n| !n.is_empty()).map(Into::into).unwrap_or_else(|| t("main.pcFallback"))
    }

    fn setup_mode(&self) -> bool {
        self.pairing_open || self.reinstall
    }

    fn bt_forgot(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| p.bt_forgot)
    }

    /// Repair Bluetooth runs (`useWiredMode().running`).
    fn bt_running(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| p.upgrade && p.running)
    }

    fn open_bt_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bt_dialog = true;
        self.bt_started = false;
        self.bt_err = SharedString::default();
        self.bt_close_task = None;
        window.focus(&self.f_bt, cx);
        cx.notify();
    }

    /// Settings > Pair a New iPhone: with no phone known setup opens at once; otherwise it asks
    /// before removing the current one.
    fn pair_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snap.name.is_some() {
            self.repair = true;
            self.repair_busy = false;
            self.repair_err = SharedString::default();
            self.repair_prog = None;
            window.focus(&self.f_repair, cx);
        } else {
            self.pairing_open = true;
            self.pairing_asked = true;
        }
        cx.notify();
    }

    fn banner(&self, id: &'static str, text: SharedString, button: Button, window: &mut Window, cx: &mut App) -> AnyElement {
        let fade = motion::appear(window, cx, motion::child(&ElementId::from(id), "in"), motion::dur::banner());
        let a = &theme::theme(cx).app;
        div()
            .id(id)
            .opacity(fade)
            .mt(px(16.))
            .flex()
            .items_center()
            .gap(px(12.))
            .pt(px(12.))
            .pr(px(12.))
            .pb(px(12.))
            .pl(px(16.))
            .rounded(metrics::R_MD)
            .text_color(a.fg)
            .bg(a.warn_bg)
            .border_1()
            .border_color(a.warn_line)
            .child(div().flex_1().min_w_0().css_wrap(13., 13. * 1.45).child(text))
            .child(button)
            .into_any_element()
    }

    fn section_title(text: SharedString, muted: bool, window: &Window, cx: &App) -> Div {
        let a = &theme::theme(cx).app;
        div()
            .mb(px(14.))
            .pb(px(8.))
            .border_b_1()
            .border_color(a.line)
            .font_weight(FontWeight::NORMAL)
            .text_color(if muted { a.muted } else { a.fg })
            .child(css::spaced_line(window, 17., 17. * 1.45, FontWeight::NORMAL, -0.005, text, None))
    }

    /// Builds setup's screen for the mode that shows and drops the other.
    fn sync_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use super::setup::{InstallEvent, InstallScreen, SetupEvent, SetupScreen};
        if self.pairing_open {
            let closable = self.pairing_asked;
            if self.setup_screen.as_ref().is_none_or(|(_, c, _)| *c != closable) {
                let screen = cx.new(|cx| SetupScreen::new(closable, window, cx));
                let sub = cx.subscribe(&screen, |this: &mut Self, _, e: &SetupEvent, cx| match e {
                    SetupEvent::Done | SetupEvent::Close => {
                        this.pairing_open = false;
                        this.pairing_asked = true;
                        cx.notify();
                    }
                });
                self.setup_screen = Some((screen, closable, sub));
            }
        } else {
            self.setup_screen = None;
        }
        if self.reinstall && !crate::app_install::enabled() {
            self.reinstall = false;
        }
        if self.reinstall && !self.pairing_open {
            if self.install_screen.is_none() {
                let screen = cx.new(|cx| InstallScreen::new(true, window, cx));
                let sub = cx.subscribe(&screen, |this: &mut Self, _, e: &InstallEvent, cx| match e {
                    InstallEvent::Continue | InstallEvent::Close => {
                        this.reinstall = false;
                        cx.notify();
                    }
                });
                self.install_screen = Some((screen, sub));
            }
        } else {
            self.install_screen = None;
        }
    }

    fn body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let narrow = self.width <= 640.;
        let pad = if narrow { 16. } else { 20. };
        // chromium's scrollbar takes its gutter from the content once the cards overflow
        let vp = window.viewport_size();
        let key = (f32::from(vp.width) as i32, f32::from(vp.height) as i32, self.snap.cards.iter().filter(|v| v.available).count() * 100 + self.snap.cards.len());
        if key != self.body_gutter_key {
            self.body_gutter_key = key;
            self.body_gutter = None;
        }
        let gutter = if self.body_gutter == Some(true) { css::GUTTER } else { 0. };
        let scroller = div()
            .id("main-body")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.body_scroll)
            .pt(px(4.))
            .pl(px(pad))
            .pr(px(pad + gutter))
            .bg(a.bg);
        // one column inside: gpui's scroll extent leaves out the children's margins and the
        // bottom padding, a flex column's own height keeps them
        // a hair right and down, as a fraction (lengths are rounded before layout, fractions are
        // not): gpui rounds a half pixel toward zero, chromium up, and the grid's tracks land on
        // halves
        let mut body = div().flex().flex_col().ml(relative(0.00002)).mt(relative(0.00002));
        if self.setup_mode() {
            // setup's screens centre themselves in a scrolling column (`.main-body-setup`)
            // setup's screens fade themselves in
            let mut scroller = scroller.flex().flex_col().pb(px(24.));
            if self.pairing_open {
                if let Some((screen, _, _)) = &self.setup_screen {
                    scroller = scroller.child(screen.clone());
                }
            } else if let Some((screen, _)) = &self.install_screen {
                scroller = scroller.child(screen.clone());
            }
            return self.body_frame(scroller, gutter > 0., &a, cx.entity().downgrade());
        }

        if self.phone_link {
            body = body.child(self.banner(
                "warn-phonelink",
                t("main.phoneLink.text"),
                Button::new("phonelink-off", t("main.phoneLink.turnOff"))
                    .look(Look::Warn)
                    .on_click(|_, _, _| core::send(|_| drop(tetherly_core::phonelink::phonelink_open_settings()))),
                window,
                cx,
            ));
        }
        if self.bt_forgot() && !self.bt_running() {
            body = body.child(self.banner(
                "warn-btforgot",
                t("main.btForgot"),
                Button::new("btforgot-repair", t("statusbar.repairBluetooth"))
                    .look(Look::Warn)
                    .disabled(self.bt_dialog)
                    .on_click(cx.listener(|this, _, window, cx| this.open_bt_dialog(window, cx))),
                window,
                cx,
            ));
        }
        if let Some(g) = self.grants.clone() {
            for (key, text, toggle) in GRANT_NOTES {
                let off = if key == "notifications" { g.notifications == Some(false) } else { g.contacts == Some(false) };
                if !off || self.dismissed.contains(&key) {
                    continue;
                }
                let msg = tf("main.grants.where", &[("text", &t(text)), ("pc", &g.pc_name), ("toggle", &t(toggle))]);
                let (id, bid) = if key == "notifications" { ("warn-grant-n", "dismiss-n") } else { ("warn-grant-c", "dismiss-c") };
                body = body.child(self.banner(
                    id,
                    msg,
                    Button::new(bid, t("common.dismiss")).look(Look::WarnQuiet).on_click(cx.listener(move |this, _, _, cx| {
                        this.dismissed.push(key);
                        cx.notify();
                    })),
                    window,
                    cx,
                ));
            }
        }

        let available: Vec<&CardView> = self.snap.cards.iter().filter(|v| v.available).collect();
        let unavailable: Vec<&CardView> = self.snap.cards.iter().filter(|v| !v.available).collect();
        let connected = !matches!(self.snap.who, Some(Who::None) | None);
        if !self.snap.cards.is_empty() && !connected && available.is_empty() {
            body = body.child(div().mt(px(20.)).max_w(px(560.)).css_wrap(13., 13. * 1.45).text_color(a.fg).child(t("main.notReachable")));
        }

        // the open panel is 208 wide under 760
        let probe_w = if self.probe_w > 40. && self.width <= 760. { 208. } else { self.probe_w };
        let content_w = (self.width - probe_w - pad * 2. - gutter).max(0.);
        let weak = cx.entity().downgrade();
        let activate: cards::Activate = std::rc::Rc::new(move |index, _, cx| {
            let _ = weak.update(cx, |this, cx| this.activate(index, cx));
        });
        let weak = cx.entity().downgrade();
        let open_settings: cards::OpenSettings = std::rc::Rc::new(move |label, _, cx| {
            let _ = weak.update(cx, |this, cx| this.open_window(label, cx));
        });
        if !available.is_empty() {
            let (n, col) = cards::grid(content_w, 12., 128., true);
            // 4 / 3 tiles at 1100 wide and up, else 1 / 0.86
            let ratio = if self.width >= 1100. { 4. / 3. } else { 1. / 0.86 };
            // a short last row keeps the grid's columns: empty shares fill it out
            let rows: Vec<Div> = available
                .chunks(n)
                .map(|row| {
                    div()
                        .flex()
                        .items_start()
                        .gap(px(12.))
                        .children(row.iter().map(|v| cards::tile(v, col, ratio, activate.clone(), open_settings.clone(), window, cx)))
                        .children((row.len()..n).map(|_| div().flex_1().min_w_0()))
                })
                .collect();
            body = body.child(div().mt(px(20.)).child(Self::section_title(t("main.sections.available"), false, window, cx)).child(div().flex().flex_col().gap(px(12.)).children(rows)));
        }
        if !unavailable.is_empty() {
            let (n, held_w) = cards::grid(content_w, 8., 260., false);
            let rows: Vec<Div> = unavailable
                .chunks(n)
                .map(|row| div().flex().items_stretch().gap(px(8.)).children(row.iter().map(|v| cards::held_row(v, held_w, window, cx))).children((row.len()..n).map(|_| div().flex_1().min_w_0())))
                .collect();
            body = body.child(
                div()
                    .mt(px(20.))
                    .child(Self::section_title(t("main.sections.unavailable"), !available.is_empty(), window, cx))
                    .child(div().flex().flex_col().gap(px(8.)).children(rows)),
            );
        }
        if !self.err.is_empty() {
            body = body.child(div().mt(px(16.)).css_text(12., 12. * 1.45).text_color(a.red).child(self.err.clone()));
        }
        let fade = motion::appear(window, cx, "body-cards", motion::dur::swap());
        self.body_frame(scroller.opacity(fade).child(body.child(div().flex_shrink_0().h(px(24.)))), gutter > 0., &a, cx.entity().downgrade())
    }

    /// The scrolling body with its drawn scrollbar over the gutter.
    fn body_frame(&self, body: Stateful<Div>, gutter: bool, a: &theme::AppColors, weak: WeakEntity<Self>) -> AnyElement {
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(body)
            .when(gutter, |d| d.child(css::scrollbar(&self.body_scroll, a.line_strong)))
            .when(self.body_gutter.is_none(), |d| {
                // the gutterless layout is measured: settle the gutter for this size
                let h = self.body_scroll.clone();
                let weak = weak.clone();
                d.child(
                    canvas(
                        move |_, window, _| {
                            let (h, weak) = (h.clone(), weak.clone());
                            // read once this frame is done: the scroll extent is set as it paints
                            window.on_next_frame(move |_, cx| {
                                let over = h.max_offset().y > px(0.);
                                let _ = weak.update(cx, |this, cx| {
                                    if this.body_gutter.is_none() {
                                        this.body_gutter = Some(over);
                                        cx.notify();
                                    }
                                });
                            });
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_0(),
                )
            })
            .into_any_element()
    }

    fn status_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let narrow = self.width <= 640.;
        let mut who = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .flex_1()
            .whitespace_nowrap()
            .child(statusbar::who_el(self.snap.who.unwrap_or(Who::None), self.phone(), narrow, window, cx));
        if !self.setup_mode() {
            who = who.child(
                div().ml(px(6.)).flex_shrink_0().child(
                    Button::new("settings", t("statusbar.settings"))
                        .look(Look::Chip)
                        .icon(Icon::Gear)
                        .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                ),
            );
        }
        // no chip while a prompt is up: the loader's line or the modal's button says so
        if let Some(admin) = self.admin.as_ref().filter(|a| a.needs() && !a.busy) {
            let items = dialogs::admin_items(&admin.missing).into_iter().map(|(_, label, _)| label.to_string()).collect::<Vec<_>>().join(", ");
            let tip = tf("statusbar.retryAdminTip", &[("tip", &t("admin.retryAdminTip")), ("items", &items)]);
            who = who.child(
                div().ml(px(6.)).flex_shrink_0().child(
                    Button::new("retry-admin", t("admin.retryAdmin"))
                        .look(Look::Chip)
                        .tooltip(tip)
                        .on_click(cx.listener(|this, _, _, cx| this.retry_admin(cx))),
                ),
            );
        }
        if self.driver.as_ref().is_some_and(|d| d.own_driver) {
            let tip = if self.driver_err.is_empty() { t("statusbar.ownDriverTip") } else { self.driver_err.clone() };
            let ink = a.tether_ink;
            who = who.child(
                div()
                    .id("use-apple-driver")
                    .ml(px(4.))
                    .px(px(4.))
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .text_color(a.muted)
                    .underline()
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.text_color(ink))
                    .on_click(cx.listener(|this, _, _, cx| this.use_apple_driver(cx)))
                    .child(t("statusbar.useAppleDriver"))
                    .tip(tip),
            );
        }
        if let Some(v) = self.update_version.clone() {
            let ver = format!("v{v}");
            let label = match &self.update_step {
                UpdateStep::Downloading(None) => t("statusbar.updateDownloadingNoPct"),
                UpdateStep::Downloading(Some(p)) => tf("statusbar.updateDownloading", &[("pct", &p.to_string())]),
                UpdateStep::Installing => t("statusbar.updateInstalling"),
                _ => tf("statusbar.update", &[("version", &ver)]),
            };
            let busy = matches!(self.update_step, UpdateStep::Downloading(_) | UpdateStep::Installing);
            let (tip, look) = match &self.update_step {
                UpdateStep::Failed(e) => (tf("statusbar.updateFailed", &[("error", e)]), Look::Pair),
                _ => (tf("statusbar.updateTip", &[("version", &ver)]), Look::PairPrimary),
            };
            who = who.child(
                div().ml(px(6.)).flex_shrink_0().child(
                    Button::new("update", label)
                        .look(look)
                        .disabled(busy)
                        .tooltip(tip)
                        .on_click(cx.listener(|this, _, _, cx| this.install_update(cx))),
                ),
            );
        }
        div()
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(if narrow { 8. } else { 16. }))
            .min_h(px(52.))
            .py(px(8.))
            .pl(px(if narrow { 16. } else { 20. }))
            .pr(px(20.))
            .bg(a.surface)
            .border_t_1()
            .border_color(a.line)
            .child(who)
            .child(statusbar::links_el(self.snap.chips.unwrap_or([Chip::Off; 3]), self.width, window, cx))
            .into_any_element()
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = true;
        // each opening starts at the top
        self.settings_scroll = ScrollHandle::new();
        self.hosted_err = SharedString::default();
        window.focus(&self.f_settings, cx);
        self.refresh_hosted(cx);
        self.load_signin(cx);
        self.resnap(cx);
        cx.notify();
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.settings = false;
        self.hosted_modal = false;
        cx.notify();
    }

    /// Full screen comes back once, the first time the window shows (winstate keeps the flag;
    /// the window manager restores the place and maximized).
    fn restore_fullscreen(&mut self, window: &mut Window) {
        if self.fullscreen_checked || !window.is_visible() {
            return;
        }
        self.fullscreen_checked = true;
        if tetherly_core::winstate::load().is_some_and(|p| p.fullscreen) && !window.is_fullscreen() {
            window.toggle_fullscreen();
        }
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_fullscreen(window);
        if let Some(h) = self.focus_next.take() {
            window.focus(&h, cx);
        }
        self.width = f32::from(window.viewport_size().width);
        let a = theme::theme(cx).app.clone();

        let brand = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .whitespace_nowrap()
            .min_w_0()
            .child(
                div()
                    .size(px(20.))
                    .flex_shrink_0()
                    .rounded(px(5.))
                    .shadow(vec![theme::shadow(0., 0., 0., 1., a.on_fill_hover)])
                    .child(img("images/logo.svg").size(px(20.)).rounded(px(5.))),
            )
            .child(div().font_family(fonts::DISPLAY).text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child(t("main.brand")));

        self.sync_setup(window, cx);
        let setup = self.setup_mode();
        let body = self.body(window, cx);
        let status = css::text_mode(TextRenderingMode::Subpixel, self.status_bar(window, cx));
        let dialogs = self.dialogs(window, cx);
        let loader = self.loader_overlay(window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(css::text_mode(TextRenderingMode::Subpixel, TitleBar::main(cx).child(brand)))
            // everything below the title bar, so the loader's scrim covers it and leaves the
            // window buttons working
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    // never during setup: setup only pairs and gathers permissions
                    .child(div().flex_1().min_h_0().flex().child(body).when(!setup, |d| d.child(self.probe.clone())))
                    .child(status)
                    .children(loader),
            )
            .children(dialogs)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CardHelp {
    /// into `cards::CARDS`
    index: usize,
    /// "Don't show again" is ticked
    hide: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum UpdateStep {
    Ready,
    Downloading(Option<u8>),
    Installing,
    Failed(String),
}
