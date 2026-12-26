//! CSS-style transitions for the controls: a value eases to its new target over a duration with
//! a cubic-bezier curve, frame by frame, only while it moves (an idle window draws nothing). The
//! first value an element shows is its target: nothing animates in on mount, as in CSS, except
//! through [`appear`] and [`since`], for content that fades in when it shows.
//! With Windows' reduce-motion setting on, values jump (`prefers-reduced-motion`).

use std::time::{Duration, Instant};

use gpui_kit::{App, ElementId, Hsla, Window};

use crate::theme;

struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    dur: Duration,
    ease: fn(f32) -> f32,
}

impl Tween {
    fn progress(&self, now: Instant) -> f32 {
        if self.dur.is_zero() {
            return 1.0;
        }
        (now.saturating_duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32()).min(1.0)
    }

    fn value(&self, now: Instant) -> f32 {
        let p = self.progress(now);
        self.from + (self.to - self.from) * (self.ease)(p)
    }
}

/// The value `key` shows this frame on its way to `target`.
pub fn tween(window: &mut Window, cx: &mut App, key: impl Into<ElementId>, target: f32, dur: Duration, ease: fn(f32) -> f32) -> f32 {
    if !theme::motion(cx) {
        return target;
    }
    let now = Instant::now();
    let state = window.use_keyed_state(key, cx, |_, _| Tween { from: target, to: target, start: now, dur, ease });
    let (value, moving) = state.update(cx, |t, _| {
        if (t.to - target).abs() > f32::EPSILON {
            t.from = t.value(now);
            t.to = target;
            t.start = now;
            t.dur = dur;
            t.ease = ease;
        }
        (t.value(now), t.progress(now) < 1.0)
    });
    if moving {
        window.request_animation_frame();
    }
    value
}

/// 0 to 1 for a two-state control (off/on, closed/open).
pub fn toggle(window: &mut Window, cx: &mut App, key: impl Into<ElementId>, on: bool, dur: Duration, ease: fn(f32) -> f32) -> f32 {
    tween(window, cx, key, if on { 1.0 } else { 0.0 }, dur, ease)
}

/// A one-shot fade from 0 to 1, timed from `start` (not frames, so a slow frame never stalls it).
#[derive(Clone, Copy, Debug)]
pub struct Fade {
    pub start: Instant,
    pub dur: Duration,
    pub ease: fn(f32) -> f32,
}

impl Fade {
    pub fn new(start: Instant, dur: Duration, ease: fn(f32) -> f32) -> Fade {
        Fade { start, dur, ease }
    }

    /// 0 to 1 at `now`; reduce motion (`motion == false`) is always the end state.
    pub fn value(&self, now: Instant, motion: bool) -> f32 {
        if !motion || self.dur.is_zero() {
            return 1.0;
        }
        let p = (now.saturating_duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32()).min(1.0);
        (self.ease)(p)
    }

    pub fn is_running(&self, now: Instant, motion: bool) -> bool {
        motion && now.saturating_duration_since(self.start) < self.dur
    }
}

/// Enter: from 0 the first frame `key` is drawn to 1 over `dur`, ease-out. Asks for frames
/// only while it runs; a new key (new content) fades in again.
pub fn appear(window: &mut Window, cx: &mut App, key: impl Into<ElementId>, dur: Duration) -> f32 {
    if !theme::motion(cx) {
        return 1.0;
    }
    let now = Instant::now();
    let start = *window.use_keyed_state(key, cx, |_, _| now).read(cx);
    since(window, cx, start, dur)
}

/// A fade timed from an event that happened at `start` (an image arriving), so content that
/// scrolls out and back after it finished never fades again.
pub fn since(window: &mut Window, cx: &App, start: Instant, dur: Duration) -> f32 {
    let motion = theme::motion(cx);
    let f = Fade::new(start, dur, ease::enter);
    let now = Instant::now();
    if f.is_running(now, motion) {
        window.request_animation_frame();
    }
    f.value(now, motion)
}

struct ColorTween {
    from: Hsla,
    to: Hsla,
    start: Instant,
    dur: Duration,
}

/// A colour that crossfades to each new `target` (a chip's state, a row's selection). The first
/// colour shown is the target.
pub fn color(window: &mut Window, cx: &mut App, key: impl Into<ElementId>, target: Hsla, dur: Duration) -> Hsla {
    if !theme::motion(cx) {
        return target;
    }
    let now = Instant::now();
    let state = window.use_keyed_state(key, cx, |_, _| ColorTween { from: target, to: target, start: now, dur });
    let (value, moving) = state.update(cx, |c, _| {
        let f = Fade::new(c.start, c.dur, ease::css);
        if c.to != target {
            c.from = lerp_color(c.from, c.to, f.value(now, true));
            c.to = target;
            c.start = now;
            c.dur = dur;
        }
        let f = Fade::new(c.start, c.dur, ease::css);
        (lerp_color(c.from, c.to, f.value(now, true)), f.is_running(now, true))
    });
    if moving {
        window.request_animation_frame();
    }
    value
}

/// The hover half of a quick background crossfade: 0 to 1 as the pointer comes and goes.
/// Hook the returned listener to the element's `on_hover`.
pub fn hover(window: &mut Window, cx: &mut App, key: ElementId, dur: Duration) -> (f32, impl Fn(&bool, &mut Window, &mut App) + 'static) {
    let state = window.use_keyed_state(child(&key, "hover"), cx, |_, _| false);
    let on = *state.read(cx);
    let t = toggle(window, cx, child(&key, "hover-t"), on, dur, ease::css);
    let set = move |h: &bool, _: &mut Window, cx: &mut App| {
        let h = *h;
        state.update(cx, |s, cx| {
            if *s != h {
                *s = h;
                cx.notify();
            }
        });
    };
    (t, set)
}

/// Linear interpolation of colours in sRGB, for colour transitions.
pub fn lerp_color(a: Hsla, b: Hsla, t: f32) -> Hsla {
    use gpui_kit::Rgba;
    // the ends are the colours themselves, untouched by the round trip
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let (mut a, mut b): (Rgba, Rgba) = (a.into(), b.into());
    // a transparent end fades the other colour's alpha, not through black
    if a.a == 0.0 {
        a = Rgba { a: 0.0, ..b };
    } else if b.a == 0.0 {
        b = Rgba { a: 0.0, ..a };
    }
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

/// A key for a part of an element: `child(&id, "knob")`.
pub fn child(id: &ElementId, part: &'static str) -> ElementId {
    ElementId::NamedChild(std::sync::Arc::new(id.clone()), part.into())
}

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// CSS `cubic-bezier(x1, y1, x2, y2)`: y at x, by Newton steps with a bisection fallback.
pub fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bez = |t: f32, p1: f32, p2: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
    };
    let d = |t: f32, p1: f32, p2: f32| {
        let u = 1.0 - t;
        3.0 * u * u * p1 + 6.0 * u * t * (p2 - p1) + 3.0 * t * t * (1.0 - p2)
    };
    let mut t = x;
    for _ in 0..8 {
        let err = bez(t, x1, x2) - x;
        if err.abs() < 1e-5 {
            return bez(t, y1, y2);
        }
        let dt = d(t, x1, x2);
        if dt.abs() < 1e-6 {
            break;
        }
        t -= err / dt;
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    t = x;
    for _ in 0..24 {
        let v = bez(t, x1, x2);
        if (v - x).abs() < 1e-5 {
            break;
        }
        if v < x { lo = t } else { hi = t }
        t = (lo + hi) / 2.0;
    }
    bez(t, y1, y2)
}

/// The curves the stylesheets use.
pub mod ease {
    use super::cubic_bezier;

    /// fades in: a gentle ease-out
    pub fn enter(x: f32) -> f32 {
        cubic_bezier(0.0, 0.0, 0.2, 1.0, x)
    }

    /// `--ease-out`
    pub fn out(x: f32) -> f32 {
        cubic_bezier(0.2, 0.7, 0.2, 1.0, x)
    }
    /// CSS `ease`
    pub fn css(x: f32) -> f32 {
        cubic_bezier(0.25, 0.1, 0.25, 1.0, x)
    }
    /// CSS `ease-out`
    pub fn css_out(x: f32) -> f32 {
        cubic_bezier(0.0, 0.0, 0.58, 1.0, x)
    }
    /// the switch knob and slider thumb spring: `cubic-bezier(0.3, 1.3, 0.5, 1)`
    pub fn spring(x: f32) -> f32 {
        cubic_bezier(0.3, 1.3, 0.5, 1.0, x)
    }
    /// menus: `cubic-bezier(0.3, 1.25, 0.5, 1)`
    pub fn menu(x: f32) -> f32 {
        cubic_bezier(0.3, 1.25, 0.5, 1.0, x)
    }
    /// Photos' panels: `cubic-bezier(0.2, 0.8, 0.2, 1)`
    pub fn photos(x: f32) -> f32 {
        cubic_bezier(0.2, 0.8, 0.2, 1.0, x)
    }
}

/// The shared timings: short and quiet.
pub mod dur {
    use super::{ms, Duration};
    /// modals, dialogs, sheets
    pub fn modal() -> Duration { ms(160) }
    /// menus, popovers, tooltips
    pub fn pop() -> Duration { ms(120) }
    /// a window's content switching (setup phase, settings section, Photos view)
    pub fn swap() -> Duration { ms(140) }
    /// banners and toasts
    pub fn banner() -> Duration { ms(160) }
    /// a thumbnail arriving
    pub fn thumb() -> Duration { ms(150) }
    /// hover and press colour
    pub fn hover() -> Duration { ms(90) }
    /// a state's colour or text changing (card on/off, chip)
    pub fn state() -> Duration { ms(140) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_runs_then_rests_at_its_end() {
        let t0 = Instant::now();
        let f = Fade::new(t0, ms(150), ease::enter);
        assert_eq!(f.value(t0, true), 0.0);
        assert!(f.is_running(t0 + ms(10), true));
        let mid = f.value(t0 + ms(75), true);
        // ease-out: past halfway at half time
        assert!(mid > 0.5 && mid < 1.0);
        assert_eq!(f.value(t0 + ms(150), true), 1.0);
        assert_eq!(f.value(t0 + ms(5000), true), 1.0);
        assert!(!f.is_running(t0 + ms(150), true));
    }

    #[test]
    fn reduce_motion_snaps_to_the_end() {
        let t0 = Instant::now();
        let f = Fade::new(t0, ms(150), ease::enter);
        assert_eq!(f.value(t0, false), 1.0);
        assert!(!f.is_running(t0, false));
    }

    #[test]
    fn enter_never_overshoots() {
        for i in 0..=100 {
            assert!((0.0..=1.0).contains(&ease::enter(i as f32 / 100.0)));
        }
        // ease-out: quick start, soft landing
        assert!(ease::enter(0.25) > 0.25);
    }

    #[test]
    fn bezier_ends_and_overshoot() {
        assert_eq!(cubic_bezier(0.3, 1.3, 0.5, 1.0, 0.0), 0.0);
        assert_eq!(cubic_bezier(0.3, 1.3, 0.5, 1.0, 1.0), 1.0);
        // the spring passes its target before settling
        assert!((0..100).map(|i| cubic_bezier(0.3, 1.3, 0.5, 1.0, i as f32 / 100.0)).any(|y| y > 1.0));
        // linear stays linear
        assert!((cubic_bezier(0.0, 0.0, 1.0, 1.0, 0.3) - 0.3).abs() < 1e-3);
    }
}
