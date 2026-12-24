//! Extend 32-bit 90 kHz wire timestamps on a single codec timeline.
//! Adjacent pictures must be less than half the clock range apart. A
//! discontinuity or an unrelated stream requires a new codec instance.
use crate::VtError;

#[derive(Default, Clone, Copy)]
pub(crate) struct Timeline {
    last: Option<i64>,
}

impl Timeline {
    // Preview does not consume a timestamp on validation or submission error.
    // Use a signed delta to preserve modest display-order reversals too.
    pub(crate) fn preview(&self, pts: u32) -> Result<i64, VtError> {
        let Some(last) = self.last else {
            return Ok(i64::from(pts));
        };
        let delta = pts.wrapping_sub(last as u32).cast_signed();
        last.checked_add(i64::from(delta))
            .ok_or(VtError::InvalidConfig("driver timeline exhausted"))
    }

    pub(crate) fn commit(&mut self, ticks: i64) {
        self.last = Some(ticks);
    }
}

#[cfg(test)]
mod tests {
    use super::Timeline;

    #[test]
    fn extends_multiple_wraps_without_drifting_or_advancing_on_preview() {
        let mut time = Timeline::default();
        assert_eq!(time.preview(0).unwrap(), 0);
        let mut pts = (1_i64 << 32) - 1500;
        for delta in [0, 1500, 3000, 90000, 1 << 30, 1 << 30, 1 << 30, 1 << 30] {
            pts += delta;
            let extended = time.preview(pts as u32).unwrap();
            assert_eq!(extended, pts);
            time.commit(extended);
        }
        // A short presentation-order reversal is not another 13-hour wrap.
        assert_eq!(time.preview((pts - 1500) as u32).unwrap(), pts - 1500);
        assert_eq!(time.preview((pts + 1500) as u32).unwrap(), pts + 1500);
    }

    #[test]
    fn rejects_a_timestamp_beyond_the_driver_range() {
        let mut time = Timeline::default();
        time.commit(i64::MAX);
        assert!(time.preview(0).is_err());
        assert_eq!(time.preview(u32::MAX).unwrap(), i64::MAX);
    }
}
