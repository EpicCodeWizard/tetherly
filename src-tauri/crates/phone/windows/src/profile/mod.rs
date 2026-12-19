//! HFP Hands-Free role logic: AT layer, feature bitmaps, indicators, call model,
//! CHLD resolver, call phase, SLC state machine and Apple extensions. No radio, no async.

#![forbid(unsafe_code)]

pub mod apple;
pub mod at;
pub mod audio;
pub mod brsf;
pub mod call;
pub mod chld;
pub mod cind;
pub mod phase;
pub mod slc;

pub use at::{AtLine, AtParser};
pub use call::{Call, CallList, CallState, Direction, Summary};
pub use chld::{Action as ChldAction, ChldError, ChldSupport};
pub use cind::Indicators;
pub use slc::{Slc, SlcAction, SlcConfig};

/// In-band ring mode from `+BSIR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InBandRing {
    On,
    Off,
    Unknown,
}

impl InBandRing {
    pub fn from_bsir(arg: &str) -> InBandRing {
        match arg.trim() {
            "1" => InBandRing::On,
            "0" => InBandRing::Off,
            _ => InBandRing::Unknown,
        }
    }
}

/// From `+CLIP:` / `+CCWA:`: `"<number>",<type>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerId {
    pub number: String,
    pub type_: u8,
}

impl CallerId {
    pub fn parse(args: &str) -> Option<CallerId> {
        let (num, ty) = args.split_once(',')?;
        Some(CallerId {
            number: num.trim().trim_matches('"').to_string(),
            type_: ty.trim().parse().unwrap_or(0),
        })
    }
}

/// The number in a `+CNUM:` line, `[<alpha>],"<number>",<type>[,<speed>,<service>]`.
pub fn cnum_number(args: &str) -> Option<String> {
    let n = args.split(',').nth(1)?.trim().trim_matches('"').trim();
    (!n.is_empty()).then(|| n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cnum_parse() {
        assert_eq!(cnum_number(",\"16505550176\",145,,4").as_deref(), Some("16505550176"));
        assert_eq!(cnum_number("\"me\",\"+15551234567\",145").as_deref(), Some("+15551234567"));
        assert_eq!(cnum_number(",\"\",129"), None);
        assert_eq!(cnum_number(""), None);
    }

    #[test]
    fn bsir_parse() {
        assert_eq!(InBandRing::from_bsir("1"), InBandRing::On);
        assert_eq!(InBandRing::from_bsir("0"), InBandRing::Off);
    }

    #[test]
    fn clip_parse() {
        let c = CallerId::parse("\"+15551234567\",145").unwrap();
        assert_eq!(c.number, "+15551234567");
        assert_eq!(c.type_, 145);
    }
}
