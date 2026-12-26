//! WinRT-free AMS to SMTC mapping. `win::smtc` applies a `SmtcView` and diffs
//! consecutive views so only what changed is touched.

use super::client::AmsHub;
use super::model::{LinkState, Snapshot};
use super::protocol::{PlaybackState, RemoteCommand, RepeatMode, ShuffleMode};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Closed,
    Paused,
    Playing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    None,
    Track,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Buttons {
    pub play: bool,
    pub pause: bool,
    pub stop: bool,
    pub next: bool,
    pub previous: bool,
    pub fast_forward: bool,
    pub rewind: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Metadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Queue position (1-based) and queue length; 0 = unknown. AMS has no
    /// album track number, so the queue position is the closest field.
    pub track_number: u32,
    pub track_count: u32,
}

/// Position anchor: the timeline is republished when this changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timeline {
    /// 0 for live / unknown duration (all-zero timeline).
    pub duration: f64,
    pub elapsed: f64,
    pub rate: f64,
    pub anchored_at: Option<Instant>,
}

impl Timeline {
    /// Extrapolated position (Apple's formula), clamped.
    pub fn position_at(&self, now: Instant) -> f64 {
        if self.duration <= 0.0 {
            return 0.0;
        }
        let since = self
            .anchored_at
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        (self.elapsed + since * self.rate).clamp(0.0, self.duration)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SmtcView {
    pub enabled: bool,
    pub status: Status,
    pub metadata: Metadata,
    pub shuffle: Option<bool>,
    pub repeat: Option<Repeat>,
    pub rate: Option<f64>,
    pub buttons: Buttons,
    pub timeline: Timeline,
}

pub fn shuffle_enabled(m: ShuffleMode) -> Option<bool> {
    match m {
        ShuffleMode::Off => Some(false),
        ShuffleMode::One | ShuffleMode::All => Some(true),
        ShuffleMode::Unknown(_) => None,
    }
}

pub fn repeat_mode(m: RepeatMode) -> Option<Repeat> {
    match m {
        RepeatMode::Off => Some(Repeat::None),
        RepeatMode::One => Some(Repeat::Track),
        RepeatMode::All => Some(Repeat::List),
        RepeatMode::Unknown(_) => None,
    }
}

pub fn status_of(s: &Snapshot) -> Status {
    if !s.has_player() {
        return Status::Closed;
    }
    match s.player.state {
        Some(PlaybackState::Playing | PlaybackState::Rewinding | PlaybackState::FastForwarding) => {
            Status::Playing
        }
        Some(PlaybackState::Paused) => Status::Paused,
        // player name without a known state: paused is the honest default
        Some(PlaybackState::Unknown(_)) | None => Status::Paused,
    }
}

pub fn view(s: &Snapshot) -> SmtcView {
    let ok = |c| AmsHub::is_supported(s, c);
    let disp = |v: &Option<String>, pair: &str| s.display(v, pair);
    let duration = s.track.duration.filter(|d| *d > 0.0).unwrap_or(0.0);
    SmtcView {
        // No player → no session (an empty card helps nobody).
        enabled: matches!(s.link.state, LinkState::Ready | LinkState::Connecting) && s.has_player(),
        status: status_of(s),
        metadata: Metadata {
            title: disp(&s.track.title, "track.title"),
            artist: disp(&s.track.artist, "track.artist"),
            album: disp(&s.track.album, "track.album"),
            track_number: s.queue.index.map(|i| i.saturating_add(1)).unwrap_or(0),
            track_count: s.queue.count.unwrap_or(0),
        },
        shuffle: s.queue.shuffle.and_then(shuffle_enabled),
        repeat: s.queue.repeat.and_then(repeat_mode),
        rate: s.player.rate,
        buttons: Buttons {
            play: ok(RemoteCommand::Play) || ok(RemoteCommand::TogglePlayPause),
            pause: ok(RemoteCommand::Pause) || ok(RemoteCommand::TogglePlayPause),
            stop: ok(RemoteCommand::Pause),
            next: ok(RemoteCommand::NextTrack),
            previous: ok(RemoteCommand::PreviousTrack),
            fast_forward: ok(RemoteCommand::SkipForward),
            rewind: ok(RemoteCommand::SkipBackward),
        },
        timeline: Timeline {
            duration,
            elapsed: s.player.elapsed.unwrap_or(0.0),
            rate: s.player.rate.unwrap_or(0.0),
            anchored_at: s.player.elapsed_received_at,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    FastForward,
    Rewind,
}

/// Pause falls back to Toggle when the player only supports Toggle; Play likewise.
pub fn button_command(b: Button, s: &Snapshot) -> Option<RemoteCommand> {
    let ok = |c| AmsHub::is_supported(s, c);
    let pick = |primary: RemoteCommand| {
        if ok(primary) {
            Some(primary)
        } else if ok(RemoteCommand::TogglePlayPause) {
            Some(RemoteCommand::TogglePlayPause)
        } else {
            None
        }
    };
    match b {
        Button::Play => pick(RemoteCommand::Play),
        Button::Pause | Button::Stop => pick(RemoteCommand::Pause),
        Button::Next => Some(RemoteCommand::NextTrack),
        Button::Previous => Some(RemoteCommand::PreviousTrack),
        Button::FastForward => Some(RemoteCommand::SkipForward),
        Button::Rewind => Some(RemoteCommand::SkipBackward),
    }
}

pub fn optimistic_status(b: Button) -> Option<Status> {
    match b {
        Button::Play => Some(Status::Playing),
        Button::Pause | Button::Stop => Some(Status::Paused),
        _ => None,
    }
}

pub fn timeline_refresh(view: &SmtcView) -> Option<Duration> {
    if view.status != Status::Playing || view.timeline.duration <= 0.0 {
        return None;
    }
    Some(if (view.timeline.rate - 1.0).abs() > f64::EPSILON {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(5)
    })
}

/// Drive shuffle/repeat toward a target with Advance commands until it matches,
/// at most `MODE_CHASE_MAX` sends or `MODE_CHASE_TIMEOUT`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeChase<T: Copy + PartialEq> {
    pub target: T,
    pub sends: u32,
    pub deadline: Instant,
}

pub const MODE_CHASE_MAX: u32 = 3;
pub const MODE_CHASE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChaseStep {
    Send,
    /// Done (matched, gave up, or timed out): republish actual state.
    Finish,
    Wait,
}

impl<T: Copy + PartialEq> ModeChase<T> {
    pub fn start(target: T, now: Instant) -> Self {
        ModeChase {
            target,
            sends: 0,
            deadline: now + MODE_CHASE_TIMEOUT,
        }
    }

    /// Decide the next step given the current mode. `changed` = a notification
    /// for this mode arrived since the last step (or this is the first step).
    pub fn step(&mut self, current: Option<T>, changed: bool, now: Instant) -> ChaseStep {
        if current == Some(self.target) {
            return ChaseStep::Finish;
        }
        if now >= self.deadline || self.sends >= MODE_CHASE_MAX {
            return ChaseStep::Finish;
        }
        if self.sends == 0 || changed {
            self.sends += 1;
            self.deadline = now + MODE_CHASE_TIMEOUT;
            ChaseStep::Send
        } else {
            ChaseStep::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::model::MediaState;
    use crate::ams::parser::{parse_entity_update, parse_supported_commands};

    fn snap(pdus: &[&[u8]], supported: Option<&[u8]>) -> Snapshot {
        let mut st = MediaState::default();
        let t = Instant::now();
        for p in pdus {
            st.apply(&parse_entity_update(p).unwrap(), t);
        }
        if let Some(s) = supported {
            st.set_supported(parse_supported_commands(s));
        }
        st.link.state = LinkState::Ready;
        st.link.remote_command = true;
        Snapshot::from_state(&st, 1, None)
    }

    #[test]
    fn status_mapping() {
        assert_eq!(view(&snap(&[], None)).status, Status::Closed);
        for (pi, want) in [
            (&b"\x00\x01\x000,0,1"[..], Status::Paused),
            (b"\x00\x01\x001,1,1", Status::Playing),
            (b"\x00\x01\x002,-2,1", Status::Playing),
            (b"\x00\x01\x003,2,1", Status::Playing),
        ] {
            assert_eq!(view(&snap(&[pi], None)).status, want);
        }
        assert_eq!(
            view(&snap(&[b"\x00\x00\x00Music"], None)).status,
            Status::Paused
        );
    }

    #[test]
    fn metadata_modes_and_rate() {
        let v = view(&snap(
            &[
                b"\x02\x02\x00Title",
                b"\x02\x00\x00Artist",
                b"\x02\x01\x01Albu",
                b"\x01\x02\x001",
                b"\x01\x03\x002",
                b"\x00\x01\x001,1.5,3",
            ],
            None,
        ));
        assert_eq!(v.metadata.title, "Title");
        assert_eq!(v.metadata.artist, "Artist");
        assert_eq!(v.metadata.album, "Albu…");
        assert_eq!((v.metadata.track_number, v.metadata.track_count), (0, 0));
        let q = view(&snap(&[b"\x01\x00\x004", b"\x01\x01\x0012"], None));
        assert_eq!((q.metadata.track_number, q.metadata.track_count), (5, 12));
        assert_eq!(v.shuffle, Some(true));
        assert_eq!(v.repeat, Some(Repeat::List));
        assert_eq!(v.rate, Some(1.5));
        assert_eq!(shuffle_enabled(ShuffleMode::Off), Some(false));
        assert_eq!(shuffle_enabled(ShuffleMode::All), Some(true));
        assert_eq!(repeat_mode(RepeatMode::Off), Some(Repeat::None));
        assert_eq!(repeat_mode(RepeatMode::One), Some(Repeat::Track));
        assert_eq!(repeat_mode(RepeatMode::Unknown(7)), None);
    }

    #[test]
    fn buttons_follow_supported_set() {
        let v = view(&snap(&[], Some(&[0, 1, 3, 4, 9, 10])));
        assert_eq!(
            v.buttons,
            Buttons {
                play: true,
                pause: true,
                stop: true,
                next: true,
                previous: true,
                fast_forward: true,
                rewind: true
            }
        );
        let v = view(&snap(&[], Some(&[2])));
        assert!(v.buttons.play && v.buttons.pause && !v.buttons.stop && !v.buttons.next);
        // Never received: optimistic.
        assert!(view(&snap(&[], None)).buttons.next);
        // Empty set: nothing.
        assert_eq!(view(&snap(&[], Some(&[]))).buttons, Buttons::default());
    }

    #[test]
    fn button_mapping_with_toggle_fallback() {
        let full = snap(&[], Some(&[0, 1, 2, 3, 4, 9, 10]));
        assert_eq!(
            button_command(Button::Play, &full),
            Some(RemoteCommand::Play)
        );
        assert_eq!(
            button_command(Button::Pause, &full),
            Some(RemoteCommand::Pause)
        );
        assert_eq!(
            button_command(Button::Stop, &full),
            Some(RemoteCommand::Pause)
        );
        assert_eq!(
            button_command(Button::Next, &full),
            Some(RemoteCommand::NextTrack)
        );
        assert_eq!(
            button_command(Button::Previous, &full),
            Some(RemoteCommand::PreviousTrack)
        );
        assert_eq!(
            button_command(Button::FastForward, &full),
            Some(RemoteCommand::SkipForward)
        );
        assert_eq!(
            button_command(Button::Rewind, &full),
            Some(RemoteCommand::SkipBackward)
        );
        let toggle_only = snap(&[], Some(&[2]));
        assert_eq!(
            button_command(Button::Pause, &toggle_only),
            Some(RemoteCommand::TogglePlayPause)
        );
        assert_eq!(button_command(Button::Play, &snap(&[], Some(&[]))), None);
    }

    #[test]
    fn timeline_rules() {
        let v = view(&snap(&[b"\x02\x03\x00200", b"\x00\x01\x001,1,10"], None));
        assert_eq!(timeline_refresh(&v), Some(Duration::from_secs(5)));
        let t = v.timeline.anchored_at.unwrap();
        assert!((v.timeline.position_at(t + Duration::from_secs(2)) - 12.0).abs() < 1e-9);
        assert_eq!(v.timeline.position_at(t + Duration::from_secs(999)), 200.0);
        let v = view(&snap(&[b"\x02\x03\x00200", b"\x00\x01\x001,2,10"], None));
        assert_eq!(timeline_refresh(&v), Some(Duration::from_secs(1)));
        // Live: all-zero timeline, no refresh.
        let v = view(&snap(&[b"\x02\x03\x000", b"\x00\x01\x001,1,500"], None));
        assert_eq!(v.timeline.duration, 0.0);
        assert_eq!(v.timeline.position_at(Instant::now()), 0.0);
        assert_eq!(timeline_refresh(&v), None);
        let v = view(&snap(&[b"\x02\x03\x00200", b"\x00\x01\x000,0,10"], None));
        assert_eq!(timeline_refresh(&v), None);
    }

    #[test]
    fn mode_chase_converges_or_gives_up() {
        let t0 = Instant::now();
        let mut c = ModeChase::start(true, t0);
        assert_eq!(c.step(Some(false), false, t0), ChaseStep::Send);
        assert_eq!(c.step(Some(false), false, t0), ChaseStep::Wait);
        assert_eq!(c.step(Some(false), true, t0), ChaseStep::Send);
        assert_eq!(c.step(Some(true), true, t0), ChaseStep::Finish);

        let mut c = ModeChase::start(Repeat::Track, t0);
        for _ in 0..3 {
            assert_eq!(c.step(Some(Repeat::List), true, t0), ChaseStep::Send);
        }
        assert_eq!(c.step(Some(Repeat::List), true, t0), ChaseStep::Finish);

        let mut c = ModeChase::start(true, t0);
        assert_eq!(c.step(Some(false), false, t0), ChaseStep::Send);
        assert_eq!(
            c.step(Some(false), false, t0 + MODE_CHASE_TIMEOUT),
            ChaseStep::Finish
        );
        // Already matching: nothing sent.
        let mut c = ModeChase::start(false, t0);
        assert_eq!(c.step(Some(false), false, t0), ChaseStep::Finish);
    }
}
