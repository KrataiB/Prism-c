//! Bounded rolling measurements for the native debug panel.

use std::collections::VecDeque;
use std::time::Duration;

const SAMPLE_LIMIT: usize = 240;

#[derive(Clone, Default)]
pub(crate) struct Timing(VecDeque<Duration>);

impl Timing {
    pub(crate) fn push(&mut self, duration: Duration) {
        if self.0.len() == SAMPLE_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(duration);
    }

    pub(crate) fn latest_and_p95(&self) -> Option<(Duration, Duration)> {
        let latest = *self.0.back()?;
        let mut samples: Vec<_> = self.0.iter().copied().collect();
        let index = (samples.len() * 95).div_ceil(100) - 1;
        Some((latest, *samples.select_nth_unstable(index).1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_and_percentile_exclude_samples_outside_the_window() {
        let mut timing = Timing::default();
        assert_eq!(None, timing.latest_and_p95());
        timing.push(Duration::from_secs(8));
        for value in 1..=240 {
            timing.push(Duration::from_millis(value));
        }
        assert_eq!(
            Some((Duration::from_millis(240), Duration::from_millis(228))),
            timing.latest_and_p95(),
        );
    }
}
