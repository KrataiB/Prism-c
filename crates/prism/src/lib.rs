//! Prism protocol reference implementation.
//!
//! Public facade with flattened module paths (`prism::crypto::KeyPair`,
//! `prism::session::Session`, etc.). Layer direction is enforced by Cargo:
//! `prism-core` -> `prism-crypto` -> `prism-media` -> `prism-session` ->
//! `prism-platform`.

pub use prism_core::{bytes, protocol, random, types};
pub use prism_crypto as crypto;
pub use prism_media::{codec, media, p1, pacing};
pub use prism_session::{admission, control, identity, negotiation, noise, session};
