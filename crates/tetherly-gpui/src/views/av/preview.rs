//! The preview side of a settings window: the camera's picture or the microphone's waveform
//! and meter, the status line under it and the note.
//!
//! The preview runs only while the row runs and the window is visible; hidden, minimized or
//! covered it stops, and the source with it. The picture and the waveform are their own entities,
//! notified per new frame, so the status line and the settings list are not drawn again for them.
//! A camera frame is uploaded while its stage paints (into a dynamic texture, never the atlas),
//! which redraws only the stage.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::{avsettings, uiwin};

use super::AvKind;
use super::capture::camera::{CameraCapture, FrameSlot};
use super::capture::mic::{MicCapture, SampleSlot};
use super::capture::{Msg, Report};
use super::model::{self, Phase, RowInfo, Status, StatusIn, Tone};
use super::pc::PcState;
use crate::core::{self, store};
use crate::i18n::t;
use crate::theme::{self, IosColors};
use crate::ui::motion::{self, ease, ms};
use super::list::av_btn;
use crate::ui::spaced::{ROOT, st};

/// The phone usually answers in well under a second: the hint only after this.
const SLOW: Duration = Duration::from_secs(6);
/// While the microphone is missing, the hardware microphone's state is read this often.
const MISSING_POLL: Duration = Duration::from_secs(2);

enum Source {
    Camera(CameraCapture),
    Mic(MicCapture),
}

pub struct PreviewPane {
    kind: AvKind,
    pc: Entity<PcState>,
    row: RowInfo,
    phase: Phase,
    detail: String,
    slow: bool,
    slow_timer: Option<Task<()>>,
    missing_poll: Option<Task<()>>,
    visible: bool,
    narrow: bool,
    retrying: bool,
    source: Option<Source>,
    /// tells this capture's messages from an older one's
    generation: u64,
    frames: Arc<FrameSlot>,
    samples: Arc<SampleSlot>,
    stage: Option<Entity<CameraStage>>,
    wave: Option<Entity<MicWave>>,
    _subs: Vec<Subscription>,
}

pub fn row_info(kind: AvKind, cx: &App) -> RowInfo {
    let s = store::get(cx).read(cx);
    let id = kind.feature();
    RowInfo {
        state: s.loaded.then(|| s.state(id)),
        gate: s.row(id).and_then(|f| f.link.clone()),
        card: s.cards.as_ref().map(|c| if kind == AvKind::Camera { c.camera } else { c.microphone }),
    }
}

impl PreviewPane {
    pub fn new(kind: AvKind, pc: Entity<PcState>, narrow: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let frames = Arc::new(FrameSlot::default());
        let samples = Arc::new(SampleSlot::default());
        let (stage, wave) = match kind {
            AvKind::Camera => (Some(cx.new(|_| CameraStage::new(frames.clone()))), None),
            AvKind::Mic => (None, Some(cx.new(|_| MicWave::new(samples.clone(), narrow)))),
        };
        let weak = cx.entity().downgrade();
        let subs = vec![
            cx.observe(&store::get(cx), |this: &mut Self, _, cx| {
                let row = row_info(this.kind, cx);
                this.set_row(row, cx);
            }),
            cx.observe(&pc, |_, _, cx| cx.notify()),
            window.observe_window_visibility(move |v, _, cx| {
                let _ = weak.update(cx, |this, cx| this.set_visible(v.is_visible(), cx));
            }),
        ];
        let mut p = PreviewPane {
            kind,
            pc,
            row: row_info(kind, cx),
            phase: Phase::Off,
            detail: String::new(),
            slow: false,
            slow_timer: None,
            missing_poll: None,
            visible: window.is_visible(),
            narrow,
            retrying: false,
            source: None,
            generation: 0,
            frames,
            samples,
            stage,
            wave,
            _subs: subs,
        };
        p.sync(cx);
        p
    }

    pub fn set_narrow(&mut self, narrow: bool, cx: &mut Context<Self>) {
        if self.narrow != narrow {
            self.narrow = narrow;
            if let Some(w) = &self.wave {
                w.update(cx, |w, cx| {
                    w.narrow = narrow;
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    fn set_row(&mut self, row: RowInfo, cx: &mut Context<Self>) {
        if row == self.row {
            return;
        }
        let was = self.row.running();
        self.row = row;
        // reopen when the row (re)starts: a restart makes a new device
        if self.row.running() && !was {
            self.pc.update(cx, |pc, cx| pc.done_restarting(cx));
            self.restart(cx);
        } else {
            self.sync(cx);
        }
        cx.notify();
    }

    fn set_visible(&mut self, v: bool, cx: &mut Context<Self>) {
        if self.visible != v {
            self.visible = v;
            self.sync(cx);
            cx.notify();
        }
    }

    fn want(&self) -> bool {
        self.row.running() && self.visible
    }

    /// Starts or stops the source to match `want`.
    fn sync(&mut self, cx: &mut Context<Self>) {
        match (self.want(), self.source.is_some()) {
            (true, false) => self.start(cx),
            (false, true) => self.stop(cx),
            (false, false) if self.phase != Phase::Off => self.set_phase(Phase::Off, String::new(), cx),
            _ => {}
        }
    }

    /// Try again, a new device, the row restarted.
    fn restart(&mut self, cx: &mut Context<Self>) {
        if self.source.is_some() {
            self.stop(cx);
        }
        self.sync(cx);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        eprintln!("{} preview: start", self.kind.feature());
        self.generation += 1;
        let generation = self.generation;
        let (tx, mut rx) = unbounded();
        self.source = Some(match self.kind {
            AvKind::Camera => Source::Camera(CameraCapture::start(self.frames.clone(), Report::new(tx, self.frames.pending.clone()))),
            AvKind::Mic => Source::Mic(MicCapture::start(self.samples.clone(), Report::new(tx, self.samples.pending.clone()))),
        });
        self.set_phase(Phase::Looking, String::new(), cx);
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                // a burst of messages in one update
                let mut batch = vec![first];
                while let Ok(m) = rx.try_recv() {
                    batch.push(m);
                }
                let alive = this.update(cx, |this, cx| {
                    if this.generation != generation || this.source.is_none() {
                        return;
                    }
                    let mut data = false;
                    for m in batch {
                        match m {
                            Msg::Phase(p, d) => this.set_phase(p, d, cx),
                            Msg::Data => data = true,
                        }
                    }
                    if data {
                        this.redraw_source(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        // the drop stops the thread; the phone may stop once nothing reads
        eprintln!("{} preview: stop", self.kind.feature());
        self.source = None;
        self.generation += 1;
        self.frames.clear();
        self.samples.clear();
        self.set_phase(Phase::Off, String::new(), cx);
    }

    fn redraw_source(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = &self.stage {
            s.update(cx, |_, cx| cx.notify());
        }
        if let Some(w) = &self.wave {
            w.update(cx, |_, cx| cx.notify());
        }
    }

    fn set_phase(&mut self, p: Phase, detail: String, cx: &mut Context<Self>) {
        if p == self.phase && detail == self.detail {
            return;
        }
        let changed = p != self.phase;
        self.phase = p;
        self.detail = detail;
        if changed {
            self.slow = false;
            self.slow_timer = (p == Phase::Waiting).then(|| {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SLOW).await;
                    let _ = this.update(cx, |this, cx| {
                        this.slow = true;
                        cx.notify();
                    });
                })
            });
            // the hardware device's state while the preview finds nothing
            self.missing_poll = None;
            if p == Phase::Missing {
                self.pc.update(cx, |pc, cx| pc.reload(cx));
                if self.kind == AvKind::Mic {
                    self.missing_poll = Some(cx.spawn(async move |this, cx| {
                        loop {
                            cx.background_executor().timer(MISSING_POLL).await;
                            if this.update(cx, |this, cx| this.pc.update(cx, |pc, cx| pc.reload(cx))).is_err() {
                                break;
                            }
                        }
                    }));
                }
            }
        }
        let live = p == Phase::Live;
        if let Some(s) = &self.stage {
            s.update(cx, |s, cx| s.set_live(live, cx));
        }
        if let Some(w) = &self.wave {
            let streaming = matches!(p, Phase::Waiting | Phase::Live);
            w.update(cx, |w, cx| w.set_state(live, streaming, cx));
        }
        cx.notify();
    }

    fn status(&self, cx: &App) -> (Status, bool) {
        let pc = self.pc.read(cx);
        let i = StatusIn {
            kind: self.kind,
            row: &self.row,
            restarting: pc.restarting,
            phase: self.phase,
            detail: &self.detail,
            slow: self.slow,
            visible: self.visible,
            which: pc.which(),
            hw: pc.hw.as_ref(),
            retrying: self.retrying,
        };
        (model::status(&i), i.hw_failed())
    }

    fn turn_on(&mut self, cx: &mut Context<Self>) {
        let card = self.kind.feature().to_string();
        cx.spawn(async move |_, _| {
            if let Err(e) = core::call_async(move |app, host| uiwin::cards_set(app, host, card, true)).await {
                eprintln!("cards_set: {e}");
            }
        })
        .detach();
    }

    /// The hardware microphone failed or never listed: start the row again.
    fn retry_hw(&mut self, cx: &mut Context<Self>) {
        self.retrying = true;
        cx.notify();
        let feature = self.kind.feature().to_string();
        cx.spawn(async move |this, cx| {
            if let Err(e) = core::call_async(move |_, host| async move { avsettings::av_hw_retry(&host, feature).await }).await {
                eprintln!("av_hw_retry: {e}");
            }
            let _ = this.update(cx, |this, cx| {
                this.retrying = false;
                this.pc.update(cx, |pc, cx| pc.reload(cx));
                this.restart(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

/// These windows draw their text with cleartype. The wrapper's id carries the scale: layout
/// keeps a node's last size across frames, and a window moved to a display of another scale kept
/// the text sizes measured at the old one (in its device pixels) until the tree's ids changed.
pub fn lcd(window: &Window, full: bool, e: impl IntoElement) -> impl IntoElement {
    let id = ElementId::Name(SharedString::from(format!("av-scale-{}", window.scale_factor())));
    crate::ui::css::text_mode(TextRenderingMode::Subpixel, div().id(id).w_full().flex_shrink_0().when(full, |d| d.h_full()).child(e))
}

fn tone_color(tone: Tone, ios: &IosColors) -> Hsla {
    match tone {
        Tone::Ok => ios.green,
        Tone::Wait => ios.orange,
        Tone::Bad => ios.red,
        Tone::Off => ios.label3,
    }
}

impl Render for PreviewPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let (status, hw_failed) = self.status(cx);
        let cam = self.kind == AvKind::Camera;
        let narrow = self.narrow;

        // the stage's message: the status while there is no picture (camera), missing or error (mic)
        let msg = if cam {
            (self.phase != Phase::Live).then(|| status.text.clone())
        } else {
            matches!(self.phase, Phase::Missing | Phase::Error).then(|| status.text.clone())
        };
        if let Some(s) = &self.stage {
            s.update(cx, |s, cx| s.set_msg(msg.clone(), cx));
        }
        if let Some(w) = &self.wave {
            // the split's left track (1.15fr against at least 320) less the pane's 28 of padding
            let vp = window.viewport_size();
            let (vw, h) = (f32::from(vp.width), f32::from(vp.height) * 0.5);
            let wave_w = vw - (vw / 2.15).max(320.) - 28.;
            let capped = wave_w * 9. / 16. > h;
            w.update(cx, |w, cx| {
                w.set_msg(msg.clone(), cx);
                if (w.height - h).abs() > 0.01 || w.capped != capped {
                    w.height = h;
                    w.capped = capped;
                    cx.notify();
                }
            });
        }

        let off = self.row.off();
        let again = matches!(self.phase, Phase::Missing | Phase::Error);
        // .av-status: 15/20 on the root's letter spacing; the detail inherits it too
        let status_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.))
            .min_h(px(44.))
            .px(px(4.))
            .text_size(px(15.))
            .line_height(px(20.))
            .child(div().size(px(10.)).flex_shrink_0().rounded_full().bg(tone_color(status.tone, &ios)))
            .child(
                div()
                    .flex_grow(1.)
                    .flex_shrink(1.)
                    .flex_basis(px(160.))
                    .min_w_0()
                    .child(st(status.text.clone(), 15., 20., ROOT))
                    .when_some(status.detail.clone(), |d, detail| d.child(st(detail, 13., 18., ROOT).pretty().color(ios.label2))),
            )
            .when(off, |d| d.child(av_btn("av-turn-on", t("settings.turnOn"), true, false, &ios, cx.listener(|this, _, _, cx| this.turn_on(cx)))))
            .when(again, |d| {
                d.child(av_btn(
                    "av-try-again",
                    t("common.tryAgain"),
                    false,
                    self.retrying,
                    &ios,
                    cx.listener(move |this, _, _, cx| if hw_failed { this.retry_hw(cx) } else { this.restart(cx) }),
                ))
            });

        let pane = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .min_w_0()
            .bg(ios.grouped_bg)
            .text_color(ios.label)
            .when(narrow, |d| d.pt(px(8.)).px(px(16.)))
            .when(!narrow, |d| d.pt(px(8.)).pr(px(8.)).pb(px(20.)).pl(px(20.)))
            .children(self.stage.clone())
            .children(self.wave.clone())
            .child(status_row)
            .when(cam, |d| d.child(div().px(px(4.)).text_color(ios.label2).child(st(t("camera.note"), 13., 18., ROOT).pretty())));
        // each view paints on its own pass: the window's cleartype mode is set here too
        lcd(window, !narrow, if narrow { pane.into_any_element() } else { div().id("av-preview-pane").size_full().overflow_y_scroll().child(pane).into_any_element() })
    }
}

// ---- the camera's stage ----

struct Gpu {
    texture: Option<DynamicTexture>,
    w: u32,
    h: u32,
}

impl Gpu {
    fn release(&mut self) {
        if let Some(t) = self.texture.take() {
            t.remove();
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct CameraStage {
    slot: Arc<FrameSlot>,
    gpu: Rc<RefCell<Gpu>>,
    live: bool,
    msg: Option<SharedString>,
}

impl CameraStage {
    fn new(slot: Arc<FrameSlot>) -> Self {
        CameraStage { slot, gpu: Rc::new(RefCell::new(Gpu { texture: None, w: 0, h: 0 })), live: false, msg: None }
    }

    fn set_live(&mut self, live: bool, cx: &mut Context<Self>) {
        if self.live != live {
            self.live = live;
            if !live {
                // nothing shows the last picture once the stream ends
                self.gpu.borrow_mut().release();
            }
            cx.notify();
        }
    }

    fn set_msg(&mut self, msg: Option<SharedString>, cx: &mut Context<Self>) {
        if self.msg != msg {
            self.msg = msg;
            cx.notify();
        }
    }
}

/// Uploads the newest frame into the stage's texture (made or remade at the frame's size).
fn upload(slot: &FrameSlot, gpu: &mut Gpu, window: &mut Window) {
    let Some(f) = slot.take() else { return };
    let size = Size { width: DevicePixels(f.w as i32), height: DevicePixels(f.h as i32) };
    let stride = f.w * 4;
    if gpu.texture.is_some() && (gpu.w, gpu.h) == (f.w, f.h) {
        if let Some(t) = gpu.texture {
            let bounds = Bounds { origin: point(DevicePixels(0), DevicePixels(0)), size };
            // refused while earlier uploads are still staged: the next frame tries again
            let _ = window.update_dynamic_texture(t, bounds, &f.data, stride);
        }
    } else {
        gpu.release();
        match window.create_dynamic_texture(size, &f.data, stride) {
            Ok(t) => {
                gpu.texture = Some(t);
                (gpu.w, gpu.h) = (f.w, f.h);
            }
            Err(e) => eprintln!("camera preview texture: {e}"),
        }
    }
    slot.recycle(f);
}

/// `object-fit: contain`.
fn contain(b: Bounds<Pixels>, w: u32, h: u32) -> Bounds<Pixels> {
    let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
    let s = (bw / w as f32).min(bh / h as f32);
    let (dw, dh) = (w as f32 * s, h as f32 * s);
    Bounds::new(point(b.origin.x + px((bw - dw) / 2.), b.origin.y + px((bh - dh) / 2.)), size(px(dw), px(dh)))
}

impl Render for CameraStage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let id = ElementId::from(cx.entity_id().as_u64());
        let t = motion::toggle(window, cx, motion::child(&id, "live"), self.live, ms(250), ease::css);
        let bg = motion::lerp_color(ios.grouped_cell, theme::hex(0x000000), t);
        let (slot, gpu) = (self.slot.clone(), self.gpu.clone());
        let live = self.live;
        lcd(window, false, div()
            .relative()
            .flex_shrink_0()
            .w_full()
            .aspect_ratio(16. / 9.)
            .rounded(px(26.))
            .overflow_hidden()
            .bg(bg)
            .child(
                div().absolute().inset_0().opacity(t).child(
                    canvas(
                        move |_, window, _| {
                            let mut g = gpu.borrow_mut();
                            if live {
                                upload(&slot, &mut g, window);
                            }
                            g.texture.map(|t| (t, g.w, g.h))
                        },
                        |bounds, tex, window, _| {
                            if let Some((t, w, h)) = tex {
                                let _ = window.paint_dynamic_texture(contain(bounds, w, h), t);
                            }
                        },
                    )
                    .size_full(),
                ),
            )
            .when_some(self.msg.clone().filter(|_| !live), |d, msg| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .text_color(ios.label2)
                        // full width, centred inside: chromium keeps the centred text at its fractional x
                        .child(st(msg, 15., 22., ROOT).center()),
                )
            }))
    }
}

// ---- the microphone's waveform and meter ----

pub struct MicWave {
    slot: Arc<SampleSlot>,
    buf: Vec<f32>,
    live: bool,
    streaming: bool,
    msg: Option<SharedString>,
    narrow: bool,
    /// half the window, `max-height: 50vh`
    height: f32,
    /// the 16:9 height would pass it
    capped: bool,
}

impl MicWave {
    fn new(slot: Arc<SampleSlot>, narrow: bool) -> Self {
        MicWave { slot, buf: Vec::new(), live: false, streaming: false, msg: None, narrow, height: 140., capped: false }
    }

    fn set_state(&mut self, live: bool, streaming: bool, cx: &mut Context<Self>) {
        if (self.live, self.streaming) != (live, streaming) {
            self.live = live;
            self.streaming = streaming;
            if !streaming {
                self.buf.clear();
            }
            cx.notify();
        }
    }

    fn set_msg(&mut self, msg: Option<SharedString>, cx: &mut Context<Self>) {
        if self.msg != msg {
            self.msg = msg;
            cx.notify();
        }
    }
}

/// The meter's fill (-60 dBFS to 0 across the bar) and whether the window clipped.
fn meter(buf: &[f32]) -> (f32, bool) {
    if buf.is_empty() {
        return (0., false);
    }
    let (mut peak, mut sum) = (0f32, 0f32);
    for v in buf {
        peak = peak.max(v.abs());
        sum += v * v;
    }
    let rms = (sum / buf.len() as f32).sqrt();
    let db = if rms > 0. { 20. * rms.log10() } else { -100. };
    (((db + 60.) / 60.).clamp(0., 1.), peak >= 0.99)
}

/// One min/max pair per device pixel column instead of every sample.
fn wave_path(buf: &[f32], b: Bounds<Pixels>, scale: f32) -> Option<Path> {
    let n = buf.len();
    if n == 0 {
        return None;
    }
    let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
    let cols = ((w * scale).round() as usize).clamp(1, n);
    let amp = (h / 2.) * 0.92;
    let mid = h / 2.;
    let mut p = PathBuilder::stroke(px(1.6));
    let at = |x: f32, y: f32| point(b.origin.x + px(x), b.origin.y + px(y));
    for x in 0..cols {
        let lo = x * n / cols;
        let hi = ((x + 1) * n / cols).max(lo + 1).min(n);
        let (mut mn, mut mx) = (buf[lo], buf[lo]);
        for v in &buf[lo + 1..hi] {
            mn = mn.min(*v);
            mx = mx.max(*v);
        }
        let px_ = if cols > 1 { x as f32 / (cols - 1) as f32 * w } else { 0. };
        if x == 0 {
            p.move_to(at(px_, mid - mx * amp));
        } else {
            p.line_to(at(px_, mid - mx * amp));
        }
        if mn != mx {
            p.line_to(at(px_, mid - mn * amp));
        }
    }
    p.build().ok()
}

impl Render for MicWave {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        if self.streaming {
            self.slot.read(&mut self.buf);
        }
        let (level, clip) = meter(&self.buf);
        let buf = std::mem::take(&mut self.buf);
        let shared: Rc<Vec<f32>> = Rc::new(buf.clone());
        self.buf = buf;
        let (sep, green) = (ios.separator, ios.green);
        let streaming = self.streaming;
        let scale = window.scale_factor();
        let wave = div()
            .relative()
            .flex_shrink_0()
            .w_full()
            .rounded(px(26.))
            .overflow_hidden()
            .bg(ios.grouped_cell)
            // as wide as the camera's stage at 16:9, 116 to half the window; 140 in one column
            .when(self.narrow, |d| d.h(px(140.)))
            // layout drops max-height beside an aspect ratio: at the cap the height is set outright
            .when(!self.narrow && !self.capped, |d| d.aspect_ratio(16. / 9.).min_h(px(116.)))
            .when(!self.narrow && self.capped, |d| d.h(px(self.height)))
            // a flat line until samples arrive: silence drawn, not an empty box
            // `background-position: center` puts the 1 px line at (h - 1) / 2
            .when(!streaming, |d| {
                d.child(
                    canvas(
                        |_, _, _| {},
                        move |b, _, window, _| {
                            let y = ((f32::from(b.size.height) - 1.) / 2.).round();
                            let r = Bounds::new(point(b.origin.x + px(20.), b.origin.y + px(y)), size(b.size.width - px(40.), px(1.)));
                            window.paint_quad(fill(r, sep));
                        },
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .when(streaming, |d| {
                d.child(
                    canvas(
                        |_, _, _| {},
                        move |b, _, window, _| {
                            let mid = f32::from(b.size.height) / 2.;
                            let line = Bounds::new(point(b.origin.x, b.origin.y + px(mid - 0.5 / scale)), size(b.size.width, px(1. / scale)));
                            window.paint_quad(fill(line, sep));
                            if let Some(p) = wave_path(&shared, b, scale) {
                                window.paint_path(p, green);
                            }
                        },
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .when_some(self.msg.clone(), |d, msg| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .text_color(ios.label2)
                        // full width, centred inside: chromium keeps the centred text at its fractional x
                        .child(st(msg, 15., 22., ROOT).center()),
                )
            });
        let meter = div()
            .h(px(6.))
            .mx(px(4.))
            .rounded(px(3.))
            .bg(ios.fill)
            .overflow_hidden()
            .child(div().h_full().w(relative(level)).bg(if clip { ios.red } else { ios.green }));
        lcd(window, false, div().flex().flex_col().gap(px(12.)).child(wave).child(meter))
    }
}

#[cfg(test)]
mod tests {
    use super::{contain, meter};
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn the_meter_spans_minus_60_to_0_dbfs() {
        assert_eq!(meter(&[0.; 16]), (0., false));
        let (f, clip) = meter(&[1.; 16]);
        assert!((f - 1.).abs() < 1e-4 && clip);
        let (f, _) = meter(&[0.001; 16]);
        assert!(f.abs() < 1e-3, "{f}");
    }

    #[test]
    fn contain_letterboxes() {
        let b = Bounds::new(point(px(0.), px(0.)), size(px(160.), px(90.)));
        let r = contain(b, 100, 100);
        assert_eq!(f32::from(r.size.width), 90.);
        assert_eq!(f32::from(r.origin.x), 35.);
    }
}
