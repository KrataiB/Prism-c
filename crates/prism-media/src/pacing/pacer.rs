//! Integer nanosecond token-bucket pacer (specification 9.3).
//!
//! Credit accrues in bits at `rate_bps`, with the sub-second part kept
//! exactly in `rem_num` (always below [`NS_PER_SEC`]), so no rounding is lost
//! between calls. A caller-supplied [`PaceClock`] drives time and sleeping;
//! the pacer never reads a wall clock and never sleeps on its own.

use core::error::Error as CoreError;
use core::fmt;

pub const NS_PER_SEC: u64 = 1_000_000_000;

/// Monotonic clock and sleep interface injected into [`Pacer`].
pub trait PaceClock {
    /// Current monotonic timestamp in nanoseconds.
    fn now_ns(&mut self) -> u64;
    /// Sleeps for at least `ns` nanoseconds, handling interrupted waits.
    fn sleep_ns(&mut self, ns: u64);
}

/// Failure reasons returned by [`Pacer`] operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaceError {
    /// A field is out of range or state is corrupted.
    Invalid,
    /// The 128-bit credit or delay arithmetic exceeded the representable range.
    Overflow,
    /// The clock moved backwards.
    ClockBackwards,
    /// The sleep callback returned before the requested interval elapsed.
    IncompleteSleep,
}

impl fmt::Display for PaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid pacing parameter",
            Self::Overflow => "pacing arithmetic overflow",
            Self::ClockBackwards => "pacing clock moved backwards",
            Self::IncompleteSleep => "pacing sleep returned early",
        })
    }
}

impl CoreError for PaceError {}

fn bytes_to_bits(bytes: usize) -> Result<u64, PaceError> {
    u64::try_from(bytes)
        .ok()
        .and_then(|b| b.checked_mul(8))
        .ok_or(PaceError::Invalid)
}

/// Token-bucket pacer state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pacer {
    rate_bps: u64,
    /// Maximum accumulated credit, in bits.
    burst_bits: u64,
    /// Whole bits currently available.
    tokens_bits: u64,
    /// Exact fractional remainder in `[0, NS_PER_SEC)`.
    rem_num: u64,
    last_ns: u64,
    initialized: bool,
}

impl Pacer {
    /// Creates a pacer with a full burst of credit.
    ///
    /// # Errors
    /// [`PaceError::Invalid`] when `rate_mbps` is zero or `burst_bytes * 8`
    /// does not fit in a `u64`.
    pub fn new(rate_mbps: u32, burst_bytes: usize) -> Result<Self, PaceError> {
        if rate_mbps == 0 {
            return Err(PaceError::Invalid);
        }
        let burst_bits = bytes_to_bits(burst_bytes)?;
        Ok(Self {
            rate_bps: u64::from(rate_mbps) * 1_000_000,
            burst_bits,
            tokens_bits: burst_bits,
            rem_num: 0,
            last_ns: 0,
            initialized: false,
        })
    }

    const fn valid(&self) -> bool {
        self.rate_bps != 0 && self.tokens_bits <= self.burst_bits && self.rem_num < NS_PER_SEC
    }

    fn refill(&mut self, now: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.last_ns = now;
            return true;
        }
        if now < self.last_ns {
            return false;
        }
        let credit =
            u128::from(now - self.last_ns) * u128::from(self.rate_bps) + u128::from(self.rem_num);
        let room = u128::from(self.burst_bits - self.tokens_bits) * u128::from(NS_PER_SEC);
        if credit >= room {
            self.tokens_bits = self.burst_bits;
            self.rem_num = 0;
        } else {
            self.tokens_bits += (credit / u128::from(NS_PER_SEC)) as u64;
            self.rem_num = (credit % u128::from(NS_PER_SEC)) as u64;
        }
        self.last_ns = now;
        true
    }

    /// Changes the rate. Elapsed credit is accrued at the old rate first.
    ///
    /// # Errors
    /// [`PaceError::Invalid`] for a zero rate or corrupted state,
    /// [`PaceError::ClockBackwards`] when the clock went backwards. On error
    /// the pacer is unchanged.
    pub fn set_rate_mbps<C: PaceClock + ?Sized>(
        &mut self,
        rate_mbps: u32,
        clock: &mut C,
    ) -> Result<(), PaceError> {
        if !self.valid() || rate_mbps == 0 {
            return Err(PaceError::Invalid);
        }
        let mut next = *self;
        if !next.refill(clock.now_ns()) {
            return Err(PaceError::ClockBackwards);
        }
        next.rate_bps = u64::from(rate_mbps) * 1_000_000;
        *self = next;
        Ok(())
    }

    /// Acquires credit for `pkt_bytes`, sleeping at most once, and returns the
    /// nanoseconds actually slept. On error the pacer state is unchanged,
    /// though the clock may already have slept. Fractional credit is retained.
    ///
    /// # Errors
    /// [`PaceError::Invalid`] for oversized input or corrupted state,
    /// [`PaceError::ClockBackwards`], [`PaceError::IncompleteSleep`] or
    /// [`PaceError::Overflow`].
    pub fn pace<C: PaceClock + ?Sized>(
        &mut self,
        pkt_bytes: usize,
        clock: &mut C,
    ) -> Result<u64, PaceError> {
        if !self.valid() {
            return Err(PaceError::Invalid);
        }
        let need_bits = bytes_to_bits(pkt_bytes)?;
        let mut next = *self;
        let now = clock.now_ns();
        if !next.refill(now) {
            return Err(PaceError::ClockBackwards);
        }
        if next.tokens_bits >= need_bits {
            next.tokens_bits -= need_bits;
            *self = next;
            return Ok(0);
        }

        let deficit = need_bits - next.tokens_bits;
        let missing = u128::from(deficit) * u128::from(NS_PER_SEC) - u128::from(next.rem_num);
        let delay = missing.div_ceil(u128::from(next.rate_bps));
        let wait = u64::try_from(delay).map_err(|_| PaceError::Overflow)?;
        if now.checked_add(wait).is_none() {
            return Err(PaceError::Overflow);
        }
        clock.sleep_ns(wait);
        let after = clock.now_ns();
        if after < now {
            return Err(PaceError::ClockBackwards);
        }
        if after - now < wait {
            return Err(PaceError::IncompleteSleep);
        }

        let mut credit =
            u128::from(after - now) * u128::from(next.rate_bps) + u128::from(next.rem_num);
        credit -= u128::from(deficit) * u128::from(NS_PER_SEC);
        if credit >= u128::from(next.burst_bits) * u128::from(NS_PER_SEC) {
            next.tokens_bits = next.burst_bits;
            next.rem_num = 0;
        } else {
            next.tokens_bits = (credit / u128::from(NS_PER_SEC)) as u64;
            next.rem_num = (credit % u128::from(NS_PER_SEC)) as u64;
        }
        next.last_ns = after;
        *self = next;
        Ok(after - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeClock {
        now: u64,
        slept: u64,
        factor: u64,
        calls: u32,
        rewind_after_sleep: bool,
        rewind_to: u64,
    }

    impl FakeClock {
        fn new(factor: u64) -> Self {
            Self {
                now: 0,
                slept: 0,
                factor,
                calls: 0,
                rewind_after_sleep: false,
                rewind_to: 0,
            }
        }
    }

    impl PaceClock for FakeClock {
        fn now_ns(&mut self) -> u64 {
            self.calls += 1;
            if self.rewind_after_sleep && self.calls >= 2 {
                return self.rewind_to;
            }
            self.now
        }

        fn sleep_ns(&mut self, ns: u64) {
            self.slept += ns * self.factor;
            self.now += ns * self.factor;
        }
    }

    #[test]
    fn configuration_validation() {
        let mut clock = FakeClock::new(1);
        assert_eq!(Err(PaceError::Invalid), Pacer::new(0, 1));
        assert_eq!(Err(PaceError::Invalid), Pacer::new(1, usize::MAX));
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Err(PaceError::Invalid), pacer.set_rate_mbps(0, &mut clock));
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        assert_eq!(Ok(8000), pacer.pace(1, &mut clock));
    }

    #[test]
    fn rejects_invalid_input() {
        let mut clock = FakeClock::new(1);
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Err(PaceError::Invalid), pacer.pace(usize::MAX, &mut clock));
        assert_eq!(0, clock.slept);
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
    }

    #[test]
    fn requires_an_advancing_clock() {
        let mut clock = FakeClock::new(0);
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        assert_eq!(Err(PaceError::IncompleteSleep), pacer.pace(1, &mut clock));
    }

    #[test]
    fn fractional_credit_is_exact_and_the_burst_caps_refill() {
        let mut clock = FakeClock::new(1);
        let mut pacer = Pacer::new(3, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        assert_eq!(Ok(2667), pacer.pace(1, &mut clock));
        assert_eq!(Ok(2667), pacer.pace(1, &mut clock));
        assert_eq!(Ok(2666), pacer.pace(1, &mut clock));
        assert_eq!(8000, clock.slept);
        clock.now += NS_PER_SEC;
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        assert_eq!(Ok(2667), pacer.pace(1, &mut clock));
    }

    #[test]
    fn oversleep_is_credited() {
        let mut clock = FakeClock::new(2);
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        assert_eq!(Ok(16000), pacer.pace(1, &mut clock));
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
    }

    #[test]
    fn rate_change_accrues_at_the_old_rate() {
        let mut clock = FakeClock::new(1);
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        clock.now += 4000;
        pacer.set_rate_mbps(8, &mut clock).unwrap();
        assert_eq!(Ok(500), pacer.pace(1, &mut clock));
    }

    #[test]
    fn fractional_remainder_survives_a_rate_change() {
        let mut clock = FakeClock::new(1);
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        clock.now += 500;
        pacer.set_rate_mbps(1, &mut clock).unwrap();
        assert_eq!(Ok(7500), pacer.pace(1, &mut clock));
    }

    #[test]
    fn backwards_clock_is_rejected_without_state_change() {
        let mut clock = FakeClock::new(1);
        clock.now = 10;
        let mut pacer = Pacer::new(1, 1).unwrap();
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));
        clock.now = 5;
        assert_eq!(Err(PaceError::ClockBackwards), pacer.pace(1, &mut clock));
        assert_eq!(
            Err(PaceError::ClockBackwards),
            pacer.set_rate_mbps(2, &mut clock)
        );
        clock.now = 8010;
        assert_eq!(Ok(0), pacer.pace(1, &mut clock));

        clock.now = 0;
        clock.calls = 0;
        let mut pacer2 = Pacer::new(1, 1).unwrap();
        clock.now = 100;
        assert_eq!(Ok(0), pacer2.pace(1, &mut clock));
        clock.calls = 0;
        clock.rewind_after_sleep = true;
        clock.rewind_to = 0;
        assert_eq!(Err(PaceError::ClockBackwards), pacer2.pace(1, &mut clock));
        clock.rewind_after_sleep = false;
        assert_eq!(Ok(0), pacer2.pace(1, &mut clock));
    }

    #[test]
    fn delay_overflow_is_rejected() {
        let mut clock = FakeClock::new(1);
        let mut pacer = Pacer::new(1, 0).unwrap();
        assert_eq!(Ok(8000), pacer.pace(1, &mut clock));
        clock.now = u64::MAX - 1;
        assert_eq!(Err(PaceError::Overflow), pacer.pace(1, &mut clock));
    }
}
