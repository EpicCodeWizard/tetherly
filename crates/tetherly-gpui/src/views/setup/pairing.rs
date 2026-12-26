//! The setup page: the iPhone app first (installed over the cable, or "Already
//! installed"), then the QR code and one automatic run with a live checklist.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use serde::Deserialize;
use tetherly_core::api::Progress;
use tetherly_core::pairflow::{self as pf, StepState};

use super::install::{InstallEvent, InstallScreen};
use super::marks::{Spinners, StepRow};
use super::{Frac, Measure, ch72, footer, heading, intro, narrow, foot_at, pair_btn_at, para, screen, steps_box, sticky, tline};
use crate::core::bus::{self, Sub};
use crate::i18n::t;
use crate::theme::{self, metrics};
use crate::ui::css;
use crate::core;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupEvent {
    /// Every step is done (900 ms after the last tick).
    Done,
    /// Close or Cancel (only when built closable).
    Close,
}

enum Phase {
    /// asking core whether the install step shows
    Loading,
    Install(Entity<InstallScreen>, Subscription),
    Run(Entity<PairingRun>, Subscription),
}

/// The setup screen main shows in its body.
pub struct SetupScreen {
    closable: bool,
    phase: Phase,
}

impl EventEmitter<SetupEvent> for SetupScreen {}

impl SetupScreen {
    pub fn new(closable: bool, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.spawn_in(_window, async move |this, cx| {
            let needed = crate::app_install::enabled() && core::call(|_| pf::pair_app_status().needed).await.unwrap_or(false);
            let _ = this.update_in(cx, |s, window, cx| {
                if needed { s.to_install(window, cx) } else { s.to_run(window, cx) }
            });
        })
        .detach();
        SetupScreen { closable, phase: Phase::Loading }
    }

    fn to_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let closable = self.closable;
        let screen = cx.new(|cx| InstallScreen::new(closable, window, cx));
        let sub = cx.subscribe_in(&screen, window, |this: &mut Self, _, e: &InstallEvent, window, cx| match e {
            InstallEvent::Continue => this.to_run(window, cx),
            InstallEvent::Close => cx.emit(SetupEvent::Close),
        });
        self.phase = Phase::Install(screen, sub);
        cx.notify();
    }

    fn to_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let closable = self.closable;
        let run = cx.new(|cx| PairingRun::new(closable, window, cx));
        let sub = cx.subscribe(&run, |_: &mut Self, _, e: &SetupEvent, cx| cx.emit(*e));
        self.phase = Phase::Run(run, sub);
        cx.notify();
    }
}

impl Render for SetupScreen {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match &self.phase {
            Phase::Loading => div().into_any_element(),
            Phase::Install(v, _) => v.clone().into_any_element(),
            Phase::Run(v, _) => v.clone().into_any_element(),
        }
    }
}

/// `datalink://batch`, read only for its events' kinds (a link that comes up restarts a run that
/// ended short).
#[derive(Deserialize, Default)]
#[serde(default)]
struct KindsBatch {
    events: Vec<Kind>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Kind {
    kind: String,
}

/// pairflow::qr_svg draws a 4 module quiet zone; 2 modules on a white card still scans. Drawn at
/// exactly `px` device pixels, edges antialiased as Chromium draws them (it ignores
/// `crispEdges` on the scaled code), instead of scaled from another raster.
fn qr_image(svg: &str, px: u32) -> Arc<Image> {
    let mut s = svg.replace(" shape-rendering=\"crispEdges\"", "");
    if let Some(start) = s.find("viewBox=\"0 0 ") {
        let rest = &s[start + 13..];
        if let Some(end) = rest.find('"') {
            let mut nums = rest[..end].split(' ').filter_map(|n| n.parse::<u32>().ok());
            if let (Some(w), Some(h)) = (nums.next(), nums.next())
                && w > 8
                && h > 8
            {
                // gpui rasterizes svg images at twice their size: half of `px` lands 1:1
                let half = px as f32 / 2.;
                let tight = format!("viewBox=\"2 2 {} {}\" width=\"{half}\" height=\"{half}\"", w - 4, h - 4);
                s.replace_range(start..start + 13 + end + 1, &tight);
            }
        }
    }
    Arc::new(Image::from_bytes(ImageFormat::Svg, s.into_bytes()))
}

/// The QR code and the run (`PairingRun`).
pub struct PairingRun {
    closable: bool,
    qr: Option<String>,
    /// the code drawn for its current device size
    qr_img: Option<(u32, Arc<Image>)>,
    qr_seq: u64,
    progress: Option<Progress>,
    err: SharedString,
    done_timer: Option<Task<()>>,
    spin: Spinners,
    measure: Measure,
    _bus: Vec<Sub>,
}

impl EventEmitter<SetupEvent> for PairingRun {}

impl PairingRun {
    fn new(closable: bool, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let e = cx.entity();
        // subscribed first, then the code and the run
        let bus = vec![
            bus::on_entity(&e, "pair://progress", |this: &mut Self, p: Progress, cx| this.set_progress(p, cx)),
            // a new setup code ("Pair new iPhone"): the code shown is always the one the PC checks
            bus::on_signal(&e, "pair://qr", |this: &mut Self, cx| this.fetch_qr(cx)),
            // a run that ended short starts again when the cable or Bluetooth comes up
            bus::on_entity(&e, "datalink://batch", |this: &mut Self, b: KindsBatch, cx| {
                if b.events.iter().any(|k| k.kind == "up") && this.ended() {
                    this.start(cx);
                }
            }),
        ];
        let mut this = PairingRun { closable, qr: None, qr_img: None, qr_seq: 0, progress: None, err: SharedString::default(), done_timer: None, spin: Spinners::default(), measure: Measure::default(), _bus: bus };
        this.fetch_qr(cx);
        this.start(cx);
        this
    }

    fn ended(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| p.finished && !p.running && !p.ok)
    }

    fn fetch_qr(&mut self, cx: &mut Context<Self>) {
        // only the latest fetch shows (a new code may land while the first is in flight)
        self.qr_seq += 1;
        let n = self.qr_seq;
        cx.spawn(async move |this, cx| {
            let r = core::call_async(|_, _| async {
                let q = pf::pair_qr().await?;
                Ok(q.svg)
            })
            .await;
            let _ = this.update(cx, |s, cx| {
                if n != s.qr_seq {
                    return;
                }
                match r {
                    Ok(svg) => {
                        s.qr = Some(svg);
                        s.qr_img = None;
                    }
                    Err(e) => s.err = e.into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let p = core::call(|_| pf::pair_start(core::app().clone())).await;
            let _ = this.update(cx, |s, cx| match p {
                Ok(p) => s.set_progress(p, cx),
                Err(e) => {
                    s.err = e.into();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_wired(&mut self, on: bool, cx: &mut Context<Self>) {
        self.err = SharedString::default();
        cx.spawn(async move |this, cx| {
            let p = core::call(move |_| pf::pair_wired(core::app().clone(), on)).await;
            let _ = this.update(cx, |s, cx| match p {
                Ok(p) => s.set_progress(p, cx),
                Err(e) => {
                    s.err = e.into();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn set_progress(&mut self, p: Progress, cx: &mut Context<Self>) {
        if self.progress.as_ref() == Some(&p) {
            return;
        }
        let ok = p.finished && p.ok;
        self.progress = Some(p);
        // done: on to the main view after a moment, unless more progress comes
        self.done_timer = ok.then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(900)).await;
                let _ = this.update(cx, |_, cx| cx.emit(SetupEvent::Done));
            })
        });
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        core::send(|_| pf::pair_cancel());
        cx.emit(SetupEvent::Close);
    }
}

impl Render for PairingRun {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let narrow = narrow(window);
        let p = self.progress.clone();
        let wired = p.as_ref().is_some_and(|p| p.wired);
        let wired_only = p.as_ref().is_some_and(|p| p.wired_only);
        let running = p.as_ref().is_some_and(|p| p.running);
        let ended = self.ended();
        let steps = p.as_ref().map(|p| p.steps.clone()).unwrap_or_default();
        let f = Frac::of(window, &self.measure);
        let w = f.width(&self.measure);

        // the head: each p at most 72ch of its own font
        let small = |weight: FontWeight, text: SharedString| {
            let max = w.map(|w| w.min(ch72(window, 13., weight)));
            div().mt(px(6.)).child(para(window, 13., weight, text, max, f))
        };
        let mut head = div()
            .flex()
            .flex_col()
            .child(heading(t("setup.title"), window, f))
            .child(intro(if wired { t("setup.introWired") } else { t("setup.introQr") }, w, window, cx, f))
            .child(small(FontWeight::SEMIBOLD, t("setup.noResume")).text_color(c.fg))
            .child(small(FontWeight::NORMAL, t("setup.testflight")).text_color(c.muted));
        if let Some(notice) = p.as_ref().and_then(|p| p.notice.clone()).filter(|n| !n.is_empty()) {
            head = head.child(
                div()
                    .mt(px(12.))
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(metrics::R_MD)
                    .bg(a.warn_bg)
                    .border_1()
                    .border_color(a.warn_line)
                    .text_color(c.fg)
                    .child(para(window, 13., FontWeight::NORMAL, notice, w.map(|w| w - 30.), f)),
            );
        }

        // the way: the code, or wired mode
        // under 600 the way is a row whose words take what is left: wrapped by layout there
        let way_w = if narrow { None } else { Some(200.) };
        // under 600 the words follow the 132 px code and a 16 gap
        let wf = if narrow { f.at(148.) } else { f };
        let way_title = |text: SharedString| div().child(tline(window, 14., FontWeight::BOLD, text, wf));
        let way_text = |text: SharedString| div().text_color(c.muted).child(para(window, 12., FontWeight::NORMAL, text, way_w, wf));
        let way = if wired {
            let mut text = if p.as_ref().is_some_and(|p| p.cable) { t("setup.wired.overCable").to_string() } else { t("setup.wired.plugIn").to_string() };
            if wired_only {
                text.push_str(&t("setup.wired.noBluetooth"));
            }
            let words = div().flex().flex_col().child(way_title(t("setup.wired.title")).mt(px(12.)));
            let col = div().flex().flex_col().gap(px(4.));
            let row = div().flex().items_center().gap(px(16.));
            Some(
                if narrow { row } else { col }
                    .child(words)
                    .child(way_text(text.into()))
                    .when(!wired_only, |d| {
                        d.child(div().mt(px(8.)).flex().child(pair_btn_at("use-bt", t("setup.wired.useBluetooth"), false, false, (!narrow).then_some(f), window, cx).on_click(cx.listener(|this, _, _, cx| this.set_wired(false, cx)))))
                    })
                    .into_any_element(),
            )
        } else if p.is_some() {
            let side = if narrow { 132. } else { 200. };
            let size = px(side);
            let dev = (side * window.scale_factor()).round() as u32;
            if self.qr_img.as_ref().is_none_or(|(d, _)| *d != dev) {
                self.qr_img = self.qr.as_deref().map(|svg| (dev, qr_image(svg, dev)));
            }
            // the code stays dark on white in dark mode too: scanners want that
            let qr = div()
                .id("qr")
                .size(size)
                .flex_shrink_0()
                .rounded(metrics::R_MD)
                .bg(theme::hex(0xffffff))
                .shadow(vec![theme::shadow(0., 0., 0., 1., c.line)])
                .overflow_hidden()
                .when_some(self.qr_img.as_ref().map(|(_, i)| i.clone()), |d, img| d.child(gpui_kit::img(img).size_full()));
            let qr = crate::ui::Tip::tip(qr, t("setup.qr.label"));
            // h2 then p in one block: no gap between them
            let words = div().flex().flex_col().min_w_0().child(way_title(t("setup.qr.title")).mt(px(12.))).child(way_text(t("setup.qr.hint")));
            let button = div().mt(px(8.)).flex().self_start().child(pair_btn_at("use-wired", t("setup.qr.useWired"), false, false, (!narrow).then_some(f), window, cx).on_click(cx.listener(|this, _, _, cx| this.set_wired(true, cx))));
            let way = if narrow { div().flex().items_center().gap(px(16.)) } else { div().flex().flex_col().gap(px(4.)) };
            Some(way.child(qr).child(words).child(button).into_any_element())
        } else {
            None
        };

        // the checklist
        let list_w = w.map(|w| if narrow { w } else { w - 220. });
        let running_ids: Vec<String> = steps.iter().filter(|s| s.state == StepState::Running).map(|s| format!("{:?}", s.id)).collect();
        let keep: Vec<&str> = running_ids.iter().map(String::as_str).collect();
        self.spin.keep(&keep);
        let mut list = steps_box(window, cx).min_w_0();
        for (i, s) in steps.into_iter().enumerate() {
            let spin = (s.state == StepState::Running).then(|| {
                let size = px(if s.sub { 14. } else { 20. });
                self.spin.get(&format!("{:?}", s.id), size, cx)
            });
            list = list.child(StepRow::new(s, i == 0).spin(spin).list_width(list_w).frac(f.at(if narrow { 0. } else { 220. })));
        }

        let body = if narrow {
            div().flex().flex_col().gap(px(20.)).children(way).child(list)
        } else {
            // the way column stays in view while the list scrolls (`position: sticky`)
            // and is its own layer there, so its text is grayscale while the rest is LCD
            div().flex().items_start().gap(px(20.)).child(sticky(px(200.), css::text_mode(TextRenderingMode::Grayscale, div().flex().flex_col().children(way)))).child(list.flex_1())
        };

        // the footer, each label at its fractional x
        let close_label = if running { t("common.cancel") } else { t("common.close") };
        let again = t("common.tryAgain");
        let mut btns: Vec<(&SharedString, bool)> = Vec::new();
        if ended {
            btns.push((&again, true));
        }
        if self.closable {
            btns.push((&close_label, false));
        }
        let mut at = foot_at(window, w, f, &btns).into_iter();
        let mut foot = footer(&self.err, window, cx);
        if ended {
            foot = foot.child(pair_btn_at("again", again.clone(), true, false, at.next().flatten(), window, cx).on_click(cx.listener(|this, _, _, cx| this.start(cx))));
        }
        if self.closable {
            foot = foot.child(pair_btn_at("close", close_label.clone(), false, false, at.next().flatten(), window, cx).on_click(cx.listener(|this, _, _, cx| this.close(cx))));
        }

        // the step fades in as setup switches to it
        let fade = crate::ui::motion::appear(window, cx, "pair-in", crate::ui::motion::dur::swap());
        css::text_mode(self.measure.text_mode(), screen(&self.measure).opacity(fade).child(head).child(body).child(foot))
    }
}

#[cfg(test)]
mod tests {
    use super::qr_image;

    #[test]
    fn qr_quiet_zone_tightens_and_sizes() {
        let img = qr_image(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 33 33" shape-rendering="crispEdges"><rect/></svg>"##, 200);
        let s = String::from_utf8(img.bytes().to_vec()).unwrap();
        assert!(s.contains(r#"viewBox="2 2 29 29" width="100" height="100""#), "{s}");
        assert!(!s.contains("crispEdges"), "{s}");
        // a tiny code keeps its box
        let img = qr_image(r#"<svg viewBox="0 0 8 8"></svg>"#, 200);
        assert!(String::from_utf8(img.bytes().to_vec()).unwrap().contains(r#"viewBox="0 0 8 8""#));
    }
}
