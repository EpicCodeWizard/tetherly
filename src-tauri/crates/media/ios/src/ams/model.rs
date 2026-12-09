//! Typed now-playing state and change tracking.
//! A repeated identical value yields an empty `ChangeSet` and allocates nothing.

use super::parser::{
    decode_text, parse_nonneg_f64, parse_playback_info, parse_u32, parse_u8, CommandSet,
    EntityUpdate,
};
use super::protocol::{
    Attribute, PlaybackState, PlayerAttr, QueueAttr, RepeatMode, ShuffleMode, TrackAttr,
};
use serde::Serialize;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeSet(u32);

macro_rules! changes {
    ($($name:ident = $bit:literal => $s:literal),+ $(,)?) => {
        impl ChangeSet {
            $(pub const $name: ChangeSet = ChangeSet(1 << $bit);)+

            const NAMES: &'static [(ChangeSet, &'static str)] = &[$((ChangeSet::$name, $s)),+];
        }
    };
}

changes!(
    PLAYER_NAME = 0 => "player_name",
    PLAYBACK_STATE = 1 => "playback_state",
    PLAYBACK_RATE = 2 => "playback_rate",
    ELAPSED = 3 => "elapsed",
    VOLUME = 4 => "volume",
    QUEUE_INDEX = 5 => "queue_index",
    QUEUE_COUNT = 6 => "queue_count",
    SHUFFLE = 7 => "shuffle_mode",
    REPEAT = 8 => "repeat_mode",
    ARTIST = 9 => "artist",
    ALBUM = 10 => "album",
    TITLE = 11 => "title",
    DURATION = 12 => "duration",
    SUPPORTED_COMMANDS = 13 => "supported_commands",
    LINK = 14 => "link",
    TRUNCATION = 15 => "truncation",
    UNKNOWN_ATTRIBUTE = 16 => "unknown_attribute",
);

impl ChangeSet {
    pub const EMPTY: ChangeSet = ChangeSet(0);
    pub const TRACK_IDENTITY: ChangeSet = ChangeSet(Self::ARTIST.0 | Self::ALBUM.0 | Self::TITLE.0);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn intersects(self, other: ChangeSet) -> bool {
        self.0 & other.0 != 0
    }

    #[cfg(test)]
    pub const fn contains(self, other: ChangeSet) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn names(self) -> impl Iterator<Item = &'static str> {
        ChangeSet::NAMES
            .iter()
            .filter(move |(c, _)| self.intersects(*c))
            .map(|(_, n)| *n)
    }
}

impl std::ops::BitOr for ChangeSet {
    type Output = ChangeSet;
    fn bitor(self, rhs: ChangeSet) -> ChangeSet {
        ChangeSet(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for ChangeSet {
    fn bitor_assign(&mut self, rhs: ChangeSet) {
        self.0 |= rhs.0;
    }
}

impl Serialize for ChangeSet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.names())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Player {
    /// Localized app name of the active player.
    pub name: Option<String>,
    pub state: Option<PlaybackState>,
    pub rate: Option<f64>,
    /// Elapsed seconds as of `elapsed_received_at`.
    pub elapsed: Option<f64>,
    #[serde(skip)]
    pub elapsed_received_at: Option<Instant>,
    /// 0.0..=1.0.
    pub volume: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Queue {
    pub index: Option<u32>,
    pub count: Option<u32>,
    pub shuffle: Option<ShuffleMode>,
    pub repeat: Option<RepeatMode>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Track {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    /// Seconds; 0 or absent for live streams.
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    #[default]
    Disconnected,
    /// Connected; discovering / subscribing AMS.
    Connecting,
    /// Connected, but the phone exposes no AMS service.
    NoMediaService,
    /// Subscribed and registered.
    Ready,
}

/// Lives with the GATT client, which reads it from Windows.
pub use bluetooth::ancs::ams_link::ConnParams;

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct LinkMeta {
    pub state: LinkState,
    /// The name the phone reports for itself; names the flyout.
    pub phone_name: Option<String>,
    pub mtu: u16,
    pub conn: Option<ConnParams>,
    /// ThroughputOptimized currently requested.
    pub low_latency: bool,
    pub remote_command: bool,
    pub entity_update: bool,
    pub entity_attribute: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AttrMeta {
    /// Bumped per notification; read-backs from an older generation are discarded.
    #[serde(skip)]
    pub generation: u32,
    /// The current value is a truncated prefix awaiting read-back.
    pub truncated: bool,
}

/// Raw value of a reserved entity/attribute, kept for the side channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnknownAttr {
    pub entity: u8,
    pub attribute: u8,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ModelStats {
    pub invalid_utf8: u64,
    pub truncated_values: u64,
    pub reserved_flag_updates: u64,
    pub unknown_attributes: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaState {
    pub player: Player,
    pub queue: Queue,
    pub track: Track,
    /// `None` until the phone has sent a Remote Command notification.
    pub supported: Option<CommandSet>,
    pub link: LinkMeta,
    /// Indexed `[entity][attribute]` for the 3 × 4 defined pairs.
    pub meta: [[AttrMeta; 4]; 3],
    pub unknown: Vec<UnknownAttr>,
    pub stats: ModelStats,
}

fn set_opt<T: PartialEq>(slot: &mut Option<T>, new: Option<T>) -> bool {
    if *slot != new {
        *slot = new;
        true
    } else {
        false
    }
}

/// Allocates only when the text changed and the old buffer is too small.
/// Empty means absent.
fn set_text(slot: &mut Option<String>, new: &str) -> bool {
    if new.is_empty() {
        return slot.take().is_some();
    }
    match slot {
        Some(cur) if cur == new => false,
        Some(cur) => {
            cur.clear();
            cur.push_str(new);
            true
        }
        None => {
            *slot = Some(new.to_owned());
            true
        }
    }
}

impl MediaState {
    fn pair_index(entity: u8, attribute: u8) -> Option<(usize, usize)> {
        let e = entity as usize;
        let a = attribute as usize;
        let defined = match e {
            0 => a <= 2,
            1 | 2 => a <= 3,
            _ => false,
        };
        defined.then_some((e, a))
    }

    pub fn generation(&self, entity: u8, attribute: u8) -> Option<u32> {
        Self::pair_index(entity, attribute).map(|(e, a)| self.meta[e][a].generation)
    }

    #[cfg(test)]
    pub fn is_truncated(&self, entity: u8, attribute: u8) -> bool {
        Self::pair_index(entity, attribute).is_some_and(|(e, a)| self.meta[e][a].truncated)
    }

    /// `t_rx` is the monotonic receive time, the anchor for elapsed extrapolation.
    pub fn apply(&mut self, upd: &EntityUpdate<'_>, t_rx: Instant) -> ChangeSet {
        if upd.flags.reserved_bits() != 0 {
            self.stats.reserved_flag_updates += 1;
        }
        let truncated = upd.truncated();
        if truncated {
            self.stats.truncated_values += 1;
        }
        if let Some((e, a)) = Self::pair_index(upd.entity_id, upd.attribute_id) {
            let m = &mut self.meta[e][a];
            m.generation = m.generation.wrapping_add(1);
        }
        self.apply_value(upd.entity_id, upd.attribute_id, upd.value, truncated, t_rx)
    }

    /// Applies a read-back unless the pair changed since `generation`; `None` when stale.
    pub fn apply_readback(
        &mut self,
        entity: u8,
        attribute: u8,
        generation: u32,
        value: &[u8],
        t_rx: Instant,
    ) -> Option<ChangeSet> {
        if self.generation(entity, attribute)? != generation {
            return None;
        }
        Some(self.apply_value(entity, attribute, value, false, t_rx))
    }

    fn apply_value(
        &mut self,
        entity: u8,
        attribute: u8,
        value: &[u8],
        truncated: bool,
        t_rx: Instant,
    ) -> ChangeSet {
        let mut ch = ChangeSet::EMPTY;
        let attr = Attribute::from_ids(entity, attribute);

        // numeric attributes are ASCII, so an invalid byte just fails to parse
        let text = decode_text(value, truncated);
        if text.lossy {
            self.stats.invalid_utf8 += 1;
        }
        let s: &str = &text.text;

        match attr {
            Attribute::Player(PlayerAttr::Name) => {
                if set_text(&mut self.player.name, s) {
                    ch |= ChangeSet::PLAYER_NAME;
                }
            }
            Attribute::Player(PlayerAttr::PlaybackInfo) => {
                ch |= self.apply_playback_info(s, t_rx);
            }
            Attribute::Player(PlayerAttr::Volume) => {
                let v = super::parser::parse_f64(s).map(|v| v.clamp(0.0, 1.0) as f32);
                if set_opt(&mut self.player.volume, v) {
                    ch |= ChangeSet::VOLUME;
                }
            }
            Attribute::Queue(QueueAttr::Index) => {
                if set_opt(&mut self.queue.index, parse_u32(s)) {
                    ch |= ChangeSet::QUEUE_INDEX;
                }
            }
            Attribute::Queue(QueueAttr::Count) => {
                if set_opt(&mut self.queue.count, parse_u32(s)) {
                    ch |= ChangeSet::QUEUE_COUNT;
                }
            }
            Attribute::Queue(QueueAttr::ShuffleMode) => {
                if set_opt(
                    &mut self.queue.shuffle,
                    parse_u8(s).map(ShuffleMode::from_u8),
                ) {
                    ch |= ChangeSet::SHUFFLE;
                }
            }
            Attribute::Queue(QueueAttr::RepeatMode) => {
                if set_opt(&mut self.queue.repeat, parse_u8(s).map(RepeatMode::from_u8)) {
                    ch |= ChangeSet::REPEAT;
                }
            }
            Attribute::Track(TrackAttr::Artist) => {
                if set_text(&mut self.track.artist, s) {
                    ch |= ChangeSet::ARTIST;
                }
            }
            Attribute::Track(TrackAttr::Album) => {
                if set_text(&mut self.track.album, s) {
                    ch |= ChangeSet::ALBUM;
                }
            }
            Attribute::Track(TrackAttr::Title) => {
                if set_text(&mut self.track.title, s) {
                    ch |= ChangeSet::TITLE;
                }
            }
            Attribute::Track(TrackAttr::Duration) => {
                if set_opt(&mut self.track.duration, parse_nonneg_f64(s)) {
                    ch |= ChangeSet::DURATION;
                }
            }
            Attribute::Player(PlayerAttr::Unknown(_))
            | Attribute::Queue(QueueAttr::Unknown(_))
            | Attribute::Track(TrackAttr::Unknown(_))
            | Attribute::Unknown { .. } => {
                return self.apply_unknown(entity, attribute, value);
            }
        }

        if let Some((e, a)) = Self::pair_index(entity, attribute) {
            let m = &mut self.meta[e][a];
            if m.truncated != truncated {
                m.truncated = truncated;
                ch |= ChangeSet::TRUNCATION;
            }
        }
        ch
    }

    fn apply_playback_info(&mut self, s: &str, t_rx: Instant) -> ChangeSet {
        let mut ch = ChangeSet::EMPTY;
        let pi = parse_playback_info(s);
        let p = &mut self.player;
        if set_opt(&mut p.state, pi.state) {
            ch |= ChangeSet::PLAYBACK_STATE;
        }
        if set_opt(&mut p.rate, pi.rate) {
            ch |= ChangeSet::PLAYBACK_RATE;
        }
        let moving = pi.rate.is_some_and(|r| r != 0.0);
        // a new elapsed is always a change; with rate != 0 even an identical one is a fresh
        // anchor (it moved back relative to extrapolation). paused + identical is a no-op
        if set_opt(&mut p.elapsed, pi.elapsed) || (moving && pi.elapsed.is_some()) {
            ch |= ChangeSet::ELAPSED;
        }
        p.elapsed_received_at = pi.elapsed.map(|_| t_rx);
        ch
    }

    fn apply_unknown(&mut self, entity: u8, attribute: u8, value: &[u8]) -> ChangeSet {
        self.stats.unknown_attributes += 1;
        if let Some(u) = self
            .unknown
            .iter_mut()
            .find(|u| u.entity == entity && u.attribute == attribute)
        {
            if u.value == value {
                return ChangeSet::EMPTY;
            }
            u.value.clear();
            u.value.extend_from_slice(value);
        } else {
            self.unknown.push(UnknownAttr {
                entity,
                attribute,
                value: value.to_vec(),
            });
        }
        ChangeSet::UNKNOWN_ATTRIBUTE
    }

    pub fn set_supported(&mut self, set: CommandSet) -> ChangeSet {
        if self.supported == Some(set) {
            ChangeSet::EMPTY
        } else {
            self.supported = Some(set);
            ChangeSet::SUPPORTED_COMMANDS
        }
    }

    /// `elapsed + (now - t_received) * rate`, clamped to `[0, duration]` when duration > 0.
    #[cfg(test)]
    pub fn position_at(&self, now: Instant) -> Option<f64> {
        let elapsed = self.player.elapsed?;
        let rate = self.player.rate.unwrap_or(0.0);
        let since = self
            .player
            .elapsed_received_at
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        let mut pos = (elapsed + since * rate).max(0.0);
        if let Some(d) = self.track.duration.filter(|d| *d > 0.0) {
            pos = pos.min(d);
        }
        Some(pos)
    }

    /// Reset everything learned from the phone (link loss); link meta is the caller's.
    pub fn clear_media(&mut self) -> ChangeSet {
        let before = self.clone();
        self.player = Player::default();
        self.queue = Queue::default();
        self.track = Track::default();
        self.supported = None;
        self.meta = Default::default();
        self.unknown.clear();
        let mut ch = ChangeSet::EMPTY;
        if before.player != self.player {
            ch |= ChangeSet::PLAYER_NAME | ChangeSet::PLAYBACK_STATE | ChangeSet::ELAPSED;
        }
        if before.queue != self.queue {
            ch |= ChangeSet::QUEUE_INDEX | ChangeSet::SHUFFLE | ChangeSet::REPEAT;
        }
        if before.track != self.track {
            ch |= ChangeSet::TRACK_IDENTITY | ChangeSet::DURATION;
        }
        if before.supported.is_some() {
            ch |= ChangeSet::SUPPORTED_COMMANDS;
        }
        ch
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Snapshot {
    pub seq: u64,
    pub link: LinkMeta,
    pub player: Player,
    pub queue: Queue,
    pub track: Track,
    /// Empty when unknown; see `supported_received`.
    pub supported_commands: CommandSet,
    pub supported_received: bool,
    /// Pairs whose value is currently a truncated prefix, e.g. `"track.title"`.
    pub truncated: Vec<&'static str>,
    pub unknown: Vec<UnknownAttr>,
    pub stats: ModelStats,
    /// Monotonic receive time of the notification that produced this snapshot.
    #[serde(skip)]
    pub rx_at: Option<Instant>,
}

const PAIR_NAMES: [[&str; 4]; 3] = [
    ["player.name", "player.playback_info", "player.volume", ""],
    [
        "queue.index",
        "queue.count",
        "queue.shuffle_mode",
        "queue.repeat_mode",
    ],
    [
        "track.artist",
        "track.album",
        "track.title",
        "track.duration",
    ],
];

impl Snapshot {
    pub fn from_state(s: &MediaState, seq: u64, rx_at: Option<Instant>) -> Self {
        let mut truncated = Vec::new();
        for (e, row) in s.meta.iter().enumerate() {
            for (a, m) in row.iter().enumerate() {
                if m.truncated {
                    truncated.push(PAIR_NAMES[e][a]);
                }
            }
        }
        Snapshot {
            seq,
            link: s.link.clone(),
            player: s.player.clone(),
            queue: s.queue.clone(),
            track: s.track.clone(),
            supported_commands: s.supported.unwrap_or_default(),
            supported_received: s.supported.is_some(),
            truncated,
            unknown: s.unknown.clone(),
            stats: s.stats,
            rx_at,
        }
    }

    pub fn has_player(&self) -> bool {
        self.player.name.is_some() || self.player.state.is_some()
    }

    pub fn is_truncated(&self, pair: &str) -> bool {
        self.truncated.contains(&pair)
    }

    /// Display text with an ellipsis while the value is a truncated prefix.
    pub fn display(&self, value: &Option<String>, pair: &str) -> String {
        match value {
            Some(v) if self.is_truncated(pair) => format!("{v}…"),
            Some(v) => v.clone(),
            None => String::new(),
        }
    }

    pub fn position_at(&self, now: Instant) -> Option<f64> {
        let elapsed = self.player.elapsed?;
        let rate = self.player.rate.unwrap_or(0.0);
        let since = self
            .player
            .elapsed_received_at
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        let mut pos = (elapsed + since * rate).max(0.0);
        if let Some(d) = self.track.duration.filter(|d| *d > 0.0) {
            pos = pos.min(d);
        }
        Some(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::parser::{parse_entity_update, parse_supported_commands};
    use std::time::Duration;

    fn upd(state: &mut MediaState, pdu: &[u8]) -> ChangeSet {
        state.apply(&parse_entity_update(pdu).unwrap(), Instant::now())
    }

    fn pdu(e: u8, a: u8, flags: u8, v: &str) -> Vec<u8> {
        let mut p = vec![e, a, flags];
        p.extend_from_slice(v.as_bytes());
        p
    }

    #[test]
    fn all_eleven_attributes_land() {
        let mut s = MediaState::default();
        let t = Instant::now();
        let cases: &[(u8, u8, &str, ChangeSet)] = &[
            (0, 0, "Music", ChangeSet::PLAYER_NAME),
            (
                0,
                1,
                "1,1.0,10.5",
                ChangeSet(
                    ChangeSet::PLAYBACK_STATE.0 | ChangeSet::PLAYBACK_RATE.0 | ChangeSet::ELAPSED.0,
                ),
            ),
            (0, 2, "0.5", ChangeSet::VOLUME),
            (1, 0, "3", ChangeSet::QUEUE_INDEX),
            (1, 1, "12", ChangeSet::QUEUE_COUNT),
            (1, 2, "2", ChangeSet::SHUFFLE),
            (1, 3, "1", ChangeSet::REPEAT),
            (2, 0, "Artist", ChangeSet::ARTIST),
            (2, 1, "Album", ChangeSet::ALBUM),
            (2, 2, "Title", ChangeSet::TITLE),
            (2, 3, "245.3", ChangeSet::DURATION),
        ];
        for (e, a, v, want) in cases {
            let ch = s.apply(&parse_entity_update(&pdu(*e, *a, 0, v)).unwrap(), t);
            assert_eq!(ch, *want, "pair {e},{a}");
        }
        assert_eq!(s.player.name.as_deref(), Some("Music"));
        assert_eq!(s.player.state, Some(PlaybackState::Playing));
        assert_eq!(s.player.rate, Some(1.0));
        assert_eq!(s.player.elapsed, Some(10.5));
        assert_eq!(s.player.elapsed_received_at, Some(t));
        assert_eq!(s.player.volume, Some(0.5));
        assert_eq!(s.queue.index, Some(3));
        assert_eq!(s.queue.count, Some(12));
        assert_eq!(s.queue.shuffle, Some(ShuffleMode::All));
        assert_eq!(s.queue.repeat, Some(RepeatMode::One));
        assert_eq!(s.track.artist.as_deref(), Some("Artist"));
        assert_eq!(s.track.album.as_deref(), Some("Album"));
        assert_eq!(s.track.title.as_deref(), Some("Title"));
        assert_eq!(s.track.duration, Some(245.3));
    }

    #[test]
    fn noop_updates_are_empty() {
        let mut s = MediaState::default();
        for p in [
            pdu(2, 2, 0, "Same"),
            pdu(0, 1, 0, "0,0.0,5"),
            pdu(1, 2, 0, "1"),
            pdu(0, 2, 0, "0.25"),
        ] {
            assert!(!upd(&mut s, &p).is_empty());
            assert!(upd(&mut s, &p).is_empty(), "{p:?}");
        }
    }

    #[test]
    fn moving_playback_info_reanchors() {
        let mut s = MediaState::default();
        upd(&mut s, &pdu(0, 1, 0, "1,1.0,5"));
        assert_eq!(upd(&mut s, &pdu(0, 1, 0, "1,1.0,5")), ChangeSet::ELAPSED);
    }

    #[test]
    fn empty_values_clear() {
        let mut s = MediaState::default();
        upd(&mut s, &pdu(2, 2, 0, "T"));
        upd(&mut s, &pdu(0, 1, 0, "1,1,1"));
        assert_eq!(upd(&mut s, &pdu(2, 2, 0, "")), ChangeSet::TITLE);
        assert_eq!(s.track.title, None);
        upd(&mut s, &pdu(0, 1, 0, ""));
        assert_eq!(s.player.state, None);
        assert_eq!(s.player.elapsed_received_at, None);
        // Empty Player.Name.
        assert!(upd(&mut s, &pdu(0, 0, 0, "")).is_empty());
        assert_eq!(s.player.name, None);
    }

    #[test]
    fn truncation_and_readback_generation() {
        let mut s = MediaState::default();
        let ch = upd(&mut s, &pdu(2, 2, 1, "A very long tit"));
        assert!(ch.contains(ChangeSet::TITLE | ChangeSet::TRUNCATION));
        assert!(s.is_truncated(2, 2));
        let g = s.generation(2, 2).unwrap();
        let t = Instant::now();
        // Read-back with the current generation lands and clears the flag.
        let ch = s
            .apply_readback(2, 2, g, b"A very long title indeed", t)
            .unwrap();
        assert!(ch.contains(ChangeSet::TITLE | ChangeSet::TRUNCATION));
        assert!(!s.is_truncated(2, 2));
        assert_eq!(s.track.title.as_deref(), Some("A very long title indeed"));
        // A newer notification makes an in-flight read-back stale.
        upd(&mut s, &pdu(2, 2, 1, "Next song tru"));
        assert_eq!(s.apply_readback(2, 2, g, b"stale", t), None);
        assert_eq!(s.track.title.as_deref(), Some("Next song tru"));
        assert_eq!(s.stats.truncated_values, 2);
        let snap = Snapshot::from_state(&s, 1, None);
        assert_eq!(snap.truncated, vec!["track.title"]);
        assert_eq!(
            snap.display(&snap.track.title, "track.title"),
            "Next song tru…"
        );
    }

    #[test]
    fn title_exactly_at_mtu_boundary_without_flag_is_complete() {
        let mut s = MediaState::default();
        let v = "x".repeat(super::super::protocol::max_value_len(23));
        upd(&mut s, &pdu(2, 2, 0, &v));
        assert!(!s.is_truncated(2, 2));
        assert_eq!(s.track.title.as_deref(), Some(v.as_str()));
    }

    #[test]
    fn truncated_utf8_split() {
        let mut s = MediaState::default();
        let mut p = vec![2, 0, 1];
        p.extend_from_slice(&"ab🎵".as_bytes()[..4]);
        upd(&mut s, &p);
        assert_eq!(s.track.artist.as_deref(), Some("ab"));
        assert_eq!(s.stats.invalid_utf8, 0);
        let mut p = vec![2, 0, 0, b'a', 0xFF];
        upd(&mut s, &p);
        assert_eq!(s.stats.invalid_utf8, 1);
        p[3] = b'b';
        upd(&mut s, &p);
        assert_eq!(s.track.artist.as_deref(), Some("b\u{FFFD}"));
    }

    #[test]
    fn reserved_ids_and_flags() {
        let mut s = MediaState::default();
        assert_eq!(upd(&mut s, &[9, 1, 0, 1, 2]), ChangeSet::UNKNOWN_ATTRIBUTE);
        assert!(upd(&mut s, &[9, 1, 0, 1, 2]).is_empty());
        assert_eq!(upd(&mut s, &[0, 3, 0, 7]), ChangeSet::UNKNOWN_ATTRIBUTE);
        assert_eq!(s.unknown.len(), 2);
        upd(&mut s, &pdu(2, 2, 0x82, "x"));
        assert_eq!(s.stats.reserved_flag_updates, 1);
        assert_eq!(s.generation(9, 1), None);
    }

    #[test]
    fn negative_and_nan_values() {
        let mut s = MediaState::default();
        upd(&mut s, &pdu(2, 3, 0, "-5"));
        assert_eq!(s.track.duration, None);
        upd(&mut s, &pdu(0, 2, 0, "NaN"));
        assert_eq!(s.player.volume, None);
        upd(&mut s, &pdu(0, 2, 0, "1.7"));
        assert_eq!(s.player.volume, Some(1.0));
        upd(&mut s, &pdu(1, 0, 0, "-1"));
        assert_eq!(s.queue.index, None);
    }

    #[test]
    fn position_extrapolation() {
        let mut s = MediaState::default();
        let t0 = Instant::now();
        s.apply(&parse_entity_update(&pdu(2, 3, 0, "100")).unwrap(), t0);
        s.apply(&parse_entity_update(&pdu(0, 1, 0, "1,2.0,10")).unwrap(), t0);
        let p = s.position_at(t0 + Duration::from_secs(3)).unwrap();
        assert!((p - 16.0).abs() < 1e-9);
        // Clamped to duration.
        assert_eq!(s.position_at(t0 + Duration::from_secs(1000)), Some(100.0));
        // Rate 0 while Playing: position holds.
        s.apply(&parse_entity_update(&pdu(0, 1, 0, "1,0,10")).unwrap(), t0);
        assert_eq!(s.position_at(t0 + Duration::from_secs(5)), Some(10.0));
        // Live stream (duration 0) is not clamped from above.
        s.apply(&parse_entity_update(&pdu(2, 3, 0, "0")).unwrap(), t0);
        s.apply(&parse_entity_update(&pdu(0, 1, 0, "1,1,500")).unwrap(), t0);
        assert_eq!(s.position_at(t0 + Duration::from_secs(1)), Some(501.0));
        // Rewinding never goes below zero.
        s.apply(&parse_entity_update(&pdu(0, 1, 0, "2,-10,5")).unwrap(), t0);
        assert_eq!(s.position_at(t0 + Duration::from_secs(1)), Some(0.0));
        let snap = Snapshot::from_state(&s, 0, None);
        assert_eq!(snap.position_at(t0 + Duration::from_secs(1)), Some(0.0));
    }

    #[test]
    fn track_change_does_not_guess_elapsed() {
        let mut s = MediaState::default();
        upd(&mut s, &pdu(0, 1, 0, "1,1,50"));
        upd(&mut s, &pdu(2, 2, 0, "Song A"));
        let ch = upd(&mut s, &pdu(2, 2, 0, "Song B"));
        assert_eq!(ch, ChangeSet::TITLE);
        assert_eq!(s.player.elapsed, Some(50.0));
    }

    #[test]
    fn supported_set_changes() {
        let mut s = MediaState::default();
        assert_eq!(
            s.set_supported(parse_supported_commands(&[0, 1])),
            ChangeSet::SUPPORTED_COMMANDS
        );
        assert!(s
            .set_supported(parse_supported_commands(&[1, 0]))
            .is_empty());
        assert_eq!(
            s.set_supported(parse_supported_commands(&[])),
            ChangeSet::SUPPORTED_COMMANDS
        );
        assert_eq!(s.supported, Some(CommandSet::empty()));
    }

    #[test]
    fn changeset_names_and_serde() {
        let c = ChangeSet::TITLE | ChangeSet::ELAPSED;
        assert_eq!(c.names().collect::<Vec<_>>(), vec!["elapsed", "title"]);
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"["elapsed","title"]"#);
        assert!(ChangeSet::TRACK_IDENTITY.contains(ChangeSet::ALBUM));
    }

    #[test]
    fn clear_media_reports_changes() {
        let mut s = MediaState::default();
        assert!(s.clear_media().is_empty());
        upd(&mut s, &pdu(2, 2, 0, "x"));
        assert!(s.clear_media().contains(ChangeSet::TITLE));
        assert_eq!(s, MediaState::default());
    }
}
