//! Class of Device decoding (Baseband assigned numbers). Pure.

pub const SERVICE_BITS: &[(u32, &str)] = &[
    (13, "LimitedDiscoverable"),
    (16, "Positioning"),
    (17, "Networking"),
    (18, "Rendering"),
    (19, "Capturing"),
    (20, "ObjectTransfer"),
    (21, "Audio"),
    (22, "Telephony"),
    (23, "Information"),
];

pub fn major_name(m: u32) -> &'static str {
    match m {
        0 => "Miscellaneous",
        1 => "Computer",
        2 => "Phone",
        3 => "LAN/Network Access Point",
        4 => "Audio/Video",
        5 => "Peripheral",
        6 => "Imaging",
        7 => "Wearable",
        8 => "Toy",
        9 => "Health",
        31 => "Uncategorized",
        _ => "reserved",
    }
}

pub fn phone_minor_name(m: u32) -> &'static str {
    match m {
        0 => "Uncategorized",
        1 => "Cellular",
        2 => "Cordless",
        3 => "Smartphone",
        4 => "Wired modem or voice gateway",
        5 => "Common ISDN access",
        _ => "reserved",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cod {
    pub raw: u32,
    pub format: u32,
    pub major: u32,
    pub minor: u32,
    pub services: Vec<&'static str>,
}

pub fn decode(raw: u32) -> Cod {
    let format = raw & 0x3;
    let minor = (raw >> 2) & 0x3F;
    let major = (raw >> 8) & 0x1F;
    let services = SERVICE_BITS.iter().filter(|(b, _)| raw & (1 << b) != 0).map(|(_, n)| *n).collect();
    Cod { raw, format, major, minor, services }
}

pub fn describe(raw: u32) -> String {
    let c = decode(raw);
    let minor = if c.major == 2 { phone_minor_name(c.minor).to_string() } else { format!("minor {}", c.minor) };
    format!(
        "0x{:06X}: major {} ({}), {} ({}), services [{}], format {}{}",
        c.raw,
        c.major,
        major_name(c.major),
        minor,
        c.minor,
        c.services.join(", "),
        c.format,
        if raw == 0x7A020C { ", matches the expected iPhone value 0x7A020C" } else { ", differs from the expected 0x7A020C" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iphone_cod() {
        let c = decode(0x7A020C);
        assert_eq!(c.major, 2);
        assert_eq!(c.minor, 3);
        assert_eq!(c.format, 0);
        assert_eq!(c.services, vec!["Networking", "Capturing", "ObjectTransfer", "Audio", "Telephony"]);
        assert!(describe(0x7A020C).contains("Smartphone"));
        assert!(describe(0x7A020C).contains("matches"));
    }

    #[test]
    fn computer_cod() {
        let c = decode(0x00010C);
        assert_eq!(c.major, 1);
        assert!(c.services.is_empty());
        assert!(describe(0x10C).contains("Computer"));
    }
}
