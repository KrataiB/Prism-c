//! Random sources: OS randomness for production and a deterministic
//! xorshift for tests and vectors.

use prism_core::{RandomSource, Status};

/// OS randomness via `getrandom`.
#[derive(Default)]
pub struct OsRandom;

impl RandomSource for OsRandom {
    fn fill(&mut self, out: &mut [u8]) -> Result<(), Status> {
        getrandom::fill(out).map_err(|_| Status::Io)
    }
}

/// Deterministic xorshift64* source for tests; never use for secrets.
pub struct FakeRandom(u64);

impl FakeRandom {
    /// Seeds the stream; a zero seed is replaced by a fixed nonzero value.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }
}

impl RandomSource for FakeRandom {
    fn fill(&mut self, out: &mut [u8]) -> Result<(), Status> {
        for b in out {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            *b = (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_random_fills_and_fake_is_deterministic() {
        let mut os = OsRandom;
        let mut buf = [0u8; 32];
        os.fill(&mut buf).unwrap();
        assert_ne!([0u8; 32], buf);

        let mut seed_a = FakeRandom::new(7);
        let mut seed_b = FakeRandom::new(7);
        let (mut out_a, mut out_b) = ([0u8; 16], [0u8; 16]);
        seed_a.fill(&mut out_a).unwrap();
        seed_b.fill(&mut out_b).unwrap();
        assert_eq!(out_a, out_b);
        let mut other_seed = FakeRandom::new(8);
        let mut out_c = [0u8; 16];
        other_seed.fill(&mut out_c).unwrap();
        assert_ne!(out_a, out_c);
    }
}
