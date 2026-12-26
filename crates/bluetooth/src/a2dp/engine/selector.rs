//! Device selectors: `id:<windows-device-id>`, `name:<substring>`, `addr:AA:BB:..` or a bare
//! address, all case-insensitive. An ambiguous `name:` is an error listing the candidates.

use crate::a2dp::engine::error::Error;
use crate::a2dp::model::{BtAddr, DeviceRecord};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    Address(BtAddr),
    Name(String),
    Id(String),
}

impl Selector {
    pub fn parse(input: &str) -> Result<Selector, Error> {
        let s = input.trim();
        if s.is_empty() {
            return Err(Error::BadSelector("empty selector".into()));
        }
        if let Some(rest) = strip_prefix_ci(s, "id:") {
            if rest.is_empty() {
                return Err(Error::BadSelector("empty id: selector".into()));
            }
            return Ok(Selector::Id(rest.to_string()));
        }
        if let Some(rest) = strip_prefix_ci(s, "name:") {
            if rest.is_empty() {
                return Err(Error::BadSelector("empty name: selector".into()));
            }
            return Ok(Selector::Name(rest.to_string()));
        }
        if let Some(rest) = strip_prefix_ci(s, "addr:").or_else(|| strip_prefix_ci(s, "address:")) {
            return BtAddr::parse(rest)
                .map(Selector::Address)
                .ok_or_else(|| Error::BadSelector(format!("not a Bluetooth address: {rest}")));
        }
        // a bare token must be an address
        BtAddr::parse(s).map(Selector::Address).ok_or_else(|| {
            Error::BadSelector(format!(
                "'{s}' is not an address; use name:<substr> or id:<deviceid>"
            ))
        })
    }

    pub fn resolve<'a>(&self, devices: &'a [DeviceRecord]) -> Result<&'a DeviceRecord, Error> {
        match self {
            Selector::Address(addr) => devices
                .iter()
                .find(|d| d.address == Some(*addr))
                .ok_or_else(|| Error::DeviceNotFound(addr.to_string())),
            Selector::Id(id) => devices
                .iter()
                .find(|d| d.id.eq_ignore_ascii_case(id))
                .ok_or_else(|| Error::DeviceNotFound(format!("id:{id}"))),
            Selector::Name(sub) => {
                let needle = sub.to_ascii_lowercase();
                let matches: Vec<&DeviceRecord> = devices
                    .iter()
                    .filter(|d| d.name.to_ascii_lowercase().contains(&needle))
                    .collect();
                match matches.as_slice() {
                    [] => Err(Error::DeviceNotFound(format!("name:{sub}"))),
                    [one] => Ok(*one),
                    many => Err(Error::AmbiguousSelector(
                        many.iter().map(|d| d.name.clone()).collect(),
                    )),
                }
            }
        }
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// The phone to stream from: the saved id if that device is still listed, else a connected
/// iPhone, any iPhone, any connected device, then the first one.
pub fn pick_phone<'a>(devs: &'a [DeviceRecord], saved: Option<&str>) -> Option<&'a DeviceRecord> {
    if let Some(id) = saved.filter(|s| !s.is_empty()) {
        if let Some(d) = devs.iter().find(|d| d.id.eq_ignore_ascii_case(id)) {
            return Some(d);
        }
    }
    let iphone = |d: &DeviceRecord| d.name.to_ascii_lowercase().contains("iphone");
    // rev: max_by_key keeps the last of equals, and the first listed should win
    devs.iter()
        .rev()
        .max_by_key(|d| (d.connected && iphone(d), iphone(d), d.connected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str, addr: &str) -> DeviceRecord {
        DeviceRecord {
            id: id.to_string(),
            name: name.to_string(),
            address: BtAddr::parse(addr),
            paired: true,
            connected: false,
            a2dp: true,
        }
    }

    fn fixture() -> Vec<DeviceRecord> {
        vec![
            dev("BTHENUM\\DEV_A", "Pixel 8", "AA:BB:CC:DD:EE:01"),
            dev("BTHENUM\\DEV_B", "Pixel 8 Pro", "AA:BB:CC:DD:EE:02"),
            dev("BTHENUM\\DEV_C", "Galaxy S24", "AA:BB:CC:DD:EE:03"),
        ]
    }

    #[test]
    fn parse_id_name_addr() {
        assert_eq!(
            Selector::parse("id:BTHENUM\\DEV_A").unwrap(),
            Selector::Id("BTHENUM\\DEV_A".into())
        );
        assert_eq!(
            Selector::parse("name:Pixel").unwrap(),
            Selector::Name("Pixel".into())
        );
        assert_eq!(
            Selector::parse("AA:BB:CC:DD:EE:01").unwrap(),
            Selector::Address(BtAddr::parse("AA:BB:CC:DD:EE:01").unwrap())
        );
        assert_eq!(
            Selector::parse("addr:aabbccddee01").unwrap(),
            Selector::Address(BtAddr::parse("AA:BB:CC:DD:EE:01").unwrap())
        );
    }

    #[test]
    fn parse_prefixes_are_case_insensitive() {
        assert!(matches!(Selector::parse("ID:x").unwrap(), Selector::Id(_)));
        assert!(matches!(
            Selector::parse("Name:x").unwrap(),
            Selector::Name(_)
        ));
    }

    #[test]
    fn parse_rejects_bad_bare_token_and_empty() {
        assert!(matches!(
            Selector::parse("Pixel"),
            Err(Error::BadSelector(_))
        ));
        assert!(matches!(Selector::parse("  "), Err(Error::BadSelector(_))));
        assert!(matches!(
            Selector::parse("addr:nothex"),
            Err(Error::BadSelector(_))
        ));
    }

    #[test]
    fn resolve_by_address_and_id() {
        let devs = fixture();
        let s = Selector::parse("AA:BB:CC:DD:EE:03").unwrap();
        assert_eq!(s.resolve(&devs).unwrap().name, "Galaxy S24");

        let s = Selector::parse("id:bthenum\\dev_b").unwrap(); // case-insensitive
        assert_eq!(s.resolve(&devs).unwrap().name, "Pixel 8 Pro");
    }

    #[test]
    fn resolve_unique_name_substring() {
        let devs = fixture();
        let s = Selector::parse("name:galaxy").unwrap();
        assert_eq!(s.resolve(&devs).unwrap().name, "Galaxy S24");
    }

    #[test]
    fn resolve_ambiguous_name_is_error_listing_candidates() {
        let devs = fixture();
        let s = Selector::parse("name:pixel").unwrap();
        match s.resolve(&devs) {
            Err(Error::AmbiguousSelector(c)) => {
                assert_eq!(c.len(), 2);
                assert!(c.contains(&"Pixel 8".to_string()));
                assert!(c.contains(&"Pixel 8 Pro".to_string()));
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn resolve_no_match_is_not_found() {
        let devs = fixture();
        assert!(matches!(
            Selector::parse("name:nokia").unwrap().resolve(&devs),
            Err(Error::DeviceNotFound(_))
        ));
        assert!(matches!(
            Selector::parse("00:00:00:00:00:00").unwrap().resolve(&devs),
            Err(Error::DeviceNotFound(_))
        ));
    }
}
