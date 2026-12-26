//! The status bar's pieces: the link chips, their states and the `who` block.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::ui::css;
use crate::core::store::Store;
use crate::core::types::LinkKind;
use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::{motion, Icon, Tip};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    Active,
    Up,
    Connecting,
    App,
    Off,
}

impl Chip {
    fn text(self) -> SharedString {
        match self {
            Chip::Active => t("statusbar.links.inUse"),
            Chip::Up => t("statusbar.links.connected"),
            Chip::Connecting => t("statusbar.links.connecting"),
            Chip::App => t("statusbar.links.appNotOpen"),
            Chip::Off => t("statusbar.links.notConnected"),
        }
    }
}

pub const LINKS: [(LinkKind, &str, Icon); 3] = [
    (LinkKind::Wired, "statusbar.links.wired", Icon::Cable),
    (LinkKind::Bluetooth, "statusbar.links.bluetooth", Icon::Bluetooth),
    (LinkKind::Wifi, "statusbar.links.wifi", Icon::Wifi),
];

/// "Connected" only while the data link is up over that transport; the cable or Bluetooth there
/// with the app not answering is "App not open", one being brought up "Connecting".
pub fn chip_state(s: &Store, kind: LinkKind) -> Chip {
    let status = s.link.as_ref();
    if status.and_then(|l| l.active.as_ref()).is_some_and(|a| a.kind == kind) {
        return Chip::Active;
    }
    if status.is_some_and(|l| l.transports.iter().any(|x| x.transport.as_ref().is_some_and(|t| t.kind == kind))) {
        return Chip::Up;
    }
    if status.is_some_and(|l| l.connecting_on(kind)) {
        return Chip::Connecting;
    }
    if (kind == LinkKind::Bluetooth && s.phone_bt()) || (kind == LinkKind::Wired && s.phone_wired()) {
        return Chip::App;
    }
    Chip::Off
}

/// Who the bar names (`.who`'s four variants).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Connected,
    WiredConnecting,
    WiredAppNotOpen,
    BtOnly,
    None,
}

pub fn who(s: &Store) -> Who {
    if s.link_up() {
        Who::Connected
    } else if s.phone_wired() {
        if s.link.as_ref().is_some_and(|l| l.connecting_on(LinkKind::Wired)) { Who::WiredConnecting } else { Who::WiredAppNotOpen }
    } else if s.phone_bt() {
        Who::BtOnly
    } else {
        Who::None
    }
}

/// The phone's part of the bar; `narrow`: under 640 the labels hide.
pub fn who_el(who: Who, phone: SharedString, narrow: bool, window: &Window, cx: &App) -> AnyElement {
    let a = &theme::theme(cx).app;
    let label = |text: SharedString| css::line_exact(window, 12., 12. * 1.45, FontWeight::NORMAL, text).flex_shrink_0().text_color(a.muted).when(narrow, |d| d.hidden());
    let name = |text: SharedString| css::line_exact(window, 13., 13. * 1.45, FontWeight::SEMIBOLD, text).min_w_0().overflow_hidden().text_ellipsis();
    let ring = theme::ring(a.surface, a.tether);
    let state = |id: &'static str, tip: SharedString| {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .rounded(metrics::R_SM)
            .tab_index(0)
            .focus_visible(move |s| s.shadow(ring.clone()))
            .tip(tip)
    };
    match who {
        Who::Connected => div().flex().items_center().gap(px(6.)).min_w_0().child(label(t("statusbar.connectedTo"))).child(name(phone)).into_any_element(),
        Who::WiredConnecting => state("who-wired", t("statusbar.wiredTip")).child(label(t("statusbar.connectingTo"))).child(name(phone)).into_any_element(),
        Who::WiredAppNotOpen => state("who-wired", t("statusbar.wiredTip")).child(name(phone)).child(label(t("statusbar.appNotOpen"))).into_any_element(),
        Who::BtOnly => state("who-bt", t("statusbar.btOnlyTip")).child(name(phone)).child(label(t("statusbar.btOnly"))).into_any_element(),
        Who::None => css::line(13., 13. * 1.45, t("statusbar.notConnected")).min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().font_weight(FontWeight::MEDIUM).text_color(a.muted).into_any_element(),
    }
}

/// The three link chips; `width` is the window's (860 and 640 are the breakpoints).
pub fn links_el(states: [Chip; 3], width: f32, window: &mut Window, cx: &mut App) -> AnyElement {
    let a = theme::theme(cx).app.clone();
    let a = &a;
    let hide_state = width <= 860.;
    let hide_text = width <= 640.;
    div()
        .flex()
        .flex_shrink_0()
        .gap(px(10.))
        .children(LINKS.iter().zip(states).map(|((kind, label, icon), st)| {
            let label = t(label);
            let text = st.text();
            let tip = tf("statusbar.links.tip", &[("link", &label), ("state", &text)]);
            let (bg, inset, fg, label_w, state_c, state_w) = match st {
                Chip::Active => (a.tether_fill, theme::inset(0., 0., 0., 2., a.chip_ring), a.on_fill, FontWeight::SEMIBOLD, a.on_fill, FontWeight::SEMIBOLD),
                Chip::Up => (a.chip, theme::inset(0., 0., 0., 1., a.chip_line), a.on_fill, FontWeight::SEMIBOLD, a.chip_soft, FontWeight::NORMAL),
                _ => (a.tile, theme::inset(0., 0., 0., 1., a.tile_line), a.muted, FontWeight::MEDIUM, a.muted, FontWeight::NORMAL),
            };
            let focus = vec![inset.clone(), theme::shadow(0., 0., 0., 2., a.surface), theme::shadow(0., 0., 0., 4., a.tether)];
            // a state change crossfades the chip's colours and fades its new state line in
            let id = ElementId::from(SharedString::from(format!("link-{kind:?}")));
            let bg = motion::color(window, cx, motion::child(&id, "bg"), bg, motion::dur::state());
            let fg = motion::color(window, cx, motion::child(&id, "fg"), fg, motion::dur::state());
            let state_c = motion::color(window, cx, motion::child(&id, "state"), state_c, motion::dur::state());
            let text_fade = motion::appear(window, cx, ElementId::NamedChild(std::sync::Arc::new(id.clone()), text.clone()), motion::dur::state());
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .min_w_0()
                .h(px(if hide_state { 32. } else { 36. }))
                .when(hide_text, |d| d.px(px(9.)))
                .when(!hide_text, |d| d.pl(px(10.)).pr(px(12.)))
                .rounded(metrics::R_MD)
                .bg(bg)
                .text_color(fg)
                .whitespace_nowrap()
                .shadow(vec![inset])
                .tab_index(0)
                .focus_visible(move |s| s.shadow(focus.clone()))
                .child(icon.el(px(18.), fg))
                .when(!hide_text, |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(css::line_exact(window, 12.5, 12.5 * 1.2, label_w, label.clone()))
                            .when(!hide_state, |d| d.child(css::line_exact(window, 11., 11. * 1.2, state_w, text.clone()).text_color(state_c).opacity(text_fade))),
                    )
                })
                .tip(tip)
        }))
        .into_any_element()
}
