//! Loaders turn continuously, one frame per display refresh while they are on screen. The angle
//! comes from one shared clock's elapsed time, so a slow frame never makes a loader skip ahead
//! or stall, and every loader on screen shows the same angle. A loader that is gone, or a
//! window that is hidden, requests no frames; reduce motion keeps it still.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;

use tetherly_core::uiwin::MAIN;

use crate::{theme, windows};

/// One turn per 900 ms (`.pair-spin`).
const DEG_PER_SEC: f64 = 400.;

/// Pure: the angle at `secs` since the shared epoch, in [0, 360).
pub fn angle_at(secs: f64) -> f32 {
    ((secs * DEG_PER_SEC) % 360.) as f32
}

/// The shared angle now.
pub fn spin_angle_now() -> f32 {
    angle_at(epoch().elapsed().as_secs_f64())
}

fn epoch() -> Instant {
    static E: OnceLock<Instant> = OnceLock::new();
    *E.get_or_init(Instant::now)
}

/// How a spinner looks: a full ring and a quarter arc on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpinStyle {
    pub ring: Hsla,
    pub arc: Hsla,
    pub stroke: Pixels,
    /// The ring's radius as a share of the box (`None`: the box's edge less 1 px).
    pub radius: Option<f32>,
}

impl SpinStyle {
    /// `.pair-spin`: 2 px, the theme's `line` ring and `tether` arc.
    pub fn theme(cx: &App) -> SpinStyle {
        let a = &theme::theme(cx).app;
        SpinStyle { ring: a.line, arc: a.tether, stroke: px(2.), radius: None }
    }

    /// The Photos window's: a faint ring of `color` and the arc in `color`, 2.2/20 of the size.
    pub fn photos(size: f32, color: Hsla) -> SpinStyle {
        SpinStyle { ring: color.opacity(0.22), arc: color, stroke: px(2.2 * size / 20.), radius: Some(7.5 / 20.) }
    }
}

/// Draws one spinner at `angle` in `b`.
fn paint(b: Bounds<Pixels>, st: SpinStyle, angle: f32, window: &mut Window) {
    let side = b.size.width.min(b.size.height);
    let r = match st.radius {
        Some(f) => side * f,
        None => side / 2. - px(1.),
    };
    let c = b.center();
    let mut ring = PathBuilder::stroke(st.stroke);
    ring.move_to(point(c.x + r, c.y));
    ring.arc_to(point(r, r), px(0.), false, true, point(c.x - r, c.y));
    ring.arc_to(point(r, r), px(0.), false, true, point(c.x + r, c.y));
    if let Ok(p) = ring.build() {
        window.paint_path(p, st.ring);
    }
    // the top quarter (a CSS border-top on a circle), turned
    let at = |deg: f32| {
        let t = (deg + angle).to_radians();
        point(c.x + r * t.cos(), c.y + r * t.sin())
    };
    let mut arc = PathBuilder::stroke(st.stroke);
    arc.move_to(at(225.));
    arc.arc_to(point(r, r), px(0.), false, true, at(315.));
    if let Ok(p) = arc.build() {
        window.paint_path(p, st.arc);
    }
}

/// A spinner drawn inside another view (a list row, a button): the same clock; it asks its
/// view for a frame every refresh while it is drawn, still under reduce motion.
pub fn spinner(size: Pixels, st: SpinStyle) -> impl IntoElement {
    canvas(
        |_, window, cx| {
            let motion = theme::motion(cx);
            if motion {
                window.request_animation_frame();
            }
            if motion { spin_angle_now() } else { 0. }
        },
        move |b, angle, window, _| paint(b, st, angle, window),
    )
    .size(size)
    .flex_shrink_0()
}

/// A spinner that is its own view, so only it redraws each frame (the startup loader, setup's
/// step marks). Stops asking for frames while the main window is hidden.
pub struct SpinView {
    size: Pixels,
    /// while the window is hidden: a slow check for it showing again, in place of frames
    wake: Option<Task<()>>,
}

impl SpinView {
    pub fn new(size: Pixels, _cx: &mut Context<Self>) -> Self {
        epoch();
        SpinView { size, wake: None }
    }
}

impl Render for SpinView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = SpinStyle::theme(cx);
        let motion = theme::motion(cx);
        if motion && windows::is_visible(MAIN) {
            self.wake = None;
            window.request_animation_frame();
        } else if motion && self.wake.is_none() {
            self.wake = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let _ = this.update(cx, |this, cx| {
                    this.wake = None;
                    cx.notify();
                });
            }));
        }
        let angle = if motion { spin_angle_now() } else { 0. };
        canvas(|_, _, _| (), move |b, _, window, _| paint(b, st, angle, window)).size(self.size).flex_shrink_0()
    }
}

#[cfg(test)]
mod tests {
    // not the glob: gpui's own `test` attribute would shadow std's
    use super::angle_at;

    #[test]
    fn the_angle_follows_time_not_frames() {
        assert_eq!(angle_at(0.), 0.);
        assert!((angle_at(0.1) - 40.).abs() < 1e-3);
        // a 250 ms hitch lands where the clock says, not one step on
        assert!((angle_at(0.35) - 140.).abs() < 1e-3);
        assert!(angle_at(0.9) < 1e-3 || angle_at(0.9) > 359.99);
        for i in 0..2000 {
            let a = angle_at(i as f64 * 0.0137);
            assert!((0. ..360.).contains(&a));
        }
    }
}
