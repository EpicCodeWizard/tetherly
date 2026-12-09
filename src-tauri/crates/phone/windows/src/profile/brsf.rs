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

    /// No codec negotiation or eSCO S4, so iOS does not offer the PC as a call
    /// audio route (the built-in path cannot carry audio).
    pub const CONTROL_ONLY: u16 = DEFAULT & !(CODEC_NEGOTIATION | ESCO_S4);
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
        assert_eq!(hf::CONTROL_ONLY, 0x177);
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
