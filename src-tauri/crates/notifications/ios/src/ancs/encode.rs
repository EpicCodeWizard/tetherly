//! Encoders for the three ANCS Control Point commands. Every write to the phone
//! is built here.

use super::ids::*;

/// Requested max lengths for Title, Subtitle and Message (up to 65535 each).
#[derive(Debug, Clone, Copy)]
pub struct AttributeLimits {
    pub title: u16,
    pub subtitle: u16,
    pub message: u16,
}

impl Default for AttributeLimits {
    fn default() -> Self {
        AttributeLimits {
            title: 255,
            subtitle: 255,
            message: 4096,
        }
    }
}

impl AttributeLimits {
    fn for_attr(&self, id: NotificationAttributeId) -> u16 {
        match id {
            NotificationAttributeId::Title => self.title,
            NotificationAttributeId::Subtitle => self.subtitle,
            NotificationAttributeId::Message => self.message,
            _ => 0,
        }
    }
}

/// Requests all eight attributes; the starred IDs 1, 2, 3 carry a 2-byte LE max length.
pub fn get_notification_attributes(uid: u32, limits: &AttributeLimits) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(20);
    cmd.push(CommandId::GetNotificationAttributes as u8);
    cmd.extend_from_slice(&uid.to_le_bytes());
    for attr in NotificationAttributeId::ALL {
        cmd.push(attr as u8);
        if attr.takes_max_len() {
            cmd.extend_from_slice(&limits.for_attr(attr).to_le_bytes());
        }
    }
    cmd
}

pub fn get_app_attributes(app_id: &str) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(app_id.len() + 3);
    cmd.push(CommandId::GetAppAttributes as u8);
    cmd.extend_from_slice(app_id.as_bytes());
    cmd.push(0x00);
    cmd.push(AppAttributeId::DisplayName as u8);
    cmd
}

pub fn perform_notification_action(uid: u32, action: ActionId) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(6);
    cmd.push(CommandId::PerformNotificationAction as u8);
    cmd.extend_from_slice(&uid.to_le_bytes());
    cmd.push(action as u8);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_worked_example() {
        // the spec's worked example for UID 42:
        // 00 2A000000 00 01 FF00 02 FF00 03 0010 04 05 06 07
        let limits = AttributeLimits {
            title: 255,
            subtitle: 255,
            message: 4096,
        };
        let cmd = get_notification_attributes(42, &limits);
        let expected = [
            0x00, // CommandID
            0x2A, 0x00, 0x00, 0x00, // UID 42 LE
            0x00, // AppIdentifier
            0x01, 0xFF, 0x00, // Title + max 255
            0x02, 0xFF, 0x00, // Subtitle + max 255
            0x03, 0x00, 0x10, // Message + max 4096
            0x04, // MessageSize
            0x05, // Date
            0x06, // PositiveActionLabel
            0x07, // NegativeActionLabel
        ];
        assert_eq!(cmd, expected);
    }

    #[test]
    fn respects_configured_limits() {
        let limits = AttributeLimits {
            title: 10,
            subtitle: 20,
            message: 65535,
        };
        let cmd = get_notification_attributes(1, &limits);
        assert_eq!(&cmd[7..9], &10u16.to_le_bytes());
        assert_eq!(&cmd[10..12], &20u16.to_le_bytes());
        assert_eq!(&cmd[13..15], &65535u16.to_le_bytes());
    }

    #[test]
    fn encodes_app_attributes() {
        let cmd = get_app_attributes("com.apple.MobileSMS");
        assert_eq!(cmd[0], 0x01);
        let nul = cmd.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&cmd[1..nul], b"com.apple.MobileSMS");
        assert_eq!(cmd[nul + 1], 0x00); // DisplayName id
        assert_eq!(cmd.len(), nul + 2);
    }

    #[test]
    fn encodes_perform_action() {
        let cmd = perform_notification_action(57, ActionId::Positive);
        assert_eq!(cmd, [0x02, 0x39, 0x00, 0x00, 0x00, 0x00]);
        let cmd = perform_notification_action(57, ActionId::Negative);
        assert_eq!(cmd[5], 0x01);
    }
}
