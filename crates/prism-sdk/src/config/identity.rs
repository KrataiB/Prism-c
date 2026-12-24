use std::path::Path;

use prism::crypto::{KeyPair, Zeroizing};
use prism::identity;
use prism_platform::key_store;
use prism_platform::random::OsRandom;

use crate::error::{Result, SdkError};

/// Static X25519 identity wrapper that zeroizes its secret key on drop.
pub struct KeyIdentity {
    keypair: KeyPair,
}

impl KeyIdentity {
    /// Generates a fresh identity using OS randomness.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] when OS randomness fails.
    pub fn generate() -> Result<Self> {
        let mut rng = OsRandom;
        let keypair = identity::generate_keypair(&mut rng)?;
        Ok(Self { keypair })
    }

    /// Constructs an identity from a 32-byte raw X25519 secret scalar.
    #[must_use]
    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        Self {
            keypair: KeyPair::from_secret(secret),
        }
    }

    /// Loads a 32-byte raw X25519 private key file using `prism_platform::key_store`.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] when the file cannot be read or has an invalid length.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let mut raw = Zeroizing::new([0u8; key_store::KEY_LEN]);
        key_store::load(path, &mut raw)?;
        Ok(Self::from_secret_bytes(*raw))
    }

    /// Saves the private key atomically with mode `0600` on Unix.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] when the target exists (`overwrite == false`) or I/O fails.
    pub fn save(&self, path: impl AsRef<Path>, overwrite: bool) -> Result<()> {
        key_store::save(path, self.keypair.secret_bytes(), overwrite)?;
        Ok(())
    }

    /// Loads an existing identity from `path`, or generates and saves a new one
    /// atomically (creating parent directories if needed).
    ///
    /// # Errors
    /// [`SdkError::Protocol`] on OS randomness, filesystem, or invalid-file errors.
    pub fn load_or_generate(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if p.exists() {
            return Self::load(p);
        }
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|_| SdkError::Protocol(prism::types::Status::Io))?;
        }
        let id = Self::generate()?;
        id.save(p, false)?;
        Ok(id)
    }

    /// Parses a 64-character lowercase hexadecimal secret key.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] on invalid hex encoding.
    pub fn from_secret_hex(hex: &str) -> Result<Self> {
        let mut raw = Zeroizing::new([0u8; 32]);
        identity::hex_decode_lower(hex.as_bytes(), raw.as_mut())?;
        Ok(Self::from_secret_bytes(*raw))
    }

    /// Public key bytes.
    #[must_use]
    pub const fn public_key(&self) -> [u8; 32] {
        self.keypair.public
    }

    /// Lowercase hex public key string.
    #[must_use]
    pub fn public_hex(&self) -> String {
        let mut hex = [0u8; 64];
        identity::hex_encode(&self.keypair.public, &mut hex);
        std::str::from_utf8(&hex).expect("hex is ascii").to_owned()
    }

    /// Lowercase hex secret key wrapped in [`Zeroizing`].
    #[must_use]
    pub fn secret_hex(&self) -> Zeroizing<String> {
        let mut hex = Zeroizing::new([0u8; 64]);
        identity::hex_encode(self.keypair.secret_bytes(), hex.as_mut());
        Zeroizing::new(
            std::str::from_utf8(hex.as_ref())
                .expect("hex is ascii")
                .to_owned(),
        )
    }

    /// Short human-readable peer fingerprint (`xxxx-xxxx-xxxx-xxxx`).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut fp = [0u8; identity::FINGERPRINT_LEN + 1];
        identity::fingerprint(self.keypair.public, &mut fp);
        std::str::from_utf8(&fp[..identity::FINGERPRINT_LEN])
            .expect("fingerprint is ascii")
            .to_owned()
    }

    /// Copies the identity into a session-owned, zeroizing [`KeyPair`].
    #[must_use]
    pub(crate) fn session_keypair(&self) -> KeyPair {
        self.keypair.clone()
    }
}

/// Parses a 64-character lowercase hex public key.
///
/// # Errors
/// [`SdkError::Protocol`] on malformed hex.
pub fn parse_public_key_hex(hex: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    identity::hex_decode_lower(hex.as_bytes(), &mut out)?;
    Ok(out)
}

/// Parses a 64-character lowercase hex PSK into a zeroizing buffer.
///
/// # Errors
/// [`SdkError::Protocol`] on malformed hex.
pub fn parse_psk_hex(hex: &str) -> Result<Zeroizing<[u8; 32]>> {
    let mut out = Zeroizing::new([0u8; 32]);
    identity::hex_decode_lower(hex.as_bytes(), out.as_mut())?;
    Ok(out)
}
