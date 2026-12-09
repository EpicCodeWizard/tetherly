"""Reference vectors for the TetherFS wireless secure channel (TFW1).

Spec (both sides implement exactly this):
  secret      32 bytes, made by the phone, given to the PC only over the cable
  hello  C->S "TFW1" + cN (16 random bytes)
  reply  S->C sN (16) + HMAC-SHA256(secret, b"TFW1 server" + cN + sN)
  proof  C->S HMAC-SHA256(secret, b"TFW1 client" + cN + sN)
  prk         HMAC-SHA256(key=cN + sN, msg=secret)
  kC2S        HMAC-SHA256(prk, b"c2s" + b"\\x01")   (PC to phone)
  kS2C        HMAC-SHA256(prk, b"s2c" + b"\\x01")   (phone to PC)
  record      len (u32 LE, 1..1 MiB) + AES-256-GCM ciphertext + 16-byte tag
              nonce = 4 zero bytes + u64 LE record counter (per direction, from 0)
              associated data = the 4 length bytes
Run: python make_secure_vectors.py > secure_channel_vectors.json
"""
import hashlib
import hmac
import json

from cryptography.hazmat.primitives.ciphers.aead import AESGCM


def h(key, msg):
    return hmac.new(key, msg, hashlib.sha256).digest()


secret = bytes(range(32))
cN = bytes(range(0x40, 0x50))
sN = bytes(range(0x80, 0x90))
server_mac = h(secret, b"TFW1 server" + cN + sN)
client_mac = h(secret, b"TFW1 client" + cN + sN)
prk = h(cN + sN, secret)
k_c2s = h(prk, b"c2s\x01")
k_s2c = h(prk, b"s2c\x01")


def record(key, counter, plain):
    ln = len(plain).to_bytes(4, "little")
    nonce = b"\x00" * 4 + counter.to_bytes(8, "little")
    return ln + AESGCM(key).encrypt(nonce, plain, ln)


out = {
    "secret": secret.hex(),
    "clientNonce": cN.hex(),
    "serverNonce": sN.hex(),
    "serverMac": server_mac.hex(),
    "clientMac": client_mac.hex(),
    "keyC2S": k_c2s.hex(),
    "keyS2C": k_s2c.hex(),
    "c2sRecord0": record(k_c2s, 0, b"hello phone").hex(),
    "c2sRecord1": record(k_c2s, 1, b"second").hex(),
    "s2cRecord0": record(k_s2c, 0, b"hello pc").hex(),
}
print(json.dumps(out, indent=2))
