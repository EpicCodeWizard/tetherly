//! Service Level Connection setup as a hardware-free state machine, in HFP 1.9
//! section 4.2 order.

use std::collections::VecDeque;

use crate::profile::at::{cmd, AtLine};
use crate::profile::brsf;
use crate::profile::chld::ChldSupport;
use crate::profile::cind::Indicators;

#[derive(Clone, Debug)]
pub struct SlcConfig {
    pub hf_features: u16,
    pub codec_ids: Vec<u8>,
    /// `<vendor>-<product>-<version>`, e.g. "05AC-1234-0100".
    pub xapl_vendor: String,
    pub xapl_features: u8,
    /// Levels reported with `AT+VGS`/`AT+VGM` after SLC.
    pub speaker: u8,
    pub mic: u8,
}

impl Default for SlcConfig {
    fn default() -> Self {
        SlcConfig {
            // control only: no codec negotiation, so the AG never routes call audio here
            hf_features: brsf::hf::CONTROL_ONLY,
            codec_ids: Vec::new(),
            xapl_vendor: "05AC-1234-0100".into(),
            xapl_features: 0x0A,
            speaker: 9,
            mic: 9,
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
    pub fn new(config: SlcConfig) -> Self {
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

    fn chld_pending(&self) -> bool {
        self.queue.iter().any(|(_, a)| *a == Await::ChldTest)
    }

    fn build_plan(&mut self) {
        let hf = self.config.hf_features;
        let ag = self.ag_features;

        if brsf::codec_negotiation_agreed(hf, ag) && !self.config.codec_ids.is_empty() {
            self.push(cmd::bac(&self.config.codec_ids), Await::JustOk("BAC"));
        }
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
        if hf & brsf::hf::EC_NR != 0 {
            self.push(cmd::nrec(false), Await::JustOk("NREC"));
        }
        // the HF must report its levels after SLC
        self.push(cmd::vgs(self.config.speaker), Await::JustOk("VGS"));
        self.push(cmd::vgm(self.config.mic), Await::JustOk("VGM"));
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
        let mut slc = Slc::new(SlcConfig::default());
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

    #[test]
    fn post_slc_commands_present() {
        let (sent, _) = run();
        for needle in [
            "AT+CLIP=1",
            "AT+CCWA=1",
            "AT+CMEE=1",
            "AT+NREC=0",
            "AT+XAPL=",
            "AT+VGS=",
            "AT+VGM=",
        ] {
            assert!(
                sent.iter().any(|s| s.starts_with(needle)),
                "missing post-SLC command {needle}"
            );
        }
    }

    #[test]
    fn error_aborts_with_failure() {
        let mut slc = Slc::new(SlcConfig::default());
        let _ = slc.begin();
        // AG rejects BRSF.
        let actions = slc.handle(&AtLine::Error);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], SlcAction::Failed(_)));
    }

    #[test]
    fn no_bac_when_ag_lacks_codec_negotiation() {
        // AG features without codec negotiation bit (9).
        let mut slc = Slc::new(SlcConfig::default());
        let _ = slc.begin();
        slc.handle(&AtLine::Response {
            name: "BRSF".into(),
            args: "1".into(), // only 3-way
        });
        let acts = slc.handle(&AtLine::Ok);
        // First queued command after BRSF must be CIND=?, not BAC.
        match &acts[0] {
            SlcAction::Send(b) => {
                assert!(String::from_utf8_lossy(b).starts_with("AT+CIND=?"))
            }
            _ => panic!("expected a send"),
        }
    }
}
