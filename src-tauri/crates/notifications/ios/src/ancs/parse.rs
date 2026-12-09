//! Decoders for the two ANCS notify characteristics: the 8-byte Notification
//! Source packet and the Data Source response body.

use super::ids::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationSourceEvent {
    pub event_id: EventId,
    pub event_flags: EventFlags,
    pub category_id: CategoryId,
    pub category_count: u8,
    pub notification_uid: u32,
}

impl NotificationSourceEvent {
    /// `None` only if shorter than 8 bytes; unknown enum and flag values are kept.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 8 {
            return None;
        }
        Some(NotificationSourceEvent {
            event_id: EventId::from_u8(bytes[0]),
            event_flags: EventFlags(bytes[1]),
            category_id: CategoryId::from_u8(bytes[2]),
            category_count: bytes[3],
            notification_uid: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAttribute {
    pub id: u8,
    pub value: Vec<u8>,
}

impl RawAttribute {
    pub fn as_string(&self) -> String {
        String::from_utf8_lossy(&self.value).into_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataSourceResponse {
    NotificationAttributes {
        uid: u32,
        attributes: Vec<RawAttribute>,
    },
    AppAttributes {
        app_id: String,
        attributes: Vec<RawAttribute>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Complete(DataSourceResponse),
    Incomplete,
    Malformed(String),
}

impl DataSourceResponse {
    /// Complete only once every ID in `expected` has arrived: the body has no length
    /// field and a fragment can end on a tuple boundary.
    pub fn parse(body: &[u8], expected: &[u8]) -> ParseOutcome {
        if body.is_empty() {
            return ParseOutcome::Incomplete;
        }
        let command = body[0];
        match CommandId::from_u8(command) {
            Some(CommandId::GetNotificationAttributes) => {
                if body.len() < 5 {
                    return ParseOutcome::Incomplete;
                }
                let uid = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
                match parse_attributes(&body[5..], expected) {
                    Ok(Some(attributes)) => {
                        ParseOutcome::Complete(DataSourceResponse::NotificationAttributes {
                            uid,
                            attributes,
                        })
                    }
                    Ok(None) => ParseOutcome::Incomplete,
                    Err(e) => ParseOutcome::Malformed(e),
                }
            }
            Some(CommandId::GetAppAttributes) => {
                let rest = &body[1..];
                let nul = match rest.iter().position(|&b| b == 0) {
                    Some(p) => p,
                    None => return ParseOutcome::Incomplete,
                };
                let app_id = String::from_utf8_lossy(&rest[..nul]).into_owned();
                match parse_attributes(&rest[nul + 1..], expected) {
                    Ok(Some(attributes)) => {
                        ParseOutcome::Complete(DataSourceResponse::AppAttributes {
                            app_id,
                            attributes,
                        })
                    }
                    Ok(None) => ParseOutcome::Incomplete,
                    Err(e) => ParseOutcome::Malformed(e),
                }
            }
            // Perform Notification Action never gets a Data Source response
            _ => ParseOutcome::Malformed(format!(
                "unexpected data source command id 0x{command:02x}"
            )),
        }
    }
}

/// `Ok(None)` means more fragments are needed. Zero-length tuples are kept (present but empty).
fn parse_attributes(mut data: &[u8], expected: &[u8]) -> Result<Option<Vec<RawAttribute>>, String> {
    let mut out = Vec::new();
    loop {
        let all_present = expected
            .iter()
            .all(|id| out.iter().any(|a: &RawAttribute| a.id == *id));
        if all_present {
            return Ok(Some(out));
        }
        if data.is_empty() {
            return Ok(None);
        }
        if data.len() < 3 {
            return Ok(None);
        }
        let id = data[0];
        let len = u16::from_le_bytes([data[1], data[2]]) as usize;
        let value_start = 3;
        let value_end = value_start + len;
        if data.len() < value_end {
            return Ok(None);
        }
        out.push(RawAttribute {
            id,
            value: data[value_start..value_end].to_vec(),
        });
        data = &data[value_end..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notification_source_packet() {
        let bytes = [0x00, 0x02, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00];
        let ev = NotificationSourceEvent::parse(&bytes).unwrap();
        assert_eq!(ev.event_id, EventId::Added);
        assert!(ev.event_flags.important());
        assert!(!ev.event_flags.silent());
        assert_eq!(ev.category_id, CategoryId::Social);
        assert_eq!(ev.category_count, 3);
        assert_eq!(ev.notification_uid, 42);
    }

    #[test]
    fn preserves_unknown_event_and_category() {
        let bytes = [0x09, 0x00, 0x63, 0x00, 0x01, 0x00, 0x00, 0x00];
        let ev = NotificationSourceEvent::parse(&bytes).unwrap();
        assert_eq!(ev.event_id, EventId::Unknown(0x09));
        assert_eq!(ev.category_id, CategoryId::Unknown(0x63));
    }

    #[test]
    fn preserves_unknown_flag_bits() {
        let flags = EventFlags(0x02 | 0x80);
        assert!(flags.important());
        assert_eq!(flags.unknown_bits(), 0x80);
        assert!(flags.names().iter().any(|n| n.contains("0x80")));
    }

    #[test]
    fn rejects_short_packet() {
        assert!(NotificationSourceEvent::parse(&[0, 0, 0]).is_none());
    }

    const NOTIF_ALL: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
    const APP_ONLY: [u8; 1] = [0];

    #[test]
    fn parses_notification_attributes_response() {
        let mut body = vec![0x00, 0x2A, 0x00, 0x00, 0x00];
        body.extend_from_slice(&[0x00, 0x00, 0x00]);
        body.extend_from_slice(&[0x01, 0x02, 0x00, b'H', b'i']);
        body.extend_from_slice(&[0x02, 0x00, 0x00]);
        body.extend_from_slice(&[0x03, 0x00, 0x00]);
        body.extend_from_slice(&[0x04, 0x00, 0x00]);
        body.extend_from_slice(&[0x05, 0x00, 0x00]);
        body.extend_from_slice(&[0x06, 0x00, 0x00]);
        body.extend_from_slice(&[0x07, 0x00, 0x00]);
        match DataSourceResponse::parse(&body, &NOTIF_ALL) {
            ParseOutcome::Complete(DataSourceResponse::NotificationAttributes {
                uid,
                attributes,
            }) => {
                assert_eq!(uid, 42);
                assert_eq!(attributes.len(), 8);
                assert_eq!(attributes[1].id, 1);
                assert_eq!(attributes[1].as_string(), "Hi");
                assert!(attributes[2].value.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn detects_incomplete_notification_response() {
        // declares a 5-byte title, supplies 2
        let mut body = vec![0x00, 0x2A, 0x00, 0x00, 0x00];
        body.extend_from_slice(&[0x01, 0x05, 0x00, b'H', b'i']);
        assert_eq!(
            DataSourceResponse::parse(&body, &NOTIF_ALL),
            ParseOutcome::Incomplete
        );
    }

    #[test]
    fn incomplete_when_ended_on_boundary_but_ids_missing() {
        // regression: ends on a tuple boundary with 7 requested IDs still missing
        let mut body = vec![0x00, 0x2A, 0x00, 0x00, 0x00];
        body.extend_from_slice(&[0x00, 0x0B, 0x00]);
        body.extend_from_slice(b"com.apple.x");
        assert_eq!(
            DataSourceResponse::parse(&body, &NOTIF_ALL),
            ParseOutcome::Incomplete,
            "must not declare complete on a tuple boundary while attributes are still missing"
        );
    }

    #[test]
    fn parses_app_attributes_response() {
        let mut body = vec![0x01];
        body.extend_from_slice(b"com.apple.MobileSMS\0");
        body.extend_from_slice(&[0x00, 0x08, 0x00]);
        body.extend_from_slice(b"Messages");
        match DataSourceResponse::parse(&body, &APP_ONLY) {
            ParseOutcome::Complete(DataSourceResponse::AppAttributes { app_id, attributes }) => {
                assert_eq!(app_id, "com.apple.MobileSMS");
                assert_eq!(attributes.len(), 1);
                assert_eq!(attributes[0].as_string(), "Messages");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn app_attributes_incomplete_without_nul() {
        let mut body = vec![0x01];
        body.extend_from_slice(b"com.apple.Mobile");
        assert_eq!(
            DataSourceResponse::parse(&body, &APP_ONLY),
            ParseOutcome::Incomplete
        );
    }
}
