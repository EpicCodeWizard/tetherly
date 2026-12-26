//! The Wi-Fi link probe side strip: collapsed to a 40 px rail
//! at every launch, opened until the window closes. It keeps its own live probe from
//! `datalink://batch` and reads the link's status from the store; while collapsed it works out
//! only whether there is a probe and whether it runs. Its rows are a virtual list.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::probeflow::{self, BoxLook, Dot, ItemRow, LiveProbe, Model, ProbeBatch, ProbeProgress, ResultBox, Row};
use super::vlabel::vertical_label;
use crate::core::bus::{self, Sub};
use crate::core::store;
use crate::core::types::DataLinkStatus;
use crate::i18n::{t, tf};
use crate::theme::{self, metrics};
use crate::ui::{Icon, Tip};

pub struct ProbePanel {
    collapsed: bool,
    live: LiveProbe,
    status: Option<DataLinkStatus>,
    last: Option<ProbeProgress>,
    /// the details, rebuilt on the next render after a change while open
    model: Rc<Model>,
    dirty: bool,
    list: ListState,
    rail_hover: bool,
    labels: HashMap<u32, (Arc<Image>, Size<Pixels>)>,
    _store: Subscription,
    _bus: Vec<Sub>,
}

impl ProbePanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let s = store::get(cx);
        let store_sub = cx.observe(&s, |this: &mut Self, s, cx| {
            let link = s.read(cx).link.clone();
            if link != this.status {
                this.last = link.as_ref().and_then(|l| l.last_probe.clone()).and_then(|v| serde_json::from_value(v).ok());
                this.status = link;
                this.changed(cx);
            }
        });
        let e = cx.entity();
        let bus = vec![bus::on_entity(&e, "datalink://batch", |this: &mut Self, b: ProbeBatch, cx| {
            let mut any = false;
            for ev in b.events {
                if ev.kind == "probe"
                    && let Some(p) = ev.progress
                {
                    this.live.on_probe(p);
                    any = true;
                }
            }
            if any {
                this.changed(cx);
            }
        })];
        let status = s.read(cx).link.clone();
        let last = status.as_ref().and_then(|l| l.last_probe.clone()).and_then(|v| serde_json::from_value(v).ok());
        ProbePanel {
            collapsed: true,
            live: LiveProbe::default(),
            status,
            last,
            model: Rc::new(Model { hidden: true, ..Default::default() }),
            dirty: true,
            list: ListState::new(0, ListAlignment::Top, px(200.)),
            rail_hover: false,
            labels: HashMap::new(),
            _store: store_sub,
            _bus: bus,
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        cx.notify();
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        self.collapsed = !self.collapsed;
        self.dirty = true;
        cx.notify();
    }

    fn rebuild(&mut self) {
        let m = probeflow::build(&self.live, self.status.as_ref(), self.last.as_ref());
        let old = self.list.item_count();
        let new = m.rows.len();
        if new > old {
            self.list.splice(old..old, new - old);
        } else if new < old {
            self.list.splice(new..old, 0);
        }
        self.list.remeasure();
        self.model = Rc::new(m);
        self.dirty = false;
    }

    fn label(&mut self, color: Hsla, window: &Window) -> (Arc<Image>, Size<Pixels>) {
        let rgba: Rgba = color.into();
        let key = ((rgba.r * 255.) as u32) << 24 | ((rgba.g * 255.) as u32) << 16 | ((rgba.b * 255.) as u32) << 8 | (rgba.a * 255.) as u32;
        self.labels.entry(key).or_insert_with(|| vertical_label(&t("probe.rail"), 12., color, window)).clone()
    }

    fn rail(&mut self, running: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let title = if running { t("probe.titleRunning") } else { t("probe.title") };
        let ink = if self.rail_hover { c.fg } else { c.muted };
        let (img, size) = self.label(ink, window);
        let (surface, focus, hover) = (c.surface, c.focus, c.hover);
        div()
            .h_full()
            .w(px(40.))
            .flex_shrink_0()
            .py(px(12.))
            .flex()
            .flex_col()
            .items_center()
            .border_l_1()
            .border_color(c.line)
            .bg(c.surface)
            .child(
                div()
                    .id("probe-rail")
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .px(px(6.))
                    .py(px(8.))
                    .rounded(metrics::R_SM)
                    .cursor_pointer()
                    .tab_index(0)
                    .when(self.rail_hover, |d| d.bg(hover))
                    .focus_visible(move |s| s.shadow(theme::ring(surface, focus)))
                    .on_hover(cx.listener(|this, h: &bool, _, cx| {
                        if this.rail_hover != *h {
                            this.rail_hover = *h;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
                    .tip(tf("probe.showDetails", &[("title", &title)]))
                    .child(pulse(running, &a, &c))
                    .child(img_el(img, size)),
            )
            .into_any_element()
    }
}

fn img_el(img: Arc<Image>, size: Size<Pixels>) -> Img {
    gpui_kit::img(img).w(size.width).h(size.height).flex_shrink_0()
}

/// `.probe-pulse`
fn pulse(on: bool, a: &theme::AppColors, c: &theme::ScopeColors) -> Div {
    div().size(px(8.)).flex_shrink_0().rounded_full().when(on, |d| d.bg(a.tether_fill)).when(!on, |d| d.bg(c.muted).opacity(0.45))
}

fn dot(d: Dot, a: &theme::AppColors, c: &theme::ScopeColors) -> Div {
    let el = div().size(px(7.)).flex_shrink_0().rounded_full();
    match d {
        Dot::Ok => el.bg(c.green),
        Dot::Bad => el.bg(c.red).opacity(0.8),
        Dot::Run => el.bg(a.tether_fill),
        Dot::Up => el.bg(c.muted).opacity(0.6),
        Dot::Off => el.shadow(vec![theme::inset(0., 0., 0., 1., c.muted)]),
    }
}

fn item(r: &ItemRow, a: &theme::AppColors, c: &theme::ScopeColors) -> Stateful<Div> {
    let hover = c.hover;
    div()
        .id(r.key.clone())
        .w_full()
        .min_h(px(28.))
        .px(px(8.))
        .py(px(4.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(metrics::R_SM)
        .when(r.active, |d| d.bg(a.tile).shadow(vec![theme::inset(0., 0., 0., 1., a.tile_line)]))
        .when(!r.active, |d| d.hover(move |s| s.bg(hover)))
        .child(dot(r.dot, a, c))
        .child(div().flex_1().min_w_0().line_height(px(12. * 1.35)).text_color(c.fg).when(r.active, |d| d.font_weight(FontWeight::SEMIBOLD)).child(r.name.clone()))
        .child(div().flex_shrink_0().whitespace_nowrap().text_color(c.muted).font_features(super::tnum()).child(r.speed.clone()))
        .tip(r.tip.clone())
}

fn result_box(b: &ResultBox, a: &theme::AppColors, c: &theme::ScopeColors) -> Div {
    let (border, bg) = match b.look {
        BoxLook::Ok => (theme::mix(c.green, 0.45, theme::transparent()), a.green_soft),
        BoxLook::Bad => (theme::mix(c.red, 0.35, theme::transparent()), c.bg),
        BoxLook::Saved => (c.line, c.bg),
    };
    div()
        .px(px(12.))
        .py(px(10.))
        .rounded(metrics::R_MD)
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex()
        .flex_col()
        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(c.fg).child(b.head.clone()))
        .when_some(b.link.clone(), |d, (name, speed)| {
            d.child(div().mt(px(4.)).flex().flex_wrap().text_color(c.fg).child(name).when(!speed.is_empty(), |d| d.child(div().text_color(c.muted).child(speed))))
        })
        .children(b.messages.iter().map(|m| div().mt(px(4.)).text_color(c.muted).child(m.clone())))
}

impl Render for ProbePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.collapsed {
            return match probeflow::rail(&self.live, self.status.as_ref(), self.last.as_ref()) {
                Some(running) => self.rail(running, window, cx),
                None => div().into_any_element(),
            };
        }
        if self.dirty {
            self.rebuild();
        }
        let model = self.model.clone();
        if model.hidden {
            return div().into_any_element();
        }
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let width = px(if window.viewport_size().width < px(760.) { 208. } else { 248. });
        let title = if model.running { t("probe.titleRunning") } else { t("probe.title") };
        // `.probe-facts` is auto / 1fr: the label column as wide as its widest label
        let dt_w = [t("probe.over"), t("probe.phaseLabel"), t("probe.methods")]
            .iter()
            .map(|s| {
                let run = TextRun { len: s.len(), font: gpui_kit::font(crate::fonts::TEXT), color: c.muted, background_color: None, underline: None, strikethrough: None };
                window.text_system().shape_line(s.clone(), px(12.), &[run], None).width
            })
            .fold(px(0.), |m, w| m.max(w))
            + px(1.);
        let this = cx.entity().downgrade();
        let (line, surface) = (c.line, c.surface);

        // the head stays above the rows and does not scroll with them
        let head = {
            let this = this.clone();
            let (surface, focus, hover) = (c.surface, c.focus, c.hover);
            let hide = div()
                .id("probe-hide")
                .size(px(26.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(metrics::R_SM)
                .cursor_pointer()
                .tab_index(0)
                .hover(move |s| s.bg(hover))
                .focus_visible(move |s| s.shadow(theme::ring(surface, focus)))
                .on_click(move |_, _, cx| {
                    let _ = this.update(cx, |p, cx| p.toggle(cx));
                })
                .tip(t("probe.hide"))
                .child(svg().path(Icon::F7("chevron_right").path()).size(px(14.)).text_color(c.muted));
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .pb(px(8.))
                .border_b_1()
                .border_color(c.line)
                .child(pulse(model.running, &a, &c))
                .child(div().flex_1().min_w_0().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(c.fg).child(title.clone()))
                .child(hide)
        };

        let list = list(self.list.clone(), move |i, _window, _cx| {
            let Some(row) = model.rows.get(i) else { return div().into_any_element() };
            let prev = if i == 0 { None } else { model.rows.get(i - 1) };
            // the panel's 12 px gap between parts, 2 px between rows of one list
            let top = match (prev, row) {
                (Some(Row::Method(_)), Row::Method(_)) | (Some(Row::Link(_)), Row::Link(_)) => 2.,
                (_, Row::LinksTitle) => 16.,
                (_, Row::Result(_)) => 14.,
                _ => 12.,
            };
            let el = match row {
                Row::Facts(f) => {
                    let dt = |s: SharedString| div().w(dt_w).flex_shrink_0().text_color(c.muted).child(s);
                    let dd = || div().flex_1().min_w_0().flex().flex_wrap().text_color(c.fg).font_weight(FontWeight::MEDIUM);
                    let line = || div().flex().gap(px(12.));
                    let counts = f.counts.iter().enumerate().map(|(n, (text, look))| {
                        let color = match look {
                            Some(true) => c.green,
                            Some(false) => c.red,
                            None => c.muted,
                        };
                        div().font_weight(FontWeight::NORMAL).text_color(color).child(if n == 0 { format!(" {text}") } else { format!(", {text}") })
                    });
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            line().child(dt(t("probe.over"))).child(
                                dd().child(f.over.clone()).when(f.resumed, |d| d.child(div().text_color(c.muted).font_weight(FontWeight::NORMAL).child(t("probe.resumed")))),
                            ),
                        )
                        .when_some(f.phase.clone(), |d, (text, tip)| {
                            d.child(line().child(dt(t("probe.phaseLabel"))).child(dd().child(div().id("probe-phase").child(text).tip(tip))))
                        })
                        .child(line().child(dt(t("probe.methods"))).child(dd().child(f.methods.clone()).children(counts)))
                        .into_any_element()
                }
                Row::Method(r) | Row::Link(r) => item(r, &a, &c).into_any_element(),
                Row::LinksTitle => div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(c.muted).child(t("probe.linksTitle")).into_any_element(),
                Row::Result(b) => result_box(b, &a, &c).into_any_element(),
            };
            div().w_full().pt(px(top)).child(el).into_any_element()
        })
        .flex_1()
        .w_full()
        .pb(px(16.));

        div()
            .id("probe-side")
            .h_full()
            .w(width)
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(line)
            .bg(surface)
            .pt(px(16.))
            .pl(px(16.))
            .pr(px(14.))
            .text_size(px(12.))
            .line_height(px(12. * 1.45))
            .child(head)
            .child(list)
            .into_any_element()
    }
}
