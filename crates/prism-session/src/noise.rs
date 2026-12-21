//! Noise IK / `IKpsk2` handshake, revision 34 (specification sections 8.3, 8.4
//! and 8.8).
//!
//! Both peers mix the prologue into the hash after `InitializeSymmetric`:
//! `"Prism P3 v1" || 0x00 || u32(pair_binding) || u32(confirm_code)` with
//! `pair_binding = BE32(SHA-256(pk_initiator || pk_responder))`.
//!
//! AEAD nonces are four zero bytes followed by the 64-bit counter: little
//! endian for ChaCha20-Poly1305, big endian for AES-GCM (section 8.3).

use prism_core::bytes::{read_be32, write_be32, write_be64, write_le64};
use prism_core::protocol::CipherSuite;
use prism_core::{Error, RandomSource, Status};
use prism_crypto::{self, AeadAlg, KeyPair, Sha256Hasher, Zeroizing};
use zeroize::Zeroize as _;

/// Prologue length defined by section 8.4.
pub const PROLOGUE_LEN: usize = 20;

/// Noise protocol name for a suite.
#[must_use]
pub const fn protocol_name(suite: CipherSuite) -> &'static str {
    match suite {
        CipherSuite::IkAesGcm => "Noise_IK_25519_AESGCM_SHA256",
        CipherSuite::IkChaChaPoly => "Noise_IK_25519_ChaChaPoly_SHA256",
        CipherSuite::IkPsk2AesGcm => "Noise_IKpsk2_25519_AESGCM_SHA256",
        CipherSuite::IkPsk2ChaChaPoly => "Noise_IKpsk2_25519_ChaChaPoly_SHA256",
    }
}

/// P2.1 media-plane AEAD for a suite: AES suites use AES-128-GCM, `ChaCha`
/// suites `ChaCha20-Poly1305` (section 8.3).
#[must_use]
pub const fn suite_to_p2_aead(suite: CipherSuite) -> AeadAlg {
    if suite.is_chacha() {
        AeadAlg::ChaCha20Poly1305
    } else {
        AeadAlg::Aes128Gcm
    }
}

/// Noise handshake AEAD for a suite (AESGCM is 32-byte keyed inside Noise).
#[must_use]
pub const fn suite_to_noise_aead(suite: CipherSuite) -> AeadAlg {
    if suite.is_chacha() {
        AeadAlg::ChaCha20Poly1305
    } else {
        AeadAlg::Aes256Gcm
    }
}

/// True for the `IKpsk2` suites, which mix a PSK into message 2.
#[must_use]
pub const fn is_psk_suite(suite: CipherSuite) -> bool {
    suite.uses_psk()
}

/// Builds the 20-byte prologue of section 8.4.
#[must_use]
pub fn build_prologue(
    pk_init: [u8; 32],
    pk_resp: [u8; 32],
    confirm_code: u32,
) -> [u8; PROLOGUE_LEN] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(&pk_init);
    hasher.update(&pk_resp);
    let digest = hasher.finalize();
    let mut out = [0u8; PROLOGUE_LEN];
    out[0..11].copy_from_slice(b"Prism P3 v1");
    out[11] = 0;
    write_be32(
        (&mut out[12..16]).try_into().unwrap(),
        read_be32(digest.first_chunk::<4>().unwrap()),
    );
    write_be32((&mut out[16..20]).try_into().unwrap(), confirm_code);
    out
}

/// Noise symmetric state plus the static/ephemeral keys of one handshake role.
/// All symmetric and private key fields are private and zeroized on drop.
pub struct Handshake {
    pub suite: CipherSuite,
    pub aead_alg: AeadAlg,
    pub is_psk: bool,
    pub is_initiator: bool,
    has_key: bool,
    nonce: u64,
    k: Zeroizing<[u8; 32]>,
    ck: Zeroizing<[u8; 32]>,
    pub h: [u8; 32],
    s_priv: Zeroizing<[u8; 32]>,
    pub s_pub: [u8; 32],
    pub rs_pub: [u8; 32],
    e_priv: Zeroizing<[u8; 32]>,
    pub e_pub: [u8; 32],
    pub re_pub: [u8; 32],
    psk: Zeroizing<[u8; 32]>,
    has_psk_val: bool,
    pub(crate) has_override_e: bool,
    override_e_priv: Zeroizing<[u8; 32]>,
    pub(crate) c1: Zeroizing<[u8; 32]>,
    pub(crate) c2: Zeroizing<[u8; 32]>,
    pub done: bool,
}

impl Handshake {
    /// Initializes the symmetric state.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a missing PSK or missing responder key for the initiator.
    pub fn new(
        suite: CipherSuite,
        is_initiator: bool,
        local_static: &KeyPair,
        peer_static_pub: Option<[u8; 32]>,
        psk: Option<[u8; 32]>,
        prologue: [u8; PROLOGUE_LEN],
    ) -> Result<Self, Status> {
        let name = protocol_name(suite);
        let psk_suite = is_psk_suite(suite);
        if psk_suite && psk.is_none() {
            return Err(Status::Invalid);
        }
        if is_initiator && peer_static_pub.is_none() {
            return Err(Status::Invalid);
        }

        let mut ns = Self {
            suite,
            aead_alg: suite_to_noise_aead(suite),
            is_psk: psk_suite,
            is_initiator,
            has_key: false,
            nonce: 0,
            k: Zeroizing::new([0; 32]),
            ck: Zeroizing::new([0; 32]),
            h: [0; 32],
            s_priv: Zeroizing::new(*local_static.secret_bytes()),
            s_pub: local_static.public,
            rs_pub: peer_static_pub.unwrap_or([0; 32]),
            e_priv: Zeroizing::new([0; 32]),
            e_pub: [0; 32],
            re_pub: [0; 32],
            psk: Zeroizing::new([0; 32]),
            has_psk_val: false,
            has_override_e: false,
            override_e_priv: Zeroizing::new([0; 32]),
            c1: Zeroizing::new([0; 32]),
            c2: Zeroizing::new([0; 32]),
            done: false,
        };
        if let Some(value) = psk
            && psk_suite
        {
            ns.psk = Zeroizing::new(value);
            ns.has_psk_val = true;
        }

        if name.len() <= 32 {
            ns.h = [0; 32];
            ns.h[..name.len()].copy_from_slice(name.as_bytes());
        } else {
            ns.h = prism_crypto::sha256(name.as_bytes());
        }
        ns.ck = Zeroizing::new(ns.h);
        ns.mix_hash(&prologue);
        let resp_s = if is_initiator { ns.rs_pub } else { ns.s_pub };
        ns.mix_hash(&resp_s);
        Ok(ns)
    }

    /// Read-only access to the `Split()` transport keys for vector checks.
    #[cfg(any(test, feature = "test-util"))]
    #[must_use]
    pub fn split_keys_for_test(&self) -> (&[u8; 32], &[u8; 32]) {
        (&self.c1, &self.c2)
    }

    /// Deterministic ephemeral private key for fixed-seed vectors or pre-drawn
    /// ephemerals.
    pub fn set_ephemeral(&mut self, e_priv: [u8; 32]) {
        self.override_e_priv = Zeroizing::new(e_priv);
        self.has_override_e = true;
    }

    const fn nonce_bytes(&self, n: u64) -> [u8; 12] {
        let mut out = [0u8; 12];
        let mut tail = [0u8; 8];
        if matches!(self.aead_alg, AeadAlg::ChaCha20Poly1305) {
            write_le64(&mut tail, n);
        } else {
            write_be64(&mut tail, n);
        }
        out[4] = tail[0];
        out[5] = tail[1];
        out[6] = tail[2];
        out[7] = tail[3];
        out[8] = tail[4];
        out[9] = tail[5];
        out[10] = tail[6];
        out[11] = tail[7];
        out
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let mut hasher = Sha256Hasher::new();
        hasher.update(&self.h);
        hasher.update(data);
        self.h = hasher.finalize();
    }

    /// Noise rev 34 `HKDF(ck, ikm, num_outputs)` using stack buffers only so
    /// intermediate key material is zeroized without heap allocations.
    fn hkdf(ck: &[u8; 32], ikm: &[u8], num_outputs: usize, out: &mut Zeroizing<[[u8; 32]; 3]>) {
        let temp_key = Zeroizing::new(prism_crypto::hmac_sha256(ck, ikm));
        out[0] = prism_crypto::hmac_sha256(temp_key.as_ref(), &[0x01]);
        if num_outputs == 1 {
            return;
        }
        let mut step = Zeroizing::new([0u8; 33]);
        step[..32].copy_from_slice(&out[0]);
        step[32] = 0x02;
        out[1] = prism_crypto::hmac_sha256(temp_key.as_ref(), step.as_ref());
        if num_outputs == 2 {
            return;
        }
        step[..32].copy_from_slice(&out[1]);
        step[32] = 0x03;
        out[2] = prism_crypto::hmac_sha256(temp_key.as_ref(), step.as_ref());
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let mut out = Zeroizing::new([[0u8; 32]; 3]);
        Self::hkdf(&self.ck, ikm, 2, &mut out);
        *self.ck = out[0];
        *self.k = out[1];
        self.nonce = 0;
        self.has_key = true;
    }

    fn mix_key_and_hash(&mut self, ikm: &[u8]) {
        let mut out = Zeroizing::new([[0u8; 32]; 3]);
        Self::hkdf(&self.ck, ikm, 3, &mut out);
        *self.ck = out[0];
        self.mix_hash(&out[1]);
        *self.k = out[2];
        self.nonce = 0;
        self.has_key = true;
    }

    fn encrypt_and_hash(&mut self, pt: &[u8], out: &mut [u8]) -> Result<usize, Status> {
        if !self.has_key {
            out[..pt.len()].copy_from_slice(pt);
            self.mix_hash(&out[..pt.len()]);
            return Ok(pt.len());
        }
        let nonce = self.nonce_bytes(self.nonce);
        let ct_len = pt.len() + prism_crypto::TAG_LENGTH;
        let (ct, tag) = out[..ct_len].split_at_mut(pt.len());
        let tag: &mut [u8; prism_crypto::TAG_LENGTH] = tag.try_into().unwrap();
        prism_crypto::aead_seal(self.aead_alg, self.k.as_ref(), &nonce, &self.h, pt, ct, tag)
            .map_err(|_| Status::Crypto)?;
        self.nonce += 1;
        self.mix_hash(&out[..ct_len]);
        Ok(ct_len)
    }

    fn decrypt_and_hash(&mut self, ct: &[u8], out_pt: &mut [u8]) -> Result<usize, Status> {
        if !self.has_key {
            out_pt[..ct.len()].copy_from_slice(ct);
            self.mix_hash(ct);
            return Ok(ct.len());
        }
        if ct.len() < prism_crypto::TAG_LENGTH {
            return Err(Status::P3Prologue);
        }
        let pt_len = ct.len() - prism_crypto::TAG_LENGTH;
        let nonce = self.nonce_bytes(self.nonce);
        let tag: [u8; prism_crypto::TAG_LENGTH] = ct[pt_len..].try_into().unwrap();
        prism_crypto::aead_open(
            self.aead_alg,
            self.k.as_ref(),
            &nonce,
            &self.h,
            &ct[..pt_len],
            tag,
            &mut out_pt[..pt_len],
        )
        .map_err(|_| Status::P3Prologue)?;
        self.nonce += 1;
        self.mix_hash(ct);
        Ok(pt_len)
    }

    fn split(&mut self) {
        let mut out = Zeroizing::new([[0u8; 32]; 3]);
        Self::hkdf(&self.ck, &[], 2, &mut out);
        *self.c1 = out[0];
        *self.c2 = out[1];
        self.done = true;
    }

    fn new_ephemeral(&mut self, rng: &mut dyn RandomSource) -> Result<(), Status> {
        if self.has_override_e {
            *self.e_priv = *self.override_e_priv;
        } else {
            rng.fill(self.e_priv.as_mut())?;
        }
        self.e_pub = prism_crypto::x25519_public(&self.e_priv);
        Ok(())
    }

    /// `-> e, es, s, ss` plus the encrypted payload.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::BufferTooSmall`], [`Status::Crypto`],
    /// [`Status::Io`].
    pub fn write_msg1(
        &mut self,
        payload: &[u8],
        out: &mut [u8],
        rng: &mut dyn RandomSource,
    ) -> Result<usize, Error> {
        if !self.is_initiator {
            return Err(Status::Invalid.into());
        }
        let need = 32 + 48 + payload.len() + 16;
        if out.len() < need {
            return Err(Status::BufferTooSmall.into());
        }

        self.new_ephemeral(rng)?;
        out[..32].copy_from_slice(&self.e_pub);
        let mut pos = 32usize;
        let e_pub = self.e_pub;
        self.mix_hash(&e_pub);
        if self.is_psk {
            self.mix_key(&e_pub);
        }

        let dh =
            prism_crypto::x25519_dh(&self.e_priv, &self.rs_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        let s_pub = self.s_pub;
        pos += self
            .encrypt_and_hash(&s_pub, &mut out[pos..])
            .inspect_err(|_| self.zeroize())?;

        let dh =
            prism_crypto::x25519_dh(&self.s_priv, &self.rs_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        pos += self
            .encrypt_and_hash(payload, &mut out[pos..])
            .inspect_err(|_| self.zeroize())?;
        Ok(pos)
    }

    /// Reads message 1 as the responder.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::P3Prologue`], [`Status::P3UnknownKey`],
    /// [`Status::BufferTooSmall`], [`Status::Crypto`].
    pub fn read_msg1(
        &mut self,
        msg: &[u8],
        expected_peer_pub: Option<[u8; 32]>,
        out_payload: &mut [u8],
    ) -> Result<usize, Status> {
        if self.is_initiator {
            return Err(Status::Invalid);
        }
        if msg.len() < 80 + 16 {
            return Err(Status::P3Prologue);
        }
        let plaintext_len = msg.len() - 80 - 16;
        if plaintext_len > out_payload.len() {
            return Err(Status::BufferTooSmall);
        }

        self.re_pub.copy_from_slice(&msg[0..32]);
        let re_pub = self.re_pub;
        self.mix_hash(&re_pub);
        if self.is_psk {
            self.mix_key(&re_pub);
        }

        let dh =
            prism_crypto::x25519_dh(&self.s_priv, &self.re_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        let mut s_buf = [0u8; 32];
        let s_pt_len = self
            .decrypt_and_hash(&msg[32..80], &mut s_buf)
            .map_err(|_| {
                self.zeroize();
                Status::P3Prologue
            })?;
        self.rs_pub = s_buf;
        if s_pt_len != 32 {
            self.zeroize();
            return Err(Status::P3Prologue);
        }
        if let Some(expected) = expected_peer_pub
            && !prism_crypto::ct_eq(&self.rs_pub, &expected)
        {
            self.zeroize();
            return Err(Status::P3UnknownKey);
        }

        let dh =
            prism_crypto::x25519_dh(&self.s_priv, &self.rs_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        self.decrypt_and_hash(&msg[80..], out_payload).map_err(|_| {
            self.zeroize();
            Status::P3Prologue
        })
    }

    /// `<- e, ee, se, [psk]` plus the encrypted payload, then `Split()`.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::BufferTooSmall`], [`Status::Crypto`],
    /// [`Status::Io`].
    pub fn write_msg2(
        &mut self,
        payload: &[u8],
        out: &mut [u8],
        rng: &mut dyn RandomSource,
    ) -> Result<usize, Error> {
        if self.is_initiator {
            return Err(Status::Invalid.into());
        }
        let need = 32 + payload.len() + 16;
        if out.len() < need {
            return Err(Status::BufferTooSmall.into());
        }

        self.new_ephemeral(rng)?;
        out[..32].copy_from_slice(&self.e_pub);
        let mut pos = 32usize;
        let e_pub = self.e_pub;
        self.mix_hash(&e_pub);
        if self.is_psk {
            self.mix_key(&e_pub);
        }

        let dh =
            prism_crypto::x25519_dh(&self.e_priv, &self.re_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        let dh =
            prism_crypto::x25519_dh(&self.e_priv, &self.rs_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        if self.is_psk {
            let psk = Zeroizing::new(*self.psk);
            self.mix_key_and_hash(psk.as_ref());
        }

        pos += self
            .encrypt_and_hash(payload, &mut out[pos..])
            .inspect_err(|_| self.zeroize())?;

        self.split();
        self.zeroize_transient();
        Ok(pos)
    }

    /// Reads message 2 as the initiator and completes with `Split()`.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::P3Prologue`], [`Status::BufferTooSmall`],
    /// [`Status::Crypto`].
    pub fn read_msg2(&mut self, msg: &[u8], out_payload: &mut [u8]) -> Result<usize, Status> {
        if !self.is_initiator {
            return Err(Status::Invalid);
        }
        if msg.len() < 32 + 16 {
            return Err(Status::P3Prologue);
        }
        let plaintext_len = msg.len() - 32 - 16;
        if plaintext_len > out_payload.len() {
            return Err(Status::BufferTooSmall);
        }

        self.re_pub.copy_from_slice(&msg[0..32]);
        let re_pub = self.re_pub;
        self.mix_hash(&re_pub);
        if self.is_psk {
            self.mix_key(&re_pub);
        }

        let dh =
            prism_crypto::x25519_dh(&self.e_priv, &self.re_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        let dh =
            prism_crypto::x25519_dh(&self.s_priv, &self.re_pub).inspect_err(|_| self.zeroize())?;
        self.mix_key(dh.as_ref());

        if self.is_psk {
            let psk = Zeroizing::new(*self.psk);
            self.mix_key_and_hash(psk.as_ref());
        }

        let pay_len = self
            .decrypt_and_hash(&msg[32..], out_payload)
            .map_err(|_| {
                self.zeroize();
                Status::P3Prologue
            })?;

        self.split();
        self.zeroize_transient();
        Ok(pay_len)
    }

    fn zeroize_transient(&mut self) {
        self.e_priv.zeroize();
        self.override_e_priv.zeroize();
        self.k.zeroize();
        self.ck.zeroize();
        self.psk.zeroize();
        self.has_override_e = false;
    }

    /// Erases all secret state and clears `has_key`/`done`.
    pub fn zeroize(&mut self) {
        self.k.zeroize();
        self.ck.zeroize();
        self.s_priv.zeroize();
        self.e_priv.zeroize();
        self.override_e_priv.zeroize();
        self.psk.zeroize();
        self.c1.zeroize();
        self.c2.zeroize();
        self.has_key = false;
        self.has_override_e = false;
        self.done = false;
    }
}

impl Default for Handshake {
    fn default() -> Self {
        Self {
            suite: CipherSuite::IkAesGcm,
            aead_alg: AeadAlg::Aes256Gcm,
            is_psk: false,
            is_initiator: false,
            has_key: false,
            nonce: 0,
            k: Zeroizing::new([0; 32]),
            ck: Zeroizing::new([0; 32]),
            h: [0; 32],
            s_priv: Zeroizing::new([0; 32]),
            s_pub: [0; 32],
            rs_pub: [0; 32],
            e_priv: Zeroizing::new([0; 32]),
            e_pub: [0; 32],
            re_pub: [0; 32],
            psk: Zeroizing::new([0; 32]),
            has_psk_val: false,
            has_override_e: false,
            override_e_priv: Zeroizing::new([0; 32]),
            c1: Zeroizing::new([0; 32]),
            c2: Zeroizing::new([0; 32]),
            done: false,
        }
    }
}

/// P3 media derivation output (section 8.8), feeding the P2.1 key schedule.
#[derive(Clone)]
pub struct MediaSecrets {
    pub master: Zeroizing<[u8; 32]>,
    pub media_salt: Zeroizing<[u8; 32]>,
    pub session_id: u32,
}

impl MediaSecrets {
    pub fn zeroize(&mut self) {
        self.master.zeroize();
        self.media_salt.zeroize();
    }
}

/// `master = HKDF(h, c1 || c2, "P3 media master")`,
/// `media_salt = HKDF(0^32, h, "P3 media salt")`,
/// `sid = BE32(HKDF(0^32, h, "P3 session id", 4))`, zero mapped to one.
#[must_use]
pub fn derive_media_secrets(h: [u8; 32], c1: [u8; 32], c2: [u8; 32]) -> MediaSecrets {
    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(&c1);
    ikm[32..].copy_from_slice(&c2);
    let mut out = MediaSecrets {
        master: Zeroizing::new([0; 32]),
        media_salt: Zeroizing::new([0; 32]),
        session_id: 0,
    };
    prism_crypto::hkdf(&h, ikm.as_ref(), b"P3 media master", out.master.as_mut())
        .expect("32-byte HKDF output within limit");

    let zero_salt = [0u8; 32];
    prism_crypto::hkdf(&zero_salt, &h, b"P3 media salt", out.media_salt.as_mut())
        .expect("32-byte HKDF output within limit");
    let mut sid_bytes = [0u8; 4];
    prism_crypto::hkdf(&zero_salt, &h, b"P3 session id", &mut sid_bytes)
        .expect("4-byte HKDF output within limit");
    let sid = read_be32(&sid_bytes);
    out.session_id = if sid == 0 { 1 } else { sid };
    out
}

#[cfg(any(test, feature = "test-util"))]
#[must_use]
pub fn test_secret(seed: u8) -> [u8; 32] {
    [seed; 32]
}

#[cfg(any(test, feature = "test-util"))]
#[must_use]
pub fn test_keypair(seed: u8) -> KeyPair {
    KeyPair::from_secret([seed; 32])
}

#[cfg(any(test, feature = "test-util"))]
#[must_use]
pub fn test_secret_increment(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8);
    }
    out
}

#[cfg(any(test, feature = "test-util"))]
#[must_use]
pub fn test_keypair_increment(seed: u8) -> KeyPair {
    KeyPair::from_secret(test_secret_increment(seed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_media::media::keys::MediaContext;

    struct FixedRandom(u8);

    impl RandomSource for FixedRandom {
        fn fill(&mut self, out: &mut [u8]) -> Result<(), Status> {
            out.copy_from_slice(&test_secret_increment(self.0)[..out.len()]);
            Ok(())
        }
    }

    fn hex(data: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        for b in data {
            write!(s, "{b:02x}").unwrap();
        }
        s
    }

    #[test]
    fn fixed_seed_vectors_match_tests_fixtures_noise_json() {
        struct Expected {
            prologue: &'static str,
            msg1: &'static str,
            msg2: &'static str,
            h: &'static str,
            c1: &'static str,
            c2: &'static str,
            master: &'static str,
            media_salt: &'static str,
            session_id: u32,
            epoch0_key: &'static str,
        }
        let expected = [
            Expected {
                prologue: "507269736d205033207631008d4a579b0001e240",
                msg1: "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c59078670595f5d37318295b849d340580168e178a9c32f4403ee8ec962d2b491a34ba5c6e605ec13642967c0f0f6874d5d20f60a739cb523d2fe465257c1324f04f2d195144c1dd49f8bb2fbd4f6e88d83e1",
                msg2: "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c482342d3fc64e6568b98869dca53b7f889cf0dd9b8fc7c17152705223117fab7138571b8",
                h: "4e8c746e68eafb0b7ef2d164090e9de5bf40590ac6f7d4a1d0963172d96fcdb6",
                c1: "701a390a5ad86b2a89c1ae97309968f4353e4366812f7ad481825b1fb4dad074",
                c2: "e2dafd8d557857986216e8dbe8277cad336caec9bc8d7b551c6d177b42dca4f9",
                master: "b6ccccbbb2556262c90d960933d3725ed796bd0d7636c4edf0e76041c5c6d07c",
                media_salt: "1e3217e9260749f060afe880414d5364f4f76ba48b870d45e36ac7af531da505",
                session_id: 0x7486_e301,
                epoch0_key: "05bb834d6cf83e2401cb9fd9ee77239e",
            },
            Expected {
                prologue: "507269736d205033207631008d4a579b0001e240",
                msg1: "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c6e23fa619a9898607591b362886731c1bace1c9a3d42d0e1cd2dad0bf50f3150b538b748279441cd6a941c61f561d73e9678d667eeac4147f84bf1468a02254b2c480cf7c27ee7b224bee260143510c879a9",
                msg2: "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c48232f80bc85f429122f779eedb724313f48202c9cb8f8a22c2eafa0e05a26d7d1b1d535",
                h: "2d392b4d5f17ed1dc4b7443ed4e0b61835039de0207eb7e29030aa91c6d9cd69",
                c1: "0f578066a56d52e7bc786eaecaf6379f7201f30bda3e2583cc5177e488cf5e36",
                c2: "6bcfc79526d4f83f3ac003ce425e13613c6842c685c704c0a90944fc0d85ee3e",
                master: "5a546333de3c85ffac659b2c02591f35e2569e29f929dfb4db7764c4266884dc",
                media_salt: "cd2e7e2ed5d67c4044b99145b7dd4bab2ce83ce351498f9252c85c8b790a89f9",
                session_id: 0xa15d_a57d,
                epoch0_key: "4937a201e0f54e082a5a88d2cdb8ea5d04daa9ea5e9352e88bd70c8f5f388012",
            },
            Expected {
                prologue: "507269736d205033207631008d4a579b0001e240",
                msg1: "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1c33eb26435ffb37ba306e7b14beb64f6048e4096c07d753c6ba3d07a861548a40df2837f51367fda64439c53735b81dfede6ef3e6367ffe68945aa0b8c9ba46340543a0d4dddfcb2e0e5f65139fe4345dfefe",
                msg2: "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c4823c424896a13c54ba0cece2de0ad91aace780fe2a4946efcf5afd2ab43e0cd3b23ba5f",
                h: "363ac1ed03b049e55ab4bcd8645b88825541913fc50b4181f5885acf1e4749e9",
                c1: "854662f2fef35f4ac1277b0b9508ff28e63dbe186ef0a09d9307fd47514308b8",
                c2: "27303d7ce2a57b51d0351ab0bfc621434d69ad828bbe2425e11025c279b50952",
                master: "6bc591c1c05a978df568e751b9b505ab15d4f41a5bf612d43db412c563919707",
                media_salt: "b7654307dfebae9a76dd4444c2329fe7725d959b984b567dc86f8647a951496f",
                session_id: 0x0e0c_8570,
                epoch0_key: "d891167420876545067c1f186149ad28",
            },
            Expected {
                prologue: "507269736d205033207631008d4a579b0001e240",
                msg1: "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1cc6edc6a8fefe3117356c9bb0572617746ce64eff188ac98998a740116e0f52770b3a2fe789c6257e188ad933e5f3bcd38bffaaf8c0ac4220780f4305e7a8685ae6e8bf7d681052a23cfdee0d1aab1cc66942",
                msg2: "23b7bb8c91ae008711fb12846780bcdf1e065f821bdfec49f57e7c7dcd4c4823e6bec0d8706d4b077149e1da7f3664ba3cc9bcaaaccd5ea4125fb543926de571a095",
                h: "aa9427135a8d87a94affef8e2be9707cf67a255dfcedf4d11829faf895c23cba",
                c1: "1bcba82de84bcc4308fb6afd75bb8255d35c07e322700e6185baebbce181bbe5",
                c2: "f00e631647d3b8b0df4d9905eb95e0bc285ce27bfc93da48ee2baac6b393ac74",
                master: "eb0d9a30abc6463cce50b5414e797dd764c58809f01e6fd612ed1bce916d7e1d",
                media_salt: "8c3af69c2ab52e5781af0aff5ca0af0341ea0d9721ef0a7254abf06ac2d4e3c8",
                session_id: 0x593e_b4ee,
                epoch0_key: "65494d10ddf9ea447438323ffbbc1e4d58a420f22c4304db0aa8f5bb94ff0511",
            },
        ];

        let is_kp = test_keypair_increment(0x10);
        let rs_kp = test_keypair_increment(0x30);
        let prologue = build_prologue(is_kp.public, rs_kp.public, 123_456);
        let suites = [
            CipherSuite::IkAesGcm,
            CipherSuite::IkChaChaPoly,
            CipherSuite::IkPsk2AesGcm,
            CipherSuite::IkPsk2ChaChaPoly,
        ];
        for (i, suite) in suites.iter().enumerate() {
            let e = &expected[i];
            assert_eq!(e.prologue, hex(&prologue));
            let psk: Option<[u8; 32]> = if is_psk_suite(*suite) {
                Some(test_secret_increment(0x90))
            } else {
                None
            };
            let mut init_hs =
                Handshake::new(*suite, true, &is_kp, Some(rs_kp.public), psk, prologue).unwrap();
            let mut resp_hs = Handshake::new(*suite, false, &rs_kp, None, psk, prologue).unwrap();
            init_hs.set_ephemeral(test_secret_increment(0x50));
            resp_hs.set_ephemeral(test_secret_increment(0x70));
            let mut rng = FixedRandom(0);

            let mut msg1 = [0u8; 256];
            let mut msg2 = [0u8; 256];
            let mut dec1 = [0u8; 256];
            let mut dec2 = [0u8; 256];
            let msg1_len = init_hs
                .write_msg1(b"prism-p3-msg1-test", &mut msg1, &mut rng)
                .unwrap();
            resp_hs
                .read_msg1(&msg1[..msg1_len], Some(is_kp.public), &mut dec1)
                .unwrap();
            let msg2_len = resp_hs
                .write_msg2(b"prism-p3-msg2-test", &mut msg2, &mut rng)
                .unwrap();
            init_hs.read_msg2(&msg2[..msg2_len], &mut dec2).unwrap();

            assert_eq!(e.msg1, hex(&msg1[..msg1_len]));
            assert_eq!(e.msg2, hex(&msg2[..msg2_len]));
            assert_eq!(e.h, hex(&init_hs.h));
            assert_eq!(e.c1, hex(init_hs.c1.as_ref()));
            assert_eq!(e.c2, hex(init_hs.c2.as_ref()));

            let secrets = derive_media_secrets(init_hs.h, *init_hs.c1, *init_hs.c2);
            assert_eq!(e.master, hex(secrets.master.as_ref()));
            assert_eq!(e.media_salt, hex(secrets.media_salt.as_ref()));
            assert_eq!(e.session_id, secrets.session_id);

            let mut ks = MediaContext::new(
                &secrets.master,
                &secrets.media_salt,
                secrets.session_id,
                suite_to_p2_aead(*suite),
                0,
                0,
            )
            .unwrap();
            assert_eq!(e.epoch0_key, hex(ks.current_key_for_test()));
            ks.zeroize_all();
        }
    }

    #[test]
    fn protocol_names_and_suite_mapping() {
        assert_eq!(
            "Noise_IK_25519_AESGCM_SHA256",
            protocol_name(CipherSuite::IkAesGcm)
        );
        assert_eq!(
            "Noise_IKpsk2_25519_ChaChaPoly_SHA256",
            protocol_name(CipherSuite::IkPsk2ChaChaPoly)
        );
        assert_eq!(None, CipherSuite::from_u8(9));
        assert_eq!(AeadAlg::Aes128Gcm, suite_to_p2_aead(CipherSuite::IkAesGcm));
        assert_eq!(
            AeadAlg::ChaCha20Poly1305,
            suite_to_p2_aead(CipherSuite::IkPsk2ChaChaPoly)
        );
        assert_eq!(
            AeadAlg::Aes256Gcm,
            suite_to_noise_aead(CipherSuite::IkPsk2AesGcm)
        );
    }

    #[test]
    fn prologue_layout() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let prologue = build_prologue(initiator.public, responder.public, 123_456);
        assert_eq!(b"Prism P3 v1", &prologue[0..11]);
        assert_eq!(0, prologue[11]);
        assert_eq!(123_456, read_be32((&prologue[16..20]).try_into().unwrap()));
        let both = [&initiator.public[..], &responder.public[..]].concat();
        let digest = prism_crypto::sha256(&both);
        assert_eq!(
            read_be32(digest.first_chunk::<4>().unwrap()),
            read_be32((&prologue[12..16]).try_into().unwrap())
        );
        let swapped = build_prologue(responder.public, initiator.public, 123_456);
        assert_ne!(prologue[12..16], swapped[12..16]);
    }

    #[test]
    fn all_four_suites_complete_a_handshake_and_agree_on_h_c1_c2() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let prologue = build_prologue(initiator.public, responder.public, 123_456);
        let suites = [
            CipherSuite::IkAesGcm,
            CipherSuite::IkChaChaPoly,
            CipherSuite::IkPsk2AesGcm,
            CipherSuite::IkPsk2ChaChaPoly,
        ];
        for (i, suite) in suites.iter().enumerate() {
            let psk_value: Option<[u8; 32]> = if i >= 2 { Some([0x90; 32]) } else { None };
            let mut init_hs = Handshake::new(
                *suite,
                true,
                &initiator,
                Some(responder.public),
                psk_value,
                prologue,
            )
            .unwrap();
            let mut resp_hs =
                Handshake::new(*suite, false, &responder, None, psk_value, prologue).unwrap();
            init_hs.set_ephemeral(test_secret(0x50));
            resp_hs.set_ephemeral(test_secret(0x70));
            let mut rng = FixedRandom(0);

            let mut msg1 = [0u8; 256];
            let msg1_len = init_hs.write_msg1(b"hello-1", &mut msg1, &mut rng).unwrap();
            assert_eq!(80 + 7 + 16, msg1_len);
            let mut dec1 = [0u8; 64];
            let dec1_len = resp_hs
                .read_msg1(&msg1[..msg1_len], Some(initiator.public), &mut dec1)
                .unwrap();
            assert_eq!(b"hello-1", &dec1[..dec1_len]);

            let mut msg2 = [0u8; 256];
            let msg2_len = resp_hs.write_msg2(b"hello-2", &mut msg2, &mut rng).unwrap();
            assert_eq!(32 + 7 + 16, msg2_len);
            let mut dec2 = [0u8; 64];
            let dec2_len = init_hs.read_msg2(&msg2[..msg2_len], &mut dec2).unwrap();
            assert_eq!(b"hello-2", &dec2[..dec2_len]);

            assert_eq!(init_hs.h, resp_hs.h);
            assert_eq!(init_hs.c1, resp_hs.c1);
            assert_eq!(init_hs.c2, resp_hs.c2);
            assert_ne!(init_hs.c1, init_hs.c2);
        }
    }

    #[test]
    fn tampered_response_tag_fails_with_p3_prologue() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let prologue = build_prologue(initiator.public, responder.public, 0);
        let mut init_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            true,
            &initiator,
            Some(responder.public),
            None,
            prologue,
        )
        .unwrap();
        let mut resp_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            false,
            &responder,
            None,
            None,
            prologue,
        )
        .unwrap();
        init_hs.set_ephemeral(test_secret(0x50));
        resp_hs.set_ephemeral(test_secret(0x70));
        let mut rng = FixedRandom(0);
        let mut msg1 = [0u8; 256];
        let msg1_len = init_hs.write_msg1(b"x", &mut msg1, &mut rng).unwrap();
        let mut dec = [0u8; 64];
        resp_hs
            .read_msg1(&msg1[..msg1_len], Some(initiator.public), &mut dec)
            .unwrap();
        let mut msg2 = [0u8; 256];
        let msg2_len = resp_hs.write_msg2(b"y", &mut msg2, &mut rng).unwrap();
        msg2[msg2_len - 1] ^= 0x80;
        assert_eq!(
            Err(Status::P3Prologue),
            init_hs.read_msg2(&msg2[..msg2_len], &mut dec)
        );
    }

    #[test]
    fn wrong_peer_static_aborts_with_p3_unknown_key() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let stranger = test_keypair(0x99);
        let prologue = build_prologue(initiator.public, responder.public, 0);
        let mut init_hs = Handshake::new(
            CipherSuite::IkChaChaPoly,
            true,
            &initiator,
            Some(responder.public),
            None,
            prologue,
        )
        .unwrap();
        let mut resp_hs = Handshake::new(
            CipherSuite::IkChaChaPoly,
            false,
            &responder,
            None,
            None,
            prologue,
        )
        .unwrap();
        init_hs.set_ephemeral(test_secret(0x50));
        resp_hs.set_ephemeral(test_secret(0x70));
        let mut rng = FixedRandom(0);
        let mut msg1 = [0u8; 256];
        let msg1_len = init_hs.write_msg1(b"x", &mut msg1, &mut rng).unwrap();
        let mut dec = [0u8; 64];
        assert_eq!(
            Err(Status::P3UnknownKey),
            resp_hs.read_msg1(&msg1[..msg1_len], Some(stranger.public), &mut dec)
        );
    }

    #[test]
    fn mismatched_prologue_fails_on_the_first_decryptable_message() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let good = build_prologue(initiator.public, responder.public, 123_456);
        let bad = build_prologue(initiator.public, responder.public, 654_321);
        let mut init_hs = Handshake::new(
            CipherSuite::IkPsk2ChaChaPoly,
            true,
            &initiator,
            Some(responder.public),
            Some([7; 32]),
            good,
        )
        .unwrap();
        let mut resp_hs = Handshake::new(
            CipherSuite::IkPsk2ChaChaPoly,
            false,
            &responder,
            None,
            Some([7; 32]),
            bad,
        )
        .unwrap();
        init_hs.set_ephemeral(test_secret(0x50));
        resp_hs.set_ephemeral(test_secret(0x70));
        let mut rng = FixedRandom(0);
        let mut msg1 = [0u8; 256];
        let msg1_len = init_hs.write_msg1(b"x", &mut msg1, &mut rng).unwrap();
        let mut dec = [0u8; 64];
        assert_eq!(
            Err(Status::P3Prologue),
            resp_hs.read_msg1(&msg1[..msg1_len], Some(initiator.public), &mut dec)
        );
    }

    #[test]
    fn pairing_mode_accepts_an_unprovisioned_peer_static() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let prologue = build_prologue(initiator.public, responder.public, 42);
        let mut init_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            true,
            &initiator,
            Some(responder.public),
            None,
            prologue,
        )
        .unwrap();
        let mut resp_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            false,
            &responder,
            None,
            None,
            prologue,
        )
        .unwrap();
        init_hs.set_ephemeral(test_secret(0x50));
        resp_hs.set_ephemeral(test_secret(0x70));
        let mut rng = FixedRandom(0);
        let mut msg1 = [0u8; 256];
        let msg1_len = init_hs.write_msg1(b"p", &mut msg1, &mut rng).unwrap();
        let mut dec = [0u8; 64];
        let dec_len = resp_hs
            .read_msg1(&msg1[..msg1_len], None, &mut dec)
            .unwrap();
        assert_eq!(b"p", &dec[..dec_len]);
        assert_eq!(initiator.public, resp_hs.rs_pub);
    }

    #[test]
    fn truncated_and_short_messages_are_rejected() {
        let initiator = test_keypair(0x10);
        let responder = test_keypair(0x30);
        let prologue = build_prologue(initiator.public, responder.public, 0);
        let mut resp_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            false,
            &responder,
            None,
            None,
            prologue,
        )
        .unwrap();
        let mut dec = [0u8; 64];
        assert_eq!(
            Err(Status::P3Prologue),
            resp_hs.read_msg1(&[0u8; 79], Some(initiator.public), &mut dec)
        );
        let mut init_hs = Handshake::new(
            CipherSuite::IkAesGcm,
            true,
            &initiator,
            Some(responder.public),
            None,
            prologue,
        )
        .unwrap();
        assert_eq!(
            Err(Status::P3Prologue),
            init_hs.read_msg2(&[0u8; 47], &mut dec)
        );
        assert_eq!(
            Err(Status::Invalid),
            init_hs.read_msg1(&[0u8; 96], Some(initiator.public), &mut dec)
        );
        let mut scratch = [0u8; 256];
        let mut rng = FixedRandom(0);
        assert_eq!(
            Err(Error::from(Status::Invalid)),
            resp_hs.write_msg1(b"x", &mut scratch, &mut rng)
        );
    }

    #[test]
    fn ikpsk2_requires_a_psk_and_ik_requires_a_peer_static_for_the_initiator() {
        let initiator = test_keypair(0x10);
        let prologue = build_prologue(initiator.public, initiator.public, 0);
        assert_eq!(
            Err(Status::Invalid),
            Handshake::new(
                CipherSuite::IkPsk2AesGcm,
                true,
                &initiator,
                Some(initiator.public),
                None,
                prologue
            )
            .map(|_| ())
        );
        assert_eq!(
            Err(Status::Invalid),
            Handshake::new(
                CipherSuite::IkAesGcm,
                true,
                &initiator,
                None,
                None,
                prologue
            )
            .map(|_| ())
        );
    }

    #[test]
    fn derive_media_secrets_maps_a_zero_session_id_to_one_and_separates_outputs() {
        let zero = [0u8; 32];
        let secrets = derive_media_secrets(zero, zero, zero);
        assert_ne!(0, secrets.session_id);
        assert_ne!(secrets.master, secrets.media_salt);

        let h = [1u8; 32];
        let c1 = [2u8; 32];
        let c2 = [3u8; 32];
        let a = derive_media_secrets(h, c1, c2);
        let mut expected_master = [0u8; 32];
        prism_crypto::hkdf(
            &h,
            &[&c1[..], &c2[..]].concat(),
            b"P3 media master",
            &mut expected_master,
        )
        .unwrap();
        assert_eq!(&expected_master, a.master.as_ref());
        let mut expected_sid = [0u8; 4];
        prism_crypto::hkdf(&zero, &h, b"P3 session id", &mut expected_sid).unwrap();
        let sid = read_be32(&expected_sid);
        assert_eq!(if sid == 0 { 1 } else { sid }, a.session_id);
    }
}
