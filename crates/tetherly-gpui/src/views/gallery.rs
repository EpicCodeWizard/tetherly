//! Every shared control on one page, in the window's own scope colours: how the foundation is
//! checked by eye and by screenshot. The main window shows it until the main view is ported.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::*;

pub struct Gallery {
    on: bool,
    modal: bool,
    alert: bool,
    modal_focus: FocusHandle,
    slider: Entity<SliderState>,
    select: Entity<SelectState>,
    field: Entity<TextFieldState>,
    wide: Entity<TextFieldState>,
    search: Entity<SearchFieldState>,
    last: SharedString,
    _subs: Vec<Subscription>,
}

impl Gallery {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let slider = cx.new(|cx| SliderState::new(0., 100., 1., 40., |v| format!("{v:.0}").into(), cx));
        let select = cx.new(|cx| {
            SelectState::new(
                vec![
                    Choice::new("wired", t("statusbar.links.wired")),
                    Choice::new("bluetooth", t("statusbar.links.bluetooth")),
                    Choice::new("wifi", t("statusbar.links.wifi")).warn(),
                ],
                "wired",
                cx,
            )
        });
        let field = cx.new(|cx| TextFieldState::numeric("60", 1., 120., 1., window, cx));
        let wide = cx.new(|cx| TextFieldState::new("", window, cx).wide());
        let search = cx.new(|cx| SearchFieldState::new(t("phone.contacts.search"), t("phone.contacts.searchAria"), window, cx));
        let subs = vec![
            cx.subscribe(&slider, |this: &mut Self, _, e: &SliderEvent, cx| {
                if let SliderEvent::Commit(v) = e {
                    this.last = format!("{v}").into();
                    cx.notify();
                }
            }),
            cx.subscribe(&select, |this: &mut Self, _, SelectEvent::Change(v), cx| {
                this.last = v.clone();
                cx.notify();
            }),
            cx.subscribe(&field, |this: &mut Self, _, e: &TextFieldEvent, cx| {
                if let TextFieldEvent::Commit(v) = e {
                    this.last = v.clone();
                    cx.notify();
                }
            }),
        ];
        // screenshots of the overlays without a pointer: TETHERLY_GPUI_GALLERY=modal|alert|select
        let open = std::env::var("TETHERLY_GPUI_GALLERY").unwrap_or_default();
        if open == "select" {
            select.update(cx, |s, cx| s.open_menu(window, cx));
        }
        Gallery {
            on: true,
            modal: open == "modal",
            alert: open == "alert",
            modal_focus: cx.focus_handle(),
            slider,
            select,
            field,
            wide,
            search,
            last: SharedString::default(),
            _subs: subs,
        }
    }
}

fn row(label: impl Into<SharedString>, c: &theme::ScopeColors, control: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(16.))
        .px(px(14.))
        .py(px(12.))
        .rounded(metrics::R_MD)
        .bg(c.surface)
        .border_1()
        .border_color(c.line)
        .child(div().flex_1().min_w_0().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child(label.into()))
        .child(control)
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = theme::colors(window, cx).clone();
        let a = theme::theme(cx).app.clone();
        let on = self.on;
        div()
            .id("gallery")
            .size_full()
            .overflow_y_scroll()
            .px(px(20.))
            .pt(px(4.))
            .pb(px(24.))
            .child(
                div()
                    .mt(px(20.))
                    .mb(px(14.))
                    .pb(px(8.))
                    .border_b_1()
                    .border_color(c.line)
                    .text_size(px(17.))
                    .child(t("main.sections.available")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(Button::new("b1", t("common.cancel")).look(Look::Modal))
                    .child(Button::new("b2", t("common.continue")).look(Look::ModalPrimary).on_click(cx.listener(|this, _, window, cx| {
                        this.modal = true;
                        window.focus(&this.modal_focus, cx);
                        cx.notify();
                    })))
                    .child(Button::new("b3", t("main.repairDialog.confirm")).look(Look::ModalDanger))
                    .child(Button::new("b4", t("statusbar.settings")).look(Look::Chip).icon(Icon::Gear))
                    .child(Button::new("b5", t("common.dismiss")).look(Look::Row))
                    .child(Button::new("b6", t("common.continue")).look(Look::RowPrimary))
                    .child(Button::new("b7", t("main.phoneLink.turnOff")).look(Look::Warn))
                    .child(Button::new("b8", t("common.dismiss")).look(Look::WarnQuiet))
                    .child(Button::new("b9", t("common.continue")).look(Look::Ios).on_click(cx.listener(|this, _, window, cx| {
                        this.alert = true;
                        window.focus(&this.modal_focus, cx);
                        cx.notify();
                    })))
                    .child(Button::new("b10", t("common.continue")).look(Look::IosPrimary))
                    .child(Button::new("b11", t("statusbar.useAppleDriver")).look(Look::Link).text_color(c.muted).underline())
                    .child(Button::new("b12", t("common.cancel")).look(Look::Modal).disabled(true)),
            )
            .child(
                div()
                    .mt(px(16.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(16.))
                    .py(px(12.))
                    .rounded(metrics::R_MD)
                    .bg(a.warn_bg)
                    .border_1()
                    .border_color(a.warn_line)
                    .child(div().flex_1().child(t("main.phoneLink.text")))
                    .child(Button::new("w1", t("main.phoneLink.turnOff")).look(Look::Warn)),
            )
            .child(
                div()
                    .mt(px(16.))
                    .max_w(px(760.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(row(
                        t("statusbar.startAtSignIn"),
                        &c,
                        Switch::new("sw", on).on_change(cx.listener(|this, v: &bool, _, cx| {
                            this.on = *v;
                            cx.notify();
                        })),
                    ))
                    .child(row(t("common.off"), &c, Switch::new("sw2", false).disabled(true)))
                    .child(row(t("camera.title"), &c, div().w(px(280.)).child(self.slider.clone())))
                    .child(row(t("statusbar.links.label"), &c, self.select.clone()))
                    .child(row(t("mic.title"), &c, self.field.clone()))
                    .child(row(t("statusbar.pairNew"), &c, self.wide.clone()))
                    .child(row(t("phone.contacts.search"), &c, div().w(px(280.)).flex().child(self.search.clone())))
                    .child(row(
                        tf("statusbar.links.tip", &[("link", &t("statusbar.links.wired")), ("state", &t("statusbar.links.inUse"))]),
                        &c,
                        div()
                            .id("tip-anchor")
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .h(px(36.))
                            .pl(px(10.))
                            .pr(px(12.))
                            .rounded(metrics::R_MD)
                            .bg(a.tether_fill)
                            .text_color(a.on_fill)
                            .shadow(vec![theme::inset(0., 0., 0., 2., a.chip_ring)])
                            .tip(tf("statusbar.links.tip", &[("link", &t("statusbar.links.wired")), ("state", &t("statusbar.links.inUse"))]))
                            .child(Icon::Cable.el(px(18.), a.on_fill))
                            .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).child(t("statusbar.links.wired"))),
                    ))
                    .child(div().text_size(px(12.)).text_color(c.muted).child(self.last.clone())),
            )
            .when(self.modal, |d| {
                d.child(
                    Modal::new("demo-modal", &self.modal_focus)
                        .title(t("main.repairDialog.title"))
                        .body(t("main.btDialog.intro"))
                        .action(Button::new("m-cancel", t("common.cancel")).on_click(cx.listener(|this, _, _, cx| {
                            this.modal = false;
                            cx.notify();
                        })))
                        .action(Button::new("m-go", t("main.repairDialog.confirm")).look(Look::ModalDanger))
                        .on_close(cx.listener(|this, _, _, cx| {
                            this.modal = false;
                            cx.notify();
                        })),
                )
            })
            .when(self.alert, |d| {
                d.child(
                    Modal::new("demo-alert", &self.modal_focus)
                        .look(ModalLook::Alert)
                        .title(t("main.speakerAirplay.title"))
                        .body(t("main.speakerAirplay.body"))
                        .action(Button::new("a-cancel", t("common.cancel")).look(Look::Alert).full_width().on_click(cx.listener(|this, _, _, cx| {
                            this.alert = false;
                            cx.notify();
                        })))
                        .action(Button::new("a-ok", t("main.speakerAirplay.ok")).look(Look::AlertDestructive).full_width())
                        .on_close(cx.listener(|this, _, _, cx| {
                            this.alert = false;
                            cx.notify();
                        })),
                )
            })
    }
}
