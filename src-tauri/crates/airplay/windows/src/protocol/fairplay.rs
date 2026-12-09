//! FairPlay SAP v3 for mirroring: canned fp-setup replies and the playfair key unwrap
//! (UxPlay lib/playfair and lib/fairplay_playfair.c, GPL-3.0, compiled by build.rs).
//!
//! fp-setup message 1 (16 bytes, version 3 at byte 4, mode at byte 14) gets one of four fixed
//! 142-byte replies. Message 2 (164 bytes) is kept and answered with a 12-byte header plus its
//! last 20 bytes. The 72-byte `ekey` of the first SETUP then unwraps to the 16-byte AES key.

#[path = "playfair_tables.rs"]
mod tables;

unsafe extern "C" {
    fn playfair_decrypt(message3: *mut u8, cipher_text: *mut u8, key_out: *mut u8);
}

pub const FP_MAGIC: &[u8; 4] = b"FPLY";
pub const FP_REPLY2_HEADER: [u8; 12] = [0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14];
pub const KEYMSG_LEN: usize = 164;
pub const EKEY_LEN: usize = 72;
pub const EIV_LEN: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FpError {
    /// Answered with 501 Not Implemented, as UxPlay does.
    Version(u8),
    Bad(String),
}

impl std::fmt::Display for FpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FpError::Version(v) => write!(f, "FairPlay version {v} is not supported"),
            FpError::Bad(s) => f.write_str(s),
        }
    }
}

/// One connection's FairPlay state.
#[derive(Default, Clone)]
pub struct PlayFair {
    keymsg: Option<[u8; KEYMSG_LEN]>,
}

impl PlayFair {
    /// One POST /fp-setup body in, the reply body out.
    pub fn setup(&mut self, msg: &[u8]) -> Result<Vec<u8>, FpError> {
        if msg.len() < 16 || &msg[..4] != FP_MAGIC {
            return Err(FpError::Bad(format!("fp-setup body of {} bytes is not FPLY", msg.len())));
        }
        if msg[4] != 3 {
            return Err(FpError::Version(msg[4]));
        }
        match msg.len() {
            16 => {
                let mode = msg[14] as usize;
                self.keymsg = None;
                tables::REPLY1
                    .get(mode)
                    .map(|r| r.to_vec())
                    .ok_or_else(|| FpError::Bad(format!("FairPlay mode {mode} not in 0..3")))
            }
            KEYMSG_LEN => {
                let mut k = [0u8; KEYMSG_LEN];
                k.copy_from_slice(msg);
                self.keymsg = Some(k);
                let mut out = FP_REPLY2_HEADER.to_vec();
                out.extend_from_slice(&msg[144..164]);
                Ok(out)
            }
            n => Err(FpError::Bad(format!("fp-setup body of {n} bytes"))),
        }
    }

    pub fn has_keymsg(&self) -> bool {
        self.keymsg.is_some()
    }

    /// The 72-byte `ekey` to the 16-byte AES key.
    pub fn decrypt_key(&self, ekey: &[u8]) -> Result<[u8; 16], String> {
        let mut m = self.keymsg.ok_or("ekey before the fp-setup handshake")?;
        // playfair indexes its tables with this byte; anything else would read out of bounds
        if m[12] > 3 {
            return Err(format!("fp-setup message 2 mode {} not in 0..3", m[12]));
        }
        let mut c: [u8; EKEY_LEN] = ekey.try_into().map_err(|_| format!("ekey of {} bytes, expected 72", ekey.len()))?;
        let mut out = [0u8; 16];
        // SAFETY: playfair reads 164 bytes of message3 and 72 of cipherText and writes 16.
        unsafe { playfair_decrypt(m.as_mut_ptr(), c.as_mut_ptr(), out.as_mut_ptr()) };
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase1_replies_by_mode() {
        let mut f = PlayFair::default();
        for mode in 0..4u8 {
            let mut req = [0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, mode, 0xbb];
            let r = f.setup(&req).unwrap();
            assert_eq!((r.len(), &r[..4], r[13]), (142, &b"FPLY"[..], mode));
            req[4] = 2;
            assert_eq!(f.setup(&req), Err(FpError::Version(2)));
        }
        let mut req = [0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, 4, 0xbb];
        assert!(f.setup(&req).is_err());
        req[0] = 0;
        assert!(f.setup(&req).is_err());
        assert!(f.setup(&[]).is_err());
    }

    #[test]
    fn decrypt_needs_handshake_and_sizes() {
        let mut f = PlayFair::default();
        assert!(f.decrypt_key(&[0u8; 72]).is_err());
        let mut m = vec![0u8; 164];
        m[..12].copy_from_slice(&[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x98]);
        m[12] = 9;
        assert_eq!(f.setup(&m).unwrap().len(), 32);
        assert!(f.decrypt_key(&[0u8; 72]).is_err(), "mode out of range");
        m[12] = 1;
        f.setup(&m).unwrap();
        assert!(f.decrypt_key(&[0u8; 71]).is_err());
        assert!(f.decrypt_key(&[0u8; 72]).is_ok());
    }
}
