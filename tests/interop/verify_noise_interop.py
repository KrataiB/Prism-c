#!/usr/bin/env python3
"""Independent Noise Protocol rev 34 + Prism P3 HKDF cross-check verifier."""

import hashlib
import hmac
import json
import struct
import subprocess
import sys

from cryptography.hazmat.primitives.asymmetric.x25519 import (
    X25519PrivateKey,
    X25519PublicKey,
)
from cryptography.hazmat.primitives.ciphers.aead import AESGCM, ChaCha20Poly1305


def sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def hmac_sha256(key: bytes, data: bytes) -> bytes:
    return hmac.new(key, data, hashlib.sha256).digest()


def noise_hkdf(ck: bytes, ikm: bytes, num_outputs: int) -> tuple[bytes, ...]:
    temp_key = hmac_sha256(ck, ikm)
    out1 = hmac_sha256(temp_key, b"\x01")
    if num_outputs == 1:
        return (out1,)
    out2 = hmac_sha256(temp_key, out1 + b"\x02")
    if num_outputs == 2:
        return (out1, out2)
    out3 = hmac_sha256(temp_key, out2 + b"\x03")
    return (out1, out2, out3)


def rfc5869_hkdf(salt: bytes, ikm: bytes, info: bytes, length: int) -> bytes:
    if not salt:
        salt = b"\x00" * 32
    prk = hmac_sha256(salt, ikm)
    t = b""
    okm = b""
    counter = 1
    while len(okm) < length:
        t = hmac_sha256(prk, t + info + bytes([counter]))
        okm += t
        counter += 1
    return okm[:length]


class RefNoise:
    def __init__(self, proto_name: str, is_chacha: bool, is_psk: bool,
                 prologue: bytes, rs_pub: bytes, psk: bytes | None):
        raw = proto_name.encode("ascii")
        self.h = raw.ljust(32, b"\x00") if len(raw) <= 32 else sha256(raw)
        self.ck = self.h
        self.is_chacha = is_chacha
        self.is_psk = is_psk
        self.k: bytes | None = None
        self.n = 0
        self.psk = psk
        self.mix_hash(prologue)
        self.mix_hash(rs_pub)  # IK pre-message: <- s

    def mix_hash(self, data: bytes) -> None:
        self.h = sha256(self.h + data)

    def mix_key(self, ikm: bytes) -> None:
        self.ck, k = noise_hkdf(self.ck, ikm, 2)
        self.k = k
        self.n = 0

    def mix_key_and_hash(self, ikm: bytes) -> None:
        self.ck, th, tk = noise_hkdf(self.ck, ikm, 3)
        self.mix_hash(th)
        self.k = tk
        self.n = 0

    def _nonce(self) -> bytes:
        if self.is_chacha:
            return b"\x00" * 4 + struct.pack("<Q", self.n)
        return b"\x00" * 4 + struct.pack(">Q", self.n)

    def encrypt_and_hash(self, pt: bytes) -> bytes:
        assert self.k is not None
        cipher = ChaCha20Poly1305(self.k) if self.is_chacha else AESGCM(self.k)
        ct = cipher.encrypt(self._nonce(), pt, self.h)
        self.n += 1
        self.mix_hash(ct)
        return ct

    def split(self) -> tuple[bytes, bytes]:
        return noise_hkdf(self.ck, b"", 2)


def run_ref(suite_id: int) -> dict[str, str]:
    protos = {
        1: ("Noise_IK_25519_AESGCM_SHA256", False, False),
        2: ("Noise_IK_25519_ChaChaPoly_SHA256", True, False),
        3: ("Noise_IKpsk2_25519_AESGCM_SHA256", False, True),
        4: ("Noise_IKpsk2_25519_ChaChaPoly_SHA256", True, True),
    }
    name, is_chacha, is_psk = protos[suite_id]

    is_priv = X25519PrivateKey.from_private_bytes(bytes(0x10 + i for i in range(32)))
    rs_priv = X25519PrivateKey.from_private_bytes(bytes(0x30 + i for i in range(32)))
    ie_priv = X25519PrivateKey.from_private_bytes(bytes(0x50 + i for i in range(32)))
    re_priv = X25519PrivateKey.from_private_bytes(bytes(0x70 + i for i in range(32)))
    psk = bytes(0x90 + i for i in range(32))

    is_pub = is_priv.public_key().public_bytes_raw()
    rs_pub = rs_priv.public_key().public_bytes_raw()
    ie_pub = ie_priv.public_key().public_bytes_raw()
    re_pub = re_priv.public_key().public_bytes_raw()

    pair_binding = struct.unpack(">I", sha256(is_pub + rs_pub)[:4])[0]
    prologue = b"Prism P3 v1\x00" + struct.pack(">II", pair_binding, 123456)

    ns = RefNoise(name, is_chacha, is_psk, prologue, rs_pub, psk if is_psk else None)

    # msg1: -> e, es, s, ss
    msg1 = bytearray()
    msg1 += ie_pub
    ns.mix_hash(ie_pub)
    if is_psk:
        ns.mix_key(ie_pub)
    ns.mix_key(ie_priv.exchange(X25519PublicKey.from_public_bytes(rs_pub)))
    msg1 += ns.encrypt_and_hash(is_pub)
    ns.mix_key(is_priv.exchange(X25519PublicKey.from_public_bytes(rs_pub)))
    msg1 += ns.encrypt_and_hash(b"prism-p3-msg1-test")

    # msg2: <- e, ee, se [psk]
    msg2 = bytearray()
    msg2 += re_pub
    ns.mix_hash(re_pub)
    if is_psk:
        ns.mix_key(re_pub)
    ns.mix_key(re_priv.exchange(X25519PublicKey.from_public_bytes(ie_pub)))
    ns.mix_key(re_priv.exchange(X25519PublicKey.from_public_bytes(is_pub)))
    if is_psk:
        ns.mix_key_and_hash(psk)
    msg2 += ns.encrypt_and_hash(b"prism-p3-msg2-test")

    h = ns.h
    c1, c2 = ns.split()
    master = rfc5869_hkdf(h, c1 + c2, b"P3 media master", 32)
    media_salt = rfc5869_hkdf(b"\x00" * 32, h, b"P3 media salt", 32)
    sid_val = struct.unpack(">I", rfc5869_hkdf(b"\x00" * 32, h, b"P3 session id", 4))[0]
    sid_val = sid_val if sid_val != 0 else 1

    prk = hmac_sha256(media_salt, master)
    key_len = 32 if is_chacha else 16
    info = b"P2-epoch" + bytes([0]) + struct.pack(">I", sid_val)
    epoch0_key = hmac_sha256(prk, info + b"\x01")[:key_len]

    return {
        "prologue": prologue.hex(),
        "is_pub": is_pub.hex(),
        "rs_pub": rs_pub.hex(),
        "msg1": bytes(msg1).hex(),
        "msg2": bytes(msg2).hex(),
        "h": h.hex(),
        "c1": c1.hex(),
        "c2": c2.hex(),
        "master": master.hex(),
        "media_salt": media_salt.hex(),
        "session_id": f"{sid_val:08x}",
        "epoch0_key": epoch0_key.hex(),
    }


def main() -> int:
    if len(sys.argv) != 3:
        print(f"Usage: {sys.argv[0]} <path-to-noise_vector> <fixture-json>", file=sys.stderr)
        return 1
    helper = sys.argv[1]
    with open(sys.argv[2], encoding="utf-8") as fixture_file:
        fixtures = json.load(fixture_file)
    for suite_id in (1, 2, 3, 4):
        out = subprocess.check_output([helper, str(suite_id)], text=True)
        got = {}
        for line in out.strip().splitlines():
            k, v = line.split("=", 1)
            got[k] = v
        exp = run_ref(suite_id)
        if fixtures.get(str(suite_id)) != exp:
            print(f"FAIL suite={suite_id}: independent reference differs from fixture", file=sys.stderr)
            return 1
        for field, expected_val in exp.items():
            if got.get(field) != expected_val:
                print(
                    f"FAIL suite={suite_id} field={field}\n"
                    f"  got: {got.get(field)}\n"
                    f"  exp: {expected_val}",
                    file=sys.stderr,
                )
                return 1
        print(f"PASS suite=0x0{suite_id} ({got['protocol']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
