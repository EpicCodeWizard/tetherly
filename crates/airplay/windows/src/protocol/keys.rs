//! Key derivation for the session and the mirroring stream.

use aes::cipher::KeyIvInit;
use sha2::{Digest, Sha512};

/// AES-128-CTR with a 128-bit big-endian counter (OpenSSL's aes-128-ctr).
pub type AesCtr = ctr::Ctr128BE<aes::Aes128>;

pub fn aes_ctr(key: &[u8; 16], iv: &[u8; 16]) -> AesCtr {
    AesCtr::new(key.into(), iv.into())
}

/// First 16 bytes of SHA-512 over the concatenated parts.
pub fn sha512_16(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

/// The session key: the FairPlay key as is, or SHA-512(key || ecdh)[..16] after pair-verify.
pub fn session_key(fairplay_key: &[u8; 16], ecdh_secret: Option<&[u8; 32]>) -> [u8; 16] {
    match ecdh_secret {
        Some(s) => sha512_16(&[fairplay_key, s]),
        None => *fairplay_key,
    }
}

/// Video key and IV for one streamConnectionID. The ID is printed unsigned: signed printing
/// gave negative numbers and broke decryption in other receivers.
pub fn stream_key_iv(session_key: &[u8; 16], stream_connection_id: u64) -> ([u8; 16], [u8; 16]) {
    let key = sha512_16(&[format!("AirPlayStreamKey{stream_connection_id}").as_bytes(), session_key]);
    let iv = sha512_16(&[format!("AirPlayStreamIV{stream_connection_id}").as_bytes(), session_key]);
    (key, iv)
}

/// System random bytes (BCryptGenRandom).
pub fn random_bytes<const N: usize>() -> [u8; N] {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut b = [0u8; N];
    // SAFETY: the buffer is valid for its length; no algorithm handle with the system RNG flag.
    let r = unsafe { BCryptGenRandom(None, &mut b, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if r.is_err() {
        // never seen; fall back to something unique per call rather than zeros
        let t = tetherly_windows::qpc::qpc().to_le_bytes();
        let h = sha512_16(&[&t, &std::process::id().to_le_bytes()]);
        for (i, x) in b.iter_mut().enumerate() {
            *x = h[i % 16] ^ (i as u8);
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::StreamCipher;

    #[test]
    fn ctr_is_continuous_across_calls() {
        let (k, iv) = ([7u8; 16], [9u8; 16]);
        let data: Vec<u8> = (0..100u8).collect();
        let mut whole = data.clone();
        aes_ctr(&k, &iv).apply_keystream(&mut whole);
        let mut parts = data.clone();
        let mut c = aes_ctr(&k, &iv);
        let (a, b) = parts.split_at_mut(37);
        c.apply_keystream(a);
        c.apply_keystream(b);
        assert_eq!(whole, parts);
    }

    #[test]
    fn stream_key_depends_on_id() {
        let s = session_key(&[1; 16], Some(&[2; 32]));
        assert_ne!(s, [1; 16]);
        assert_ne!(stream_key_iv(&s, 1), stream_key_iv(&s, 2));
        assert_ne!(random_bytes::<16>(), random_bytes::<16>());
    }
}
