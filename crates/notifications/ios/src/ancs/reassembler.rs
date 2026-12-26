//! Data Source fragment reassembly. Only one command is ever in flight, so every
//! fragment belongs to it; completion is decided by the parser, never by
//! counting packets.

use super::parse::{DataSourceResponse, ParseOutcome};

/// Accumulates Data Source fragments for the single in-flight command.
#[derive(Debug, Default)]
pub struct Reassembler {
    buffer: Vec<u8>,
    expected: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassemblyState {
    NeedMore,
    /// The buffer has been reset.
    Complete(DataSourceResponse),
    /// The buffer has been reset so the next command starts clean.
    Malformed(String),
}

impl Reassembler {
    pub fn new() -> Self {
        Reassembler {
            buffer: Vec::new(),
            expected: Vec::new(),
        }
    }

    /// Call when a command is promoted to in-flight; `expected` is its requested attribute IDs.
    pub fn begin(&mut self, expected: Vec<u8>) {
        self.buffer.clear();
        self.expected = expected;
    }

    /// Drop partial data, keeping the expected set; on timeout, so a stale fragment can't leak.
    pub fn reset(&mut self) {
        self.buffer.clear();
    }

    #[allow(dead_code)]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    pub fn push(&mut self, fragment: &[u8]) -> ReassemblyState {
        self.buffer.extend_from_slice(fragment);
        match DataSourceResponse::parse(&self.buffer, &self.expected) {
            ParseOutcome::Complete(resp) => {
                self.buffer.clear();
                ReassemblyState::Complete(resp)
            }
            ParseOutcome::Incomplete => ReassemblyState::NeedMore,
            ParseOutcome::Malformed(e) => {
                self.buffer.clear();
                ReassemblyState::Malformed(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ancs::parse::DataSourceResponse;

    fn title_only() -> Vec<u8> {
        vec![1]
    }

    #[test]
    fn reassembles_across_fragments() {
        // UID 7, Title "Hello", split mid-value across 3 fragments
        let mut full = vec![0x00, 0x07, 0x00, 0x00, 0x00];
        full.extend_from_slice(&[0x01, 0x05, 0x00]);
        full.extend_from_slice(b"Hello");

        let mut r = Reassembler::new();
        r.begin(title_only());
        assert_eq!(r.push(&full[0..4]), ReassemblyState::NeedMore);
        assert_eq!(r.push(&full[4..9]), ReassemblyState::NeedMore);
        match r.push(&full[9..]) {
            ReassemblyState::Complete(DataSourceResponse::NotificationAttributes {
                uid,
                attributes,
            }) => {
                assert_eq!(uid, 7);
                assert_eq!(attributes[0].as_string(), "Hello");
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(r.buffered_len(), 0);
    }

    #[test]
    fn multi_attribute_response_split_on_tuple_boundaries() {
        // regression: split exactly on tuple boundaries must not complete early
        let mut full = vec![0x00, 0x2A, 0x00, 0x00, 0x00];
        full.extend_from_slice(&[0x00, 0x0B, 0x00]);
        full.extend_from_slice(b"com.apple.x");
        full.extend_from_slice(&[0x01, 0x02, 0x00, b'H', b'i']);
        for id in 2u8..=7 {
            full.extend_from_slice(&[id, 0x00, 0x00]);
        }
        let after_app = 5 + 3 + 11;
        let after_title = after_app + 5;

        let mut r = Reassembler::new();
        r.begin(vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(r.push(&full[0..after_app]), ReassemblyState::NeedMore);
        assert_eq!(
            r.push(&full[after_app..after_title]),
            ReassemblyState::NeedMore
        );
        match r.push(&full[after_title..]) {
            ReassemblyState::Complete(DataSourceResponse::NotificationAttributes {
                uid,
                attributes,
            }) => {
                assert_eq!(uid, 42);
                assert_eq!(attributes.len(), 8);
                assert_eq!(attributes[0].as_string(), "com.apple.x");
                assert_eq!(attributes[1].as_string(), "Hi");
            }
            other => panic!("expected complete with 8 attrs, got: {other:?}"),
        }
        assert_eq!(r.buffered_len(), 0);
    }

    #[test]
    fn reset_clears_partial() {
        let mut r = Reassembler::new();
        r.begin(title_only());
        r.push(&[0x00, 0x07]);
        assert!(r.buffered_len() > 0);
        r.reset();
        assert_eq!(r.buffered_len(), 0);
    }
}
