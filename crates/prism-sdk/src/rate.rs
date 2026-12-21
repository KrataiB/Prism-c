//! Optional per-session rate control for encoders owned by the application.

use std::time::{Duration, Instant};

use prism::media::sender::FecMode;

/// Encoder bitrate bounds in decimal Mbps. The latency budget covers SDK
/// transmission time, including parity and packet pacing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateControlConfig {
    pub min_mbps: u32,
    pub target_mbps: u32,
    pub max_mbps: u32,
    pub latency_budget: Duration,
}

/// Latest feedback and local transmission measurements for one sender.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetworkStats {
    pub loss_permille: u16,
    pub jitter_us: u16,
    pub repaired_strips: u32,
    pub deadline_misses: u64,
    pub feedback_age: Option<Duration>,
}

/// Encoder and transport settings for the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateRecommendation {
    pub bitrate_mbps: u32,
    pub pacing_mbps: u32,
    pub fec: FecMode,
    /// Consider renegotiating a lower resolution at the same frame rate.
    pub reduce_resolution: bool,
}

pub(crate) struct RateControl {
    pub config: RateControlConfig,
    pub bitrate: u32,
    pub deadline_misses: u64,
    pub reduce_resolution: bool,
    last_change: Instant,
    clean_since: Option<Instant>,
    last_feedback: Option<Instant>,
    wire_percent: u64,
    floor_pressure: u8,
    pub stronger_fec: bool,
}

impl RateControl {
    pub fn new(config: RateControlConfig, now: Instant) -> Self {
        Self {
            bitrate: config.target_mbps,
            config,
            deadline_misses: 0,
            reduce_resolution: false,
            last_change: now,
            clean_since: None,
            last_feedback: None,
            wire_percent: 100,
            floor_pressure: 0,
            stronger_fec: false,
        }
    }

    pub fn pacing_for(&self, bitrate: u32, fec: FecMode) -> u32 {
        // Reserve IP/UDP and Prism headers plus at least one repair group.
        let reserve = match fec {
            FecMode::StripXor => 110,
            FecMode::BurstXor { group_size, .. } => {
                110 + 100u64.div_ceil(u64::from(group_size.count()))
            }
        };
        (u64::from(bitrate) * self.wire_percent.max(reserve))
            .div_ceil(100)
            .min(u64::from(u32::MAX)) as u32
    }

    pub fn fit_pacing(&mut self, cap: u32, fec: FecMode) {
        let percent = u64::from(self.pacing_for(100, fec));
        let fit = (u64::from(cap) * 100 / percent) as u32;
        self.bitrate = self.bitrate.min(fit.max(self.config.min_mbps));
    }

    /// A large recovery picture can spend the negotiated link headroom
    /// without changing the ordinary inter-picture send rate.
    pub fn recovery_pacing(&self, wire_bytes: usize, steady: u32, ceiling: u32) -> u32 {
        let required = (wire_bytes as u128 * 8_000).div_ceil(self.config.latency_budget.as_nanos());
        required.clamp(u128::from(steady), u128::from(ceiling)) as u32
    }

    pub fn feedback(&mut self, now: Instant, loss: u16, jitter_us: u16, backoff: bool) {
        if self
            .last_feedback
            .replace(now)
            .is_some_and(|previous| now.duration_since(previous) > Duration::from_millis(250))
        {
            self.clean_since = None;
        }
        let jitter = Duration::from_micros(u64::from(jitter_us));
        if backoff || loss >= 10 || jitter >= self.config.latency_budget / 2 {
            // Jitter can signal queue pressure. Add parity based on loss.
            self.stronger_fec |= loss >= 10;
            self.back_off(now);
        } else if loss <= 2 && jitter < self.config.latency_budget / 4 {
            let since = *self.clean_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(1)
                && now.duration_since(self.last_change) >= Duration::from_secs(1)
            {
                self.bitrate = self
                    .bitrate
                    .saturating_add((self.bitrate / 20).max(1))
                    .min(self.config.max_mbps);
                self.last_change = now;
                self.floor_pressure = 0;
                self.reduce_resolution = false;
                self.stronger_fec = false;
            }
        } else {
            self.clean_since = None;
        }
    }

    pub fn record_send(&mut self, now: Instant, elapsed: Duration, coded: usize, wire: u64) {
        if coded > 0 {
            let sample = wire
                .saturating_mul(100)
                .div_ceil(coded as u64)
                .clamp(100, 400);
            self.wire_percent = (self.wire_percent * 7 + sample).div_ceil(8);
        }
        if elapsed > self.config.latency_budget {
            self.deadline_misses = self.deadline_misses.saturating_add(1);
            self.back_off(now);
        }
    }

    fn back_off(&mut self, now: Instant) {
        self.clean_since = None;
        if now.duration_since(self.last_change) < Duration::from_millis(100) {
            return;
        }
        let min = self.config.min_mbps;
        if self.bitrate == min {
            self.floor_pressure = self.floor_pressure.saturating_add(1);
            self.reduce_resolution = self.floor_pressure >= 3;
        }
        self.bitrate = (u64::from(self.bitrate) * 4 / 5).max(u64::from(min)) as u32;
        self.last_change = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_pacing_uses_wire_size_without_exceeding_the_ceiling() {
        let controller = RateControl::new(
            RateControlConfig {
                min_mbps: 6,
                target_mbps: 12,
                max_mbps: 30,
                latency_budget: Duration::from_millis(40),
            },
            Instant::now(),
        );
        assert_eq!(15, controller.recovery_pacing(1_000, 15, 100));
        assert_eq!(81, controller.recovery_pacing(405_000, 15, 100));
        assert_eq!(100, controller.recovery_pacing(1_000_000, 15, 100));
    }

    #[test]
    fn send_deadlines_and_rate_changes_are_session_local() {
        let now = Instant::now();
        let config = RateControlConfig {
            min_mbps: 5,
            target_mbps: 20,
            max_mbps: 25,
            latency_budget: Duration::from_millis(16),
        };
        let mut limited = RateControl::new(config, now);
        let unaffected = RateControl::new(config, now);
        limited.fit_pacing(14, FecMode::StripXor);
        assert_eq!(12, limited.bitrate);
        let later = now + Duration::from_millis(150);
        limited.record_send(later, Duration::from_millis(25), 60_000, 90_000);
        assert_eq!(9, limited.bitrate);
        assert_eq!(1, limited.deadline_misses);
        for i in 1..=7 {
            limited.feedback(later + Duration::from_millis(i * 200), 0, 0, false);
        }
        assert_eq!(10, limited.bitrate);
        assert_eq!(20, unaffected.bitrate);
        assert_eq!(0, unaffected.deadline_misses);
    }

    #[test]
    fn fast_backoff_slow_recovery_and_floor_pressure() {
        let now = Instant::now();
        let mut control = RateControl::new(
            RateControlConfig {
                min_mbps: 8,
                target_mbps: 20,
                max_mbps: 30,
                latency_budget: Duration::from_millis(16),
            },
            now,
        );
        assert_eq!(22, control.pacing_for(20, FecMode::StripXor));
        control.feedback(now + Duration::from_millis(100), 15, 0, false);
        assert_eq!(16, control.bitrate);
        control.feedback(now + Duration::from_millis(110), 50, 0, false);
        assert_eq!(16, control.bitrate);
        for i in 2..=7 {
            control.feedback(now + Duration::from_millis(i * 100), 50, 0, false);
        }
        assert_eq!(8, control.bitrate);
        assert!(control.reduce_resolution);
        control.feedback(now + Duration::from_secs(1), 0, 0, false);
        assert_eq!(8, control.bitrate);
        for i in 5..=10 {
            control.feedback(now + Duration::from_millis(i * 200), 0, 0, false);
        }
        assert_eq!(9, control.bitrate);
        assert!(!control.reduce_resolution);
    }
}
