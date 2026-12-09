//! Legacy pairing (pair-setup, pair-verify). Not advertised (bit 27 off), so iOS skips it; kept
//! so a sender that pairs anyway still gets through.
//!
//! pair-setup: the sender posts its 32-byte Ed25519 public key, we answer with ours.
//!
//! pair-verify message 1: `01 00 00 00 | sender X25519 pub (32) | sender Ed25519 pub (32)`.
//! We make an X25519 key pair, compute the shared secret, derive
//! `key = SHA-512("Pair-Verify-AES-Key" || secret)[..16]` and
//! `iv = SHA-512("Pair-Verify-AES-IV" || secret)[..16]`, sign `our X25519 pub || sender X25519 pub`
//! with Ed25519 and answer `our X25519 pub || AES-128-CTR(signature)`.
//!
//! pair-verify message 2: `00 00 00 00 | AES-128-CTR(sender signature)`. The CTR stream is
//! restarted with the same key and IV and advanced by 64 bytes (the bytes our own signature
//! used) before decrypting. The sender signs `sender X25519 pub || our X25519 pub`.
//!
//! The shared secret is mixed into the FairPlay AES key (see [`super::keys`]).

use aes::cipher::StreamCipher;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use x25519_dalek::{PublicKey, StaticSecret};

use super::keys::{aes_ctr, random_bytes, sha512_16};

/// The receiver's long-term Ed25519 key (its `pk` in TXT records and /info).
pub struct Identity {
    signing: SigningKey,
}

impl Identity {
    pub fn from_seed(seed: [u8; 32]) -> Identity {
        Identity { signing: SigningKey::from_bytes(&seed) }
    }
    pub fn random() -> Identity {
        Identity::from_seed(random_bytes())
    }
    pub fn public(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }
}

/// POST /pair-setup.
pub fn pair_setup(id: &Identity, body: &[u8]) -> Result<Vec<u8>, String> {
    if body.len() != 32 {
        return Err(format!("pair-setup body has {} bytes, expected 32", body.len()));
    }
    Ok(id.public().to_vec())
}

pub fn verify_key_iv(secret: &[u8; 32]) -> ([u8; 16], [u8; 16]) {
    (
        sha512_16(&[b"Pair-Verify-AES-Key", secret]),
        sha512_16(&[b"Pair-Verify-AES-IV", secret]),
    )
}

struct Pending {
    ours: [u8; 32],
    theirs: [u8; 32],
    their_ed: [u8; 32],
    secret: [u8; 32],
}

/// Per connection pair-verify state.
#[derive(Default)]
pub struct PairVerify {
    pending: Option<Pending>,
    /// X25519 shared secret once the sender's signature checked out.
    pub secret: Option<[u8; 32]>,
}

impl PairVerify {
    /// One POST /pair-verify body; returns the reply body.
    pub fn handle(&mut self, id: &Identity, body: &[u8]) -> Result<Vec<u8>, String> {
        match body.first() {
            Some(1) => self.step1(id, body),
            Some(0) => self.step2(body),
            _ => Err("pair-verify: unknown message".into()),
        }
    }

    fn step1(&mut self, id: &Identity, body: &[u8]) -> Result<Vec<u8>, String> {
        if body.len() < 68 {
            return Err(format!("pair-verify 1 has {} bytes, expected 68", body.len()));
        }
        let theirs: [u8; 32] = body[4..36].try_into().unwrap();
        let their_ed: [u8; 32] = body[36..68].try_into().unwrap();
        let sk = StaticSecret::from(random_bytes::<32>());
        let ours = PublicKey::from(&sk).to_bytes();
        let secret = sk.diffie_hellman(&PublicKey::from(theirs)).to_bytes();

        let mut msg = [0u8; 64];
        msg[..32].copy_from_slice(&ours);
        msg[32..].copy_from_slice(&theirs);
        let mut sig = id.signing.sign(&msg).to_bytes();
        let (key, iv) = verify_key_iv(&secret);
        aes_ctr(&key, &iv).apply_keystream(&mut sig);

        self.secret = None;
        self.pending = Some(Pending { ours, theirs, their_ed, secret });
        let mut out = ours.to_vec();
        out.extend_from_slice(&sig);
        Ok(out)
    }

    fn step2(&mut self, body: &[u8]) -> Result<Vec<u8>, String> {
        let p = self.pending.take().ok_or("pair-verify 2 without step 1")?;
        if body.len() < 68 {
            return Err(format!("pair-verify 2 has {} bytes, expected 68", body.len()));
        }
        let mut sig: [u8; 64] = body[4..68].try_into().unwrap();
        let (key, iv) = verify_key_iv(&p.secret);
        let mut c = aes_ctr(&key, &iv);
        c.apply_keystream(&mut [0u8; 64]);
        c.apply_keystream(&mut sig);

        let mut msg = [0u8; 64];
        msg[..32].copy_from_slice(&p.theirs);
        msg[32..].copy_from_slice(&p.ours);
        let vk = VerifyingKey::from_bytes(&p.their_ed).map_err(|e| format!("pair-verify: bad sender key: {e}"))?;
        vk.verify(&msg, &Signature::from_bytes(&sig))
            .map_err(|_| "pair-verify: sender signature does not match".to_string())?;
        self.secret = Some(p.secret);
        Ok(Vec::new())
    }
}

/// The sender side, for tests.
#[cfg(test)]
pub(crate) mod client {
    use super::*;

    pub struct Client {
        pub ed: SigningKey,
        x: StaticSecret,
        pub x_pub: [u8; 32],
        pub secret: Option<[u8; 32]>,
    }

    impl Client {
        pub fn new() -> Client {
            let x = StaticSecret::from(random_bytes::<32>());
            let x_pub = PublicKey::from(&x).to_bytes();
            Client { ed: SigningKey::from_bytes(&random_bytes()), x, x_pub, secret: None }
        }
        pub fn setup_body(&self) -> Vec<u8> {
            self.ed.verifying_key().to_bytes().to_vec()
        }
        pub fn verify1(&self) -> Vec<u8> {
            let mut m = vec![1, 0, 0, 0];
            m.extend_from_slice(&self.x_pub);
            m.extend_from_slice(&self.ed.verifying_key().to_bytes());
            m
        }
        /// Checks the receiver's reply and builds message 2.
        pub fn verify2(&mut self, server_ed: &[u8; 32], reply: &[u8]) -> Result<Vec<u8>, String> {
            if reply.len() != 96 {
                return Err(format!("reply has {} bytes", reply.len()));
            }
            let theirs: [u8; 32] = reply[..32].try_into().unwrap();
            let secret = self.x.diffie_hellman(&PublicKey::from(theirs)).to_bytes();
            let (key, iv) = verify_key_iv(&secret);
            let mut c = aes_ctr(&key, &iv);
            let mut sig: [u8; 64] = reply[32..96].try_into().unwrap();
            c.apply_keystream(&mut sig);
            let mut msg = theirs.to_vec();
            msg.extend_from_slice(&self.x_pub);
            VerifyingKey::from_bytes(server_ed)
                .map_err(|e| e.to_string())?
                .verify(&msg, &Signature::from_bytes(&sig))
                .map_err(|_| "receiver signature does not match".to_string())?;

            let mut mine_msg = self.x_pub.to_vec();
            mine_msg.extend_from_slice(&theirs);
            let mut mine = self.ed.sign(&mine_msg).to_bytes();
            c.apply_keystream(&mut mine);
            self.secret = Some(secret);
            let mut out = vec![0, 0, 0, 0];
            out.extend_from_slice(&mine);
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_pairing() {
        let id = Identity::random();
        let mut c = client::Client::new();
        assert_eq!(pair_setup(&id, &c.setup_body()).unwrap(), id.public());
        let mut pv = PairVerify::default();
        let r1 = pv.handle(&id, &c.verify1()).unwrap();
        let m2 = c.verify2(&id.public(), &r1).unwrap();
        assert!(pv.handle(&id, &m2).unwrap().is_empty());
        assert_eq!(pv.secret, c.secret);
    }

    #[test]
    fn rejects_bad_signature() {
        let id = Identity::random();
        let mut c = client::Client::new();
        let mut pv = PairVerify::default();
        let r1 = pv.handle(&id, &c.verify1()).unwrap();
        let mut m2 = c.verify2(&id.public(), &r1).unwrap();
        m2[10] ^= 1;
        assert!(pv.handle(&id, &m2).is_err());
        assert!(pv.secret.is_none());
    }
}
