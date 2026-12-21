//! Randomness source trait.
//!
//! Protocol code never calls the operating system directly: it accepts a
//! [`RandomSource`] from the caller. The platform layer implements it with
//! OS randomness and tests use deterministic fakes.

use crate::Status;

/// Source of random bytes for ephemeral keys, cookies and identifiers.
pub trait RandomSource {
    /// Fill `out` with random bytes.
    ///
    /// # Errors
    /// [`Status::Io`] when the underlying source fails.
    fn fill(&mut self, out: &mut [u8]) -> Result<(), Status>;
}
