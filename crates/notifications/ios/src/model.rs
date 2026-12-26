//! Domain types between the ANCS protocol layer and the presentation layers:
//! the decoded notification record and the per-session app name cache.

use crate::ancs::{
    CategoryId, EventFlags, EventId, NotificationAttributeId, NotificationSourceEvent, RawAttribute,
};
use std::collections::HashMap;

/// `present` tells an empty string from an absent attribute.
#[derive(Debug, Clone, Default)]
pub struct TextAttr {
    pub present: bool,
    pub value: String,
    /// Value bytes that arrived over the air.
    pub byte_len: usize,
}

impl TextAttr {
    pub fn absent() -> Self {
        TextAttr {
            present: false,
            value: String::new(),
            byte_len: 0,
        }
    }

    pub fn from_raw(raw: &RawAttribute) -> Self {
        TextAttr {
            present: true,
            value: raw.as_string(),
            byte_len: raw.value.len(),
        }
    }

    pub fn non_empty(&self) -> Option<&str> {
        if self.present && !self.value.is_empty() {
            Some(&self.value)
        } else {
            None
        }
    }
}

/// Everything ANCS sent for one notification, so the log can print it without loss.
#[derive(Debug, Clone)]
pub struct NotificationRecord {
    pub event_id: EventId,
    pub flags: EventFlags,
    pub category: CategoryId,
    pub category_count: u8,
    pub uid: u32,

    pub app_id: String,
    /// Falls back to `app_id` when unknown.
    pub app_name: String,
    pub title: TextAttr,
    pub subtitle: TextAttr,
    pub message: TextAttr,
    pub message_size: Option<u32>,
    /// Raw `yyyyMMdd'T'HHmmSS` string from the phone.
    pub date: TextAttr,
    pub positive_action: TextAttr,
    pub negative_action: TextAttr,
}

impl NotificationRecord {
    /// Header only; Removed events never get attributes.
    pub fn from_source(ev: &NotificationSourceEvent) -> Self {
        NotificationRecord {
            event_id: ev.event_id,
            flags: ev.event_flags,
            category: ev.category_id,
            category_count: ev.category_count,
            uid: ev.notification_uid,
            app_id: String::new(),
            app_name: String::new(),
            title: TextAttr::absent(),
            subtitle: TextAttr::absent(),
            message: TextAttr::absent(),
            message_size: None,
            date: TextAttr::absent(),
            positive_action: TextAttr::absent(),
            negative_action: TextAttr::absent(),
        }
    }

    /// Keeps empty attributes; `app_name` stays equal to `app_id` until the cache resolves it.
    pub fn apply_attributes(&mut self, attributes: &[RawAttribute]) {
        for attr in attributes {
            match NotificationAttributeId::from_u8(attr.id) {
                Some(NotificationAttributeId::AppIdentifier) => {
                    self.app_id = attr.as_string();
                }
                Some(NotificationAttributeId::Title) => self.title = TextAttr::from_raw(attr),
                Some(NotificationAttributeId::Subtitle) => self.subtitle = TextAttr::from_raw(attr),
                Some(NotificationAttributeId::Message) => self.message = TextAttr::from_raw(attr),
                Some(NotificationAttributeId::MessageSize) => {
                    self.message_size = attr.as_string().trim().parse::<u32>().ok();
                }
                Some(NotificationAttributeId::Date) => self.date = TextAttr::from_raw(attr),
                Some(NotificationAttributeId::PositiveActionLabel) => {
                    self.positive_action = TextAttr::from_raw(attr)
                }
                Some(NotificationAttributeId::NegativeActionLabel) => {
                    self.negative_action = TextAttr::from_raw(attr)
                }
                None => {
                    // no slot for it, but never drop it silently
                    tracing::trace!(
                        attr_id = attr.id,
                        len = attr.value.len(),
                        "unknown notification attribute id"
                    );
                }
            }
        }
        if self.app_name.is_empty() {
            self.app_name = self.app_id.clone();
        }
    }

    /// Never empty: app name, then app id, then a placeholder.
    pub fn display_name(&self) -> String {
        if !self.app_name.is_empty() {
            self.app_name.clone()
        } else if !self.app_id.is_empty() {
            self.app_id.clone()
        } else {
            "(unknown app)".to_string()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Positive,
    Negative,
}

/// WinRT-free so the engine can be unit-tested; `win::toast` maps the WinRT reason onto it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissReason {
    /// X or swipe: the only user-intent signal.
    UserCanceled,
    TimedOut,
    ApplicationHidden,
}

impl DismissReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            DismissReason::UserCanceled => "user_canceled",
            DismissReason::TimedOut => "timed_out",
            DismissReason::ApplicationHidden => "application_hidden",
        }
    }
}

/// In-memory bundle id to display name. An empty answer caches the bundle id so
/// the phone is not asked again.
#[derive(Debug, Default)]
pub struct AppNameCache {
    map: HashMap<String, String>,
}

impl AppNameCache {
    pub fn new() -> Self {
        AppNameCache {
            map: HashMap::new(),
        }
    }

    pub fn contains(&self, app_id: &str) -> bool {
        self.map.contains_key(app_id)
    }

    pub fn get(&self, app_id: &str) -> Option<&str> {
        self.map.get(app_id).map(|s| s.as_str())
    }

    pub fn insert(&mut self, app_id: &str, display_name: &str) {
        let resolved = if display_name.is_empty() {
            app_id.to_string()
        } else {
            display_name.to_string()
        };
        self.map.insert(app_id.to_string(), resolved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ancs::RawAttribute;

    #[test]
    fn app_cache_falls_back_to_bundle_id() {
        let mut c = AppNameCache::new();
        c.insert("com.foo.bar", "");
        assert_eq!(c.get("com.foo.bar"), Some("com.foo.bar"));
        assert!(c.contains("com.foo.bar"));
    }

    #[test]
    fn apply_attributes_captures_empty_and_present() {
        let mut rec = NotificationRecord::from_source(
            &crate::ancs::NotificationSourceEvent::parse(&[0, 0, 4, 1, 5, 0, 0, 0]).unwrap(),
        );
        rec.apply_attributes(&[
            RawAttribute {
                id: 0,
                value: b"com.apple.MobileSMS".to_vec(),
            },
            RawAttribute {
                id: 1,
                value: b"Anna Ho".to_vec(),
            },
            RawAttribute {
                id: 2,
                value: vec![],
            },
            RawAttribute {
                id: 3,
                value: b"running late".to_vec(),
            },
            RawAttribute {
                id: 4,
                value: b"12".to_vec(),
            },
            RawAttribute {
                id: 7,
                value: b"Clear".to_vec(),
            },
        ]);
        assert_eq!(rec.app_id, "com.apple.MobileSMS");
        assert_eq!(rec.title.value, "Anna Ho");
        assert!(rec.subtitle.present);
        assert!(rec.subtitle.non_empty().is_none());
        assert_eq!(rec.message.byte_len, 12);
        assert_eq!(rec.message_size, Some(12));
        assert!(!rec.positive_action.present);
        assert_eq!(rec.negative_action.value, "Clear");
    }
}
