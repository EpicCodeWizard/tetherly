//! The viewer's video controls, after the Photos app on iOS 26: a glass capsule
//! in place of the strip with play and pause, elapsed time, a filmstrip scrubber, the time left,
//! mute and a more menu (loop, speed, download). Keys are the viewer's: Space plays and pauses,
//! Left and Right seek 5 s, M mutes, Page Up and Page Down turn the page.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{Item, dur};
use super::originals::State;
use super::prefs;
use super::video::{self, Video};
use super::viewer::{Viewer, ViewerEvent};
use super::widgets::{self, Glass};
use super::pool;
use crate::i18n::{t, tf};
use crate::theme::{self, PhotosColors};
use crate::ui::{Icon, Tip};

const SPEEDS: [f64; 4] = [0.5, 1., 1.5, 2.];
const FRAMES: usize = 12;

thread_local! {
    // the session's speed and loop; mute is kept for good
    static RATE: Cell<f64> = const { Cell::new(1.) };
    static LOOP: Cell<bool> = const { Cell::new(false) };
    static MUTED: Cell<Option<bool>> = const { Cell::new(None) };
    static TRACK: Rc<Cell<Bounds<Pixels>>> = Rc::new(Cell::new(Bounds::default()));
}

fn muted() -> bool {
    MUTED.with(|m| match m.get() {
        Some(v) => v,
        None => {
            let v = prefs::get().video_muted;
            m.set(Some(v));
            v
        }
    })
}

/// (muted, loop, rate) for every video the viewer opens.
pub fn prefs() -> (bool, bool, f64) {
    (muted(), LOOP.with(|l| l.get()), RATE.with(|r| r.get()))
}

pub fn toggle_mute(v: Option<&Video>) {
    let m = !muted();
    MUTED.with(|c| c.set(Some(m)));
    prefs::update(|p| p.video_muted = m);
    if let Some(v) = v {
        v.set_muted(m);
    }
}

/// The scrubber's frames for the playing video.
#[derive(Default)]
pub struct Film {
    pub frames: Vec<Option<Arc<RenderImage>>>,
    _task: Option<Task<()>>,
}

impl Film {
    fn any(&self) -> bool {
        self.frames.iter().any(|f| f.is_some())
    }
}

/// Frames along the video from a second muted engine, decoded on the pool as they come.
pub fn start_film(path: PathBuf, cx: &mut Context<Viewer>) -> Film {
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    video::filmstrip(path, FRAMES, 72, tx);
    let task = cx.spawn(async move |this, cx| {
        while let Some((i, f)) = rx.next().await {
            let (otx, orx) = futures::channel::oneshot::channel();
            pool::submit(false, None, move || {
                let _ = otx.send(pool::from_bgra(f.w, f.h, &f.bytes));
            });
            let Ok(Ok(img)) = orx.await else { continue };
            let ok = this
                .update(cx, |v, cx| {
                    if v.film.frames.len() < FRAMES {
                        v.film.frames.resize(FRAMES, None);
                    }
                    v.film.frames[i] = Some(img);
                    cx.notify();
                })
                .is_ok();
            if !ok {
                break;
            }
        }
    });
    Film { frames: Vec::new(), _task: Some(task) }
}

impl Viewer {
    fn seek_to(&mut self, x: f32, length: f64) {
        let b = TRACK.with(|t| t.get());
        let w = f32::from(b.size.width);
        if w <= 0. {
            return;
        }
        let f = ((x - f32::from(b.origin.x)) / w).clamp(0., 1.) as f64;
        if let Some(p) = &self.playback {
            p.video.seek(f * length);
        }
    }

    pub(super) fn player(&mut self, it: &Item, p: &PhotosColors, dark: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let on = self.player_on(cx);
        let (paused, time, len) = match self.playback.as_ref().filter(|_| on).and_then(|pb| pb.video.status.lock().ok().map(|s| (s.paused, s.time, s.duration))) {
            Some((pa, ti, du)) => (pa, ti, if du > 0. { du } else { it.dur.unwrap_or(0.) }),
            None => (true, 0., it.dur.unwrap_or(0.)),
        };
        let playing = on && !paused;
        let orig = self.orig_state(cx);
        let loading = (self.want_video && orig.as_ref().is_some_and(|o| o.0 == State::Loading)).then(|| orig.as_ref().map_or(0., |o| o.1));
        let shown = time.min(len);
        let left = (len - shown).max(0.);
        let frac = if len > 0. { (shown / len).clamp(0., 1.) as f32 } else { 0. };
        let glass = Glass::plain(p, true);
        let fg = p.label;
        let muted_c = p.label2;
        let on_bg = glass.on;
        let (is_muted, looped, rate) = prefs();
        let film = self.film.any() && self.decodes;

        let btn = |id: &'static str| {
            div().id(id).size(px(40.)).flex_shrink_0().rounded_full().flex().items_center().justify_center().hover(move |s| s.bg(on_bg))
        };
        let time_el = |s: String| {
            div()
                .flex_shrink_0()
                .min_w(px(40.))
                .text_center()
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted_c)
                .font_features(widgets::tnum())
                .child(s)
        };

        // the track: a line with a fill, or the filmstrip on black; the head on top
        let track_cell = TRACK.with(|t| t.clone());
        let mut track = div()
            .id("ph-vp-track")
            .relative()
            .flex_1()
            .min_w(px(60.))
            .h(px(36.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .when(!on, |d| d.opacity(0.5))
            .child(
                canvas(move |b, _, _| track_cell.set(b), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            );
        if film {
            let frames = self.film.frames.clone();
            track = track.child(
                div().flex().size_full().rounded(px(8.)).overflow_hidden().bg(theme::hex(0)).children((0..FRAMES).map(|i| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .children(frames.get(i).cloned().flatten().map(|f| img(ImageSource::Render(f)).size_full().object_fit(ObjectFit::Cover)))
                })),
            );
        } else {
            track = track.child(
                div().relative().w_full().h(px(5.)).rounded(px(3.)).bg(p.label3).overflow_hidden().child(
                    div().absolute().left_0().top_0().bottom_0().w(relative(frac)).bg(fg).rounded(px(3.)),
                ),
            );
        }
        let head_h = if film { 44. } else { 18. };
        track = track.child(
            div()
                .absolute()
                .top(px((36. - head_h) / 2.))
                .left(relative(frac))
                .ml(px(-2.))
                .w(px(4.))
                .h(px(head_h))
                .rounded(px(2.))
                .bg(theme::hex(0xffffff))
                .shadow(vec![theme::shadow(0., 0., 0., 0.5, theme::hexa(0, 0.25)), theme::shadow(0., 1., 4., 0., theme::hexa(0, 0.35))]),
        );
        if on {
            let length = len;
            track = track.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, e: &MouseDownEvent, _, cx| {
                    let was = v.vid_playing();
                    if let Some(p) = &v.playback {
                        p.video.pause();
                    }
                    v.scrub = Some(was);
                    v.seek_to(f32::from(e.position.x), length);
                    cx.stop_propagation();
                    cx.notify();
                }),
            );
        }
        // while scrubbing the pointer is followed anywhere in the window
        if self.scrub.is_some() {
            let me = cx.entity().downgrade();
            let length = len;
            track = track.child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        let m = me.clone();
                        window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                let _ = m.update(cx, |v, cx| {
                                    v.seek_to(f32::from(e.position.x), length);
                                    cx.notify();
                                });
                            }
                        });
                        let m = me.clone();
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                let _ = m.update(cx, |v, cx| {
                                    if let Some(true) = v.scrub.take()
                                        && let Some(p) = &v.playback
                                    {
                                        p.video.play();
                                    }
                                    cx.notify();
                                });
                            }
                        });
                    },
                )
                .absolute()
                .inset_0(),
            );
        }
        let track = track.tip(tf("photos.player.positionValue", &[("at", &dur(shown.floor())), ("length", &dur(len))]));

        // the more menu
        let menu = self.vmenu.then(|| {
            let mg = Glass::menu(p, dark);
            let fade = crate::ui::motion::appear(window, cx, "ph-vmenu-in", crate::ui::motion::dur::pop());
            let mut panel = widgets::menu_panel(&mg, fade)
                .child(widgets::menu_row("ph-vm-loop", t("photos.player.loop"), None, Some(looped), false, &mg).on_click(cx.listener(|v, _, _, cx| {
                    let l = !LOOP.with(|c| c.get());
                    LOOP.with(|c| c.set(l));
                    if let Some(p) = &v.playback {
                        p.video.set_loop(l);
                    }
                    cx.notify();
                })))
                .child(widgets::menu_sep(p))
                .child(div().mt(px(2.)).mx(px(26.)).mb(px(4.)).text_size(px(13.)).line_height(px(18.)).text_color(muted_c).child(t("photos.player.speed")));
            for (k, s) in SPEEDS.into_iter().enumerate() {
                let label = if s == 1. { t("photos.player.normalSpeed") } else { tf("photos.player.speedValue", &[("rate", &s)]) };
                panel = panel.child(widgets::menu_row(("ph-vm-speed", k), label, None, Some(rate == s), false, &mg).on_click(cx.listener(move |v, _, _, cx| {
                    RATE.with(|c| c.set(s));
                    if let Some(p) = &v.playback {
                        p.video.set_rate(s);
                    }
                    cx.notify();
                })));
            }
            let id = it.id.clone();
            panel = panel.child(widgets::menu_sep(p)).child(
                widgets::menu_row("ph-vm-dl", t("photos.downloadToPc"), Some(Icon::F7("square_arrow_down")), None, false, &mg).on_click(cx.listener(
                    move |v, _, _, cx| {
                        v.vmenu = false;
                        cx.emit(ViewerEvent::Download(vec![id.clone()]));
                        cx.notify();
                    },
                )),
            );
            div()
                .absolute()
                .right_0()
                .bottom(px(52.))
                .child(panel.id("ph-vmenu").on_mouse_down_out(cx.listener(|v, _, _, cx| {
                    v.vmenu = false;
                    cx.notify();
                })))
        });

        let play_icon = match loading {
            Some(f) => widgets::ring(f, 20., fg).into_any_element(),
            None if playing => Icon::F7("pause_fill").el(px(22.), fg).into_any_element(),
            None => div().ml(px(1.)).child(Icon::F7("play_fill").el(px(22.), fg)).into_any_element(),
        };
        let capsule = glass
            .apply(div())
            .w_full()
            .max_w(px(760.))
            .h(px(52.))
            .px(px(6.))
            .rounded(px(26.))
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                btn("ph-vp-play")
                    .child(play_icon)
                    .tip(if playing { t("photos.player.pauseTip") } else { t("photos.player.playTip") })
                    .on_click(cx.listener(|v, _, _, cx| v.play_video(cx))),
            )
            .child(time_el(dur(shown.floor())))
            .child(track)
            .child(time_el(tf("photos.player.remaining", &[("time", &dur(left.ceil()))]).to_string()))
            .child(
                btn("ph-vp-mute")
                    .child(Icon::F7(if is_muted { "speaker_slash_fill" } else { "speaker_2_fill" }).el(px(20.), fg))
                    .tip(if is_muted { t("photos.player.unmuteTip") } else { t("photos.player.muteTip") })
                    .on_click(cx.listener(|v, _, _, cx| {
                        toggle_mute(v.playback.as_ref().map(|p| &p.video));
                        cx.notify();
                    })),
            )
            .child(
                div().relative().child(
                    btn("ph-vp-more")
                        .when(self.vmenu, |d| d.bg(on_bg))
                        .child(Icon::F7("ellipsis").el(px(20.), fg))
                        .when(!self.vmenu, |d| d.tip(t("photos.player.more")))
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.vmenu = !v.vmenu;
                            cx.notify();
                        })),
                )
                .children(menu),
            );
        div().px(px(20.)).flex().justify_center().child(capsule).into_any_element()
    }
}
