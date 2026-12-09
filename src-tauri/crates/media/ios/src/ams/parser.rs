//! Zero-copy AMS parsers and typed value decoders.
//! Total: any input gives a value, `None` or a `ParseError`, never a panic.

use super::protocol::{EntityUpdateFlags, PlaybackState, RemoteCommand, ENTITY_UPDATE_HEADER};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// Fewer than the 3 header bytes of an Entity Update notification.
    TooShort(usize),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::TooShort(n) => write!(f, "entity update too short ({n} bytes)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityUpdate<'a> {
    pub entity_id: u8,
    pub attribute_id: u8,
    pub flags: EntityUpdateFlags,
    pub value: &'a [u8],
}

impl EntityUpdate<'_> {
    #[cfg(test)]
    pub fn attribute(&self) -> super::protocol::Attribute {
        super::protocol::Attribute::from_ids(self.entity_id, self.attribute_id)
    }

    pub fn truncated(&self) -> bool {
        self.flags.truncated()
    }
}

/// `[EntityID][AttributeID][Flags][value...]`; the value may be empty.
pub fn parse_entity_update(bytes: &[u8]) -> Result<EntityUpdate<'_>, ParseError> {
    if bytes.len() < ENTITY_UPDATE_HEADER {
        return Err(ParseError::TooShort(bytes.len()));
    }
    Ok(EntityUpdate {
        entity_id: bytes[0],
        attribute_id: bytes[1],
        flags: EntityUpdateFlags(bytes[2]),
        value: &bytes[ENTITY_UPDATE_HEADER..],
    })
}

/// Bitset of the 14 defined command IDs, plus a flag for any reserved ID seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommandSet {
    bits: u16,
    overflow: bool,
}

impl CommandSet {
    pub const fn empty() -> Self {
        CommandSet {
            bits: 0,
            overflow: false,
        }
    }

    pub fn insert(&mut self, cmd: RemoteCommand) {
        match cmd.to_u8() {
            v @ 0..=13 => self.bits |= 1 << v,
            _ => self.overflow = true,
        }
    }

    pub fn contains(self, cmd: RemoteCommand) -> bool {
        match cmd.to_u8() {
            v @ 0..=13 => self.bits & (1 << v) != 0,
            _ => false,
        }
    }

    pub fn has_unknown(self) -> bool {
        self.overflow
    }

    #[cfg(test)]
    pub fn is_empty(self) -> bool {
        self.bits == 0
    }

    // `is_empty` is test-only; public since the crate split
    #[allow(clippy::len_without_is_empty)]
    pub fn len(self) -> usize {
        self.bits.count_ones() as usize
    }

    pub fn iter(self) -> impl Iterator<Item = RemoteCommand> {
        RemoteCommand::ALL
            .into_iter()
            .filter(move |c| self.contains(*c))
    }
}

impl serde::Serialize for CommandSet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(self.len()))?;
        for c in self.iter() {
            seq.serialize_element(&c)?;
        }
        seq.end()
    }
}

pub fn parse_supported_commands(bytes: &[u8]) -> CommandSet {
    let mut s = CommandSet::empty();
    for &b in bytes {
        s.insert(RemoteCommand::from_u8(b));
    }
    s
}

/// `"<state>,<rate>,<elapsed>"`; each bad or missing field becomes `None` on its own.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlaybackInfo {
    pub state: Option<PlaybackState>,
    pub rate: Option<f64>,
    pub elapsed: Option<f64>,
}

impl PlaybackInfo {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.state.is_none() && self.rate.is_none() && self.elapsed.is_none()
    }
}

pub fn parse_playback_info(s: &str) -> PlaybackInfo {
    let mut it = s.split(',');
    let state = it.next().and_then(parse_u8).map(PlaybackState::from_u8);
    // rate may be negative (rewinding) or zero
    let rate = it.next().and_then(parse_f64);
    // a negative position is meaningless
    let elapsed = it.next().and_then(parse_nonneg_f64);
    PlaybackInfo {
        state,
        rate,
        elapsed,
    }
}

/// Finite floats only: Rust's parser accepts "nan" and "inf".
pub fn parse_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn parse_nonneg_f64(s: &str) -> Option<f64> {
    parse_f64(s).filter(|v| *v >= 0.0)
}

/// Accepts an integral float like "3.0"; some players format numbers that way.
pub fn parse_u32(s: &str) -> Option<u32> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = t.parse::<i64>() {
        return u32::try_from(v).ok();
    }
    let f = parse_f64(t)?;
    if f >= 0.0 && f <= u32::MAX as f64 && f.fract() == 0.0 {
        Some(f as u32)
    } else {
        None
    }
}

pub fn parse_u8(s: &str) -> Option<u8> {
    parse_u32(s).and_then(|v| u8::try_from(v).ok())
}

/// Inverse of `protocol::encode_registration`; `None` without attributes.
#[cfg(test)]
pub fn parse_registration(bytes: &[u8]) -> Option<(super::protocol::EntityId, &[u8])> {
    match bytes {
        [e, attrs @ ..] if !attrs.is_empty() => {
            Some((super::protocol::EntityId::from_u8(*e), attrs))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText<'a> {
    pub text: Cow<'a, str>,
    /// An incomplete trailing code point was cut by truncation and dropped.
    pub trimmed: bool,
    /// Invalid UTF-8 not explained by truncation; decoded lossily.
    pub lossy: bool,
}

/// Borrowed when valid. If truncation split the last code point, trimmed to the
/// valid prefix (still borrowed); otherwise decoded lossily with `lossy = true`.
pub fn decode_text(value: &[u8], truncated: bool) -> DecodedText<'_> {
    match std::str::from_utf8(value) {
        Ok(s) => DecodedText {
            text: Cow::Borrowed(s),
            trimmed: false,
            lossy: false,
        },
        Err(e) if truncated && e.error_len().is_none() => {
            let valid = &value[..e.valid_up_to()];
            // `valid_up_to` guarantees this prefix is valid UTF-8
            let s = std::str::from_utf8(valid).unwrap_or_default();
            DecodedText {
                text: Cow::Borrowed(s),
                trimmed: true,
                lossy: false,
            }
        }
        Err(_) => DecodedText {
            text: String::from_utf8_lossy(value),
            trimmed: false,
            lossy: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::protocol::*;

    #[test]
    fn entity_update_sample_payloads() {
        // Track Title "Hi", not truncated.
        let u = parse_entity_update(&[2, 2, 0, b'H', b'i']).unwrap();
        assert_eq!(u.attribute(), Attribute::Track(TrackAttr::Title));
        assert_eq!(u.value, b"Hi");
        assert!(!u.truncated());
        // Player PlaybackInfo.
        let u = parse_entity_update(b"\x00\x01\x001,1.0,12.5").unwrap();
        assert_eq!(u.attribute(), Attribute::Player(PlayerAttr::PlaybackInfo));
        assert_eq!(u.value, b"1,1.0,12.5");
        // Empty value (absent attribute / no player).
        let u = parse_entity_update(&[0, 0, 0]).unwrap();
        assert!(u.value.is_empty());
        // Truncated flag + reserved bits.
        let u = parse_entity_update(&[2, 0, 0x81, b'x']).unwrap();
        assert!(u.truncated());
        assert_eq!(u.flags.reserved_bits(), 0x80);
        // Reserved entity / attribute.
        let u = parse_entity_update(&[9, 9, 0]).unwrap();
        assert_eq!(
            u.attribute(),
            Attribute::Unknown {
                entity: 9,
                attribute: 9
            }
        );
    }

    #[test]
    fn entity_update_too_short() {
        assert_eq!(parse_entity_update(&[]), Err(ParseError::TooShort(0)));
        assert_eq!(parse_entity_update(&[0, 1]), Err(ParseError::TooShort(2)));
    }

    #[test]
    fn entity_update_max_length_value_borrows() {
        let mut pdu = vec![2, 2, 0];
        pdu.extend(std::iter::repeat_n(b'a', max_value_len(512)));
        let u = parse_entity_update(&pdu).unwrap();
        assert_eq!(u.value.len(), 506);
        assert!(std::ptr::eq(u.value.as_ptr(), pdu[3..].as_ptr()));
    }

    #[test]
    fn supported_commands() {
        let s = parse_supported_commands(&[0, 1, 3, 4]);
        assert!(s.contains(RemoteCommand::Play));
        assert!(s.contains(RemoteCommand::NextTrack));
        assert!(!s.contains(RemoteCommand::TogglePlayPause));
        assert_eq!(s.len(), 4);
        assert!(!s.has_unknown());
        assert_eq!(
            s.iter().collect::<Vec<_>>(),
            vec![
                RemoteCommand::Play,
                RemoteCommand::Pause,
                RemoteCommand::NextTrack,
                RemoteCommand::PreviousTrack
            ]
        );
        let all: Vec<u8> = (0..14).collect();
        assert_eq!(parse_supported_commands(&all).len(), 14);
        let empty = parse_supported_commands(&[]);
        assert!(empty.is_empty());
        let reserved = parse_supported_commands(&[2, 14, 255]);
        assert!(reserved.has_unknown());
        assert_eq!(reserved.len(), 1);
        assert!(!reserved.contains(RemoteCommand::Unknown(14)));
        // Duplicates are idempotent.
        assert_eq!(parse_supported_commands(&[5, 5, 5]).len(), 1);
        assert_eq!(
            serde_json::to_string(&parse_supported_commands(&[2, 11])).unwrap(),
            r#"["toggle","like"]"#
        );
    }

    #[test]
    fn playback_info_variants() {
        let p = |s| parse_playback_info(s);
        assert_eq!(
            p("1,1.0,12.5"),
            PlaybackInfo {
                state: Some(PlaybackState::Playing),
                rate: Some(1.0),
                elapsed: Some(12.5)
            }
        );
        assert_eq!(
            p(" 0 , 0.000 , 3 "),
            PlaybackInfo {
                state: Some(PlaybackState::Paused),
                rate: Some(0.0),
                elapsed: Some(3.0)
            }
        );
        assert_eq!(p("2,-2.0,40").rate, Some(-2.0));
        assert_eq!(p("3,2,1").state, Some(PlaybackState::FastForwarding));
        assert_eq!(p("7,1,1").state, Some(PlaybackState::Unknown(7)));
        assert!(p("").is_empty());
        assert_eq!(p("1").state, Some(PlaybackState::Playing));
        assert_eq!(p("1").rate, None);
        assert_eq!(p("1,1.5").rate, Some(1.5));
        assert_eq!(p("1,1.5").elapsed, None);
        assert_eq!(p("1,nan,inf").rate, None);
        assert_eq!(p("1,NaN,inf").elapsed, None);
        assert_eq!(p("1,1,-5").elapsed, None);
        assert_eq!(p("x,y,z"), PlaybackInfo::default());
        assert_eq!(p(",,"), PlaybackInfo::default());
        assert_eq!(p("-1,1,1").state, None);
        assert_eq!(p("1,1,1,extra").elapsed, Some(1.0));
        assert_eq!(p("1.0,1,1").state, Some(PlaybackState::Playing));
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_u32("3"), Some(3));
        assert_eq!(parse_u32(" 12 "), Some(12));
        assert_eq!(parse_u32("3.0"), Some(3));
        assert_eq!(parse_u32("3.5"), None);
        assert_eq!(parse_u32("-1"), None);
        assert_eq!(parse_u32(""), None);
        assert_eq!(parse_u32("4294967296"), None);
        assert_eq!(parse_u8("256"), None);
        assert_eq!(parse_u8("2"), Some(2));
        assert_eq!(parse_f64("0.5"), Some(0.5));
        assert_eq!(parse_f64("inf"), None);
        assert_eq!(parse_f64("-inf"), None);
        assert_eq!(parse_nonneg_f64("-0.1"), None);
        assert_eq!(parse_nonneg_f64("245.7"), Some(245.7));
    }

    #[test]
    fn text_valid_and_unicode() {
        for s in [
            "Hello",
            "🎵 Song 🎶",
            "مرحبا بالعالم",
            "e\u{0301}le\u{0301}ve",
            "日本語のタイトル",
            "",
        ] {
            let d = decode_text(s.as_bytes(), false);
            assert_eq!(d.text, s);
            assert!(matches!(d.text, Cow::Borrowed(_)));
            assert!(!d.trimmed && !d.lossy);
        }
    }

    #[test]
    fn text_four_byte_code_point_split_at_truncation_boundary() {
        // "ab🎵" is 2 + 4 bytes; a 17-byte MTU-23 value can split the emoji.
        let full = "abcdefghijklmn🎵".as_bytes(); // 14 + 4 = 18 bytes
        for cut in 15..18 {
            let d = decode_text(&full[..cut], true);
            assert_eq!(d.text, "abcdefghijklmn");
            assert!(d.trimmed);
            assert!(!d.lossy);
            assert!(matches!(d.text, Cow::Borrowed(_)));
        }
        // Same bytes without the truncated flag are invalid → lossy.
        let d = decode_text(&full[..16], false);
        assert!(d.lossy);
        assert!(d.text.ends_with('\u{FFFD}'));
    }

    #[test]
    fn text_invalid_mid_string_is_lossy_even_if_truncated() {
        let d = decode_text(b"ab\xFFcd", true);
        assert!(d.lossy);
        assert_eq!(d.text, "ab\u{FFFD}cd");
    }

    mod prop {
        use super::super::*;
        use crate::ams::model::MediaState;
        use crate::ams::protocol::{encode_registration, EntityId};
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn parser_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
                let _ = parse_supported_commands(&bytes);
                let _ = decode_text(&bytes, true);
                let _ = decode_text(&bytes, false);
                if let Ok(u) = parse_entity_update(&bytes) {
                    let mut s = MediaState::default();
                    let _ = s.apply(&u, std::time::Instant::now());
                    let _ = s.position_at(std::time::Instant::now());
                }
            }

            #[test]
            fn playback_info_never_panics(s in ".{0,64}") {
                let _ = parse_playback_info(&s);
            }

            #[test]
            fn registration_round_trip(e in any::<u8>(), attrs in proptest::collection::vec(any::<u8>(), 1..8)) {
                let bytes = encode_registration(EntityId::from_u8(e), &attrs);
                let (pe, pa) = parse_registration(&bytes).unwrap();
                prop_assert_eq!(pe.to_u8(), e);
                prop_assert_eq!(pa, &attrs[..]);
            }

            #[test]
            fn supported_set_round_trip(ids in proptest::collection::vec(0u8..14, 0..20)) {
                let set = parse_supported_commands(&ids);
                for id in &ids {
                    prop_assert!(set.contains(RemoteCommand::from_u8(*id)));
                }
                let back: Vec<u8> = set.iter().map(|c| c.to_u8()).collect();
                prop_assert_eq!(parse_supported_commands(&back), set);
            }
        }
    }
}
