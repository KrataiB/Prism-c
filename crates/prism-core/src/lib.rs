//! Prism protocol foundation layer.
//!
//! Shared value types ([`types`]), wire registries and constants
//! ([`protocol`]) and byte-order helpers ([`bytes`]). This crate has no
//! dependencies on other Prism crates; every higher layer builds on it.

pub mod bytes;
pub mod protocol;
pub mod random;
pub mod types;

pub use bytes::{read_be16, read_be32, read_be64, write_be16, write_be32, write_be64, write_le64};
pub use random::RandomSource;
pub use types::{Error, PeerAddr, PeerIp, Result, Status, frame_diff};
