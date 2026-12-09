//! CIND indicators. The index map comes from `AT+CIND=?` and must never be
//! hardcoded; `+CIEV:<index>,<value>` updates one indicator by index.

use std::collections::BTreeMap;

pub const IND_SERVICE: &str = "service";
pub const IND_CALL: &str = "call";
pub const IND_CALLSETUP: &str = "callsetup";
pub const IND_CALLHELD: &str = "callheld";
pub const IND_SIGNAL: &str = "signal";
pub const IND_ROAM: &str = "roam";
pub const IND_BATTCHG: &str = "battchg";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Indicators {
    /// index (1-based) -> name
    order: Vec<String>,
    values: BTreeMap<String, u32>,
}

impl Indicators {
    /// e.g. `("service",(0,1)),("call",(0,1)),("callsetup",(0,3)),...`
    pub fn parse_test(args: &str) -> Indicators {
        let mut order = Vec::new();
        let bytes = args.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j] != b'"' {
                    j += 1;
                }
                if j <= bytes.len() {
                    order.push(args[start..j].to_string());
                }
                i = j + 1;
            } else {
                i += 1;
            }
        }
        let values = order.iter().map(|n| (n.clone(), 0)).collect();
        Indicators { order, values }
    }

    /// `AT+CIND?` values, in map order.
    pub fn set_values(&mut self, args: &str) {
        for (i, tok) in args.split(',').enumerate() {
            if let (Some(name), Ok(v)) = (self.order.get(i), tok.trim().parse::<u32>()) {
                self.values.insert(name.clone(), v);
            }
        }
    }

    /// Returns the name, or `None` for an unknown index.
    pub fn apply_ciev(&mut self, index: usize, value: u32) -> Option<String> {
        let name = self.order.get(index.checked_sub(1)?)?.clone();
        self.values.insert(name.clone(), value);
        Some(name)
    }

    pub fn value(&self, name: &str) -> Option<u32> {
        self.values.get(name).copied()
    }

    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.order.iter().position(|n| n == name).map(|i| i + 1)
    }

    pub fn names(&self) -> &[String] {
        &self.order
    }

    pub fn call(&self) -> u32 {
        self.value(IND_CALL).unwrap_or(0)
    }
    pub fn callsetup(&self) -> u32 {
        self.value(IND_CALLSETUP).unwrap_or(0)
    }
    pub fn callheld(&self) -> u32 {
        self.value(IND_CALLHELD).unwrap_or(0)
    }
    pub fn service(&self) -> u32 {
        self.value(IND_SERVICE).unwrap_or(0)
    }
    pub fn signal(&self) -> u32 {
        self.value(IND_SIGNAL).unwrap_or(0)
    }
    pub fn roam(&self) -> u32 {
        self.value(IND_ROAM).unwrap_or(0)
    }
    pub fn battchg(&self) -> u32 {
        self.value(IND_BATTCHG).unwrap_or(0)
    }
}

pub fn parse_ciev(args: &str) -> Option<(usize, u32)> {
    let (i, v) = args.split_once(',')?;
    Some((i.trim().parse().ok()?, v.trim().parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    // iOS-typical ordering (but the parser must not assume it).
    const IOS_TEST: &str = "(\"call\",(0,1)),(\"callsetup\",(0,3)),(\"service\",(0,1)),(\"signal\",(0,5)),(\"roam\",(0,1)),(\"battchg\",(0,5)),(\"callheld\",(0,2))";

    #[test]
    fn parse_arbitrary_order() {
        let ind = Indicators::parse_test(IOS_TEST);
        assert_eq!(ind.index_of(IND_CALL), Some(1));
        assert_eq!(ind.index_of(IND_CALLSETUP), Some(2));
        assert_eq!(ind.index_of(IND_CALLHELD), Some(7));
        assert_eq!(ind.names().len(), 7);
    }

    #[test]
    fn read_values_by_position() {
        let mut ind = Indicators::parse_test(IOS_TEST);
        // call=0,callsetup=0,service=1,signal=4,roam=0,battchg=3,callheld=0
        ind.set_values("0,0,1,4,0,3,0");
        assert_eq!(ind.service(), 1);
        assert_eq!(ind.signal(), 4);
        assert_eq!(ind.battchg(), 3);
        assert_eq!(ind.call(), 0);
    }

    #[test]
    fn ciev_updates_by_index_not_name() {
        let mut ind = Indicators::parse_test(IOS_TEST);
        ind.set_values("0,0,1,4,0,3,0");
        // index 2 is callsetup in this map
        assert_eq!(ind.apply_ciev(2, 3), Some("callsetup".into()));
        assert_eq!(ind.callsetup(), 3);
        assert_eq!(ind.apply_ciev(99, 1), None);
    }

    #[test]
    fn ciev_arg_parse() {
        assert_eq!(parse_ciev("2,1"), Some((2, 1)));
        assert_eq!(parse_ciev("bad"), None);
    }

    #[test]
    fn different_order_yields_different_indices() {
        // callheld first: indices must follow the map
        let alt = "(\"callheld\",(0,2)),(\"call\",(0,1))";
        let ind = Indicators::parse_test(alt);
        assert_eq!(ind.index_of(IND_CALLHELD), Some(1));
        assert_eq!(ind.index_of(IND_CALL), Some(2));
    }
}
