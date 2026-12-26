//! Closed-loop seek over AMS. There is no absolute seek, only app-sized skips, so this
//! skips one step at a time, measures where each landed and stops within half a skip.
//! Pure state machine; `win::smtc` feeds it snapshots and sends the commands.

use super::client::AmsHub;
use super::model::Snapshot;
use super::protocol::RemoteCommand;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Assumed skip size before the first measurement for an app.
pub const DEFAULT_STEP: f64 = 15.0;
/// Hard bound on skips per seek.
pub const MAX_SKIPS: u32 = 30;
/// How long to wait for the phone to report the post-skip position.
pub const ECHO_TIMEOUT: Duration = Duration::from_secs(2);
/// A skip that moved the position less than this did nothing.
const MIN_EFFECT: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Forward,
    Backward,
}

impl Dir {
    fn command(self) -> RemoteCommand {
        match self {
            Dir::Forward => RemoteCommand::SkipForward,
            Dir::Backward => RemoteCommand::SkipBackward,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SkipSteps {
    pub forward: Option<f64>,
    pub backward: Option<f64>,
}

impl SkipSteps {
    fn get(&self, d: Dir) -> f64 {
        let (own, other) = match d {
            Dir::Forward => (self.forward, self.backward),
            Dir::Backward => (self.backward, self.forward),
        };
        own.or(other).unwrap_or(DEFAULT_STEP)
    }

    fn learn(&mut self, d: Dir, v: f64) {
        let slot = match d {
            Dir::Forward => &mut self.forward,
            Dir::Backward => &mut self.backward,
        };
        // Apps use fixed skip sizes; smooth only against measurement jitter.
        *slot = Some(match *slot {
            Some(old) if (old - v).abs() < 2.0 => (old + v) / 2.0,
            _ => v,
        });
    }
}

/// Learned steps keyed by player name, kept for the session.
#[derive(Debug, Default)]
pub struct StepBook(HashMap<String, SkipSteps>);

impl StepBook {
    pub fn for_player(&mut self, s: &Snapshot) -> &mut SkipSteps {
        let key = s.player.name.clone().unwrap_or_default();
        self.0.entry(key).or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekEnd {
    /// Within half a skip of the target.
    Reached,
    /// The player does not offer the needed skip command (or position unknown).
    Unsupported,
    /// The app ignored the skip (position did not move).
    NoEffect,
    /// The phone did not report a new position in time.
    Timeout,
    Limit,
    /// The track changed or a new seek replaced this one.
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SeekStep {
    Send(RemoteCommand),
    Wait,
    Done(SeekEnd),
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    dir: Dir,
    sent_at: Instant,
    /// Extrapolated position when the skip was sent.
    from_pos: f64,
    rate: f64,
}

#[derive(Debug, Clone)]
pub struct SeekChase {
    pub target: f64,
    track: (Option<String>, Option<String>),
    in_flight: Option<InFlight>,
    pub skips: u32,
    last_dir: Option<Dir>,
    reversals: u32,
    best_err: f64,
}

fn track_key(s: &Snapshot) -> (Option<String>, Option<String>) {
    (s.track.title.clone(), s.track.artist.clone())
}

impl SeekChase {
    /// Begin a seek to `target` seconds. Returns the chase and its first step.
    pub fn start(target: f64, s: &Snapshot, steps: &SkipSteps, now: Instant) -> (Self, SeekStep) {
        let target = match s.track.duration.filter(|d| *d > 0.0) {
            Some(d) => target.clamp(0.0, d),
            None => target.max(0.0),
        };
        let mut c = SeekChase {
            target,
            track: track_key(s),
            in_flight: None,
            skips: 0,
            last_dir: None,
            reversals: 0,
            best_err: f64::INFINITY,
        };
        let step = match s.position_at(now) {
            Some(pos) => c.decide(pos, s, steps, now),
            None => SeekStep::Done(SeekEnd::Unsupported),
        };
        (c, step)
    }

    fn decide(&mut self, pos: f64, s: &Snapshot, steps: &SkipSteps, now: Instant) -> SeekStep {
        let err = self.target - pos;
        self.best_err = self.best_err.min(err.abs());
        let dir = if err > 0.0 {
            Dir::Forward
        } else {
            Dir::Backward
        };
        let step = steps.get(dir);
        if err.abs() <= step / 2.0 {
            return SeekStep::Done(SeekEnd::Reached);
        }
        if !AmsHub::is_supported(s, dir.command()) {
            return SeekStep::Done(SeekEnd::Unsupported);
        }
        if self.skips >= MAX_SKIPS {
            return SeekStep::Done(SeekEnd::Limit);
        }
        if self.last_dir.is_some_and(|d| d != dir) {
            // overshot: one correction is fine, flip-flopping means skips can't resolve the rest
            if self.reversals >= 1 {
                return SeekStep::Done(SeekEnd::Reached);
            }
            self.reversals += 1;
        }
        self.last_dir = Some(dir);
        self.skips += 1;
        self.in_flight = Some(InFlight {
            dir,
            sent_at: now,
            from_pos: pos,
            rate: s.player.rate.unwrap_or(0.0),
        });
        SeekStep::Send(dir.command())
    }

    /// Feed a new snapshot. `steps` is the current player's book entry.
    pub fn on_update(&mut self, s: &Snapshot, steps: &mut SkipSteps, now: Instant) -> SeekStep {
        if track_key(s) != self.track {
            return SeekStep::Done(SeekEnd::Interrupted);
        }
        let Some(f) = self.in_flight else {
            return SeekStep::Wait;
        };
        // Wait for a PlaybackInfo anchored after the skip went out.
        let (Some(elapsed), Some(anchor)) = (s.player.elapsed, s.player.elapsed_received_at) else {
            return SeekStep::Wait;
        };
        if anchor <= f.sent_at {
            return SeekStep::Wait;
        }
        self.in_flight = None;
        // Where it would be without the skip, at the same instant.
        let expected = f.from_pos + anchor.duration_since(f.sent_at).as_secs_f64() * f.rate;
        let moved = elapsed - expected;
        let effective = match f.dir {
            Dir::Forward => moved,
            Dir::Backward => -moved,
        };
        if effective < MIN_EFFECT {
            // Ignored, or clamped at the start/end of the track.
            let near_edge = elapsed <= MIN_EFFECT
                || s.track.duration.is_some_and(|d| d - elapsed <= MIN_EFFECT);
            return SeekStep::Done(if near_edge {
                SeekEnd::Reached
            } else {
                SeekEnd::NoEffect
            });
        }
        steps.learn(f.dir, effective);
        let pos = s.position_at(now).unwrap_or(elapsed);
        self.decide(pos, s, steps, now)
    }

    pub fn on_tick(&self, now: Instant) -> Option<SeekStep> {
        let f = self.in_flight?;
        (now.duration_since(f.sent_at) >= ECHO_TIMEOUT).then_some(SeekStep::Done(SeekEnd::Timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::model::{LinkState, MediaState};
    use crate::ams::parser::{parse_entity_update, parse_supported_commands};

    /// A simulated phone: fixed skip sizes, optional clamping.
    struct Phone {
        st: MediaState,
        fwd: f64,
        back: f64,
        t: Instant,
    }

    impl Phone {
        fn new(pos: f64, duration: f64, fwd: f64, back: f64, supported: &[u8]) -> Self {
            let mut st = MediaState::default();
            let t = Instant::now();
            st.link.state = LinkState::Ready;
            st.link.remote_command = true;
            st.set_supported(parse_supported_commands(supported));
            let mut p = Phone { st, fwd, back, t };
            p.eu(0, 0, "Podcasts");
            p.eu(2, 2, "Episode");
            p.eu(2, 3, &duration.to_string());
            p.set_pos(pos);
            p
        }
        fn eu(&mut self, e: u8, a: u8, v: &str) {
            let mut pdu = vec![e, a, 0];
            pdu.extend_from_slice(v.as_bytes());
            self.st.apply(&parse_entity_update(&pdu).unwrap(), self.t);
        }
        fn set_pos(&mut self, pos: f64) {
            // Paused (rate 0) keeps the arithmetic exact.
            self.eu(0, 1, &format!("0,0.0,{pos}"));
        }
        fn snap(&self) -> Snapshot {
            Snapshot::from_state(&self.st, 1, None)
        }
        fn handle(&mut self, c: RemoteCommand) {
            let d = self.st.track.duration.unwrap();
            let pos = self.st.player.elapsed.unwrap();
            self.t += Duration::from_millis(100);
            match c {
                RemoteCommand::SkipForward => self.set_pos((pos + self.fwd).min(d)),
                RemoteCommand::SkipBackward => self.set_pos((pos - self.back).max(0.0)),
                _ => unreachable!(),
            }
        }
    }

    /// Run a seek to completion; returns (end, final position, skips).
    fn run(p: &mut Phone, target: f64, steps: &mut SkipSteps) -> (SeekEnd, f64, u32) {
        let now = p.t;
        let (mut c, mut step) = SeekChase::start(target, &p.snap(), steps, now);
        loop {
            match step {
                SeekStep::Send(cmd) => {
                    p.handle(cmd);
                    step = c.on_update(&p.snap(), steps, p.t);
                }
                SeekStep::Wait => panic!("phone always answers"),
                SeekStep::Done(e) => return (e, p.st.player.elapsed.unwrap(), c.skips),
            }
        }
    }

    #[test]
    fn learns_the_real_step_and_lands_within_half_a_step() {
        // App skips 30 s forward, 15 s back; we assume 15 at first.
        let mut p = Phone::new(100.0, 3600.0, 30.0, 15.0, &[9, 10]);
        let mut steps = SkipSteps::default();
        let (end, pos, _) = run(&mut p, 400.0, &mut steps);
        assert_eq!(end, SeekEnd::Reached);
        assert!((pos - 400.0).abs() <= 15.0, "pos {pos}");
        assert_eq!(steps.forward, Some(30.0));
        // Second seek uses the learned size: backward 15.
        let (end, pos, _) = run(&mut p, 310.0, &mut steps);
        assert_eq!(end, SeekEnd::Reached);
        assert!((pos - 310.0).abs() <= 7.5, "pos {pos}");
        assert_eq!(steps.backward, Some(15.0));
    }

    #[test]
    fn small_requests_send_nothing() {
        let mut p = Phone::new(100.0, 3600.0, 15.0, 15.0, &[9, 10]);
        let mut steps = SkipSteps::default();
        let (end, pos, skips) = run(&mut p, 105.0, &mut steps);
        assert_eq!((end, pos, skips), (SeekEnd::Reached, 100.0, 0));
    }

    #[test]
    fn unsupported_direction() {
        let mut p = Phone::new(100.0, 3600.0, 15.0, 15.0, &[9]);
        let (end, _, skips) = run(&mut p, 10.0, &mut SkipSteps::default());
        assert_eq!((end, skips), (SeekEnd::Unsupported, 0));
    }

    #[test]
    fn app_ignoring_skips_stops_after_one() {
        let mut p = Phone::new(100.0, 3600.0, 0.0, 0.0, &[9, 10]);
        let (end, _, skips) = run(&mut p, 300.0, &mut SkipSteps::default());
        assert_eq!((end, skips), (SeekEnd::NoEffect, 1));
    }

    #[test]
    fn overshoot_is_corrected_once() {
        // 60 s skips forward, 10 s back: first guess overshoots.
        let mut p = Phone::new(0.0, 3600.0, 60.0, 10.0, &[9, 10]);
        let mut steps = SkipSteps::default();
        let (end, pos, _) = run(&mut p, 25.0, &mut steps);
        assert_eq!(end, SeekEnd::Reached);
        assert!((pos - 25.0).abs() <= 30.0, "pos {pos}");
    }

    #[test]
    fn clamps_at_track_end() {
        let mut p = Phone::new(100.0, 120.0, 15.0, 15.0, &[9, 10]);
        // Target past the end is clamped to the duration (120).
        let (end, pos, _) = run(&mut p, 500.0, &mut SkipSteps::default());
        assert_eq!(end, SeekEnd::Reached);
        assert!((pos - 120.0).abs() <= 7.5, "pos {pos}");
    }

    #[test]
    fn bounded_by_max_skips() {
        let mut p = Phone::new(0.0, 100_000.0, 15.0, 15.0, &[9, 10]);
        let (end, _, skips) = run(&mut p, 99_000.0, &mut SkipSteps::default());
        assert_eq!((end, skips), (SeekEnd::Limit, MAX_SKIPS));
    }

    #[test]
    fn waits_for_fresh_position_and_times_out() {
        let p = Phone::new(100.0, 3600.0, 15.0, 15.0, &[9, 10]);
        let now = p.t + Duration::from_millis(10);
        let mut steps = SkipSteps::default();
        let (mut c, s) = SeekChase::start(200.0, &p.snap(), &steps, now);
        assert_eq!(s, SeekStep::Send(RemoteCommand::SkipForward));
        // Snapshot anchored before the skip: keep waiting.
        assert_eq!(c.on_update(&p.snap(), &mut steps, now), SeekStep::Wait);
        assert_eq!(c.on_tick(now + Duration::from_millis(500)), None);
        assert_eq!(
            c.on_tick(now + ECHO_TIMEOUT),
            Some(SeekStep::Done(SeekEnd::Timeout))
        );
    }

    #[test]
    fn track_change_interrupts() {
        let mut p = Phone::new(100.0, 3600.0, 15.0, 15.0, &[9, 10]);
        let mut steps = SkipSteps::default();
        let (mut c, _) = SeekChase::start(200.0, &p.snap(), &steps, p.t);
        p.eu(2, 2, "Other episode");
        assert_eq!(
            c.on_update(&p.snap(), &mut steps, p.t),
            SeekStep::Done(SeekEnd::Interrupted)
        );
    }

    #[test]
    fn playing_rate_is_accounted_for() {
        // Playing at 2x: the position drifts during the skip round trip, and
        // that drift must not be mistaken for skip distance.
        let mut p = Phone::new(100.0, 3600.0, 15.0, 15.0, &[9, 10]);
        p.eu(0, 1, "1,2.0,100");
        let t0 = p.t;
        let mut steps = SkipSteps::default();
        let (mut c, s) = SeekChase::start(130.0, &p.snap(), &steps, t0);
        assert_eq!(s, SeekStep::Send(RemoteCommand::SkipForward));
        // 1 s later the phone reports 100 + 2 (drift) + 15 (skip) = 117.
        p.t = t0 + Duration::from_secs(1);
        p.eu(0, 1, "1,2.0,117");
        let _ = c.on_update(&p.snap(), &mut steps, p.t);
        assert_eq!(steps.forward, Some(15.0));
    }

    #[test]
    fn step_book_is_per_player() {
        let p = Phone::new(0.0, 100.0, 15.0, 15.0, &[9, 10]);
        let mut book = StepBook::default();
        book.for_player(&p.snap()).forward = Some(30.0);
        assert_eq!(book.for_player(&p.snap()).forward, Some(30.0));
        let mut other = p.snap();
        other.player.name = Some("Audible".into());
        assert_eq!(book.for_player(&other).forward, None);
    }
}
