//! Apple Media Service wire protocol (Apple Media Service Reference v1.1.1).
//! Reserved IDs survive a round trip as `Unknown(u8)`. No WinRT here.

use std::fmt;

/// GATT UUIDs and ATT error codes; they live with the GATT client.
pub use bluetooth::ancs::ams_ids::{att, uuid};

/// Entity Update notification header: EntityID, AttributeID, Flags.
pub const ENTITY_UPDATE_HEADER: usize = 3;

/// Largest Entity Update value for an ATT MTU (3-byte ATT + 3-byte AMS header).
pub fn max_value_len(att_mtu: u16) -> usize {
    (att_mtu as usize).saturating_sub(6)
}

macro_rules! u8_enum {
    ($(#[$m:meta])* $name:ident { $($var:ident = $val:literal => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($var,)+
            Unknown(u8),
        }

        // Uniform generated API; not every enum uses every helper.
        #[allow(dead_code)]
        impl $name {
            pub const fn from_u8(v: u8) -> Self {
                match v {
                    $($val => $name::$var,)+
                    other => $name::Unknown(other),
                }
            }

            pub const fn to_u8(self) -> u8 {
                match self {
                    $($name::$var => $val,)+
                    $name::Unknown(v) => v,
                }
            }

            /// Stable lowercase name used in logs and the side-channel JSON.
            pub fn name(self) -> std::borrow::Cow<'static, str> {
                match self {
                    $($name::$var => std::borrow::Cow::Borrowed($s),)+
                    $name::Unknown(v) => std::borrow::Cow::Owned(format!("unknown_{v}")),
                }
            }

            pub fn from_name(s: &str) -> Option<Self> {
                match s {
                    $($s => Some($name::$var),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.name())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.name())
            }
        }
    };
}

u8_enum!(
    RemoteCommand {
        Play = 0 => "play",
        Pause = 1 => "pause",
        TogglePlayPause = 2 => "toggle",
        NextTrack = 3 => "next",
        PreviousTrack = 4 => "previous",
        VolumeUp = 5 => "volume_up",
        VolumeDown = 6 => "volume_down",
        AdvanceRepeatMode = 7 => "advance_repeat",
        AdvanceShuffleMode = 8 => "advance_shuffle",
        SkipForward = 9 => "skip_forward",
        SkipBackward = 10 => "skip_backward",
        LikeTrack = 11 => "like",
        DislikeTrack = 12 => "dislike",
        BookmarkTrack = 13 => "bookmark",
    }
);

impl RemoteCommand {
    /// Every defined command, in ID order.
    pub const ALL: [RemoteCommand; 14] = [
        RemoteCommand::Play,
        RemoteCommand::Pause,
        RemoteCommand::TogglePlayPause,
        RemoteCommand::NextTrack,
        RemoteCommand::PreviousTrack,
        RemoteCommand::VolumeUp,
        RemoteCommand::VolumeDown,
        RemoteCommand::AdvanceRepeatMode,
        RemoteCommand::AdvanceShuffleMode,
        RemoteCommand::SkipForward,
        RemoteCommand::SkipBackward,
        RemoteCommand::LikeTrack,
        RemoteCommand::DislikeTrack,
        RemoteCommand::BookmarkTrack,
    ];

    pub const fn encode(self) -> [u8; 1] {
        [self.to_u8()]
    }

    /// Play/Pause/Toggle are never dropped from the command queue.
    pub const fn is_transport(self) -> bool {
        matches!(
            self,
            RemoteCommand::Play | RemoteCommand::Pause | RemoteCommand::TogglePlayPause
        )
    }

    pub const fn is_volume(self) -> bool {
        matches!(self, RemoteCommand::VolumeUp | RemoteCommand::VolumeDown)
    }
}

u8_enum!(
    EntityId {
        Player = 0 => "player",
        Queue = 1 => "queue",
        Track = 2 => "track",
    }
);

u8_enum!(
    PlayerAttr {
        Name = 0 => "name",
        PlaybackInfo = 1 => "playback_info",
        Volume = 2 => "volume",
    }
);

u8_enum!(
    QueueAttr {
        Index = 0 => "index",
        Count = 1 => "count",
        ShuffleMode = 2 => "shuffle_mode",
        RepeatMode = 3 => "repeat_mode",
    }
);

u8_enum!(
    TrackAttr {
        Artist = 0 => "artist",
        Album = 1 => "album",
        Title = 2 => "title",
        Duration = 3 => "duration",
    }
);

u8_enum!(
    PlaybackState {
        Paused = 0 => "paused",
        Playing = 1 => "playing",
        Rewinding = 2 => "rewinding",
        FastForwarding = 3 => "fast_forwarding",
    }
);

u8_enum!(
    ShuffleMode {
        Off = 0 => "off",
        One = 1 => "one",
        All = 2 => "all",
    }
);

u8_enum!(
    RepeatMode {
        Off = 0 => "off",
        One = 1 => "one",
        All = 2 => "all",
    }
);

/// A reserved entity keeps both raw bytes; a reserved attribute of a known entity
/// becomes that entity's `Unknown(u8)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Attribute {
    Player(PlayerAttr),
    Queue(QueueAttr),
    Track(TrackAttr),
    Unknown { entity: u8, attribute: u8 },
}

impl Attribute {
    pub const fn from_ids(entity: u8, attribute: u8) -> Self {
        match EntityId::from_u8(entity) {
            EntityId::Player => Attribute::Player(PlayerAttr::from_u8(attribute)),
            EntityId::Queue => Attribute::Queue(QueueAttr::from_u8(attribute)),
            EntityId::Track => Attribute::Track(TrackAttr::from_u8(attribute)),
            EntityId::Unknown(_) => Attribute::Unknown { entity, attribute },
        }
    }
}

/// The Entity Update flags byte. Bit 0 = Truncated; bits 1-7 reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EntityUpdateFlags(pub u8);

impl EntityUpdateFlags {
    pub const TRUNCATED: u8 = 0x01;
    pub const RESERVED_MASK: u8 = 0xFE;

    pub const fn truncated(self) -> bool {
        self.0 & Self::TRUNCATED != 0
    }

    pub const fn reserved_bits(self) -> u8 {
        self.0 & Self::RESERVED_MASK
    }
}

pub const REGISTER_PLAYER: [u8; 4] = [0x00, 0x00, 0x01, 0x02];
pub const REGISTER_QUEUE: [u8; 5] = [0x01, 0x00, 0x01, 0x02, 0x03];
pub const REGISTER_TRACK: [u8; 5] = [0x02, 0x00, 0x01, 0x02, 0x03];

/// The three registration writes, Player → Queue → Track.
pub const REGISTRATIONS: [&[u8]; 3] = [&REGISTER_PLAYER, &REGISTER_QUEUE, &REGISTER_TRACK];

#[cfg(test)]
pub fn encode_registration(entity: EntityId, attributes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + attributes.len());
    v.push(entity.to_u8());
    v.extend_from_slice(attributes);
    v
}

/// The Entity Attribute write that selects a pair for a full-value read-back.
pub const fn encode_entity_attribute_request(entity: u8, attribute: u8) -> [u8; 2] {
    [entity, attribute]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_command_ids_match_spec_table() {
        let table: [(u8, RemoteCommand); 14] = [
            (0, RemoteCommand::Play),
            (1, RemoteCommand::Pause),
            (2, RemoteCommand::TogglePlayPause),
            (3, RemoteCommand::NextTrack),
            (4, RemoteCommand::PreviousTrack),
            (5, RemoteCommand::VolumeUp),
            (6, RemoteCommand::VolumeDown),
            (7, RemoteCommand::AdvanceRepeatMode),
            (8, RemoteCommand::AdvanceShuffleMode),
            (9, RemoteCommand::SkipForward),
            (10, RemoteCommand::SkipBackward),
            (11, RemoteCommand::LikeTrack),
            (12, RemoteCommand::DislikeTrack),
            (13, RemoteCommand::BookmarkTrack),
        ];
        for (id, cmd) in table {
            assert_eq!(RemoteCommand::from_u8(id), cmd);
            assert_eq!(cmd.to_u8(), id);
            assert_eq!(cmd.encode(), [id]);
            assert_eq!(RemoteCommand::from_name(&cmd.name()), Some(cmd));
        }
        assert_eq!(RemoteCommand::ALL.map(|c| c.to_u8()), table.map(|(i, _)| i));
    }

    #[test]
    fn reserved_ids_are_preserved() {
        for v in 14..=255u8 {
            assert_eq!(RemoteCommand::from_u8(v), RemoteCommand::Unknown(v));
            assert_eq!(RemoteCommand::from_u8(v).to_u8(), v);
        }
        for v in 3..=255u8 {
            assert_eq!(EntityId::from_u8(v).to_u8(), v);
            assert!(matches!(EntityId::from_u8(v), EntityId::Unknown(_)));
        }
        assert_eq!(PlayerAttr::from_u8(3), PlayerAttr::Unknown(3));
        assert_eq!(QueueAttr::from_u8(4), QueueAttr::Unknown(4));
        assert_eq!(TrackAttr::from_u8(4), TrackAttr::Unknown(4));
        assert_eq!(PlaybackState::from_u8(4), PlaybackState::Unknown(4));
        assert_eq!(ShuffleMode::from_u8(3), ShuffleMode::Unknown(3));
        assert_eq!(RepeatMode::from_u8(9).name(), "unknown_9");
    }

    #[test]
    fn entity_and_attribute_tables() {
        assert_eq!(EntityId::from_u8(0), EntityId::Player);
        assert_eq!(EntityId::from_u8(1), EntityId::Queue);
        assert_eq!(EntityId::from_u8(2), EntityId::Track);
        assert_eq!(
            Attribute::from_ids(0, 1),
            Attribute::Player(PlayerAttr::PlaybackInfo)
        );
        assert_eq!(
            Attribute::from_ids(0, 2),
            Attribute::Player(PlayerAttr::Volume)
        );
        assert_eq!(
            Attribute::from_ids(1, 0),
            Attribute::Queue(QueueAttr::Index)
        );
        assert_eq!(
            Attribute::from_ids(1, 1),
            Attribute::Queue(QueueAttr::Count)
        );
        assert_eq!(
            Attribute::from_ids(1, 2),
            Attribute::Queue(QueueAttr::ShuffleMode)
        );
        assert_eq!(
            Attribute::from_ids(1, 3),
            Attribute::Queue(QueueAttr::RepeatMode)
        );
        assert_eq!(
            Attribute::from_ids(2, 0),
            Attribute::Track(TrackAttr::Artist)
        );
        assert_eq!(
            Attribute::from_ids(2, 1),
            Attribute::Track(TrackAttr::Album)
        );
        assert_eq!(
            Attribute::from_ids(2, 2),
            Attribute::Track(TrackAttr::Title)
        );
        assert_eq!(
            Attribute::from_ids(2, 3),
            Attribute::Track(TrackAttr::Duration)
        );
        assert_eq!(
            Attribute::from_ids(7, 1),
            Attribute::Unknown {
                entity: 7,
                attribute: 1
            }
        );
        assert_eq!(PlaybackState::from_u8(0), PlaybackState::Paused);
        assert_eq!(PlaybackState::from_u8(1), PlaybackState::Playing);
        assert_eq!(PlaybackState::from_u8(2), PlaybackState::Rewinding);
        assert_eq!(PlaybackState::from_u8(3), PlaybackState::FastForwarding);
        for (v, s, r) in [
            (0, ShuffleMode::Off, RepeatMode::Off),
            (1, ShuffleMode::One, RepeatMode::One),
            (2, ShuffleMode::All, RepeatMode::All),
        ] {
            assert_eq!(ShuffleMode::from_u8(v), s);
            assert_eq!(RepeatMode::from_u8(v), r);
        }
    }

    #[test]
    fn registration_bytes_match_spec() {
        assert_eq!(REGISTER_PLAYER, [0x00, 0x00, 0x01, 0x02]);
        assert_eq!(REGISTER_QUEUE, [0x01, 0x00, 0x01, 0x02, 0x03]);
        assert_eq!(REGISTER_TRACK, [0x02, 0x00, 0x01, 0x02, 0x03]);
        assert_eq!(
            encode_registration(EntityId::Player, &[0, 1, 2]),
            REGISTER_PLAYER.to_vec()
        );
        assert_eq!(encode_entity_attribute_request(2, 2), [2, 2]);
    }

    #[test]
    fn flags_and_mtu() {
        assert!(EntityUpdateFlags(1).truncated());
        assert!(!EntityUpdateFlags(0).truncated());
        assert_eq!(EntityUpdateFlags(0xFF).reserved_bits(), 0xFE);
        assert_eq!(EntityUpdateFlags(0x03).reserved_bits(), 0x02);
        assert_eq!(max_value_len(23), 17);
        assert_eq!(max_value_len(185), 179);
        assert_eq!(max_value_len(0), 0);
    }

    #[test]
    fn uuids_are_the_documented_ones() {
        assert_eq!(
            format!("{:032X}", uuid::SERVICE),
            "89D3502B0F36433A8EF4C502AD55F8DC"
        );
        assert_eq!(
            format!("{:032X}", uuid::REMOTE_COMMAND),
            "9B3C81D857B14A8AB8DF0E56F7CA51C2"
        );
        assert_eq!(
            format!("{:032X}", uuid::ENTITY_UPDATE),
            "2F7CABCE808D411F9A0CBB92BA96C102"
        );
        assert_eq!(
            format!("{:032X}", uuid::ENTITY_ATTRIBUTE),
            "C6B2F38C23AB46D8A6ABA3A870BBD5D7"
        );
    }
}
