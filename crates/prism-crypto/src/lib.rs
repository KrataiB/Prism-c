//! The only crate in the workspace that imports cryptographic primitives.
//! Everything else uses this wrapper so a primitive or policy change happens
//! once.
//!
//! Uses `RustCrypto` (`aes-gcm` 0.11, `chacha20poly1305` 0.11, `sha2` 0.11,
//! `hmac` 0.13, `hkdf` 0.13) and `x25519-dalek` 3.0. Interoperability is
//! proven by `tests/fixtures/noise.json` and the independent Python verifier.

use core::fmt;

use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use chacha20poly1305::ChaCha20Poly1305;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize as _;
pub use zeroize::Zeroizing;

use prism_core::Status;

/// AEAD algorithms used by Noise and P2.1 (wire registry values preserved).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AeadAlg {
    /// 16-byte key (P2.1 default)
    Aes128Gcm = 0,
    /// 32-byte key (P2.1 and Noise `ChaChaPoly`)
    ChaCha20Poly1305 = 1,
    /// 32-byte key (Noise AESGCM)
    Aes256Gcm = 2,
}

pub const TAG_LENGTH: usize = 16;
pub const NONCE_LENGTH: usize = 12;
pub const KEY_LENGTH_SHA256: usize = 32;

/// Checked zeroization that the optimizer may not elide.
pub fn zeroize(slice: &mut [u8]) {
    slice.zeroize();
}

/// Constant-time equality.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[must_use]
pub const fn aead_key_length(alg: AeadAlg) -> usize {
    match alg {
        AeadAlg::Aes128Gcm => 16,
        AeadAlg::ChaCha20Poly1305 | AeadAlg::Aes256Gcm => 32,
    }
}

fn check_aead_len(data_len: usize, aad_len: usize) -> Result<(), Status> {
    if data_len
        .checked_add(aad_len)
        .is_none_or(|n| n > u32::MAX as usize)
    {
        return Err(Status::Invalid);
    }
    Ok(())
}

/// Pre-expanded AEAD cipher schedule, avoiding key expansion per packet.
///
/// Secret key schedules are kept inside this opaque type and never exposed as
/// public mutable fields.
#[derive(Clone)]
pub enum AeadKey {
    Aes128Gcm(Box<Aes128Gcm>),
    ChaCha20Poly1305(Box<ChaCha20Poly1305>),
    Aes256Gcm(Box<Aes256Gcm>),
}

impl fmt::Debug for AeadKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AeadKey({:?}, <redacted>)", self.alg())
    }
}

impl AeadKey {
    /// Expands `key` for `alg`.
    ///
    /// # Errors
    /// [`Status::Invalid`] when `key.len()` does not match `alg`.
    pub fn new(alg: AeadAlg, key: &[u8]) -> Result<Self, Status> {
        if key.len() != aead_key_length(alg) {
            return Err(Status::Invalid);
        }
        Ok(match alg {
            AeadAlg::Aes128Gcm => Self::Aes128Gcm(Box::new(
                Aes128Gcm::new_from_slice(key).map_err(|_| Status::Invalid)?,
            )),
            AeadAlg::ChaCha20Poly1305 => Self::ChaCha20Poly1305(Box::new(
                ChaCha20Poly1305::new_from_slice(key).map_err(|_| Status::Invalid)?,
            )),
            AeadAlg::Aes256Gcm => Self::Aes256Gcm(Box::new(
                Aes256Gcm::new_from_slice(key).map_err(|_| Status::Invalid)?,
            )),
        })
    }

    #[must_use]
    pub const fn alg(&self) -> AeadAlg {
        match self {
            Self::Aes128Gcm(_) => AeadAlg::Aes128Gcm,
            Self::ChaCha20Poly1305(_) => AeadAlg::ChaCha20Poly1305,
            Self::Aes256Gcm(_) => AeadAlg::Aes256Gcm,
        }
    }

    /// Seals `pt` into `ct` (same length, non-overlapping) and writes the
    /// authentication tag to `tag`. Clears `ct` on failure so partial plaintext
    /// is never exposed.
    ///
    /// # Errors
    /// [`Status::Invalid`] for mismatched or overflowing lengths;
    /// [`Status::Crypto`] on primitive failure.
    pub fn seal_detached(
        &self,
        nonce: &[u8; NONCE_LENGTH],
        aad: &[u8],
        pt: &[u8],
        ct: &mut [u8],
        tag: &mut [u8; TAG_LENGTH],
    ) -> Result<(), Status> {
        if ct.len() != pt.len() {
            return Err(Status::Invalid);
        }
        check_aead_len(pt.len(), aad.len())?;
        let nonce = nonce.into();
        let buf = InOutBuf::new(pt, ct).map_err(|_| Status::Invalid)?;
        let res = match self {
            Self::Aes128Gcm(c) => c.encrypt_inout_detached(nonce, aad, buf),
            Self::ChaCha20Poly1305(c) => c.encrypt_inout_detached(nonce, aad, buf),
            Self::Aes256Gcm(c) => c.encrypt_inout_detached(nonce, aad, buf),
        };
        if let Ok(t) = res {
            *tag = t.into();
            Ok(())
        } else {
            zeroize(ct);
            Err(Status::Crypto)
        }
    }

    /// Verifies `tag` and decrypts `ct` into `pt` (same length, non-overlapping).
    /// On failure `pt` is zeroized and [`Status::Crypto`] is returned without
    /// exposing partial plaintext.
    ///
    /// # Errors
    /// [`Status::Invalid`] for mismatched or overflowing lengths;
    /// [`Status::Crypto`] when the tag does not verify.
    pub fn open_detached(
        &self,
        nonce: &[u8; NONCE_LENGTH],
        aad: &[u8],
        ct: &[u8],
        tag: [u8; TAG_LENGTH],
        pt: &mut [u8],
    ) -> Result<(), Status> {
        if pt.len() != ct.len() {
            return Err(Status::Invalid);
        }
        check_aead_len(ct.len(), aad.len())?;
        let nonce = nonce.into();
        let tag = tag.into();
        let buf = InOutBuf::new(ct, pt).map_err(|_| Status::Invalid)?;
        let res = match self {
            Self::Aes128Gcm(c) => c.decrypt_inout_detached(nonce, aad, buf, &tag),
            Self::ChaCha20Poly1305(c) => c.decrypt_inout_detached(nonce, aad, buf, &tag),
            Self::Aes256Gcm(c) => c.decrypt_inout_detached(nonce, aad, buf, &tag),
        };
        if res.is_err() {
            zeroize(pt);
            return Err(Status::Crypto);
        }
        Ok(())
    }
}

/// One-shot AEAD seal convenience wrapper. Hot paths should cache [`AeadKey`].
///
/// # Errors
/// [`Status::Invalid`] for wrong key/buffer lengths; [`Status::Crypto`] on
/// primitive failure.
pub fn aead_seal(
    alg: AeadAlg,
    key: &[u8],
    nonce: &[u8; NONCE_LENGTH],
    aad: &[u8],
    pt: &[u8],
    ct: &mut [u8],
    tag: &mut [u8; TAG_LENGTH],
) -> Result<(), Status> {
    let cipher = AeadKey::new(alg, key)?;
    cipher.seal_detached(nonce, aad, pt, ct, tag)
}

/// One-shot AEAD open convenience wrapper. On tag failure `pt` is zeroized and
/// [`Status::Crypto`] is returned. Hot paths should cache [`AeadKey`].
///
/// # Errors
/// [`Status::Invalid`] for wrong key/buffer lengths; [`Status::Crypto`] when
/// authentication fails.
pub fn aead_open(
    alg: AeadAlg,
    key: &[u8],
    nonce: &[u8; NONCE_LENGTH],
    aad: &[u8],
    ct: &[u8],
    tag: [u8; TAG_LENGTH],
    pt: &mut [u8],
) -> Result<(), Status> {
    let cipher = AeadKey::new(alg, key)?;
    cipher.open_detached(nonce, aad, ct, tag, pt)
}

/// Incremental SHA-256 wrapper so higher layers never depend on `sha2`.
#[derive(Clone, Default)]
pub struct Sha256Hasher(Sha256);

impl Sha256Hasher {
    #[must_use]
    pub fn new() -> Self {
        Self(Sha256::new())
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    #[must_use]
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// HMAC-SHA-256.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// RFC 5869 HKDF-Extract with SHA-256. Returned PRK zeroizes on drop.
#[must_use]
pub fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(Hkdf::<Sha256>::extract(Some(salt), ikm).0.into())
}

/// RFC 5869 HKDF-Expand with SHA-256.
///
/// # Errors
/// [`Status::Invalid`] if `okm.len()` exceeds the HKDF-SHA-256 limit (255 * 32).
pub fn hkdf_expand(prk: &[u8; 32], info: &[u8], okm: &mut [u8]) -> Result<(), Status> {
    Hkdf::<Sha256>::from_prk(prk)
        .map_err(|_| Status::Invalid)?
        .expand(info, okm)
        .map_err(|_| Status::Invalid)
}

/// Combined RFC 5869 HKDF-SHA-256 (extract then expand).
///
/// # Errors
/// [`Status::Invalid`] if `okm.len()` exceeds the HKDF-SHA-256 limit (255 * 32).
pub fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8], okm: &mut [u8]) -> Result<(), Status> {
    let prk = hkdf_extract(salt, ikm);
    hkdf_expand(&prk, info, okm)
}

/// Derives the X25519 public key from `priv_key` with clamping.
#[must_use]
pub fn x25519_public(priv_key: &[u8; 32]) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(*priv_key)).to_bytes()
}

/// Static X25519 keypair. Secret bytes are zeroized on drop and redacted in `Debug`.
#[derive(Clone)]
pub struct KeyPair {
    secret: Zeroizing<[u8; 32]>,
    pub public: [u8; 32],
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyPair")
            .field("secret", &"<redacted>")
            .field("public", &self.public)
            .finish()
    }
}

impl KeyPair {
    /// Derives the public key from `secret` with X25519 clamping.
    #[must_use]
    pub fn from_secret(secret: [u8; 32]) -> Self {
        let secret = Zeroizing::new(secret);
        let public = x25519_public(&secret);
        Self { secret, public }
    }

    /// Borrows the private key bytes without copying.
    #[must_use]
    pub fn secret_bytes(&self) -> &[u8; 32] {
        &self.secret
    }

    /// Explicitly erases the private key bytes.
    pub fn zeroize(&mut self) {
        self.secret.zeroize();
    }
}

/// X25519 Diffie-Hellman. Rejects an all-zero shared secret (low-order peer
/// key), as the Noise specification requires.
///
/// # Errors
/// [`Status::Crypto`] for a low-order peer key.
pub fn x25519_dh(priv_key: &[u8; 32], peer_pub: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, Status> {
    let shared = Zeroizing::new(
        StaticSecret::from(*priv_key)
            .diffie_hellman(&PublicKey::from(*peer_pub))
            .to_bytes(),
    );
    if bool::from(shared.ct_eq(&[0u8; 32])) {
        return Err(Status::Crypto);
    }
    Ok(shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aead_round_trip_and_tamper_rejection() {
        let key = [7u8; 32];
        let nonce = [1u8; 12];
        let pt = b"prism aead test";
        let mut ct = [0u8; 15];
        let mut tag = [0u8; 16];
        let cipher = AeadKey::new(AeadAlg::ChaCha20Poly1305, &key).unwrap();
        cipher
            .seal_detached(&nonce, b"aad", pt, &mut ct, &mut tag)
            .unwrap();
        let mut back = [0u8; 15];
        cipher
            .open_detached(&nonce, b"aad", &ct, tag, &mut back)
            .unwrap();
        assert_eq!(pt, &back);
        tag[0] ^= 1;
        assert_eq!(
            Err(Status::Crypto),
            cipher.open_detached(&nonce, b"aad", &ct, tag, &mut back)
        );
        assert_eq!([0u8; 15], back);
    }

    #[test]
    fn aead_rejects_bad_key_and_buffer_lengths() {
        let key = [7u8; 16];
        assert_eq!(
            Err(Status::Invalid),
            AeadKey::new(AeadAlg::Aes256Gcm, &key).map(|_| ())
        );
        let cipher = AeadKey::new(AeadAlg::Aes128Gcm, &key).unwrap();
        let mut ct = [0u8; 4];
        let mut tag = [0u8; 16];
        assert_eq!(
            Err(Status::Invalid),
            cipher.seal_detached(&[0; 12], b"", b"123", &mut ct, &mut tag)
        );
    }

    #[test]
    fn sha256_known_answer() {
        let digest = sha256(b"abc");
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"a");
        hasher.update(b"bc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(expected, digest);
        assert_eq!(expected, hasher.finalize());
    }

    #[test]
    fn hkdf_sha256_rfc_5869_test_case_1() {
        let ikm = [0x0b; 22];
        let salt = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
        ];
        let info = [0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9];
        let expected: [u8; 42] = [
            0x3c, 0xb2, 0x5f, 0x25, 0xfa, 0xac, 0xd5, 0x7a, 0x90, 0x43, 0x4f, 0x64, 0xd0, 0x36,
            0x2f, 0x2a, 0x2d, 0x2d, 0x0a, 0x90, 0xcf, 0x1a, 0x5a, 0x4c, 0x5d, 0xb0, 0x2d, 0x56,
            0xec, 0xc4, 0xc5, 0xbf, 0x34, 0x00, 0x72, 0x08, 0xd5, 0xb8, 0x87, 0x18, 0x58, 0x65,
        ];
        let mut okm = [0u8; 42];
        hkdf(&salt, &ikm, &info, &mut okm).unwrap();
        assert_eq!(expected, okm);
    }

    #[test]
    fn hkdf_expand_rejects_oversized_output() {
        let prk = [0u8; 32];
        let mut too_big = vec![0u8; 255 * 32 + 1];
        assert_eq!(Err(Status::Invalid), hkdf_expand(&prk, b"", &mut too_big));
    }

    #[test]
    fn x25519_rfc_7748_vector() {
        let alice_priv: [u8; 32] = [
            0x77, 0x07, 0x6d, 0x0a, 0x73, 0x18, 0xa5, 0x7d, 0x3c, 0x16, 0xc1, 0x72, 0x51, 0xb2,
            0x66, 0x45, 0xdf, 0x4c, 0x2f, 0x87, 0xeb, 0xc0, 0x99, 0x2a, 0xb1, 0x77, 0xfb, 0xa5,
            0x1d, 0xb9, 0x2c, 0x2a,
        ];
        let bob_pub: [u8; 32] = [
            0xde, 0x9e, 0xdb, 0x7d, 0x7b, 0x7d, 0xc1, 0xb4, 0xd3, 0x5b, 0x61, 0xc2, 0xec, 0xe4,
            0x35, 0x37, 0x3f, 0x83, 0x43, 0xc8, 0x5b, 0x78, 0x67, 0x4d, 0xad, 0xfc, 0x7e, 0x14,
            0x6f, 0x88, 0x2b, 0x4f,
        ];
        let expected_shared: [u8; 32] = [
            0x4a, 0x5d, 0x9d, 0x5b, 0xa4, 0xce, 0x2d, 0xe1, 0x72, 0x8e, 0x3b, 0xf4, 0x80, 0x35,
            0x0f, 0x25, 0xe0, 0x7e, 0x21, 0xc9, 0x47, 0xd1, 0x9e, 0x33, 0x76, 0xf0, 0x9b, 0x3c,
            0x1e, 0x16, 0x17, 0x42,
        ];
        let shared = x25519_dh(&alice_priv, &bob_pub).unwrap();
        assert_eq!(&expected_shared, shared.as_slice());
    }

    #[test]
    fn constant_time_equality() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}
