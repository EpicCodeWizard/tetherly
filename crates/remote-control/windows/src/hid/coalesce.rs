//! Per-interval coalescing: sums motion, queues transitions in order, drops only reports
//! superseded by a newer one of the same Report ID, and plays scroll glides.

use std::collections::VecDeque;
use std::time::Instant;

use super::encoder::{EncodedReport, Encoder};
use super::events::InputEvent;
use super::report_map::HIRES_MULTIPLIER;
use super::usage::REPORT_ID_MOUSE;

/// Scroll notches per report. iOS scrolls a whole notch per unit, so bigger values jump.
const WHEEL_PER_REPORT: i32 = 2;
/// Undrained scroll cap, so a fast flick cannot over-scroll or lag.
const SCROLL_PENDING_CAP: i32 = 8;
/// Raw Windows wheel delta per notch.
pub const WHEEL_DELTA: i32 = 120;

enum Entry {
    /// Keyboard and consumer reports: exact states, sent as encoded.
    Report { report: EncodedReport, at: Option<Instant> },
    /// Encoded when sent. A `button_change` entry is never merged into.
    Mouse { buttons: u8, dx: i32, dy: i32, wheel: i32, pan: i32, button_change: bool, at: Option<Instant> },
}

impl Entry {
    fn report_id(&self) -> u8 {
        match self {
            Entry::Report { report, .. } => report.report_id,
            Entry::Mouse { .. } => REPORT_ID_MOUSE,
        }
    }
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

pub struct Coalescer {
    queue: VecDeque<Entry>,
    dx: i32,
    dy: i32,
    // pending scroll, in fine units while the multiplier is on
    wheel: i32,
    pan: i32,
    // raw remainder, already scaled by the multiplier
    wheel_acc: i32,
    pan_acc: i32,
    wheel_step: i32,
    pan_step: i32,
    wheel_mult: i32,
    pan_mult: i32,
    // earliest input behind the pending motion (latency stats)
    motion_at: Option<Instant>,
    // side: AC Pan (F1/F12), vert: wheel (Shift+F1/F12)
    side: EasedGlide,
    vert: EasedGlide,
    max_queue: usize,
    dropped: u64,
}

fn linear_easing(t: f32) -> f32 {
    t
}

/// A shortcut scroll released over `d` reports along `easing(progress) * total`; `rate` sets `d`.
struct EasedGlide {
    total: i32,
    done: i32,
    r: u32,
    d: u32,
    rate: f32,
    /// Report units per glide unit (the resolution multiplier).
    scale: i32,
    easing: fn(f32) -> f32,
}

impl EasedGlide {
    fn new() -> Self {
        // near-instant: a full i8 field per report
        Self { total: 0, done: 0, r: 0, d: 0, rate: 127.0, scale: 1, easing: linear_easing }
    }

    fn set_rate(&mut self, rate: f32) {
        self.rate = rate.clamp(0.02, 127.0);
    }

    fn set_easing(&mut self, f: fn(f32) -> f32) {
        self.easing = f;
    }

    fn active(&self) -> bool {
        self.done != self.total
    }

    /// Adds to any undelivered remainder, so a quick re-press extends the glide.
    fn push(&mut self, n: i32) {
        let remaining = self.total - self.done;
        self.total = (remaining + n.saturating_mul(self.scale)).clamp(-100_000, 100_000);
        self.done = 0;
        self.r = 0;
        self.d = if self.total == 0 {
            0
        } else {
            let rate = self.rate * self.scale as f32;
            ((self.total.unsigned_abs() as f32 / rate).round() as u32).max(1)
        };
    }

    /// Uncapped delta for this report; the caller clamps it and reports back via `commit`.
    fn step(&mut self) -> i32 {
        if !self.active() {
            return 0;
        }
        self.r += 1;
        let d = self.d.max(1);
        // past the duration aim at the full total, so a clamped remainder still drains
        let target = if self.r >= d {
            self.total
        } else {
            let t = self.r as f32 / d as f32;
            ((self.easing)(t) * self.total as f32).round() as i32
        };
        target - self.done
    }

    fn commit(&mut self, emitted: i32) {
        self.done += emitted;
    }

    fn clear(&mut self) {
        self.total = 0;
        self.done = 0;
        self.r = 0;
        self.d = 0;
    }
}

impl Coalescer {
    pub fn new(max_queue: usize) -> Self {
        assert!(max_queue >= 4, "queue cap must be >= 4 for the drop policy to be safe");
        Self {
            queue: VecDeque::with_capacity(max_queue + 1),
            dx: 0,
            dy: 0,
            wheel: 0,
            pan: 0,
            wheel_acc: 0,
            pan_acc: 0,
            wheel_step: WHEEL_DELTA,
            pan_step: WHEEL_DELTA,
            wheel_mult: 1,
            pan_mult: 1,
            motion_at: None,
            side: EasedGlide::new(),
            vert: EasedGlide::new(),
            max_queue,
            dropped: 0,
        }
    }

    /// Raw delta per scroll unit; higher = less sensitive.
    pub fn set_scroll_steps(&mut self, wheel_step: i32, pan_step: i32) {
        self.wheel_step = wheel_step.max(1);
        self.pan_step = pan_step.max(1);
    }

    /// The host wrote the Feature report. Pending scroll is rescaled; glides restart.
    pub fn set_hires(&mut self, wheel: bool, pan: bool) {
        let wm = if wheel { HIRES_MULTIPLIER } else { 1 };
        let pm = if pan { HIRES_MULTIPLIER } else { 1 };
        if wm != self.wheel_mult {
            self.wheel = self.wheel * wm / self.wheel_mult;
            self.wheel_acc = 0;
            self.wheel_mult = wm;
            self.vert.clear();
            self.vert.scale = wm;
        }
        if pm != self.pan_mult {
            self.pan = self.pan * pm / self.pan_mult;
            self.pan_acc = 0;
            self.pan_mult = pm;
            self.side.clear();
            self.side.scale = pm;
        }
    }

    pub fn multipliers(&self) -> (i32, i32) {
        (self.wheel_mult, self.pan_mult)
    }

    /// Average units per report (sets the glide duration).
    pub fn set_side_rate(&mut self, rate: f32) {
        self.side.set_rate(rate);
    }
    pub fn set_side_easing(&mut self, f: fn(f32) -> f32) {
        self.side.set_easing(f);
    }
    pub fn set_vert_rate(&mut self, rate: f32) {
        self.vert.set_rate(rate);
    }
    pub fn set_vert_easing(&mut self, f: fn(f32) -> f32) {
        self.vert.set_easing(f);
    }

    fn has_motion(&self) -> bool {
        self.dx != 0
            || self.dy != 0
            || self.wheel != 0
            || self.pan != 0
            || self.side.active()
            || self.vert.active()
    }

    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn has_pending(&self) -> bool {
        self.has_motion() || !self.queue.is_empty()
    }

    pub fn push_event(&mut self, encoder: &mut Encoder, event: InputEvent) {
        self.push(encoder, event, None);
    }

    pub fn push_event_at(&mut self, encoder: &mut Encoder, event: InputEvent, at: Instant) {
        self.push(encoder, event, Some(at));
    }

    fn mark_motion(&mut self, at: Option<Instant>) {
        self.motion_at = earliest(self.motion_at, at);
    }

    fn add_wheel(&mut self, units: i32) {
        let cap = SCROLL_PENDING_CAP * self.wheel_mult;
        self.wheel = (self.wheel + units).clamp(-cap, cap);
    }

    fn add_pan(&mut self, units: i32) {
        let cap = SCROLL_PENDING_CAP * self.pan_mult;
        self.pan = (self.pan + units).clamp(-cap, cap);
    }

    fn push(&mut self, encoder: &mut Encoder, event: InputEvent, at: Option<Instant>) {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                self.dx = self.dx.saturating_add(dx);
                self.dy = self.dy.saturating_add(dy);
                self.mark_motion(at);
            }
            InputEvent::Wheel(w) => {
                self.add_wheel(w.saturating_mul(self.wheel_mult));
                self.mark_motion(at);
            }
            InputEvent::Pan(p) => {
                self.add_pan(p.saturating_mul(self.pan_mult));
                self.mark_motion(at);
            }
            InputEvent::WheelDelta(raw) => {
                self.wheel_acc = self.wheel_acc.saturating_add(raw.saturating_mul(self.wheel_mult));
                let units = self.wheel_acc / self.wheel_step;
                if units != 0 {
                    self.wheel_acc -= units * self.wheel_step;
                    self.add_wheel(units);
                    self.mark_motion(at);
                }
            }
            InputEvent::PanDelta(raw) => {
                self.pan_acc = self.pan_acc.saturating_add(raw.saturating_mul(self.pan_mult));
                let units = self.pan_acc / self.pan_step;
                if units != 0 {
                    self.pan_acc -= units * self.pan_step;
                    self.add_pan(units);
                    self.mark_motion(at);
                }
            }
            InputEvent::SideScroll(p) => self.side.push(p),
            InputEvent::VertScroll(w) => self.vert.push(w),
            InputEvent::ReleaseAll => {
                self.clear_motion();
                self.queue.clear();
                for r in encoder.release_all() {
                    self.enqueue_report(r, at);
                }
            }
            other => {
                // earlier motion goes out before this transition
                self.flush_motion(encoder);
                if let Some(report) = encoder.handle(other) {
                    if report.report_id == REPORT_ID_MOUSE {
                        self.enqueue(Entry::Mouse {
                            buttons: encoder.buttons(),
                            dx: 0,
                            dy: 0,
                            wheel: 0,
                            pan: 0,
                            button_change: true,
                            at,
                        });
                    } else {
                        self.enqueue_report(report, at);
                    }
                }
            }
        }
    }

    /// One mouse report: full pointer delta, scroll capped per report. Joins an unsent
    /// pure-motion entry at the back of the queue when the sums still fit.
    fn flush_motion(&mut self, encoder: &Encoder) {
        if !self.has_motion() {
            return;
        }
        // touchpad scroll capped per report, glide step on top, both within i8
        let wcap = WHEEL_PER_REPORT * self.wheel_mult;
        let pcap = WHEEL_PER_REPORT * self.pan_mult;
        let etouch_wheel = self.wheel.clamp(-wcap, wcap);
        let etouch_pan = self.pan.clamp(-pcap, pcap);

        let vert_want = self.vert.step();
        let combined_wheel = (etouch_wheel + vert_want).clamp(-127, 127);
        self.vert.commit(combined_wheel - etouch_wheel);

        let side_want = self.side.step();
        let combined_pan = (etouch_pan + side_want).clamp(-127, 127);
        self.side.commit(combined_pan - etouch_pan);

        let (dx, dy, at) = (self.dx, self.dy, self.motion_at);
        self.dx = 0;
        self.dy = 0;
        self.wheel -= etouch_wheel;
        self.pan -= etouch_pan;
        // Scroll still pending keeps the time of the input behind it.
        if self.wheel == 0 && self.pan == 0 {
            self.motion_at = None;
        }

        if let Some(Entry::Mouse { dx: qx, dy: qy, wheel: qw, pan: qp, button_change: false, at: qat, .. }) =
            self.queue.back_mut()
        {
            let (nx, ny) = (*qx + dx, *qy + dy);
            let (nw, np) = (*qw + combined_wheel, *qp + combined_pan);
            if fits_i16(nx) && fits_i16(ny) && fits_i8(nw) && fits_i8(np) {
                *qx = nx;
                *qy = ny;
                *qw = nw;
                *qp = np;
                *qat = earliest(*qat, at);
                return;
            }
        }
        self.enqueue(Entry::Mouse {
            buttons: encoder.buttons(),
            dx,
            dy,
            wheel: combined_wheel,
            pan: combined_pan,
            button_change: false,
            at,
        });
    }

    fn clear_motion(&mut self) {
        self.dx = 0;
        self.dy = 0;
        self.wheel = 0;
        self.pan = 0;
        self.wheel_acc = 0;
        self.pan_acc = 0;
        self.motion_at = None;
        self.side.clear();
        self.vert.clear();
    }

    fn enqueue_report(&mut self, report: EncodedReport, at: Option<Instant>) {
        if report.report_id == REPORT_ID_MOUSE {
            // release_all's all-clear mouse report
            self.enqueue(Entry::Mouse {
                buttons: report.payload[0],
                dx: 0,
                dy: 0,
                wheel: 0,
                pan: 0,
                button_change: true,
                at,
            });
        } else {
            self.enqueue(Entry::Report { report, at });
        }
    }

    fn enqueue(&mut self, entry: Entry) {
        self.queue.push_back(entry);
        self.enforce_cap();
    }

    /// Drops only superseded reports, so no key can be stranded.
    fn enforce_cap(&mut self) {
        while self.queue.len() > self.max_queue {
            let Some((idx, next)) = self.first_superseded_index() else {
                // unreachable with max_queue >= 4 and 3 report ids; never strand a key
                break;
            };
            if let Some(Entry::Mouse { dx, dy, wheel, pan, at, .. }) = self.queue.remove(idx) {
                // `next` shifted down by one after the removal.
                if let Some(Entry::Mouse { dx: nx, dy: ny, wheel: nw, pan: np, at: nat, .. }) =
                    self.queue.get_mut(next - 1)
                {
                    *nx = (*nx).saturating_add(dx);
                    *ny = (*ny).saturating_add(dy);
                    *nw = (*nw + wheel).clamp(-127, 127);
                    *np = (*np + pan).clamp(-127, 127);
                    *nat = earliest(*nat, at);
                }
            }
            self.dropped += 1;
        }
    }

    /// Oldest entry with a newer one of the same Report ID queued, and that newer entry's index.
    fn first_superseded_index(&self) -> Option<(usize, usize)> {
        for (i, r) in self.queue.iter().enumerate() {
            let id = r.report_id();
            if let Some(j) = self.queue.iter().skip(i + 1).position(|later| later.report_id() == id) {
                return Some((i, i + 1 + j));
            }
        }
        None
    }

    /// Flush motion, then emit at most one report. `None` when idle.
    pub fn drain_tick(&mut self, encoder: &Encoder) -> Option<EncodedReport> {
        self.drain_tick_timed(encoder).map(|(r, _)| r)
    }

    /// Also the earliest input time in the report (`None` for glide-only reports).
    pub fn drain_tick_timed(&mut self, encoder: &Encoder) -> Option<(EncodedReport, Option<Instant>)> {
        self.flush_motion(encoder);
        Some(match self.queue.pop_front()? {
            Entry::Report { report, at } => (report, at),
            Entry::Mouse { buttons, dx, dy, wheel, pan, at, .. } => {
                (Encoder::mouse_report_with(buttons, dx, dy, wheel, pan), at)
            }
        })
    }
}

fn fits_i16(v: i32) -> bool {
    (-32767..=32767).contains(&v)
}

fn fits_i8(v: i32) -> bool {
    (-127..=127).contains(&v)
}
