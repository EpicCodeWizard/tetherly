//! Apple AT extensions: `AT+XAPL` after SLC, battery via `AT+IPHONEACCEV`.

/// Bit values from Apple's accessory design guidelines.
pub mod xapl_feature {
    pub const BATTERY: u8 = 1 << 1;
    pub const DOCK_STATE: u8 = 1 << 2;
    pub const SIRI: u8 = 1 << 3;
    pub const NOISE_REDUCTION: u8 = 1 << 4;
    /// Sent verbatim. By the names above 0x0A is battery + Siri; battery + NR would be 0x12.
    pub const DEFAULT: u8 = 0x0A;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XaplReply {
    pub name: String,
    pub features: u8,
}

pub fn parse_xapl(args: &str) -> Option<XaplReply> {
    let (name, feat) = args.split_once(',')?;
    Some(XaplReply {
        name: name.trim().to_string(),
        features: feat.trim().parse().ok()?,
    })
}

/// Percent (0-100) to the 0-9 scale `AT+IPHONEACCEV` wants.
pub fn battery_level_0_9(percent: u8) -> u8 {
    ((percent as u16 * 9 + 50) / 100).min(9) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_features_are_battery_and_nr() {
        assert_eq!(xapl_feature::DEFAULT, 0x0A);
    }

    #[test]
    fn parse_iphone_reply() {
        let r = parse_xapl("iPhone,10").unwrap();
        assert_eq!(r.name, "iPhone");
        assert_eq!(r.features, 10);
    }

    #[test]
    fn battery_scale() {
        assert_eq!(battery_level_0_9(0), 0);
        assert_eq!(battery_level_0_9(100), 9);
        assert_eq!(battery_level_0_9(50), 5);
    }
}
