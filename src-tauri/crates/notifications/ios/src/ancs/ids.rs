//! ANCS enumerations and flag sets. Unknown values keep their raw byte, since
//! Apple extends these lists over time.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventId {
    Added,
    Modified,
    Removed,
    Unknown(u8),
}

impl EventId {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => EventId::Added,
            1 => EventId::Modified,
            2 => EventId::Removed,
            other => EventId::Unknown(other),
        }
    }

    pub fn name(&self) -> String {
        match self {
            EventId::Added => "added".into(),
            EventId::Modified => "modified".into(),
            EventId::Removed => "removed".into(),
            EventId::Unknown(v) => format!("unknown(0x{v:02x})"),
        }
    }

    pub fn raw(&self) -> u8 {
        match self {
            EventId::Added => 0,
            EventId::Modified => 1,
            EventId::Removed => 2,
            EventId::Unknown(v) => *v,
        }
    }
}

impl Serialize for EventId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventFlags(pub u8);

impl EventFlags {
    pub const SILENT: u8 = 0x01;
    pub const IMPORTANT: u8 = 0x02;
    pub const PRE_EXISTING: u8 = 0x04;
    pub const POSITIVE_ACTION: u8 = 0x08;
    pub const NEGATIVE_ACTION: u8 = 0x10;

    pub fn silent(&self) -> bool {
        self.0 & Self::SILENT != 0
    }
    pub fn important(&self) -> bool {
        self.0 & Self::IMPORTANT != 0
    }
    pub fn pre_existing(&self) -> bool {
        self.0 & Self::PRE_EXISTING != 0
    }
    pub fn positive_action(&self) -> bool {
        self.0 & Self::POSITIVE_ACTION != 0
    }
    pub fn negative_action(&self) -> bool {
        self.0 & Self::NEGATIVE_ACTION != 0
    }

    pub fn unknown_bits(&self) -> u8 {
        let known = Self::SILENT
            | Self::IMPORTANT
            | Self::PRE_EXISTING
            | Self::POSITIVE_ACTION
            | Self::NEGATIVE_ACTION;
        self.0 & !known
    }

    pub fn names(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.silent() {
            v.push("silent".to_string());
        }
        if self.important() {
            v.push("important".to_string());
        }
        if self.pre_existing() {
            v.push("preexisting".to_string());
        }
        if self.positive_action() {
            v.push("positive_action".to_string());
        }
        if self.negative_action() {
            v.push("negative_action".to_string());
        }
        let unk = self.unknown_bits();
        if unk != 0 {
            v.push(format!("unknown(0x{unk:02x})"));
        }
        v
    }
}

impl Serialize for EventFlags {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.names().serialize(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryId {
    Other,
    IncomingCall,
    MissedCall,
    Voicemail,
    Social,
    Schedule,
    Email,
    News,
    HealthAndFitness,
    BusinessAndFinance,
    Location,
    Entertainment,
    Unknown(u8),
}

impl CategoryId {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => CategoryId::Other,
            1 => CategoryId::IncomingCall,
            2 => CategoryId::MissedCall,
            3 => CategoryId::Voicemail,
            4 => CategoryId::Social,
            5 => CategoryId::Schedule,
            6 => CategoryId::Email,
            7 => CategoryId::News,
            8 => CategoryId::HealthAndFitness,
            9 => CategoryId::BusinessAndFinance,
            10 => CategoryId::Location,
            11 => CategoryId::Entertainment,
            other => CategoryId::Unknown(other),
        }
    }

    /// Also the name `--allow-category` and `--deny-category` match against.
    pub fn name(&self) -> String {
        match self {
            CategoryId::Other => "other".into(),
            CategoryId::IncomingCall => "incomingcall".into(),
            CategoryId::MissedCall => "missedcall".into(),
            CategoryId::Voicemail => "voicemail".into(),
            CategoryId::Social => "social".into(),
            CategoryId::Schedule => "schedule".into(),
            CategoryId::Email => "email".into(),
            CategoryId::News => "news".into(),
            CategoryId::HealthAndFitness => "healthandfitness".into(),
            CategoryId::BusinessAndFinance => "businessandfinance".into(),
            CategoryId::Location => "location".into(),
            CategoryId::Entertainment => "entertainment".into(),
            CategoryId::Unknown(v) => format!("unknown(0x{v:02x})"),
        }
    }

    pub fn is_incoming_call(&self) -> bool {
        matches!(self, CategoryId::IncomingCall)
    }

    pub fn raw(&self) -> u8 {
        match self {
            CategoryId::Other => 0,
            CategoryId::IncomingCall => 1,
            CategoryId::MissedCall => 2,
            CategoryId::Voicemail => 3,
            CategoryId::Social => 4,
            CategoryId::Schedule => 5,
            CategoryId::Email => 6,
            CategoryId::News => 7,
            CategoryId::HealthAndFitness => 8,
            CategoryId::BusinessAndFinance => 9,
            CategoryId::Location => 10,
            CategoryId::Entertainment => 11,
            CategoryId::Unknown(v) => *v,
        }
    }
}

impl Serialize for CategoryId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NotificationAttributeId {
    AppIdentifier = 0,
    Title = 1,
    Subtitle = 2,
    Message = 3,
    MessageSize = 4,
    Date = 5,
    PositiveActionLabel = 6,
    NegativeActionLabel = 7,
}

impl NotificationAttributeId {
    pub const ALL: [NotificationAttributeId; 8] = [
        NotificationAttributeId::AppIdentifier,
        NotificationAttributeId::Title,
        NotificationAttributeId::Subtitle,
        NotificationAttributeId::Message,
        NotificationAttributeId::MessageSize,
        NotificationAttributeId::Date,
        NotificationAttributeId::PositiveActionLabel,
        NotificationAttributeId::NegativeActionLabel,
    ];

    /// The spec's starred IDs 1, 2, 3, which need a 2-byte max length in the request.
    pub fn takes_max_len(&self) -> bool {
        matches!(
            self,
            NotificationAttributeId::Title
                | NotificationAttributeId::Subtitle
                | NotificationAttributeId::Message
        )
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => NotificationAttributeId::AppIdentifier,
            1 => NotificationAttributeId::Title,
            2 => NotificationAttributeId::Subtitle,
            3 => NotificationAttributeId::Message,
            4 => NotificationAttributeId::MessageSize,
            5 => NotificationAttributeId::Date,
            6 => NotificationAttributeId::PositiveActionLabel,
            7 => NotificationAttributeId::NegativeActionLabel,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AppAttributeId {
    DisplayName = 0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CommandId {
    GetNotificationAttributes = 0,
    GetAppAttributes = 1,
    PerformNotificationAction = 2,
}

impl CommandId {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => CommandId::GetNotificationAttributes,
            1 => CommandId::GetAppAttributes,
            2 => CommandId::PerformNotificationAction,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ActionId {
    Positive = 0,
    Negative = 1,
}

pub use bluetooth::ancs::ancs_ids::AncsError;
