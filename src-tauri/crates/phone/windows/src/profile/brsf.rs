//! HFP feature bitmaps: HF BRSF, AG BRSF and SDP SupportedFeatures.

pub mod hf {
    pub const EC_NR: u16 = 1 << 0;
    pub const THREE_WAY: u16 = 1 << 1;
    pub const CLI_PRESENTATION: u16 = 1 << 2;
    pub const VOICE_RECOGNITION: u16 = 1 << 3;
    pub const REMOTE_VOLUME: u16 = 1 << 4;
    pub const ENHANCED_CALL_STATUS: u16 = 1 << 5;
    pub const ENHANCED_CALL_CONTROL: u16 = 1 << 6;
    pub const CODEC_NEGOTIATION: u16 = 1 << 7;
    pub const HF_INDICATORS: u16 = 1 << 8;
    pub const ESCO_S4: u16 = 1 << 9;
    pub const ENHANCED_VR_STATUS: u16 = 1 << 10;
    pub const VR_TEXT: u16 = 1 << 11;

    /// 0x3F7; voice recognition bits off.
    pub const DEFAULT: u16 = EC_NR
        | THREE_WAY
        | CLI_PRESENTATION
        | REMOTE_VOLUME
        | ENHANCED_CALL_STATUS
        | ENHANCED_CALL_CONTROL
        | CODEC_NEGOTIATION
        | HF_INDICATORS
        | ESCO_S4;

    /// Call control only; the PC is never the call's speaker or mic. Off: codec negotiation
    /// and eSCO S4 (no `+BCS`, no wideband), voice recognition (no Siri over HFP, which opens
    /// SCO), remote volume (no `+VGS`/`+VGM`: this HF has no speaker) and EC/NR (no
    /// `AT+NREC=0`, so the phone keeps its own echo cancelling). What keeps the audio on the
    /// phone is below these bits: iOS sets up SCO to the HF on a call, and Windows never takes
    /// it because the in-box Hands-Free driver that would accept SCO is disabled by Set up
    /// (`setup::free_hands_free_channel`). The request hangs until the controller's 5 s
    /// connection-accept timeout while the phone's route reads "DESKTOP" and the call is silent (an
    /// unhold waiting on it failed after 5033 ms). There is no AT command that tells an AG to keep
    /// audio, so the HF releases its link on each such edge instead ([`super::audio`]), and never
    /// sends `AT+BCC`/`AT+BCS`/`AT+BVRA` ([`blocked_at`]).
    pub const CONTROL_ONLY: u16 = DEFAULT
        & !(CODEC_NEGOTIATION | ESCO_S4 | VOICE_RECOGNITION | REMOTE_VOLUME | EC_NR | ENHANCED_VR_STATUS | VR_TEXT);
}

pub mod ag {
    pub const THREE_WAY: u16 = 1 << 0;
    pub const EC_NR: u16 = 1 << 1;
    pub const VOICE_RECOGNITION: u16 = 1 << 2;
    pub const IN_BAND_RING: u16 = 1 << 3;
    pub const VOICE_TAG: u16 = 1 << 4;
    pub const REJECT_CALL: u16 = 1 << 5;
    pub const ENHANCED_CALL_STATUS: u16 = 1 << 6;
    pub const ENHANCED_CALL_CONTROL: u16 = 1 << 7;
    pub const EXTENDED_ERRORS: u16 = 1 << 8;
    pub const CODEC_NEGOTIATION: u16 = 1 << 9;
    pub const HF_INDICATORS: u16 = 1 << 10;
    pub const ESCO_S4: u16 = 1 << 11;
    pub const ENHANCED_VR_STATUS: u16 = 1 << 12;
    pub const VR_TEXT: u16 = 1 << 13;
}

/// Attribute 0x0311; a different bitmap from BRSF.
pub mod sdp {
    pub const EC_NR: u16 = 1 << 0;
    pub const THREE_WAY: u16 = 1 << 1;
    pub const CLI_PRESENTATION: u16 = 1 << 2;
    pub const VOICE_RECOGNITION: u16 = 1 << 3;
    pub const REMOTE_VOLUME: u16 = 1 << 4;
    pub const WIDE_BAND_SPEECH: u16 = 1 << 5;
    pub const ENHANCED_VR_STATUS: u16 = 1 << 6;
    pub const VR_TEXT: u16 = 1 << 7;
}

/// Wide band speech is set only when a wideband codec is actually offered.
pub fn sdp_features_from_hf(hf_features: u16, wideband: bool) -> u16 {
    let mut s = 0;
    if hf_features & hf::EC_NR != 0 {
        s |= sdp::EC_NR;
    }
    if hf_features & hf::THREE_WAY != 0 {
        s |= sdp::THREE_WAY;
    }
    if hf_features & hf::CLI_PRESENTATION != 0 {
        s |= sdp::CLI_PRESENTATION;
    }
    if hf_features & hf::VOICE_RECOGNITION != 0 {
        s |= sdp::VOICE_RECOGNITION;
    }
    if hf_features & hf::REMOTE_VOLUME != 0 {
        s |= sdp::REMOTE_VOLUME;
    }
    if wideband {
        s |= sdp::WIDE_BAND_SPEECH;
    }
    if hf_features & hf::ENHANCED_VR_STATUS != 0 {
        s |= sdp::ENHANCED_VR_STATUS;
    }
    if hf_features & hf::VR_TEXT != 0 {
        s |= sdp::VR_TEXT;
    }
    s
}

/// Raw AT lines this HF never sends, as they set up, steer or size call audio on the PC:
/// codec connection and selection, Siri (opens SCO), echo control, speaker and mic gain, and a
/// second feature exchange. Compared without the `AT` prefix and case.
pub fn blocked_at(raw: &str) -> bool {
    let t = raw.trim().to_ascii_uppercase();
    let t = t.strip_prefix("AT").unwrap_or(&t).trim_start();
    ["+BCC", "+BCS", "+BAC", "+BVRA", "+NREC", "+VGS", "+VGM", "+BRSF"]
        .iter()
        .any(|p| t.starts_with(p))
}

pub fn codec_negotiation_agreed(hf_features: u16, ag_features: u16) -> bool {
    hf_features & hf::CODEC_NEGOTIATION != 0 && ag_features & ag::CODEC_NEGOTIATION != 0
}

pub fn esco_s4_agreed(hf_features: u16, ag_features: u16) -> bool {
    hf_features & hf::ESCO_S4 != 0 && ag_features & ag::ESCO_S4 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hf_default_is_0x3f7() {
        assert_eq!(hf::DEFAULT, 0x3F7);
        assert_eq!(hf::DEFAULT & hf::VOICE_RECOGNITION, 0);
    }

    #[test]
    fn control_only_drops_audio_bits() {
        assert_eq!(hf::CONTROL_ONLY & hf::CODEC_NEGOTIATION, 0);
        assert_eq!(hf::CONTROL_ONLY & hf::ESCO_S4, 0);
        assert_ne!(hf::CONTROL_ONLY & hf::THREE_WAY, 0);
        assert_ne!(hf::CONTROL_ONLY & hf::ENHANCED_CALL_CONTROL, 0);
        assert_eq!(hf::CONTROL_ONLY & hf::VOICE_RECOGNITION, 0);
        assert_eq!(hf::CONTROL_ONLY & hf::REMOTE_VOLUME, 0);
        assert_eq!(hf::CONTROL_ONLY & hf::EC_NR, 0);
        // 3-way, caller id, enhanced call status and control, HF indicators
        assert_eq!(hf::CONTROL_ONLY, 0x166);
        // the HF's SDP features then claim no audio ability at all
        assert_eq!(sdp_features_from_hf(hf::CONTROL_ONLY, false), sdp::THREE_WAY | sdp::CLI_PRESENTATION);
    }

    #[test]
    fn audio_at_lines_are_blocked() {
        for raw in ["AT+BCC", "+BCS=1", "at+bac=1,2", "AT+BVRA=1", "AT+NREC=0", "AT+VGS=9", "+VGM=9", "AT+BRSF=4095"] {
            assert!(blocked_at(raw), "{raw}");
        }
        for raw in ["+CLCC", "ATD5551234;", "AT+CHLD=2", "AT+BTRH?", "ATA", "AT+CHUP", "AT+VTS=1"] {
            assert!(!blocked_at(raw), "{raw}");
        }
    }

    #[test]
    fn sdp_mapping_for_defaults() {
        let s = sdp_features_from_hf(hf::DEFAULT, true);
        assert_eq!(
            s,
            sdp::EC_NR
                | sdp::THREE_WAY
                | sdp::CLI_PRESENTATION
                | sdp::REMOTE_VOLUME
                | sdp::WIDE_BAND_SPEECH
        );
        assert_eq!(s, 0x37);
    }

    #[test]
    fn sdp_mapping_without_wideband_drops_wbs() {
        let s = sdp_features_from_hf(hf::DEFAULT, false);
        assert_eq!(s & sdp::WIDE_BAND_SPEECH, 0);
    }

    #[test]
    fn negotiation_agreement() {
        let ag = ag::CODEC_NEGOTIATION | ag::ESCO_S4;
        assert!(codec_negotiation_agreed(hf::DEFAULT, ag));
        assert!(esco_s4_agreed(hf::DEFAULT, ag));
        assert!(!codec_negotiation_agreed(hf::DEFAULT, 0));
    }
}
