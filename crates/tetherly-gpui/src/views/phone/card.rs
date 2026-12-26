//! The contact card: the photo and name, the four actions,
//! the calls of a Recents row, then the phone numbers, emails, addresses, birthday and notes.
//! Only calling works from here; the rest is on the iPhone.

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::api::{self, CallKind, Contact, Labeled, day_heading, format_number, label_or, now_local, parse_at, time_text};
use super::avatar::{self, Avatars, avatar, photo_id};
use super::lists::CardTarget;
use super::text::text;
use super::widgets::{self, glass_circle, ph};
use crate::fonts;
use crate::i18n::{t, tf};
use crate::theme;
use crate::ui::{Icon, Tip};

pub enum CardEvent {
    Back,
    Call(String),
}

pub struct ContactCard {
    target: CardTarget,
    back: SharedString,
    contact: Option<Contact>,
    /// false without Bluetooth: nothing on the card dials
    can_call: bool,
    scroll: ScrollHandle,
    avatars: Entity<Avatars>,
    _load: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<CardEvent> for ContactCard {}

impl ContactCard {
    pub fn new(target: CardTarget, back: SharedString, can_call: bool, cx: &mut Context<Self>) -> Self {
        let avatars = avatar::get(cx);
        let subs = vec![cx.observe(&avatars, |_, _, cx| cx.notify())];
        let load = target.contact_id.clone().map(|id| {
            cx.spawn(async move |this, cx| {
                let c = api::contact(id).await;
                let _ = this.update(cx, |card, cx| {
                    card.contact = c;
                    cx.notify();
                });
            })
        });
        ContactCard { target, back, contact: None, can_call, scroll: ScrollHandle::new(), avatars, _load: load, _subs: subs }
    }

    pub fn back_label(&self) -> &SharedString {
        &self.back
    }

    pub fn set_can_call(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.can_call != on {
            self.can_call = on;
            cx.notify();
        }
    }
}

fn group(cx: &App) -> Div {
    div().mb(px(18.)).rounded(px(24.)).bg(ph(cx).cell).overflow_hidden().flex().flex_col()
}

/// `.ph-field`, with the hairline above it from the second one on.
fn field(id: impl Into<ElementId>, first: bool, window: &Window, cx: &App) -> Stateful<Div> {
    let ph = ph(cx);
    let line = widgets::hairline(window);
    div()
        .id(id)
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(1.))
        .px(px(18.))
        .py(px(11.))
        .text_color(ph.label)
        .when(!first, |d| d.child(div().absolute().top_0().left(px(18.)).right_0().h(line).bg(ph.sep)))
}

impl Render for ContactCard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ph = ph(cx);
        let f = widgets::focus(window, cx);
        let only = t("phone.onlyOnPhone");
        let c = self.contact.clone();
        let tg = self.target.clone();
        let name: SharedString = c
            .as_ref()
            .map(|c| c.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| (!tg.name.is_empty()).then(|| tg.name.clone()))
            .unwrap_or_else(|| format_number(&tg.number))
            .into();
        let phones: Vec<Labeled> = match c.as_ref().filter(|c| !c.phones.is_empty()) {
            Some(c) => c.phones.clone(),
            None if !tg.number.is_empty() => vec![Labeled { label: tg.label.clone(), value: tg.number.clone() }],
            None => Vec::new(),
        };
        let first = phones.first().map(|p| p.value.clone());
        let has_photo = c.as_ref().map(|c| c.has_photo).unwrap_or(tg.has_photo);
        let pid = photo_id(tg.contact_id.as_deref(), has_photo);
        let photo = pid.as_ref().and_then(|p| self.avatars.read(cx).image(p));
        if photo.is_none()
            && let Some(p) = pid
        {
            self.avatars.update(cx, |a, cx| a.want([p], cx));
        }
        let avatar_name = c.as_ref().map(|c| c.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| tg.name.clone());

        // the four actions
        let action = |id: &'static str, icon: &'static str, label: &'static str, enabled: bool| {
            div()
                .id(id)
                .flex_1()
                .h(px(62.))
                .rounded(px(16.))
                .bg(ph.cell)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .text_color(if enabled { ph.blue } else { ph.label3 })
                .child(Icon::F7(icon).el(px(24.), if enabled { ph.blue } else { ph.label3 }))
                .child(text(12., FontWeight::MEDIUM, t(label)).el(window))
        };
        let call_action = if self.can_call {
            let n = first.clone();
            action("ph-act-call", "phone_fill", "phone.card.call", n.is_some()).when_some(n, |d, n| {
                d.tab_index(0)
                    .active(|s| s.opacity(0.6))
                    .focus_visible(move |s| s.shadow(theme::ring(ph.grouped, f)))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(CardEvent::Call(n.clone()))))
            })
        } else {
            action("ph-act-call", "phone_fill", "phone.card.call", false).tip(t("phone.callsNeedBt"))
        };
        let actions = div()
            .flex()
            .gap(px(8.))
            .mb(px(18.))
            .child(action("ph-act-msg", "bubble_left_fill", "phone.card.message", false).tip(only.clone()))
            .child(call_action)
            .child(action("ph-act-video", "videocam_fill", "phone.card.video", false).tip(only.clone()))
            .child(action("ph-act-mail", "envelope_fill", "phone.card.mail", false).tip(only.clone()));

        let now = now_local();
        let calls = tg.calls.clone().and_then(|(kind, times)| {
            let times: Vec<i64> = times.iter().filter_map(|s| parse_at(s)).collect();
            let first = *times.first()?;
            let kind_text = match kind {
                CallKind::Missed => t("phone.card.kind.missed"),
                CallKind::Received => t("phone.card.kind.received"),
                CallKind::Dialed => t("phone.card.kind.dialed"),
            };
            Some(
                group(cx)
                    .px(px(18.))
                    .py(px(12.))
                    .child(div().mb(px(4.)).child(text(15., FontWeight::SEMIBOLD, day_heading(first, now)).el(window)))
                    .children(times.into_iter().map(|at| {
                        div()
                            .flex()
                            .gap(px(14.))
                            .child(div().min_w(px(72.)).child(text(15., FontWeight::NORMAL, time_text(at)).lh(22.).el(window)))
                            .child(div().when(kind == CallKind::Missed, |d| d.text_color(ph.red)).child(text(15., FontWeight::NORMAL, kind_text.clone()).lh(22.).el(window)))
                    })),
            )
        });

        let mut body = div()
            .px(px(16.))
            .pb(px(40.))
            .child(
                div()
                    .pt(px(2.))
                    .pb(px(16.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(avatar(&avatar_name, photo, 112., window, cx))
                    .child(div().mt(px(12.)).max_w_full().flex().justify_center().child(text(30., FontWeight::SEMIBOLD, name).family(fonts::DISPLAY).track(0.2).ellipsis().el(window)))
                    .when_some(c.as_ref().map(|c| c.organization.clone()).filter(|o| !o.is_empty()), |d, o| {
                        d.child(div().mt(px(2.)).max_w_full().flex().justify_center().text_color(ph.label2).child(text(15., FontWeight::NORMAL, o).ellipsis().el(window)))
                    }),
            )
            .child(actions)
            .children(calls);

        if !phones.is_empty() {
            let mut g = group(cx);
            for (i, p) in phones.iter().enumerate() {
                let label = label_or(&p.label, "phone.labels.phone");
                let shown = format_number(&p.value);
                let mut el = field(("ph-phone", i), i == 0, window, cx)
                    .child(text(15., FontWeight::NORMAL, label).el(window))
                    .child(div().flex().when(self.can_call, |d| d.text_color(ph.blue)).child(text(17., FontWeight::NORMAL, shown.clone()).el(window)));
                if self.can_call {
                    let n = p.value.clone();
                    el = el
                        .tab_index(0)
                        .active(move |s| s.bg(ph.fill))
                        .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., f)]))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(CardEvent::Call(n.clone()))));
                }
                g = g.child(el);
            }
            body = body.child(g);
        }
        let text_group = |id: &'static str, rows: Vec<(SharedString, String, bool)>, window: &Window, cx: &App| {
            let mut g = group(cx);
            for (i, (label, value, link)) in rows.into_iter().enumerate() {
                g = g.child(
                    field((id, i), i == 0, window, cx)
                        .child(text(15., FontWeight::NORMAL, label).el(window))
                        .child(div().flex().when(link, |d| d.text_color(ph.blue)).child(if value.contains('\n') {
                            // white-space: pre-line keeps its lines; the line helper draws one
                            div().text_size(px(17.)).line_height(px(23.8)).child(value).into_any_element()
                        } else {
                            text(17., FontWeight::NORMAL, value).el(window).into_any_element()
                        })),
                );
            }
            g
        };
        if let Some(c) = &c {
            if !c.emails.is_empty() {
                let rows = c.emails.iter().map(|e| (label_or(&e.label, "phone.labels.email"), e.value.clone(), true)).collect();
                body = body.child(text_group("ph-email", rows, window, cx));
            }
            if !c.addresses.is_empty() {
                let rows = c.addresses.iter().map(|(l, v)| (label_or(l, "phone.labels.address"), v.clone(), false)).collect();
                body = body.child(text_group("ph-addr", rows, window, cx));
            }
            if let Some(b) = c.birthday.clone() {
                body = body.child(text_group("ph-bday", vec![(t("phone.labels.birthday"), b, false)], window, cx));
            }
            if let Some(n) = c.note.clone().filter(|n| !n.is_empty()) {
                body = body.child(text_group("ph-note", vec![(t("phone.labels.notes"), n, false)], window, cx));
            }
        }
        let plain = |id: &'static str, label: &'static str, first: bool| {
            field(id, first, window, cx).py(px(13.)).text_color(ph.label3).tip(only.clone()).child(text(17., FontWeight::NORMAL, t(label)).el(window))
        };
        body = body.child(
            group(cx)
                .child(plain("ph-send", "phone.card.sendMessage", true))
                .child(plain("ph-share", "phone.card.shareContact", false))
                .child(plain("ph-fav", "phone.card.addToFavorites", false)),
        );

        let back = tf("phone.card.backTo", &[("name", &self.back)]);
        div()
            .relative()
            .size_full()
            .bg(ph.grouped)
            .child(
                div()
                    .id("ph-card-scroll")
                    .absolute()
                    .inset_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .bg(ph.grouped)
                    .child(div().h(px(58.)))
                    .child(body),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .pt(px(6.))
                    .px(px(16.))
                    .pb(px(8.))
                    .flex()
                    .justify_between()
                    .block_mouse_except_scroll()
                    .bg(linear_gradient(180., linear_color_stop(ph.grouped, 0.55), linear_color_stop(ph.grouped.opacity(0.), 1.)))
                    .child(
                        glass_circle("ph-card-back", Icon::F7("chevron_left"), 22., false, window, cx)
                            .tip(back)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CardEvent::Back))),
                    )
                    .child(widgets::edit_pill("ph-card-edit", window, cx)),
            )
    }
}
