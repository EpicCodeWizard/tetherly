//! Service Level Connection setup as a hardware-free state machine, in HFP 1.9
//! section 4.2 order.

use std::collections::VecDeque;

use crate::profile::at::{cmd, AtLine};
use crate::profile::brsf;
use crate::profile::chld::ChldSupport;
use crate::profile::cind::Indicators;

#[derive(Clone, Debug)]
pub struct SlcConfig {
    /// Masked to [`brsf::hf::CONTROL_ONLY`] by [`Slc::new`]: no audio bit can be sent.
    pub hf_features: u16,
    /// `<vendor>-<product>-<version>`, e.g. "05AC-1234-0100".
    pub xapl_vendor: String,
    pub xapl_features: u8,
    /// Stop before `AT+CMER` when `AT+CIND?` shows an active or held call ([`SlcAction::InCall`]).
    /// Without a service level connection iOS has no Hands-Free unit to route that call to.
    pub stop_in_call: bool,
}

impl Default for SlcConfig {
    fn default() -> Self {
        SlcConfig {
            // control only: no codec negotiation, so the AG never routes call audio here
            hf_features: brsf::hf::CONTROL_ONLY,
            xapl_vendor: "05AC-1234-0100".into(),
            // battery only: no Siri status, as Siri over HFP would open call audio here
            xapl_features: crate::profile::apple::xapl_feature::BATTERY,
            stop_in_call: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Await {
    Brsf,
    CindTest,
    CindRead,
    ChldTest,
    /// Only needs `OK`.
    JustOk(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlcAction {
    Send(Vec<u8>),
    /// The mandatory SLC steps are complete; the link is usable.
    Established,
    /// A call is in progress ([`SlcConfig::stop_in_call`]): nothing more was sent, close the link.
    InCall,
    Failed(String),
}

pub struct Slc {
    config: SlcConfig,
    await_: Option<Await>,
    queue: VecDeque<(Vec<u8>, Await)>,
    established: bool,

    pub ag_features: u16,
    pub indicators: Indicators,
    pub chld: ChldSupport,
}

impl Slc {
    pub fn new(mut config: SlcConfig) -> Self {
        // whatever the caller asked for, the phone never hears an audio feature from this HF
        config.hf_features &= brsf::hf::CONTROL_ONLY;
        Slc {
            config,
            await_: None,
            queue: VecDeque::new(),
            established: false,
            ag_features: 0,
            indicators: Indicators::default(),
            chld: ChldSupport::default(),
        }
    }

    pub fn established(&self) -> bool {
        self.established
    }

    /// True once mandatory and post-SLC commands have all completed.
    pub fn is_idle(&self) -> bool {
        self.await_.is_none() && self.queue.is_empty()
    }

    /// Returns the first command (`AT+BRSF`).
    pub fn begin(&mut self) -> Vec<u8> {
        let c = cmd::brsf(self.config.hf_features);
        self.await_ = Some(Await::Brsf);
        c
    }

    pub fn handle(&mut self, line: &AtLine) -> Vec<SlcAction> {
        let mut out = Vec::new();
        let Some(await_) = self.await_.clone() else {
            return out;
        };

        if let AtLine::Response { name, args } = line {
            match (&await_, name.as_str()) {
                (Await::Brsf, "BRSF") => {
                    self.ag_features = args.parse().unwrap_or(0);
                }
                (Await::CindTest, "CIND") => {
                    self.indicators = Indicators::parse_test(args);
                }
                (Await::CindRead, "CIND") => {
                    self.indicators.set_values(args);
                }
                (Await::ChldTest, "CHLD") => {
                    self.chld = ChldSupport::parse(args);
                }
                _ => {}
            }
            return out; // wait for the final OK
        }

        match line {
            AtLine::Error | AtLine::CmeError(_) => {
                let step = describe(&await_);
                self.await_ = None;
                out.push(SlcAction::Failed(format!("SLC step '{step}' failed")));
                return out;
            }
            AtLine::Ok => {}
            _ => return out, // unsolicited lines mid-handshake
        }

        if await_ == Await::CindRead && self.config.stop_in_call && self.in_call() {
            self.queue.clear();
            self.await_ = None;
            out.push(SlcAction::InCall);
            return out;
        }

        // the rest of the plan depends on the AG features
        if await_ == Await::Brsf {
            self.build_plan();
        }

        // established after CMER, or after CHLD=? when the AG has three-way
        if matches!(&await_, Await::JustOk("CMER")) && !self.chld_pending() {
            self.mark_established(&mut out);
        }
        if matches!(&await_, Await::ChldTest) {
            self.mark_established(&mut out);
        }

        if let Some((bytes, next)) = self.queue.pop_front() {
            self.await_ = Some(next);
            out.push(SlcAction::Send(bytes));
        } else {
            self.await_ = None;
        }
        out
    }

    fn mark_established(&mut self, out: &mut Vec<SlcAction>) {
        if !self.established {
            self.established = true;
            out.push(SlcAction::Established);
        }
    }

    /// An active or held call, from `AT+CIND?`. A ringing call alone is not: the PC shows it.
    fn in_call(&self) -> bool {
        self.indicators.call() == 1 || self.indicators.callheld() != 0
    }

    fn chld_pending(&self) -> bool {
        self.queue.iter().any(|(_, a)| *a == Await::ChldTest)
    }

    fn build_plan(&mut self) {
        let ag = self.ag_features;

        // no AT+BAC: no codecs, so no codec connection and no call audio here
        self.push(cmd::cind_test(), Await::CindTest);
        self.push(cmd::cind_read(), Await::CindRead);
        self.push(cmd::cmer_enable(), Await::JustOk("CMER"));
        if ag & brsf::ag::THREE_WAY != 0 {
            self.push(cmd::chld_test(), Await::ChldTest);
        }
        self.push(
            cmd::xapl(&self.config.xapl_vendor, self.config.xapl_features),
            Await::JustOk("XAPL"),
        );
        // post-SLC setup
        self.push(cmd::clip(true), Await::JustOk("CLIP"));
        self.push(cmd::ccwa(true), Await::JustOk("CCWA"));
        self.push(cmd::cmee(true), Await::JustOk("CMEE"));
        // no AT+VGS/AT+VGM, whatever the features: each one sets the phone's call volume and
        // shows its volume HUD, so the phone's volume changes only when the user changes it
    }

    fn push(&mut self, bytes: Vec<u8>, await_: Await) {
        self.queue.push_back((bytes, await_));
    }
}

fn describe(a: &Await) -> &str {
    match a {
        Await::Brsf => "BRSF",
        Await::CindTest => "CIND=?",
        Await::CindRead => "CIND?",
        Await::ChldTest => "CHLD=?",
        Await::JustOk(s) => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::at::AtParser;

    /// Scripted fake AG mirroring an iOS transcript.
    fn fake_ag_reply(cmd: &str) -> &'static [u8] {
        if cmd.starts_with("AT+BRSF=") {
            b"\r\n+BRSF: 4079\r\nOK\r\n" // AG features incl. 3-way, codec, S4
        } else if cmd.starts_with("AT+BAC=") {
            b"\r\nOK\r\n"
        } else if cmd.starts_with("AT+CIND=?") {
            b"\r\n+CIND: (\"call\",(0,1)),(\"callsetup\",(0,3)),(\"service\",(0,1)),(\"signal\",(0,5)),(\"roam\",(0,1)),(\"battchg\",(0,5)),(\"callheld\",(0,2))\r\nOK\r\n"
        } else if cmd.starts_with("AT+CIND?") {
            b"\r\n+CIND: 0,0,1,4,0,3,0\r\nOK\r\n"
        } else if cmd.starts_with("AT+CHLD=?") {
            b"\r\n+CHLD: (0,1,1x,2,2x,3)\r\nOK\r\n"
        } else {
            b"\r\nOK\r\n"
        }
    }

    fn run() -> (Vec<String>, Slc) {
        run_with(SlcConfig::default())
    }

    fn run_with(config: SlcConfig) -> (Vec<String>, Slc) {
        let mut slc = Slc::new(config);
        let mut parser = AtParser::new();
        let mut sent = Vec::new();

        let mut pending = vec![slc.begin()];
        let mut established = false;
        while let Some(cmd_bytes) = pending.pop() {
            let cmd_str = String::from_utf8_lossy(&cmd_bytes).trim().to_string();
            sent.push(cmd_str.clone());
            for line in parser.push(fake_ag_reply(&cmd_str)) {
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => pending.insert(0, b),
                        SlcAction::Established => established = true,
                        SlcAction::Failed(e) => panic!("SLC failed: {e}"),
                        SlcAction::InCall => panic!("stopped for a call"),
                    }
                }
            }
        }
        assert!(established, "SLC never reached Established");
        (sent, slc)
    }

    #[test]
    fn full_slc_sequence_order() {
        let (sent, slc) = run();
        // The mandatory prefix must be in spec order.
        assert!(sent[0].starts_with("AT+BRSF="));
        let idx = |needle: &str| sent.iter().position(|s| s.starts_with(needle)).unwrap();
        // control only: no codec list, so the AG never routes call audio here
        assert!(!sent.iter().any(|s| s.starts_with("AT+BAC=")));
        assert!(idx("AT+BRSF=") < idx("AT+CIND=?"));
        assert!(idx("AT+CIND=?") < idx("AT+CIND?"));
        assert!(idx("AT+CIND?") < idx("AT+CMER="));
        assert!(idx("AT+CMER=") < idx("AT+CHLD=?"));
        assert_eq!(slc.ag_features, 4079);
        assert!(slc.chld.release_specific); // 1x advertised
        assert_eq!(slc.indicators.index_of("callheld"), Some(7));
        assert_eq!(slc.indicators.service(), 1);
        assert_eq!(slc.indicators.signal(), 4);
    }

    /// Runs the SLC against `cind` as the `AT+CIND?` values; true when it stopped for a call.
    fn stops_with(cind: &'static [u8]) -> (bool, Vec<String>) {
        let mut slc = Slc::new(SlcConfig { stop_in_call: true, ..SlcConfig::default() });
        let mut parser = AtParser::new();
        let mut sent = Vec::new();
        let mut pending = vec![slc.begin()];
        let mut stopped = false;
        while let Some(cmd_bytes) = pending.pop() {
            let cmd_str = String::from_utf8_lossy(&cmd_bytes).trim().to_string();
            sent.push(cmd_str.clone());
            let reply = if cmd_str.starts_with("AT+CIND?") { cind } else { fake_ag_reply(&cmd_str) };
            for line in parser.push(reply) {
                for action in slc.handle(&line) {
                    match action {
                        SlcAction::Send(b) => pending.insert(0, b),
                        SlcAction::InCall => stopped = true,
                        _ => {}
                    }
                }
            }
        }
        (stopped, sent)
    }

    /// No CMER during a call: without an SLC iOS has no Hands-Free unit to move the call's audio to.
    #[test]
    fn a_call_in_progress_stops_before_cmer() {
        for cind in [&b"\r\n+CIND: 1,0,1,4,0,3,0\r\nOK\r\n"[..], b"\r\n+CIND: 0,0,1,4,0,3,2\r\nOK\r\n"] {
            let (stopped, sent) = stops_with(cind);
            assert!(stopped);
            assert!(!sent.iter().any(|s| s.starts_with("AT+CMER")));
        }
        // ringing only, or no call: the link comes up so the PC can show and answer it
        for cind in [&b"\r\n+CIND: 0,1,1,4,0,3,0\r\nOK\r\n"[..], b"\r\n+CIND: 0,0,1,4,0,3,0\r\nOK\r\n"] {
            let (stopped, sent) = stops_with(cind);
            assert!(!stopped);
            assert!(sent.iter().any(|s| s.starts_with("AT+CMER")));
        }
    }

    #[test]
    fn post_slc_commands_present() {
        let (sent, _) = run();
        for needle in ["AT+CLIP=1", "AT+CCWA=1", "AT+CMEE=1", "AT+XAPL="] {
            assert!(
                sent.iter().any(|s| s.starts_with(needle)),
                "missing post-SLC command {needle}"
            );
        }
    }

    /// Control only: nothing that sets up, steers or sizes call audio goes to the phone.
    #[test]
    fn control_only_sends_no_audio_commands() {
        let (sent, _) = run();
        assert_eq!(sent[0], format!("AT+BRSF={}", brsf::hf::CONTROL_ONLY));
        for s in &sent {
            assert!(!brsf::blocked_at(s) || s.starts_with("AT+BRSF="), "sent {s}");
        }
        assert!(sent.iter().any(|s| s == "AT+XAPL=05AC-1234-0100,2"), "{sent:?}");
    }

    /// Even a config asking for every audio feature sends the control-only bits and no codec.
    #[test]
    fn audio_features_cannot_be_advertised() {
        let (sent, _) = run_with(SlcConfig { hf_features: 0xFFFF, ..SlcConfig::default() });
        assert_eq!(sent[0], format!("AT+BRSF={}", brsf::hf::CONTROL_ONLY));
        for s in &sent {
            assert!(!brsf::blocked_at(s) || s.starts_with("AT+BRSF="), "sent {s}");
        }
    }

    /// The phone's volume is the user's: no speaker or mic gain on connect, even when the HF
    /// claims remote volume control (each AT+VGS/AT+VGM shows the phone's volume HUD).
    #[test]
    fn slc_never_sets_the_phones_volume() {
        for hf_features in [brsf::hf::CONTROL_ONLY, brsf::hf::DEFAULT] {
            let (sent, _) = run_with(SlcConfig { hf_features, ..SlcConfig::default() });
            for s in &sent {
                let u = s.to_ascii_uppercase();
                assert!(!u.starts_with("AT+VGS") && !u.starts_with("AT+VGM"), "{hf_features:#x} sent {s}");
            }
        }
    }

    #[test]
    fn error_aborts_with_failure() {
        let mut slc = Slc::new(SlcConfig::default());
        let _ = slc.begin();
        // AG rejects BRSF
        let actions = slc.handle(&AtLine::Error);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], SlcAction::Failed(_)));
    }

    #[test]
    fn no_bac_when_ag_lacks_codec_negotiation() {
        // AG features without the codec negotiation bit (9)
        let mut slc = Slc::new(SlcConfig::default());
        let _ = slc.begin();
        slc.handle(&AtLine::Response {
            name: "BRSF".into(),
            args: "1".into(), // only 3-way
        });
        let acts = slc.handle(&AtLine::Ok);
        // the first queued command after BRSF must be CIND=?, not BAC
        match &acts[0] {
            SlcAction::Send(b) => {
                assert!(String::from_utf8_lossy(b).starts_with("AT+CIND=?"))
            }
            _ => panic!("expected a send"),
        }
    }
}
