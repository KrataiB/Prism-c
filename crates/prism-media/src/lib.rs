//! Prism media plane: P1 strip framing, native codecs, pacing and the P2.1
//! encrypted media protocol.
//!
//! Sub-namespaces follow the protocol layers: [`p1`], [`codec`], [`pacing`]
//! and [`media`]. Wire helpers and receiver state are hidden inside their
//! namespace; only the documented API is re-exported.

pub mod codec;
pub mod media;
pub mod p1;
pub mod pacing;
pub(crate) mod util;
