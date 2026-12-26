//! Text buttons. Each [`Look`] is one button style, with its exact height,
//! padding, radius, type, colours and hover, disabled and focus states. Enter and Space press a
//! focused button (gpui-fast synthesizes the click).
//!
//! ```ignore
//! Button::new("ok", t("common.continue")).look(Look::ModalPrimary).on_click(|_, w, cx| ...)
//! Button::new("gear", t("statusbar.settings")).look(Look::Chip).icon(Icon::Gear)
//! ```

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::icon::Icon;
use crate::theme::{self, metrics, ring};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// `.modal-btn`: 32 high, 16 side padding, 6 radius, a strong border on the surface.
    Modal,
    /// `.modal-btn-primary`: the logo's fill blue, white 600.
    ModalPrimary,
    /// `.modal-btn-danger`: red, white 600.
    ModalDanger,
    /// `.srow-btn`: 28 high, 12 padding, 12 px 600, transparent with a strong border.
    Row,
    /// `.srow-btn-primary`.
    RowPrimary,
    /// `.settings-modal .srow-btn`: the Settings dialog's 32 high rows' buttons, 13 px.
    RowLarge,
    /// `.pair-btn`: setup's footer buttons, 32 high.
    Pair,
    /// `.pair-btn-primary`: 650 weight.
    PairPrimary,
    /// `.pair-new`: the status bar's small outlined buttons (Settings, Retry admin), 26 high.
    Chip,
    /// `.update-btn`: the status bar's update offer, ink-blue fill.
    ChipFilled,
    /// `.warn-btn`: the caution banner's button, orange fill.
    Warn,
    /// `.warn-btn-quiet`: Dismiss on a caution banner.
    WarnQuiet,
    /// `.av-btn`: iOS 26 capsule, gray with blue text, 34 high.
    Ios,
    /// `.av-btn-primary`: filled blue capsule.
    IosPrimary,
    /// `.av-alert-btn` / `.ph-alert-buttons button`: alert capsules, 48 high.
    Alert,
    /// The alert's destructive choice (red text).
    AlertDestructive,
    /// `.ph-alert-buttons button.strong`: the alert's default choice, blue fill.
    AlertStrong,
    /// `.ph-btn-primary`: Photos' sheet button, 36 high blue capsule.
    SheetPrimary,
    /// `.driver-link`, `.hn-copy`, `.inst-link`: text only.
    Link,
}

struct Spec {
    h: Pixels,
    pad: Pixels,
    radius: Pixels,
    size: Pixels,
    weight: FontWeight,
    bg: Hsla,
    hover_bg: Hsla,
    fg: Hsla,
    border: Option<Hsla>,
    disabled_opacity: f32,
    underline: bool,
}

fn spec(look: Look, window: &Window, cx: &App) -> Spec {
    let t = theme::theme(cx);
    let c = theme::colors(window, cx);
    let (a, i) = (&t.app, &t.ios);
    let none = theme::transparent();
    let w600 = FontWeight::SEMIBOLD;
    // 650 has no face: css matching takes the bold
    let w650 = FontWeight::BOLD;
    match look {
        Look::Modal => Spec { h: px(32.), pad: px(16.), radius: metrics::R_SM, size: c.font_size, weight: FontWeight::NORMAL, bg: c.surface, hover_bg: c.hover, fg: c.fg, border: Some(c.line_strong), disabled_opacity: 0.6, underline: false },
        Look::ModalPrimary => Spec { bg: c.accent, hover_bg: c.accent_hover, fg: theme::hex(0xffffff), border: Some(c.accent), weight: w600, ..spec(Look::Modal, window, cx) },
        Look::ModalDanger => Spec { bg: c.danger, hover_bg: c.danger_hover, fg: theme::hex(0xffffff), border: Some(c.danger), weight: w600, ..spec(Look::Modal, window, cx) },
        Look::Row => Spec { h: px(28.), pad: px(12.), radius: metrics::R_SM, size: px(12.), weight: w600, bg: none, hover_bg: c.hover, fg: c.fg, border: Some(c.line_strong), disabled_opacity: 0.6, underline: false },
        Look::RowPrimary => Spec { bg: c.accent, hover_bg: c.accent_hover, fg: theme::hex(0xffffff), border: Some(c.accent), ..spec(Look::Row, window, cx) },
        Look::RowLarge => Spec { h: px(32.), pad: px(16.), size: px(13.), ..spec(Look::Row, window, cx) },
        Look::Pair => Spec { h: px(32.), pad: px(16.), radius: metrics::R_SM, size: c.font_size, weight: FontWeight::NORMAL, bg: c.surface, hover_bg: c.hover, fg: c.fg, border: Some(c.line_strong), disabled_opacity: 0.55, underline: false },
        Look::PairPrimary => Spec { bg: a.tether_fill, hover_bg: a.tether_fill_hover, fg: a.on_fill, border: Some(a.tether_fill), weight: w650, ..spec(Look::Pair, window, cx) },
        Look::Chip => Spec { h: px(26.), pad: px(10.), radius: metrics::R_SM, size: px(12.), weight: w600, bg: none, hover_bg: c.hover, fg: a.tether_ink, border: Some(c.line_strong), disabled_opacity: 0.6, underline: false },
        Look::ChipFilled => Spec { bg: a.tether_ink, hover_bg: a.tether_ink.opacity(0.9), fg: c.surface, border: Some(a.tether_ink), disabled_opacity: 0.7, ..spec(Look::Chip, window, cx) },
        Look::Warn => Spec { h: px(28.), pad: px(12.), radius: metrics::R_SM, size: px(12.), weight: w650, bg: a.caution, hover_bg: a.caution_hover, fg: a.caution_on, border: None, disabled_opacity: 0.6, underline: false },
        Look::WarnQuiet => Spec { bg: none, hover_bg: c.hover, fg: c.fg, border: Some(c.line_strong), weight: w600, ..spec(Look::Warn, window, cx) },
        Look::Ios => Spec { h: px(34.), pad: px(14.), radius: px(17.), size: px(15.), weight: w600, bg: i.fill3, hover_bg: i.fill2, fg: i.blue, border: None, disabled_opacity: 0.4, underline: false },
        Look::IosPrimary => Spec { bg: i.blue, hover_bg: theme::mix(i.blue, 0.92, theme::hex(0xffffff)), fg: theme::hex(0xffffff), ..spec(Look::Ios, window, cx) },
        Look::Alert => Spec { h: px(48.), pad: px(16.), radius: px(24.), size: px(17.), weight: w600, bg: i.fill2, hover_bg: i.fill, fg: i.label, border: None, disabled_opacity: 0.35, underline: false },
        Look::AlertDestructive => Spec { fg: i.red, ..spec(Look::Alert, window, cx) },
        Look::AlertStrong => Spec { bg: t.photos.blue, hover_bg: theme::mix(t.photos.blue, 0.92, theme::hex(0xffffff)), fg: theme::hex(0xffffff), ..spec(Look::Alert, window, cx) },
        Look::SheetPrimary => Spec { h: px(36.), pad: px(18.), radius: px(18.), size: px(17.), weight: w600, bg: t.photos.blue, hover_bg: t.photos.blue, fg: theme::hex(0xffffff), border: None, disabled_opacity: 0.35, underline: false },
        Look::Link => Spec { h: px(20.), pad: px(0.), radius: px(4.), size: px(12.), weight: w600, bg: none, hover_bg: none, fg: a.tether_ink, border: None, disabled_opacity: 0.6, underline: false },
    }
}

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    look: Look,
    icon: Option<Icon>,
    disabled: bool,
    full_width: bool,
    fg: Option<Hsla>,
    underline: bool,
    tooltip: Option<SharedString>,
    on_click: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Button {
            id: id.into(),
            label: label.into(),
            look: Look::Modal,
            icon: None,
            disabled: false,
            full_width: false,
            fg: None,
            underline: false,
            tooltip: None,
            on_click: None,
        }
    }

    pub fn look(mut self, look: Look) -> Self {
        self.look = look;
        self
    }

    /// A glyph before the label (`.settings-btn`: 14 px, 6 gap).
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn disabled(mut self, d: bool) -> Self {
        self.disabled = d;
        self
    }

    /// Fills its row (`.hn-done`).
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }

    /// Text colour override (`.driver-link` is muted until hover).
    pub fn text_color(mut self, c: Hsla) -> Self {
        self.fg = Some(c);
        self
    }

    /// Underlined text (`.driver-link`, `.inst-link`).
    pub fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(f));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let s = spec(self.look, window, cx);
        let c = theme::colors(window, cx);
        let fg = self.fg.unwrap_or(s.fg);
        let ring = ring(c.bg, c.focus);
        let disabled = self.disabled;
        let underline = self.underline || s.underline;
        // the main window's buttons inherit body's 1.45 line, laid out as chromium does
        let css_line = matches!(
            self.look,
            Look::Modal | Look::ModalPrimary | Look::ModalDanger | Look::Row | Look::RowPrimary | Look::RowLarge | Look::Chip | Look::ChipFilled | Look::Warn | Look::WarnQuiet | Look::Link
        );
        // a quick crossfade to the hover colour, in place of CSS's instant :hover
        let (hov, on_hover) = super::motion::hover(window, cx, self.id.clone(), super::motion::dur::hover());
        let bg = if disabled { s.bg } else { super::motion::lerp_color(s.bg, s.hover_bg, hov) };
        let mut el = div()
            .id(self.id)
            .h(s.h)
            .px(s.pad)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .rounded(s.radius)
            .bg(bg)
            .text_color(fg)
            .text_size(s.size)
            .font_weight(s.weight)
            .whitespace_nowrap()
            .when_some(s.border, |d, b| d.border_1().border_color(b))
            .when(self.full_width, |d| d.w_full())
            .when_some(self.icon, |d, i| d.child(i.el(px(14.), fg)))
            .child(if css_line {
                super::css::line_exact(window, f32::from(s.size), f32::from(s.size) * 1.45, s.weight, self.label).when(underline, |d| d.underline())
            } else {
                div().when(underline, |d| d.underline()).child(self.label)
            });
        if disabled {
            el = el.opacity(s.disabled_opacity);
        } else {
            el = el
                .tab_index(0)
                .cursor_pointer()
                .on_hover(on_hover)
                .focus_visible(move |st| st.shadow(ring));
            if let Some(f) = self.on_click {
                el = el.on_click(move |e, w, cx| f(e, w, cx));
            }
        }
        if let Some(tip) = self.tooltip {
            el = super::tooltip::Tip::tip(el, tip);
        }
        el
    }
}
