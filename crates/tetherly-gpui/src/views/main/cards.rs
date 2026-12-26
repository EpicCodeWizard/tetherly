//! The feature cards: what each card is,
//! whether it can run, its state line and tooltip, and how it draws. The derivation is pure so a
//! change in the store renders the cards only when what they show changed.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::ui::css;
use super::types::{AdminState, Grants};
use crate::core::store::Store;
use crate::core::types::{Cards, Feature, Gate};
use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::{motion, Icon, Tip};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKey {
    Notifications,
    Media,
    Clipboard,
    Files,
    Camera,
    Microphone,
    Speaker,
}

impl CardKey {
    pub fn id(self) -> &'static str {
        match self {
            CardKey::Notifications => "notifications",
            CardKey::Media => "media",
            CardKey::Clipboard => "clipboard",
            CardKey::Files => "files",
            CardKey::Camera => "camera",
            CardKey::Microphone => "microphone",
            CardKey::Speaker => "speaker",
        }
    }

    pub fn of(self, c: &Cards) -> bool {
        match self {
            CardKey::Notifications => c.notifications,
            CardKey::Media => c.media,
            CardKey::Clipboard => c.clipboard,
            CardKey::Files => c.files,
            CardKey::Camera => c.camera,
            CardKey::Microphone => c.microphone,
            CardKey::Speaker => c.speaker,
        }
    }
}

pub struct CardDef {
    pub id: &'static str,
    pub title: &'static str,
    pub icon: Icon,
    /// feature ids whose gates decide the card; any one usable is enough
    pub features: &'static [&'static str],
    /// rows that run for the card; any of them live is "on"
    pub rows: &'static [&'static str],
    pub window: Option<&'static str>,
    pub card: Option<CardKey>,
    pub settings: Option<&'static str>,
    pub needs: Option<&'static str>,
    pub limited_state: Option<&'static str>,
}

const fn def(id: &'static str, title: &'static str, icon: Icon, features: &'static [&'static str], rows: &'static [&'static str]) -> CardDef {
    CardDef { id, title, icon, features, rows, window: None, card: None, settings: None, needs: None, limited_state: None }
}

pub static CARDS: [CardDef; 10] = [
    // mirrors over the cable or Wi-Fi; remote control only with Bluetooth
    CardDef { window: Some("mirror"), needs: Some("main.cards.screenNeeds"), limited_state: Some("main.cards.screenLimited"), ..def("screen", "main.cards.screen", Icon::Screen, &["screen-mirror", "airplay", "remote-control"], &[]) },
    CardDef { card: Some(CardKey::Notifications), ..def("notifications", "main.cards.notifications", Icon::Bell, &["notifications"], &["notifications-media", "notifications"]) },
    CardDef { card: Some(CardKey::Media), ..def("media", "main.cards.media", Icon::Music, &["notifications"], &["notifications-media", "media-controls"]) },
    // without Bluetooth the window is contacts only
    CardDef { window: Some("phone"), limited_state: Some("main.cards.phoneLimited"), ..def("phone", "main.cards.phone", Icon::Phone, &["phone-calls"], &[]) },
    CardDef { card: Some(CardKey::Clipboard), ..def("clipboard", "main.cards.clipboard", Icon::Clipboard, &["clipboard"], &["clipboard"]) },
    CardDef { card: Some(CardKey::Files), ..def("files", "main.cards.files", Icon::Folder, &["files-windows"], &["files"]) },
    CardDef { window: Some("photos"), ..def("photos", "main.cards.photos", Icon::Photos, &["photos"], &[]) },
    CardDef { card: Some(CardKey::Camera), settings: Some("camera-settings"), ..def("camera", "main.cards.camera", Icon::Camera, &["camera"], &["camera"]) },
    CardDef { card: Some(CardKey::Microphone), settings: Some("mic-settings"), ..def("microphone", "main.cards.microphone", Icon::Mic, &["microphone"], &["microphone"]) },
    // the PC as the phone's speaker: Bluetooth first, then AirPlay audio, then the cable; never on a call
    CardDef { card: Some(CardKey::Speaker), ..def("speaker", "main.cards.speaker", Icon::Speaker, &["bluetooth-speaker", "airplay", "screen-mirror"], &["bluetooth-speaker", "airplay-audio", "screen-audio"]) },
];

/// A card that is only an on/off switch (no window, no settings window) explains itself the
/// first times it is turned on.
pub fn shows_help(d: &CardDef) -> bool {
    d.card.is_some() && d.window.is_none() && d.settings.is_none()
}

/// The help popup's title and body for a card that [`shows_help`].
pub fn help_text(id: &str) -> Option<(SharedString, SharedString)> {
    Some(match id {
        "notifications" => (t("cardHelp.notifications.title"), t("cardHelp.notifications.body")),
        "media" => (t("cardHelp.media.title"), t("cardHelp.media.body")),
        "clipboard" => (t("cardHelp.clipboard.title"), t("cardHelp.clipboard.body")),
        "files" => (t("cardHelp.files.title"), t("cardHelp.files.body")),
        "speaker" => (t("cardHelp.speaker.title"), t("cardHelp.speaker.body")),
        _ => return None,
    })
}

/// the speaker's routes the Screen window also needs (Bluetooth does not)
const SPEAKER_LINK_ROWS: [&str; 2] = ["airplay-audio", "screen-audio"];

/// The admin item ids whose cards wait for admin (`adminHeld`).
fn admin_held(admin: Option<&AdminState>, feature: &str) -> Option<SharedString> {
    admin.filter(|a| a.blocked.iter().any(|b| b == feature)).map(|_| t("admin.cardHeld"))
}

/// `heldText`.
fn held_text(g: Option<&Gate>, unavailable: Option<&str>, needs: Option<&'static str>) -> Option<SharedString> {
    if let Some(u) = unavailable.filter(|u| !u.is_empty()) {
        return Some(SharedString::from(u.to_string()));
    }
    let g = g?;
    if g.ready {
        return None;
    }
    if let Some(n) = needs
        && g.link != "native"
        && g.link != "ready"
    {
        return Some(t(n));
    }
    Some(match g.link.as_str() {
        "needs_cable" => t("main.held.needsCable"),
        "needs_bluetooth" => t("main.held.needsBluetooth"),
        "needs_wifi" => t("main.held.needsWifi"),
        "bandwidth" => t("main.held.bandwidth"),
        "no_transport" => t("main.held.noTransport"),
        _ => g.held.clone().map(SharedString::from).unwrap_or_else(|| t("main.held.notNow")),
    })
}

/// One card as it shows now (`CardView`).
#[derive(Clone, Debug, PartialEq)]
pub struct CardView {
    pub index: usize,
    pub available: bool,
    pub held: SharedString,
    /// available but cut down, and why ("" for the whole card)
    pub limited: SharedString,
    pub on: bool,
    pub busy: bool,
}

impl CardView {
    pub fn def(&self) -> &'static CardDef {
        &CARDS[self.index]
    }
}

/// The `views` memo: every card, available or not. Empty before the features load.
pub fn derive(s: &Store, admin: Option<&AdminState>, grants: Option<&Grants>) -> Vec<CardView> {
    if s.features.is_empty() {
        return Vec::new();
    }
    let by = |id: &str| s.features.iter().find(|f| f.feature == id);
    // the Screen window and the speaker share AirPlay and the cable: without Bluetooth only one runs
    let bt = s.phone_bt();
    let screen_holds = s.window_open("mirror") && !bt;
    let speaker_holds = s.cards.as_ref().is_some_and(|c| c.speaker) && SPEAKER_LINK_ROWS.iter().any(|r| s.state(r).live());
    CARDS
        .iter()
        .enumerate()
        .map(|(index, d)| {
            let fs: Vec<&Feature> = d.features.iter().filter_map(|id| by(id)).collect();
            let contacts_off = d.id == "phone" && grants.is_some_and(|g| g.contacts == Some(false));
            // a feature whose setup still needs admin is unavailable until Retry admin sets it up
            let usable: Vec<&Feature> = if contacts_off {
                Vec::new()
            } else {
                fs.iter()
                    .copied()
                    .filter(|f| {
                        f.available
                            && f.unavailable.as_deref().is_none_or(str::is_empty)
                            && f.link.as_ref().is_some_and(|g| g.ready)
                            && !admin.is_some_and(|a| a.blocked.iter().any(|b| *b == f.feature))
                    })
                    .collect()
            };
            let busy_with = if d.id == "speaker" && screen_holds {
                Some(t("main.cards.speakerScreenBusy"))
            } else if d.id == "screen" && speaker_holds {
                Some(t("main.cards.screenSpeakerBusy"))
            } else {
                None
            };
            if let Some(held) = busy_with {
                return CardView { index, available: false, held, limited: SharedString::default(), on: false, busy: false };
            }
            let held = if !usable.is_empty() {
                SharedString::default()
            } else if contacts_off {
                t("main.grants.contacts")
            } else if let Some(first) = fs.first() {
                admin_held(admin, &first.feature)
                    .or_else(|| held_text(first.link.as_ref(), first.unavailable.as_deref(), d.needs))
                    .unwrap_or_else(|| t("main.held.notInBuild"))
            } else {
                t("common.loading")
            };
            // cut down only when no usable gate gives the whole card
            let limited = if !usable.is_empty() && usable.iter().all(|f| f.link.as_ref().is_some_and(|g| g.limited.is_some())) {
                usable[0].link.as_ref().and_then(|g| g.limited.clone()).map(SharedString::from).unwrap_or_default()
            } else {
                SharedString::default()
            };
            let running = d.rows.iter().any(|r| s.state(r).live());
            let on = match (d.window, d.card) {
                (Some(w), _) => s.window_open(w),
                (None, Some(k)) => s.cards.as_ref().is_some_and(|c| k.of(c)),
                _ => false,
            };
            CardView { index, available: !usable.is_empty(), held, limited, on, busy: d.card.is_some() && on && !running }
        })
        .collect()
}

/// `true` once each time the speaker moves to AirPlay (the note's trigger).
pub fn speaker_on_airplay(s: &Store) -> bool {
    s.cards.as_ref().is_some_and(|c| c.speaker) && s.state("airplay-audio").live()
}

/// The grid's columns and card size for a body content width: at most six
/// across, 128 minimum, 12 apart.
pub fn grid(width: f32, gap: f32, min: f32, cap_six: bool) -> (usize, f32) {
    let min = if cap_six { min.max((width - 60.) / 6.) } else { min };
    let n = (((width + gap) / (min + gap)).floor() as usize).max(1);
    let col = ((width - gap * (n as f32 - 1.)) / n as f32).max(0.);
    (n, col)
}

pub type Activate = std::rc::Rc<dyn Fn(usize, &mut Window, &mut App)>;
pub type OpenSettings = std::rc::Rc<dyn Fn(&'static str, &mut Window, &mut App)>;

/// The available tile (`.card`, `.card-on` / `.card-off`): a grid column `w` wide, `ratio` wide to
/// high. The box takes its share of the row and its height from the ratio, both layout relations,
/// so its edges land where the grid's fractional tracks put them.
pub fn tile(v: &CardView, w: f32, ratio: f32, activate: Activate, open_settings: OpenSettings, window: &mut Window, cx: &mut App) -> AnyElement {
    let a = theme::theme(cx).app.clone();
    let a = &a;
    let d = v.def();
    let title = t(d.title);
    // window cards stay gray whatever their state: the window is the state
    let lit = v.on && d.window.is_none();
    let main_id = ElementId::from(("card-main", v.index));
    // on/off crossfades its colours; hover crossfades to the hover fill
    let lit_t = motion::toggle(window, cx, motion::child(&main_id, "lit"), lit, motion::dur::state(), motion::ease::css);
    let (hov, on_hover) = motion::hover(window, cx, main_id.clone(), motion::dur::hover());
    let mix = |off: Hsla, on: Hsla| motion::lerp_color(off, on, lit_t);
    let (base_bg, hover_bg, base_border, fg, sub) = (
        mix(a.tile, a.tether_fill),
        mix(a.tile_hover, a.tether_fill_hover),
        mix(a.tile_line, a.tether_fill),
        mix(a.fg, a.on_fill),
        mix(a.muted, a.on_fill),
    );
    let bg = motion::lerp_color(base_bg, hover_bg, hov);
    let border = motion::lerp_color(base_border, hover_bg, hov);
    let name = title.to_lowercase();
    let action = match d.window {
        Some(_) if v.on => tf("main.card.bringToFront", &[("name", &name)]),
        Some(_) => tf("main.card.open", &[("name", &name)]),
        None if v.on => t("common.on"),
        None => t("common.off"),
    };
    let tip = if v.limited.is_empty() { action } else { tf("main.card.tipLimited", &[("action", &action), ("limited", &v.limited)]) };
    let state = if v.busy {
        t("main.card.starting")
    } else if d.window.is_some() && v.on {
        t("main.card.windowOpen")
    } else if let (false, Some(ls)) = (v.limited.is_empty(), d.limited_state) {
        t(ls)
    } else if d.window.is_some() {
        t("main.card.opensWindow")
    } else if v.on {
        t("common.on")
    } else {
        t("common.off")
    };
    // container query sizes: 16%, 8% and 5% of the card's width, clamped
    let icon_px = (w * 0.16).clamp(28., 44.);
    let title_px = (w * 0.08).clamp(14., 22.);
    let state_px = (w * 0.05).clamp(12., 14.);
    // a state too long for the card wraps to a second line, and the icon gives up the height
    // (the svg's auto height shrinks in the column; its box keeps the width, the drawing centres)
    let lines = css::break_lines(window, state_px, FontWeight::NORMAL, &state, w - 34.).len().max(1) as f32;
    let room = w / ratio - 34. - 8. - (title_px * 1.2 + 1. + lines * state_px * 1.45);
    let icon_h = icon_px.min(room.max(0.));
    // a new state line fades in
    let state_fade = motion::appear(window, cx, ElementId::NamedChild(std::sync::Arc::new(main_id.clone()), state.clone()), motion::dur::state());
    let ring = if lit { vec![theme::shadow(0., 0., 0., 2., a.bg), theme::shadow(0., 0., 0., 4., a.tether)] } else { theme::ring(a.bg, a.tether) };
    // no scale transform in GPUI: a press darkens the fill a little instead
    let press = theme::mix(hover_bg, 0.92, theme::hex(0));
    let index = v.index;
    let main = div()
        .id(main_id)
        // over the tile's strut: the strut gives the height, the card fills it
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .p(px(16.))
        .flex()
        .flex_col()
        .items_start()
        .justify_between()
        .gap(px(8.))
        .rounded(metrics::R_LG)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .cursor_pointer()
        .tab_index(0)
        .on_hover(on_hover)
        .active(move |s| s.bg(press).border_color(press))
        .focus_visible(move |s| s.shadow(ring.clone()))
        .on_click(move |_, w, cx| activate(index, w, cx))
        .child(div().w(px(icon_px)).h(px(icon_h)).flex_shrink_0().flex().justify_center().child(d.icon.el(px(icon_h), fg)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .min_w_0()
                .max_w_full()
                // 650 has no face: css matching takes the bold; -0.01em tracking, cut to the card
                .child(css::spaced_line(window, title_px, title_px * 1.2, FontWeight::BOLD, -0.01, title.clone(), Some(w - 34.)))
                .child(css::para(window, state_px, state_px * 1.45, FontWeight::NORMAL, state, w - 34.).text_color(sub).opacity(state_fade)),
        )
        .tip(tip);
    let badge_c = mix(a.muted, a.on_fill);
    let gear_c = badge_c;
    let gear_hover_bg = if lit { a.on_fill_hover } else { a.hover };
    let gear_hover_fg = if lit { a.on_fill } else { a.fg };
    div()
        .relative()
        .flex_1()
        .min_w_0()
        .rounded(metrics::R_LG)
        // the grid track's exact height, by a strut: flex shares alone ignore aspect-ratio
        .child(css::strut(w / ratio))
        .child(main)
        .when(d.window.is_some(), |el| el.child(div().absolute().top(px(12.)).right(px(12.)).child(Icon::Window.el(px(18.), badge_c))))
        .when_some(d.settings, |el, label| {
            let tip = tf("main.card.settings", &[("name", &title)]);
            let ring = theme::ring(a.bg, a.tether);
            let open = open_settings.clone();
            el.child(
                div()
                    .id(("card-gear", index))
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .size(px(28.))
                    .rounded(metrics::R_SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .group("card-gear")
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.bg(gear_hover_bg))
                    .focus_visible(move |s| s.shadow(ring.clone()))
                    // the card under it must not also toggle
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        cx.stop_propagation();
                        open(label, w, cx);
                    })
                    .child(Icon::Gear.el(px(18.), gear_c).group_hover("card-gear", move |s| s.text_color(gear_hover_fg)))
                    .tip(tip),
            )
        })
        .into_any_element()
}

/// The unavailable row (`.card-held`): a share of its row, as tall as the row.
pub fn held_row(v: &CardView, w: f32, window: &Window, cx: &App) -> AnyElement {
    let a = &theme::theme(cx).app;
    let d = v.def();
    let ring = theme::ring(a.bg, a.tether);
    let row = div()
        .id(("card-held", v.index))
        .flex_1()
        .min_w_0()
        .min_h(px(56.))
        .px(px(14.))
        .py(px(12.))
        .flex()
        .items_center()
        .gap(px(12.))
        .rounded(metrics::R_MD)
        .border_1()
        .border_color(a.line)
        .text_color(a.fg)
        .cursor(CursorStyle::OperationNotAllowed)
        // still focusable, so the printed reason is reachable from the keyboard
        .tab_index(0)
        .focus_visible(move |s| s.shadow(ring.clone()))
        .child(d.icon.el(px(22.), a.muted))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .flex_1()
                .child(css::line(13., 13. * 1.3, t(d.title)).font_weight(FontWeight::BOLD).min_w_0().truncate())
                .child(css::para(window, 12., 12. * 1.35, FontWeight::NORMAL, v.held.clone(), w - 2. - 28. - 22. - 12.).text_color(a.muted)),
        )
        .tip(v.held.clone());
    // the padding sits inside: a padded share would start from its padding, not from zero
    div().flex_1().min_w_0().flex().child(row).into_any_element()
}

#[cfg(test)]
mod tests {
    // not a glob: gpui's own `test` attribute would shadow the std one
    use super::{CARDS, grid, help_text, shows_help};

    #[test]
    fn only_switch_cards_get_help() {
        let with: Vec<&str> = CARDS.iter().filter(|d| shows_help(d)).map(|d| d.id).collect();
        assert_eq!(with, ["notifications", "media", "clipboard", "files", "speaker"]);
        for d in &CARDS {
            assert_eq!(help_text(d.id).is_some(), shows_help(d), "{}", d.id);
        }
        // window cards and the cards with a settings window never ask
        for id in ["screen", "phone", "photos", "camera", "microphone"] {
            assert!(!shows_help(CARDS.iter().find(|d| d.id == id).unwrap()), "{id}");
        }
    }

    #[test]
    fn six_columns_at_most_and_128_minimum() {
        assert_eq!(grid(1600., 12., 128., true).0, 6);
        let (n, col) = grid(700., 12., 128., true);
        // as css auto-fill: 5 * 128 + 4 * 12 = 688 fits in 700
        assert_eq!(n, 5);
        assert!((col * 5. + 48. - 700.).abs() < 0.01);
        assert_eq!(grid(100., 12., 128., true).0, 1);
        assert_eq!(grid(560., 8., 260., false).0, 2);
    }
}
