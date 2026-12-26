//! The Phone window: the iOS 26 Phone app, Classic
//! layout. Favorites, Recents, Contacts and the keypad in a floating tab bar, the contact card,
//! and the call screen over everything while a call is up.
//!
//! - Calls (keypad, recents, favorites, dialing) need the phone on Bluetooth; over the cable or
//!   Wi-Fi alone the window is contacts only. Off until the gate is known, so nothing dials early.
//! - Each page is its own entity: a scroll re-renders only that page, and each keeps its place.
//! - The window is kept: closing it hides it (`ui://hidden` resets the overlays), and contacts
//!   changes while hidden only mark the list stale until it shows again.
//! - Call audio never comes to the PC: the call screen mirrors the phone's call state only.
//!
//! Screenshots without a pointer (made-up data only): `TETHERLY_GPUI_PHONE` takes a comma list of
//! `open`, `calls`, `tab=<favorites|recents|contacts|keypad>`, `typed=<digits>`,
//! `call=<incoming|outgoing|active|waiting|held|keypad|more>`, `card`, `add`, `lists` (made-up
//! favorites and recents, since the mock phone has no PBAP).

mod api;
mod avatar;
mod call;
mod card;
mod keypad;
mod lists;
mod text;
mod widgets;

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::uiwin::PHONE;

use crate::core::bus::{self, Sub};
use crate::core::store;
use crate::core::types::BatchItem;
use crate::i18n::{t, tf};
use crate::theme::{self, hex, hexa};
use crate::ui::{Icon, TitleBar};
use crate::windows;

use api::{CallEvent, CallKind, Changed, ContactsChanged, Favorite, Prefill, Recent, call_up, dialable, format_number};
use avatar::Avatars;
use call::{CallScreen, CallScreenEvent};
use card::{CardEvent, ContactCard};
use keypad::{Keypad, KeypadEvent};
use lists::{CardTarget, ContactsPage, FavoritesPage, ListEvent, RecentsPage};
use widgets::{NAV_H, glass_pill, ph, segmented};

pub fn register() {
    windows::register(PHONE, |window, cx| cx.new(|cx| Phone::new(window, cx)).into());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Favorites,
    Recents,
    Contacts,
    Keypad,
}

const TABS: [(Tab, &str, &str); 4] = [
    (Tab::Favorites, "phone.tabs.favorites", "star_fill"),
    (Tab::Recents, "phone.tabs.recents", "clock_fill"),
    (Tab::Contacts, "phone.tabs.contacts", "person_crop_circle_fill"),
    (Tab::Keypad, "phone.tabs.keypad", "circle_grid_3x3_fill"),
];

fn tab_label(tab: Tab) -> SharedString {
    TABS.iter().find(|(x, _, _)| *x == tab).map(|(_, k, _)| t(k)).unwrap_or_default()
}

const NOTICE: Duration = Duration::from_millis(4000);

struct OpenCard {
    card: Entity<ContactCard>,
    /// opened over the call (its back label is the call's)
    over_call: bool,
    _sub: Subscription,
}

pub struct Phone {
    focus: FocusHandle,
    /// focus the window's root on the next frame (keys reach the keypad through it)
    refocus: bool,
    calls: bool,
    force_calls: bool,
    /// screenshots: made-up lists the store never replaces
    demo_lists: bool,
    tab: Tab,
    favorites: Vec<Favorite>,
    recents: Vec<Recent>,
    pbap_error: Option<String>,
    call: Option<CallEvent>,
    card: Option<OpenCard>,
    add_call: bool,
    add_from_keypad: bool,
    notice: Option<SharedString>,
    start_err: Option<SharedString>,
    notice_timer: Option<(SharedString, Task<()>)>,
    query: String,
    load_seq: u64,
    load: Option<Task<()>>,
    hidden: bool,
    contacts_dirty: bool,
    contacts_timer: Option<Task<()>>,
    contacts_seen: bool,
    favorites_page: Entity<FavoritesPage>,
    recents_page: Entity<RecentsPage>,
    contacts_page: Entity<ContactsPage>,
    keypad: Entity<Keypad>,
    add_keypad: Entity<Keypad>,
    call_screen: Entity<CallScreen>,
    avatars: Entity<Avatars>,
    _subs: Vec<Subscription>,
    _bus: Vec<Sub>,
}

/// A made-up call for screenshots (555-01xx numbers are fictional).
fn demo_call(kind: &str) -> CallEvent {
    api::freeze_clock();
    let now = api::now_ms() - 83_000.;
    let line = |idx: i64, state: &str, number: &str, name: Option<&str>| {
        serde_json::json!({ "idx": idx, "dir": "in", "state": state, "mpty": false, "number": number, "name": name, "since": now })
    };
    let calls = match kind {
        "incoming" => vec![line(1, "incoming", "+15550100142", Some("Avery Mock"))],
        "outgoing" => vec![line(1, "alerting", "+15550100177", None)],
        "waiting" => vec![line(1, "active", "+15550100142", Some("Avery Mock")), line(2, "waiting", "+15550100188", Some("Jordan Sample"))],
        "held" => vec![line(1, "active", "+15550100142", Some("Avery Mock")), line(2, "held", "+15550100188", Some("Jordan Sample"))],
        _ => vec![line(1, "active", "+15550100142", Some("Avery Mock"))],
    };
    let phase = if kind == "incoming" { "ringing" } else { "in-call" };
    serde_json::from_value(serde_json::json!({ "phase": phase, "held": 0, "calls": calls })).unwrap_or_default()
}

/// Made-up favorites and recents for screenshots.
fn demo_lists() -> (Vec<Favorite>, Vec<Recent>) {
    let fav = |name: &str, number: &str, label: &str| Favorite { name: name.into(), number: number.into(), label: label.into(), contact_id: None, has_photo: false };
    let rec = |name: &str, number: &str, kind: CallKind, at: &str, count: usize| Recent {
        number: number.into(),
        name: name.into(),
        label: if name.is_empty() { String::new() } else { "mobile".into() },
        kind,
        at: Some(at.into()),
        times: vec![at.into(); count],
        count,
        contact_id: None,
        has_photo: false,
    };
    (
        vec![fav("Avery Mock", "+15550100142", "mobile"), fav("Jordan Sample", "+15550100188", "iPhone"), fav("Riley Example", "+15550100101", "")],
        vec![
            rec("Avery Mock", "+15550100142", CallKind::Dialed, "2026-12-24T09:05:00", 1),
            rec("Jordan Sample", "+15550100188", CallKind::Missed, "2026-12-24T08:41:00", 3),
            rec("", "+15550100177", CallKind::Received, "2026-12-23T18:20:00", 1),
            rec("Riley Example", "+15550100101", CallKind::Received, "2026-12-21T12:00:00", 1),
            rec("", "", CallKind::Missed, "2026-12-01T07:30:00", 1),
        ],
    )
}

impl Phone {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let demo = std::env::var("TETHERLY_GPUI_PHONE").unwrap_or_default();
        let has = |k: &str| demo.split(',').any(|x| x.trim() == k);
        let val = |k: &str| demo.split(',').find_map(|x| x.trim().strip_prefix(k).and_then(|v| v.strip_prefix('=')).map(str::to_string));

        let favorites_page = cx.new(FavoritesPage::new);
        let recents_page = cx.new(RecentsPage::new);
        let contacts_page = cx.new(|cx| ContactsPage::new(window, cx));
        let keypad = cx.new(|_| Keypad::new(false));
        let add_keypad = cx.new(|_| Keypad::new(true));
        let call_screen = cx.new(CallScreen::new);
        let avatars = avatar::get(cx);
        let store = store::get(cx);

        let subs = vec![
            cx.observe(&store, |p: &mut Self, _, cx| p.gate(false, cx)),
            cx.subscribe(&favorites_page, |p: &mut Self, _, e: &ListEvent, cx| p.list_event(e, cx)),
            cx.subscribe(&recents_page, |p: &mut Self, _, e: &ListEvent, cx| p.list_event(e, cx)),
            cx.subscribe(&contacts_page, |p: &mut Self, _, e: &ListEvent, cx| p.list_event(e, cx)),
            cx.subscribe(&keypad, |p: &mut Self, _, e: &KeypadEvent, cx| match e {
                KeypadEvent::Call(n) => p.dial(n, cx),
                KeypadEvent::OpenContact(m) => {
                    // the contact's card, in Contacts: Back returns to the contact list
                    p.set_tab(Tab::Contacts, cx);
                    let target = CardTarget {
                        contact_id: Some(m.id.clone()),
                        has_photo: m.has_photo,
                        name: m.name.clone(),
                        number: m.number.clone(),
                        label: m.label.clone(),
                        calls: None,
                    };
                    p.open_card(target, t("phone.tabs.contacts"), false, cx);
                }
            }),
            cx.subscribe(&add_keypad, |p: &mut Self, _, e: &KeypadEvent, cx| {
                if let KeypadEvent::Call(n) = e {
                    p.dial(n, cx)
                }
            }),
            cx.subscribe(&call_screen, |p: &mut Self, _, e: &CallScreenEvent, cx| match e {
                CallScreenEvent::AddCall => {
                    p.add_call = true;
                    p.cover(cx);
                }
                CallScreenEvent::Info(number, who) => {
                    let target = CardTarget {
                        contact_id: who.as_ref().and_then(|w| w.contact_id.clone()),
                        has_photo: who.as_ref().is_some_and(|w| w.has_photo),
                        name: who.as_ref().map(|w| w.name.clone()).unwrap_or_default(),
                        number: number.clone(),
                        label: who.as_ref().and_then(|w| w.label.clone()).unwrap_or_default(),
                        calls: None,
                    };
                    p.open_card(target, t("phone.call.backLabel"), true, cx);
                }
            }),
        ];

        let e = cx.entity();
        let bus = vec![
            bus::on_entity(&e, "feature-batch", |p: &mut Self, items: Vec<BatchItem>, cx| {
                for it in items.iter().filter(|i| i.id == api::ROW && i.kind == "call") {
                    // anything else on the row is no call event
                    if let Ok(c) = serde_json::from_str::<CallEvent>(&it.json) {
                        p.set_call(Some(c), cx);
                    }
                }
            }),
            bus::on_entity(&e, "phone://changed", |p: &mut Self, c: Changed, cx| {
                if let Some(f) = c.favorites {
                    p.favorites = f;
                }
                if let Some(r) = c.recents {
                    p.recents = r;
                }
                p.pbap_error = c.error;
                p.push_lists(cx);
            }),
            bus::on_entity(&e, "contacts://changed", |p: &mut Self, c: ContactsChanged, cx| {
                let ids: Option<Vec<String>> = (!c.reset).then(|| c.upserted.iter().chain(c.photos.iter()).cloned().collect());
                p.avatars.update(cx, |a, cx| a.forget(ids.as_deref(), cx));
                // hidden: reload when shown; visible: once a burst of changes settles
                p.contacts_timer = None;
                // prewarmed and never shown counts as hidden too
                if p.hidden || !windows::is_visible(PHONE) {
                    p.contacts_dirty = true;
                } else {
                    p.contacts_timer = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(Duration::from_millis(150)).await;
                        let _ = this.update(cx, |p, cx| {
                            p.reload_store(cx);
                            p.call_screen.update(cx, |c, cx| c.contacts_changed(cx));
                        });
                    }));
                }
            }),
            bus::on_entity(&e, "phone://prefill", |p: &mut Self, f: Prefill, cx| p.prefill(Some(f.number), cx)),
            // the window is only hidden on close (uiwin.rs): the next opening starts clean
            bus::on_signal(&e, "ui://hidden", |p: &mut Self, cx| {
                p.hidden = true;
                p.card = None;
                p.add_call = false;
                p.add_keypad.update(cx, |k, cx| k.set_typed(String::new(), cx));
                p.notice = None;
                p.notice_timer = None;
                p.call_screen.update(cx, |c, cx| c.set_hidden(true, cx));
                p.cover(cx);
            }),
            // shown again: the backend restarted the rows (uiwin.rs); show their state and the store
            bus::on_signal(&e, "ui://shown", |p: &mut Self, cx| {
                p.hidden = false;
                p.start(cx);
                if p.contacts_dirty {
                    p.reload_store(cx);
                    p.call_screen.update(cx, |c, cx| c.contacts_changed(cx));
                } else {
                    p.load_contacts(cx);
                }
                p.call_screen.update(cx, |c, cx| c.set_hidden(false, cx));
                p.refocus = true;
                cx.notify();
            }),
        ];

        let tab = match val("tab").as_deref() {
            Some("favorites") => Tab::Favorites,
            Some("contacts") => Tab::Contacts,
            Some("keypad") => Tab::Keypad,
            _ => Tab::Recents,
        };
        let mut p = Phone {
            focus: cx.focus_handle(),
            refocus: true,
            calls: false,
            force_calls: has("calls"),
            demo_lists: has("lists"),
            tab,
            favorites: Vec::new(),
            recents: Vec::new(),
            pbap_error: None,
            call: None,
            card: None,
            add_call: false,
            add_from_keypad: true,
            notice: None,
            start_err: None,
            notice_timer: None,
            query: String::new(),
            load_seq: 0,
            load: None,
            hidden: false,
            contacts_dirty: false,
            contacts_timer: None,
            contacts_seen: tab == Tab::Contacts,
            favorites_page,
            recents_page,
            contacts_page,
            keypad,
            add_keypad,
            call_screen,
            avatars,
            _subs: subs,
            _bus: bus,
        };
        p.gate(true, cx);
        p.first_load(p.demo_lists, cx);
        if let Some(typed) = val("typed") {
            p.keypad.update(cx, |k, cx| k.set_typed(typed, cx));
        }
        if let Some(kind) = val("call") {
            p.set_call(Some(demo_call(&kind)), cx);
            if kind == "keypad" || kind == "more" {
                p.call_screen.update(cx, |c, cx| c.demo(&kind, cx));
            }
            if has("add") {
                p.add_call = true;
                p.cover(cx);
            }
        }
        if has("card") {
            let target = CardTarget {
                contact_id: None,
                has_photo: false,
                // the info button of the made-up Recents row 2
                name: "Jordan Sample".into(),
                number: "+15550100188".into(),
                label: "mobile".into(),
                calls: Some((CallKind::Missed, vec!["2026-12-24T08:41:00".into(); 3])),
            };
            let back = tab_label(p.shown_tab());
            p.open_card(target, back, false, cx);
        }
        if has("open") {
            crate::core::send(|_| {
                let _ = tetherly_core::uiwin::open(crate::core::app(), PHONE);
            });
        }
        p
    }

    /// cache first, then the phone; the window opening pulls from the phone itself (uiwin.rs)
    fn first_load(&mut self, demo: bool, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (f, r) = if demo { demo_lists() } else { futures::join!(api::favorites(), api::recents()) };
            let _ = this.update(cx, |p, cx| {
                p.favorites = f;
                p.recents = r;
                p.push_lists(cx);
            });
            if let Some(c) = api::call_state().await {
                let _ = this.update(cx, |p, cx| p.set_call(Some(c), cx));
            }
        })
        .detach();
        self.start(cx);
        // tel: and callto: links (telurl.rs): fill the keypad, never dial
        cx.spawn(async move |this, cx| {
            let n = api::take_prefill().await;
            let _ = this.update(cx, |p, cx| p.prefill(n, cx));
        })
        .detach();
        self.load_contacts(cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let err = api::start().await;
            let _ = this.update(cx, |p, cx| {
                p.start_err = err.map(|e| tf("phone.notice.startError", &[("error", &e)]));
                p.arm_notice(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn push_lists(&mut self, cx: &mut Context<Self>) {
        let (f, r, e) = (self.favorites.clone(), self.recents.clone(), self.pbap_error.clone());
        self.favorites_page.update(cx, |pg, cx| pg.set(f, e.clone(), cx));
        self.recents_page.update(cx, |pg, cx| pg.set(r, e, cx));
        let last = self.recents.iter().find(|r| r.kind == CallKind::Dialed && !r.number.is_empty()).map(|r| r.number.clone());
        self.keypad.update(cx, |k, _| k.set_last_dialed(last));
    }

    /// The Bluetooth gate of the Phone card's feature.
    fn gate(&mut self, first: bool, cx: &mut Context<Self>) {
        let bt = self.force_calls
            || store::get(cx).read(cx).feature(api::PHONE_FEATURE).and_then(|f| f.link.as_ref()).is_some_and(|g| g.phone_bt);
        if bt == self.calls && !first {
            return;
        }
        self.calls = bt;
        let note = (!bt).then(|| t("phone.callsNeedBt"));
        self.contacts_page.update(cx, |pg, cx| pg.set_note(note, cx));
        if let Some(c) = &self.card {
            c.card.update(cx, |card, cx| card.set_can_call(bt, cx));
        }
        self.arm_notice(cx);
        cx.notify();
    }

    fn shown_tab(&self) -> Tab {
        // contacts only without Bluetooth; the chosen tab comes back with it
        if self.calls { self.tab } else { Tab::Contacts }
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        // the contacts page opening or closing is a pull trigger (phonewin.rs), for the tab the
        // user picked: a Bluetooth gate change alone is no page opening
        let on = tab == Tab::Contacts;
        if on != self.contacts_seen {
            self.contacts_seen = on;
            api::refresh();
        }
        self.refocus = true;
        cx.notify();
    }

    fn live(&self) -> bool {
        call_up(self.call.as_ref())
    }

    fn set_call(&mut self, c: Option<CallEvent>, cx: &mut Context<Self>) {
        self.call = c;
        // a call event means the Hands-Free link carries it: the screen does not wait for the gate
        if !self.live() {
            self.add_call = false;
        }
        if let Some(c) = self.call.clone() {
            self.call_screen.update(cx, |s, cx| s.set_call(c, cx));
        }
        self.cover(cx);
        cx.notify();
    }

    /// Tells the call screen whether something is open over it.
    fn cover(&mut self, cx: &mut Context<Self>) {
        let covered = self.add_call || self.card.as_ref().is_some_and(|c| c.over_call);
        self.call_screen.update(cx, |s, cx| s.set_covered(covered, cx));
        self.refocus = true;
        cx.notify();
    }

    fn prefill(&mut self, n: Option<String>, cx: &mut Context<Self>) {
        let v = dialable(n.as_deref().unwrap_or(""), "");
        if v.is_empty() {
            return;
        }
        self.card = None;
        if self.calls {
            self.keypad.update(cx, |k, cx| k.set_typed(v, cx));
            self.set_tab(Tab::Keypad, cx);
        } else {
            self.set_notice(Some(tf("phone.notice.notDialed", &[("reason", &t("phone.callsNeedBt")), ("number", &format_number(&v))])), cx);
        }
        self.cover(cx);
    }

    // ---- contacts ----

    /// contacts stream in batches: each batch reloads the list, and only the newest load shows
    fn load_contacts(&mut self, cx: &mut Context<Self>) {
        self.load_seq += 1;
        let seq = self.load_seq;
        let query = self.query.trim().to_string();
        let wait = if self.query.is_empty() { 0 } else { 90 };
        self.load = Some(cx.spawn(async move |this, cx| {
            if wait > 0 {
                cx.background_executor().timer(Duration::from_millis(wait)).await;
            }
            // the contacts store is unavailable: keep what is shown
            let Some((rows, state)) = api::all_contacts(query).await else { return };
            let _ = this.update(cx, |p, cx| {
                if seq == p.load_seq {
                    p.contacts_page.update(cx, |pg, cx| pg.set_items(Rc::new(rows), state, cx));
                }
            });
        }));
    }

    fn reload_store(&mut self, cx: &mut Context<Self>) {
        self.contacts_dirty = false;
        self.load_contacts(cx);
        if self.demo_lists {
            return;
        }
        cx.spawn(async move |this, cx| {
            let (f, r) = futures::join!(api::favorites(), api::recents());
            let _ = this.update(cx, |p, cx| {
                p.favorites = f;
                p.recents = r;
                p.push_lists(cx);
            });
        })
        .detach();
    }

    // ---- actions ----

    fn list_event(&mut self, e: &ListEvent, cx: &mut Context<Self>) {
        match e {
            ListEvent::Call(n) => self.dial(n, cx),
            ListEvent::Redial => self.place("redial", None, cx),
            ListEvent::Info(target) => {
                let back = tab_label(self.shown_tab());
                self.open_card(target.clone(), back, false, cx);
            }
            ListEvent::Open(c) => {
                let target = CardTarget { contact_id: Some(c.id.to_string()), has_photo: c.has_photo, name: c.name.to_string(), number: c.phone.clone().unwrap_or_default(), label: String::new(), calls: None };
                if self.live() && self.add_call {
                    self.open_card(target, t("phone.call.backLabel"), true, cx);
                } else {
                    let back = tab_label(self.shown_tab());
                    self.open_card(target, back, false, cx);
                }
            }
            ListEvent::Query(q) => {
                if self.query != *q {
                    self.query = q.clone();
                    self.load_contacts(cx);
                }
            }
        }
    }

    fn open_card(&mut self, target: CardTarget, back: SharedString, over_call: bool, cx: &mut Context<Self>) {
        let can_call = self.calls || over_call;
        let card = cx.new(|cx| ContactCard::new(target, back, can_call, cx));
        let sub = cx.subscribe(&card, |p: &mut Self, _, e: &CardEvent, cx| match e {
            CardEvent::Back => {
                p.card = None;
                p.cover(cx);
            }
            CardEvent::Call(n) => p.dial(n, cx),
        });
        self.card = Some(OpenCard { card, over_call, _sub: sub });
        self.cover(cx);
    }

    fn dial(&mut self, number: &str, cx: &mut Context<Self>) {
        let n = dialable(number, ",;");
        if !n.is_empty() {
            self.place("dial", Some(n), cx);
        }
    }

    fn place(&mut self, action: &'static str, n: Option<String>, cx: &mut Context<Self>) {
        if !self.calls {
            self.set_notice(Some(t("phone.callsNeedBt")), cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let r = api::command(action, n).await;
            let _ = this.update(cx, |p, cx| match r {
                Ok(()) => {
                    p.set_notice(None, cx);
                    p.add_call = false;
                    p.add_keypad.update(cx, |k, cx| k.set_typed(String::new(), cx));
                    // a contact card opened over the call has done its job
                    if p.card.as_ref().is_some_and(|c| c.over_call) {
                        p.card = None;
                    }
                    p.cover(cx);
                }
                Err(e) => p.set_notice(Some(e.into()), cx),
            });
        })
        .detach();
    }

    // ---- the notice ----

    fn shown_notice(&self) -> Option<SharedString> {
        self.notice.clone().or_else(|| if self.calls { self.start_err.clone() } else { None })
    }

    fn set_notice(&mut self, n: Option<SharedString>, cx: &mut Context<Self>) {
        self.notice = n;
        self.arm_notice(cx);
        cx.notify();
    }

    /// the notice clears itself after 4 s; a click or Enter clears it sooner
    fn arm_notice(&mut self, cx: &mut Context<Self>) {
        let Some(n) = self.shown_notice() else {
            self.notice_timer = None;
            return;
        };
        if self.notice_timer.as_ref().is_some_and(|(m, _)| *m == n) {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE).await;
            let _ = this.update(cx, |p, cx| p.clear_notice(cx));
        });
        self.notice_timer = Some((n, task));
    }

    fn clear_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        self.start_err = None;
        self.notice_timer = None;
        cx.notify();
    }

    // ---- keys ----

    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Enter on a control reached by Tab is that control's; only an unfocused Enter dials
        let root = self.focus.is_focused(window);
        if e.keystroke.key == "enter" && !root {
            return;
        }
        let used = if self.live() {
            if self.add_call && self.add_from_keypad && self.card.is_none() {
                self.add_keypad.update(cx, |k, cx| k.key(e, cx))
            } else {
                self.call_screen.update(cx, |s, cx| s.key(e, cx))
            }
        } else if self.card.is_none() && self.shown_tab() == Tab::Keypad {
            self.keypad.update(cx, |k, cx| k.key(e, cx))
        } else {
            false
        };
        if used {
            cx.stop_propagation();
        }
    }

    // ---- render parts ----

    fn tab_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let ph = ph(cx);
        let f = widgets::focus(window, cx);
        let mut shadow = ph.glass_shadow.clone();
        shadow.push(theme::inset(0., 0., 0., 0.5, ph.glass_edge));
        let mut bar = div()
            .id("ph-tabbar")
            .absolute()
            .left(px(21.))
            .right(px(21.))
            .bottom(px(20.))
            .h(px(62.))
            .p(px(4.))
            .flex()
            .rounded(px(31.))
            .bg(ph.glass)
            .shadow(shadow)
            .block_mouse_except_scroll()
            // arrow keys move between tabs, as in any tab list
            .on_key_down(cx.listener(|p, e: &KeyDownEvent, window, cx| {
                let at = TABS.iter().position(|(x, _, _)| *x == p.tab).unwrap_or(0);
                let to = match e.keystroke.key.as_str() {
                    "right" => (at + 1) % TABS.len(),
                    "left" => (at + TABS.len() - 1) % TABS.len(),
                    "home" => 0,
                    "end" => TABS.len() - 1,
                    _ => return,
                };
                p.set_tab(TABS[to].0, cx);
                p.refocus = false;
                let _ = window;
                cx.stop_propagation();
            }));
        for (i, (tab, key, icon)) in TABS.iter().enumerate() {
            let sel = self.tab == *tab;
            let color = if sel { ph.blue } else { ph.label };
            let tab = *tab;
            bar = bar.child(
                div()
                    .id(("ph-tab", i))
                    .flex_1()
                    .h_full()
                    .rounded(px(27.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(1.))
                    .pt(px(2.))
                    .text_color(color)
                    .when(sel, |d| d.bg(ph.tab_sel))
                    .tab_index(if sel { 0 } else { -1 })
                    .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., f)]))
                    .on_click(cx.listener(move |p, _, _, cx| p.set_tab(tab, cx)))
                    .child(Icon::F7(icon).el(px(28.), color))
                    .child(text::text(10., FontWeight::SEMIBOLD, t(key)).el(window)),
            );
        }
        bar
    }

    fn notice_el(&self, text: SharedString, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let ph = ph(cx);
        let f = widgets::focus(window, cx);
        let mut shadow = ph.glass_shadow.clone();
        shadow.push(theme::inset(0., 0., 0., 0.5, ph.glass_edge));
        let mut ring = theme::ring(ph.bg, f);
        ring.extend(ph.glass_shadow.clone());
        let fade = crate::ui::motion::appear(window, cx, ElementId::Name(format!("ph-notice-{text}").into()), crate::ui::motion::dur::banner());
        div()
            .id("ph-notice")
            .opacity(fade)
            .absolute()
            .left(px(28.))
            .right(px(28.))
            .bottom(px(94.))
            .py(px(10.))
            .px(px(14.))
            .rounded(px(16.))
            .bg(ph.glass)
            .shadow(shadow)
            .text_size(px(13.))
            .line_height(px(18.2))
            .text_color(ph.label2)
            .text_center()
            .block_mouse_except_scroll()
            .tab_index(0)
            .focus_visible(move |s| s.shadow(ring))
            .on_click(cx.listener(|p, _, _, cx| p.clear_notice(cx)))
            .on_key_down(cx.listener(|p, e: &KeyDownEvent, _, cx| {
                if matches!(e.keystroke.key.as_str(), "enter" | "space" | "escape") {
                    p.clear_notice(cx);
                    cx.stop_propagation();
                }
            }))
            .child(text)
    }

    fn add_call_overlay(&self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let ph = ph(cx);
        let me = cx.entity().downgrade();
        let seg = segmented(
            "ph-add-from",
            &[t("phone.tabs.keypad"), t("phone.tabs.contacts")],
            if self.add_from_keypad { 0 } else { 1 },
            window,
            cx,
            move |i, _, cx| {
                let _ = me.update(cx, |p, cx| {
                    p.add_from_keypad = i == 0;
                    p.refocus = true;
                    cx.notify();
                });
            },
        );
        div()
            .id("ph-add-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(ph.bg)
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(NAV_H))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .pt(px(4.))
                    .pb(px(6.))
                    .px(px(16.))
                    .child(div().flex_1())
                    .child(seg)
                    .child(
                        div().flex_1().flex().justify_end().child(glass_pill("ph-add-cancel", t("common.cancel"), false, window, cx).on_click(cx.listener(|p, _, _, cx| {
                            p.add_call = false;
                            p.cover(cx);
                        }))),
                    ),
            )
            .child(div().relative().flex_1().min_h_0().map(|d| {
                if self.add_from_keypad {
                    d.child(self.add_keypad.clone())
                } else {
                    d.child(self.contacts_page.clone())
                }
            }))
    }
}

impl Render for Phone {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.refocus) {
            window.focus(&self.focus, cx);
        }
        let ph = ph(cx);
        let c = theme::colors(window, cx).clone();
        let live = self.live();
        let tab = self.shown_tab();
        let card = self.card.as_ref().map(|c| (c.card.clone(), c.over_call));

        // title bar: part of the screen, grouped behind the card, the call's gray in a call
        let (bar_bg, text, glyph) = if live {
            (ph.call_titlebar, hexa(0xffffff, 0.7), hexa(0xffffff, 0.7))
        } else if card.as_ref().is_some_and(|(_, over)| !over) {
            (ph.grouped, ph.label.opacity(0.72), ph.label2)
        } else {
            (ph.bg, ph.label.opacity(0.72), ph.label2)
        };
        let titlebar = TitleBar::new(window, cx)
            .height(theme::metrics::TITLEBAR_H_PHONE)
            .button_width(theme::metrics::TB_BTN_W_PHONE)
            .no_maximize()
            .bg(bar_bg)
            .buttons(glyph, c.hover, if live { hex(0xffffff) } else { c.fg })
            .child(div().text_color(text).child(text::text(12., FontWeight::SEMIBOLD, t("phone.title")).track(0.).el(window)));

        // the page under everything; skipped while the call covers the window
        let body: Option<AnyElement> = (!live).then(|| match &card {
            Some((c, false)) => c.clone().into_any_element(),
            _ => match tab {
                Tab::Favorites => self.favorites_page.clone().into_any_element(),
                Tab::Recents => self.recents_page.clone().into_any_element(),
                Tab::Contacts => self.contacts_page.clone().into_any_element(),
                // the keypad page holds still
                Tab::Keypad => div().size_full().bg(ph.bg).child(self.keypad.clone()).into_any_element(),
            },
        });
        // a new page (tab, a contact's card) fades in
        let page_key = if matches!(card, Some((_, false))) { "ph-page-card".to_string() } else { format!("ph-page-{tab:?}") };
        let page_fade = crate::ui::motion::appear(window, cx, ElementId::Name(page_key.into()), crate::ui::motion::dur::swap());
        let notice = self.shown_notice().filter(|_| !live).map(|n| self.notice_el(n, window, cx));
        let tabbar = (card.is_none() && self.calls && !live).then(|| self.tab_bar(window, cx));
        let overlay = (live && self.add_call).then(|| self.add_call_overlay(window, cx));
        let call_card = card.filter(|(_, over)| *over && live).map(|(c, _)| div().id("ph-card-overlay").absolute().inset_0().occlude().bg(ph.bg).child(c));

        div()
            .id("phone")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .size_full()
            .flex()
            .flex_col()
            .bg(ph.bg)
            .text_color(ph.label)
            .text_size(px(17.))
            .child(titlebar)
            // the page's text draws cleartype (opaque layers); its title bar text is gray
            .child(crate::ui::css::text_mode(
                TextRenderingMode::Subpixel,
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .children(body.map(|b| div().absolute().inset_0().opacity(page_fade).child(b)))
                    .children(notice)
                    .children(tabbar)
                    // the call's backdrop is its own layer, so the call's text draws gray
                    .when(live, |d| d.child(crate::ui::css::text_mode(TextRenderingMode::Grayscale, self.call_screen.clone())))
                    .children(overlay)
                    .children(call_card),
            ))
    }
}
