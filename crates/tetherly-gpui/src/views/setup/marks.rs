//! The checklist's pieces (step rows, their marks, the live text): setup, the install step and main's Pair Bluetooth dialog use them.

use std::collections::HashMap;

use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::api::StepId;
use tetherly_core::pairflow::{StepState, StepView};

use super::spin::SpinView;
use super::{Frac, LH12, pair_btn_at, para, text_w, tline};
use crate::i18n::{t, tf};
use crate::theme;
use crate::ui::css;

/// The state column's text; a step that waits on this PC (the UAC prompt, Bluetooth off) says so.
pub fn state_text(s: &StepView) -> SharedString {
    if s.state == StepState::Needs && s.detail.as_deref().is_some_and(|d| d.contains("this PC")) {
        return t("setup.stepState.needsYou");
    }
    // skipping file access shares no drives; there is nothing to turn on later
    if s.state == StepState::Skipped && s.id == StepId::FileAccess {
        return t("setup.stepState.skippedFiles");
    }
    state_name(s.state)
}

pub(crate) fn state_name(s: StepState) -> SharedString {
    match s {
        StepState::Waiting => t("setup.stepState.waiting"),
        StepState::Running => t("setup.stepState.running"),
        StepState::Done => t("setup.stepState.done"),
        StepState::Needs => t("setup.stepState.needs"),
        StepState::Skipped => t("setup.stepState.skipped"),
    }
}

/// What a screen reader would hear: the step that waits on the user, else the one running.
pub fn live_text(steps: &[StepView]) -> SharedString {
    let now = steps.iter().find(|s| s.state == StepState::Needs).or_else(|| steps.iter().find(|s| s.state == StepState::Running));
    match now {
        Some(s) => tf("setup.liveText", &[("title", &s.title), ("state", &state_text(s))]),
        None => SharedString::default(),
    }
}

/// The loaders a screen shows, one per running row, kept while the row runs so its 300 ms delay
/// and angle carry over between renders.
#[derive(Default)]
pub(crate) struct Spinners(HashMap<String, Entity<SpinView>>);

impl Spinners {
    pub fn get<V: 'static>(&mut self, key: &str, size: Pixels, cx: &mut Context<V>) -> AnyView {
        self.0.entry(key.to_string()).or_insert_with(|| cx.new(|cx| SpinView::new(size, cx))).clone().into()
    }

    /// Drops the loaders whose rows stopped running.
    pub fn keep(&mut self, running: &[&str]) {
        self.0.retain(|k, _| running.contains(&k.as_str()));
    }
}

/// `.pair-mark`: done (muted disc, surface check), needs (blue disc, white mark), running (the
/// loader), else a small hollow dot.
#[derive(IntoElement)]
pub struct StepMark {
    state: StepState,
    size: Pixels,
    spin: Option<AnyView>,
}

impl StepMark {
    pub fn new(state: StepState) -> Self {
        StepMark { state, size: px(20.), spin: None }
    }

    /// 14 for silent sub steps.
    pub fn size(mut self, s: Pixels) -> Self {
        self.size = s;
        self
    }

    /// The loader to show while running (see `Spinners`); none draws a still ring.
    pub fn spin(mut self, v: Option<AnyView>) -> Self {
        self.spin = v;
        self
    }
}

impl RenderOnce for StepMark {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx);
        let size = self.size;
        match self.state {
            StepState::Running => match self.spin {
                Some(v) => div().size(size).flex_shrink_0().child(v).into_any_element(),
                None => div().size(size).flex_shrink_0().rounded_full().border_2().border_color(a.line).into_any_element(),
            },
            StepState::Done | StepState::Needs => {
                let done = self.state == StepState::Done;
                let (disc, ink) = if done { (c.muted, c.surface) } else { (a.tether_fill, a.on_fill) };
                canvas(
                    |_, _, _| (),
                    move |b, _, window, _| {
                        // drawn in a 20 unit box
                        let k = b.size.width / 20.;
                        let p = |x: f32, y: f32| point(b.origin.x + k * x, b.origin.y + k * y);
                        let mut circle = PathBuilder::fill();
                        circle.move_to(p(19., 10.));
                        circle.arc_to(point(k * 9., k * 9.), px(0.), false, true, p(1., 10.));
                        circle.arc_to(point(k * 9., k * 9.), px(0.), false, true, p(19., 10.));
                        circle.close();
                        if let Ok(path) = circle.build() {
                            window.paint_path(path, disc);
                        }
                        let style = PathStyle::Stroke(StrokeOptions { line_width: (k * 2.).as_f32(), line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() });
                        let mut mark = PathBuilder::stroke(k * 2.).with_style(style);
                        if done {
                            mark.move_to(p(6., 10.4));
                            mark.line_to(p(8.6, 13.));
                            mark.line_to(p(14., 7.6));
                        } else {
                            mark.move_to(p(10., 5.5));
                            mark.line_to(p(10., 11.));
                            mark.move_to(p(10., 14.));
                            mark.line_to(p(10., 14.5));
                        }
                        if let Ok(path) = mark.build() {
                            window.paint_path(path, ink);
                        }
                    },
                )
                .size(size)
                .flex_shrink_0()
                .into_any_element()
            }
            // `.pair-dot::after`: 8 px with a 1.5 px strong line
            _ => div()
                .size(size)
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(px(8.)).rounded_full().border(px(1.5)).border_color(c.line_strong))
                .into_any_element(),
        }
    }
}

/// One checklist row (`.pair-step`): its mark, title, detail and state, or "Continue without it"
/// for a grant the iPhone keeps off (the detail says where to turn it on).
#[derive(IntoElement)]
pub struct StepRow {
    step: StepView,
    first: bool,
    spin: Option<AnyView>,
    list_w: Option<f32>,
    frac: Frac,
}

impl StepRow {
    /// `first`: no line above it (`.pair-step + .pair-step`).
    pub fn new(step: StepView, first: bool) -> Self {
        StepRow { step, first, spin: None, list_w: None, frac: Frac::default() }
    }

    pub fn spin(mut self, v: Option<AnyView>) -> Self {
        self.spin = v;
        self
    }

    /// The list's outer width, so the detail breaks where Chromium breaks it.
    pub fn list_width(mut self, w: Option<f32>) -> Self {
        self.list_w = w;
        self
    }

    /// Where the list's left edge really is (see [`Frac`]).
    pub fn frac(mut self, f: Frac) -> Self {
        self.frac = f;
        self
    }
}

impl RenderOnce for StepRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let s = self.step;
        let sub = s.sub;
        let needs = s.state == StepState::Needs;
        let quiet = matches!(s.state, StepState::Skipped | StepState::Waiting);
        let skip = s.action.as_deref() == Some("grant_off") && s.state != StepState::Done;
        let state = state_text(&s);
        let id = s.id;
        let key = SharedString::from(format!("step-{:?}", s.id));
        let state_weight = if needs { FontWeight::BOLD } else { FontWeight::NORMAL };

        // the text column: the list less its border, the row's padding, the mark, gaps and the right side
        let right_w = if skip {
            text_w(window, 13., FontWeight::NORMAL, &t("setup.continueWithout")) + 34.
        } else {
            text_w(window, 12., state_weight, &state)
        };
        let (pad_l, mark) = if sub { (48., 14.) } else { (16., 20.) };
        let text_wd = self.list_w.map(|w| (w - 2. - pad_l - 16. - mark - 24. - right_w).max(0.));

        let f = self.frac;
        let tsize = if sub { 12. } else { 13. };
        let tweight = if needs && !sub { FontWeight::BOLD } else { FontWeight::NORMAL };
        let title = div().when(quiet || sub, |d| d.text_color(c.muted)).child(para(window, tsize, tweight, s.title.clone(), text_wd, f));
        let text = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(title)
            .when_some(s.detail.clone().filter(|d| !d.is_empty()), |d, detail| d.child(div().text_color(c.muted).child(para(window, 12., FontWeight::NORMAL, detail, text_wd, f))));
        // the right side ends 17 in from the list's right edge, the screen's
        let right_at = self.list_w.map(|_| f.end(17. + right_w));
        let right = if skip {
            // the positive action (Settings) is on the iPhone: the detail says where
            pair_btn_at(ElementId::Name(key.clone()), t("setup.continueWithout"), false, false, right_at, window, cx)
                .on_click(move |_, _, _| {
                    crate::core::send(move |_| tetherly_core::pairflow::pair_skip(id));
                })
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .text_color(if needs { a.tether_ink } else { c.muted })
                .child(match right_at {
                    Some(at) => tline(window, 12., state_weight, state, at),
                    None => css::line_exact(window, 12., LH12, state_weight, state),
                })
                .into_any_element()
        };

        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .when(sub, |d| d.pt(px(4.)).pb(px(4.)).pl(px(48.)).pr(px(16.)))
            .when(!sub, |d| d.px(px(16.)).py(px(12.)).min_h(px(48.)))
            .when(!self.first && !sub, |d| d.border_t_1().border_color(c.line))
            .child(StepMark::new(s.state).size(px(mark)).spin(self.spin))
            .child(text)
            .child(right)
    }
}
