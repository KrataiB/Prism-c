//! Exact timing for video and audio from one capture clock.
use crate::{Result, SdkError};
use std::time::Duration;

/// Map a capture index to elapsed time, wrapping 90 kHz PTS and a block
/// of interleaved audio. Derive the index from the source clock, including
/// any skipped pictures. Device resampling and playout remain with the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaCadence {
    numerator: u16,
    denominator: u16,
    sample_rate: u32,
    origin: u32,
}

/// The start of a picture and the audio interval up to the next picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTiming {
    /// Elapsed time since capture index zero, rounded down to nanoseconds.
    pub offset: Duration,
    /// The common presentation timestamp to pass to both send methods.
    pub pts_90khz: u32,
    /// Index of the first audio sample frame relative to capture start.
    pub audio_start: u64,
    /// Number of sample frames per channel. Multiply by channel count and
    /// bytes per sample to size packed PCM, checking the transport limit.
    pub audio_frames: u32,
}

impl MediaCadence {
    /// Use the video rate `fps_num / fps_den`, audio sample rate in Hz
    /// per channel and PTS of the first picture. The chosen transport and
    /// codecs must support the rates separately.
    ///
    /// # Errors
    /// Rejects zero rates, ambiguous PTS steps at or above half the clock
    /// range, and audio intervals outside `1..=u32::MAX` sample frames.
    pub fn new(fps_num: u16, fps_den: u16, sample_rate: u32, origin: u32) -> Result<Self> {
        let frames = u64::from(fps_num);
        let seconds = u64::from(fps_den);
        let samples = u64::from(sample_rate) * seconds;
        if frames == 0
            || seconds == 0
            || samples < frames
            || samples.div_ceil(frames) > u64::from(u32::MAX)
            || (90_000 * seconds).div_ceil(frames) > i32::MAX as u64
        {
            return Err(SdkError::InvalidConfig("invalid video or audio cadence"));
        }
        Ok(Self {
            numerator: fps_num,
            denominator: fps_den,
            sample_rate,
            origin,
        })
    }

    /// Compute any picture directly. Each boundary is rounded down from
    /// the original rational time, so fractional intervals never accumulate
    /// a rounding error. Skipping a picture leaves a gap on both tracks.
    ///
    /// # Errors
    /// Rejects an index whose time or exclusive audio end exceeds `u64`.
    pub fn at(self, index: u64) -> Result<FrameTiming> {
        let den = u128::from(self.numerator);
        let step = u128::from(self.denominator);
        let time = u128::from(index) * step;
        let rate = u128::from(self.sample_rate);
        // Even the exclusive end uses at most 64 + 16 + 32 bits.
        let start = time * rate / den;
        let end = (time + step) * rate / den;
        if end > u128::from(u64::MAX) {
            return Err(SdkError::InvalidConfig("audio position overflow"));
        }
        // At least one audio sample per second, so elapsed whole seconds
        // also fit u64 after the audio bound above.
        let offset = Duration::new(
            (time / den) as u64,
            (time % den * 1_000_000_000 / den) as u32,
        );
        Ok(FrameTiming {
            offset,
            pts_90khz: self.origin.wrapping_add((time * 90_000 / den) as u32),
            audio_start: start as u64,
            audio_frames: (end - start) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_rate_uses_sample_boundaries_and_skips_lost_captures() {
        let cadence = MediaCadence::new(60_000, 1001, 48_000, 0).unwrap();
        let first = [0, 1, 2, 3, 4, 5].map(|index| cadence.at(index).unwrap());
        assert_eq!(
            first.map(|t| t.pts_90khz),
            [0, 1501, 3003, 4504, 6006, 7507]
        );
        assert_eq!(
            first.map(|t| t.audio_start),
            [0, 800, 1601, 2402, 3203, 4004]
        );
        assert_eq!(
            first.map(|t| t.audio_frames),
            [800, 801, 801, 801, 801, 800]
        );
        assert_eq!(first[1].offset, Duration::from_nanos(16_683_333));
        let later = cadence.at(60_000).unwrap();
        assert_eq!(later.offset, Duration::from_secs(1001));
        assert_eq!(later.audio_start, 48_048_000);
        assert_eq!(later.pts_90khz, 90_090_000);
    }

    #[test]
    fn preview_keeps_the_main_clock_over_wrap_and_multiple_days() {
        let origin = u32::MAX - 2999;
        let program = MediaCadence::new(60, 1, 48_000, origin).unwrap();
        let preview = MediaCadence::new(30, 1, 48_000, origin).unwrap();
        assert_eq!(program.at(2).unwrap().pts_90khz, 0);
        for pair in [0, 1, 2, 7_776_000] {
            let main = program.at(2 * pair).unwrap();
            let low = preview.at(pair).unwrap();
            assert_eq!(
                (main.pts_90khz, main.offset, main.audio_start),
                (low.pts_90khz, low.offset, low.audio_start)
            );
            assert_eq!((main.audio_frames, low.audio_frames), (800, 1600));
        }
        let last = program.at(15_552_000).unwrap();
        assert_eq!(last.pts_90khz, 1_853_160_520);
        assert_eq!(last.audio_start, 12_441_600_000);
        assert_eq!(last.offset, Duration::from_secs(259_200));
    }

    #[test]
    fn invalid_rates_and_unrepresentable_positions_are_rejected() {
        for (num, den, hz) in [
            (0, 1, 48_000),
            (60, 0, 48_000),
            (60, 1, 0),
            (1, u16::MAX, 48_000),
            (60, 1, 30),
        ] {
            assert!(MediaCadence::new(num, den, hz, 0).is_err());
        }
        assert!(MediaCadence::new(1, 2, u32::MAX, 0).is_err());
        let standard = MediaCadence::new(60, 1, 48_000, 0).unwrap();
        assert!(standard.at(u64::MAX).is_err());
    }
}
