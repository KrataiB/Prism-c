//! Prism platform adapters: the only layer that touches the operating system.
//!
//! Protocol crates ([`prism_core`], media, session) never import this crate;
//! applications and integration tests do. Each adapter reports failures with
//! the shared [`prism_core::Status`] registry.

pub mod clock;
#[cfg(feature = "discovery")]
pub mod discovery;
pub mod key_store;
pub mod process;
pub mod random;
pub mod udp;
