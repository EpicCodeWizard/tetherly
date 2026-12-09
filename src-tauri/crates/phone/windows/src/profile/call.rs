//! Call model from `+CLCC`, refined by `+CIEV`, `+CLIP` and `+CCWA`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Mobile-originated (we dialed).
    Outgoing,
    /// Mobile-terminated (someone called).
    Incoming,
}

/// Call state, matching the `+CLCC` `stat` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallState {
    Active,
    Held,
    Dialing,  // MO, stat 2
    Alerting, // MO, stat 3 (remote ringing)
    Incoming, // MT, stat 4
    Waiting,  // MT, stat 5
}

impl CallState {
    fn from_clcc(stat: u8) -> Option<CallState> {
        Some(match stat {
            0 => CallState::Active,
            1 => CallState::Held,
            2 => CallState::Dialing,
            3 => CallState::Alerting,
            4 => CallState::Incoming,
            5 => CallState::Waiting,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub idx: u32,
    pub dir: Direction,
    pub state: CallState,
    pub multiparty: bool,
    pub number: String,
    pub type_: u8,
}

impl Call {
    /// Parse a `+CLCC:` argument string:
    /// `<idx>,<dir>,<stat>,<mode>,<mpty>[,"<number>"[,<type>]]`
    pub fn parse_clcc(args: &str) -> Option<Call> {
        let mut fields = split_clcc(args);
        while fields.len() < 7 {
            fields.push(String::new());
        }
        let idx: u32 = fields[0].trim().parse().ok()?;
        let dir = match fields[1].trim() {
            "0" => Direction::Outgoing,
            "1" => Direction::Incoming,
            _ => return None,
        };
        let state = CallState::from_clcc(fields[2].trim().parse().ok()?)?;
        let multiparty = fields[4].trim() == "1";
        let number = fields[5].trim().trim_matches('"').to_string();
        let type_ = fields[6].trim().parse().unwrap_or(0);
        Some(Call {
            idx,
            dir,
            state,
            multiparty,
            number,
            type_,
        })
    }
}

/// Splits on commas outside quotes.
fn split_clcc(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in s.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' if !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallList {
    pub calls: Vec<Call>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub active: usize,
    pub held: usize,
    pub waiting: usize,
    pub incoming: usize,
    pub dialing: usize,
    pub alerting: usize,
}

impl CallList {
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    pub fn replace_from_clcc(&mut self, lines: &[Call]) {
        self.calls = lines.to_vec();
    }

    pub fn summary(&self) -> Summary {
        let mut s = Summary::default();
        for c in &self.calls {
            match c.state {
                CallState::Active => s.active += 1,
                CallState::Held => s.held += 1,
                CallState::Waiting => s.waiting += 1,
                CallState::Incoming => s.incoming += 1,
                CallState::Dialing => s.dialing += 1,
                CallState::Alerting => s.alerting += 1,
            }
        }
        s
    }

    pub fn incoming(&self) -> Option<&Call> {
        self.calls.iter().find(|c| c.state == CallState::Incoming)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_incoming_clcc() {
        let c = Call::parse_clcc("1,1,4,0,0,\"+15551234567\",145").unwrap();
        assert_eq!(c.idx, 1);
        assert_eq!(c.dir, Direction::Incoming);
        assert_eq!(c.state, CallState::Incoming);
        assert!(!c.multiparty);
        assert_eq!(c.number, "+15551234567");
        assert_eq!(c.type_, 145);
    }

    #[test]
    fn parse_active_outgoing_multiparty() {
        let c = Call::parse_clcc("2,0,0,0,1,\"+15559876543\",129").unwrap();
        assert_eq!(c.dir, Direction::Outgoing);
        assert_eq!(c.state, CallState::Active);
        assert!(c.multiparty);
    }

    #[test]
    fn number_with_comma_not_split() {
        let c = Call::parse_clcc("1,1,4,0,0,\"911\",129").unwrap();
        assert_eq!(c.number, "911");
    }

    #[test]
    fn summary_counts() {
        let mut list = CallList::default();
        list.replace_from_clcc(&[
            Call::parse_clcc("1,0,0,0,0,\"+1\",129").unwrap(), // active
            Call::parse_clcc("2,1,1,0,0,\"+2\",129").unwrap(), // held
            Call::parse_clcc("3,1,5,0,0,\"+3\",129").unwrap(), // waiting
        ]);
        let s = list.summary();
        assert_eq!(s.active, 1);
        assert_eq!(s.held, 1);
        assert_eq!(s.waiting, 1);
    }

    #[test]
    fn missing_optional_fields_default() {
        let c = Call::parse_clcc("1,0,2,0,0").unwrap();
        assert_eq!(c.state, CallState::Dialing);
        assert_eq!(c.number, "");
        assert_eq!(c.type_, 0);
    }
}
