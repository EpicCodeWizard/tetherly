//! Prompt and `status` block rendering.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Disconnected,
    Connecting,
    Idle,
    Ringing,
    InCall,
}

#[derive(Clone, Debug)]
pub struct PromptState {
    pub phase: Phase,
    pub ringing_number: Option<String>,
    /// The name the phone put in `+CLIP` with that number, when it sends one.
    pub ringing_name: Option<String>,
    pub in_call_secs: Option<u64>,
    pub held: usize,
    /// Every call the phone reports (`+CLCC`), in its order.
    pub calls: Vec<crate::profile::Call>,
    /// The `callsetup` indicator: 0 none, 1 incoming, 2 dialing, 3 remote ringing.
    pub setup: u8,
    /// Multiparty actions the phone supports (`+CHLD=?`): merge, swap.
    pub can_merge: bool,
    pub can_swap: bool,
    /// The phone ended the call (its call indicators all read 0) and only the `AT+CLCC` check
    /// is left. Kept through a link drop: a drop right after an end is not a mid-call drop.
    pub ending: bool,
    /// The phone's own numbers (`AT+CNUM`). Never shown as the other party of a call.
    pub own_numbers: Vec<String>,
    /// The link is down, but a reconnect check saw the call still on (`call` 1) a moment ago.
    pub call_seen: bool,
}

impl Default for PromptState {
    fn default() -> Self {
        PromptState {
            phase: Phase::Disconnected,
            ringing_number: None,
            ringing_name: None,
            in_call_secs: None,
            held: 0,
            calls: Vec::new(),
            setup: 0,
            can_merge: false,
            can_swap: false,
            ending: false,
            own_numbers: Vec::new(),
            call_seen: false,
        }
    }
}

pub fn mmss(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn truncate_number(n: &str, max: usize) -> String {
    if n.chars().count() <= max {
        n.to_string()
    } else {
        let mut s: String = n.chars().take(max).collect();
        s.push('…');
        s
    }
}

/// e.g. `hfp[in-call 02:13 | held 1]> `
pub fn render(state: &PromptState) -> String {
    let inner = match state.phase {
        Phase::Disconnected => "disconnected".to_string(),
        Phase::Connecting => "connecting".to_string(),
        Phase::Idle => "idle".to_string(),
        Phase::Ringing => {
            let who = state
                .ringing_number
                .as_deref()
                .map(|n| truncate_number(n, 8))
                .unwrap_or_else(|| "call".into());
            format!("ringing {who}")
        }
        Phase::InCall => {
            let dur = state
                .in_call_secs
                .map(mmss)
                .unwrap_or_else(|| "00:00".into());
            let mut tag = format!("in-call {dur}");
            if state.held > 0 {
                tag.push_str(&format!(" | held {}", state.held));
            }
            tag
        }
    };
    format!("hfp[{inner}]> ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmss_format() {
        assert_eq!(mmss(0), "00:00");
        assert_eq!(mmss(133), "02:13");
        assert_eq!(mmss(3599), "59:59");
    }

    #[test]
    fn disconnected_prompt() {
        let s = PromptState::default();
        assert_eq!(render(&s), "hfp[disconnected]> ");
    }

    #[test]
    fn in_call_prompt_with_held() {
        let s = PromptState {
            phase: Phase::InCall,
            in_call_secs: Some(133),
            held: 1,
            ..PromptState::default()
        };
        assert_eq!(render(&s), "hfp[in-call 02:13 | held 1]> ");
    }

    #[test]
    fn ringing_prompt_truncates_number() {
        let s = PromptState {
            phase: Phase::Ringing,
            ringing_number: Some("+15551234567".into()),
            ..PromptState::default()
        };
        assert_eq!(render(&s), "hfp[ringing +1555123…]> ");
    }
}
