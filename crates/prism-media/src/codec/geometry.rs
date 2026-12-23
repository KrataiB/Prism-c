//! Strip geometry, profile mapping, staggered refresh and the native lossless
//! codec registry (specification 6.1-6.4, 6.6).
//!
//! Everything here is a pure function over static tables: no allocation, I/O
//! or clocks.

use prism_core::protocol::{self, CodecProfile, GeometryId};
use prism_core::{Result, Status};

/// 1080p 4:2:2 picture size: 1920 luma columns, 1080 rows, 960 chroma
/// columns per plane (6.2, 6.3).
pub const WIDTH_1080P: u16 = 1920;
pub const HEIGHT_1080P: u16 = 1080;
pub const CHROMA_WIDTH_1080P: u16 = 960;

/// Strips per 1080p picture (6.2).
pub const STRIPS_1080P: u8 = protocol::P1_MAX_STRIPS;

/// Default staggered refresh period K (6.4).
pub const DEFAULT_REFRESH_K: u8 = 8;

/// Maximum encoded planar strip size for the even-row table, in bytes.
pub const EVEN_ROWS_PLANAR_MAX_STRIP_BYTES: usize = 561_603;

/// Maximum encoded planar strip size for the short-tail table, in bytes.
pub const SHORT_TAIL_PLANAR_MAX_STRIP_BYTES: usize = 581_103;

/// Native lossless codec registry (6.6). The numeric values are not carried on
/// the wire; the strip header magic is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LosslessCodec {
    PredictiveBlocks = 0,
    SplitBlocks = 1,
    Radix10 = 2,
    Radix10ShortTail = 3,
    RowRuns = 4,
}

impl LosslessCodec {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::PredictiveBlocks),
            1 => Some(Self::SplitBlocks),
            2 => Some(Self::Radix10),
            3 => Some(Self::Radix10ShortTail),
            4 => Some(Self::RowRuns),
            _ => None,
        }
    }
}

impl TryFrom<u8> for LosslessCodec {
    type Error = Status;

    fn try_from(v: u8) -> core::result::Result<Self, Self::Error> {
        Self::from_u8(v).ok_or(Status::Invalid)
    }
}

/// Row span of one strip; `row_end` is exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripGeom {
    pub row_start: u16,
    pub row_end: u16,
    pub height: u16,
}

/// Section 6.2 row boundaries for AVC, Predictive Blocks, Split Blocks and Radix-10.
const ROWS_EVEN_BOUNDARIES: [u16; STRIPS_1080P as usize + 1] =
    [0, 16, 144, 288, 416, 544, 688, 816, 944, 1080];

/// 1080p luma row boundaries for the short-tail table.
const ROWS_SHORT_TAIL: [u16; STRIPS_1080P as usize + 1] =
    [0, 16, 165, 313, 462, 610, 759, 907, 1056, 1080];

/// Maximum encoded size across the nine lossless NV12 strips.
pub const LOSSLESS_NV12_MAX_STRIP_BYTES: usize = {
    let mut tallest = 0;
    let mut i = 0;
    while i < STRIPS_1080P as usize {
        let height = ROWS_EVEN_BOUNDARIES[i + 1] - ROWS_EVEN_BOUNDARIES[i];
        if height > tallest {
            tallest = height;
        }
        i += 1;
    }
    super::lossless::worst_case_bytes(WIDTH_1080P, tallest, tallest / 2) as usize
};

/// Row span of strip `strip_id` for a 1080p picture (6.2). All planes share
/// these boundaries: planar 4:2:2 has full vertical chroma resolution.
///
/// # Errors
/// [`Status::Invalid`] for a strip ID outside `0..8`.
pub fn strip_geom(geom_id: GeometryId, strip_id: u8) -> Result<StripGeom> {
    if strip_id >= STRIPS_1080P {
        return Err(Status::Invalid.into());
    }
    let table: &[u16; STRIPS_1080P as usize + 1] = match geom_id {
        GeometryId::EvenRowBoundaries => &ROWS_EVEN_BOUNDARIES,
        GeometryId::ShortTail => &ROWS_SHORT_TAIL,
    };
    let start = table[usize::from(strip_id)];
    let end = table[usize::from(strip_id) + 1];
    Ok(StripGeom {
        row_start: start,
        row_end: end,
        height: end - start,
    })
}

/// Default geometry for a codec profile. The native lossless profile uses the short-tail
/// table for planar 4:2:2 and selects the even-row table for NV12 separately.
#[must_use]
pub const fn geometry_for_profile(profile: CodecProfile) -> GeometryId {
    if matches!(profile, CodecProfile::Lossless) {
        GeometryId::ShortTail
    } else {
        GeometryId::EvenRowBoundaries
    }
}

/// Checks for a nonzero strip count and an even picture height. For nine-strip
/// 1080p video, the table must cover `[0, height]`. NV12 negotiation selects the
/// even-row table so its chroma plane can use half-height row spans.
#[must_use]
pub const fn validate_geometry(geom_id: GeometryId, strip_count: u8, height: u16) -> bool {
    if strip_count == 0 || (height & 1) != 0 {
        return false;
    }
    if height == HEIGHT_1080P && strip_count == STRIPS_1080P {
        let table: &[u16; STRIPS_1080P as usize + 1] = match geom_id {
            GeometryId::EvenRowBoundaries => &ROWS_EVEN_BOUNDARIES,
            GeometryId::ShortTail => &ROWS_SHORT_TAIL,
        };
        return table[0] == 0 && table[STRIPS_1080P as usize] == height;
    }
    true
}

/// Section 6.4 staggered periodic refresh: strip `strip_id` is coded as IDR
/// at frame 0, when `frame_idx mod K = strip_id mod K` with `K > 0`, or when
/// the strip's bit is set in the latest authenticated FEEDBACK
/// `stale_idr_mask`. The mask has 64 bits, so strip IDs above 63 are only
/// refreshed by the periodic rule.
#[must_use]
pub const fn should_code_idr(
    frame_idx: u32,
    strip_id: u8,
    refresh_k: u8,
    stale_idr_mask: u64,
) -> bool {
    if frame_idx == 0 {
        return true;
    }
    if refresh_k > 0 && frame_idx % (refresh_k as u32) == (strip_id % refresh_k) as u32 {
        return true;
    }
    if strip_id < 64 && (stale_idr_mask >> strip_id) & 1 != 0 {
        return true;
    }
    false
}

/// Worst-case encoded planar strip size for a native lossless codec (6.6).
#[must_use]
pub const fn lossless_max_bytes(codec: LosslessCodec) -> usize {
    match codec {
        LosslessCodec::PredictiveBlocks | LosslessCodec::SplitBlocks | LosslessCodec::Radix10 => {
            EVEN_ROWS_PLANAR_MAX_STRIP_BYTES
        }
        LosslessCodec::Radix10ShortTail | LosslessCodec::RowRuns => {
            SHORT_TAIL_PLANAR_MAX_STRIP_BYTES
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_geometry_spans_for_both_tables() {
        let g0 = strip_geom(GeometryId::EvenRowBoundaries, 0).unwrap();
        assert_eq!(0, g0.row_start);
        assert_eq!(16, g0.row_end);
        assert_eq!(16, g0.height);

        let g8 = strip_geom(GeometryId::EvenRowBoundaries, 8).unwrap();
        assert_eq!(944, g8.row_start);
        assert_eq!(1080, g8.row_end);

        let t1 = strip_geom(GeometryId::ShortTail, 1).unwrap();
        assert_eq!(16, t1.row_start);
        assert_eq!(165, t1.row_end);
        assert_eq!(149, t1.height);

        let t8 = strip_geom(GeometryId::ShortTail, 8).unwrap();
        assert_eq!(1056, t8.row_start);
        assert_eq!(1080, t8.row_end);
        assert_eq!(24, t8.height);
    }

    #[test]
    fn strip_geometry_tables_are_contiguous_and_cover_the_picture() {
        for geom in [GeometryId::EvenRowBoundaries, GeometryId::ShortTail] {
            let mut previous_end = 0u16;
            let mut total = 0usize;
            for b in 0..STRIPS_1080P {
                let g = strip_geom(geom, b).unwrap();
                assert_eq!(previous_end, g.row_start);
                assert_eq!(g.row_end - g.row_start, g.height);
                previous_end = g.row_end;
                total += usize::from(g.height);
            }
            assert_eq!(HEIGHT_1080P, previous_end);
            assert_eq!(usize::from(HEIGHT_1080P), total);
        }
    }

    #[test]
    fn strip_geometry_rejects_unknown_strip_ids() {
        assert_eq!(
            Err(Status::Invalid.into()),
            strip_geom(GeometryId::EvenRowBoundaries, STRIPS_1080P)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            strip_geom(GeometryId::ShortTail, 255)
        );
    }

    #[test]
    fn validate_geometry_requires_even_heights_and_a_known_geometry() {
        assert!(validate_geometry(GeometryId::EvenRowBoundaries, 9, 1080));
        assert!(validate_geometry(GeometryId::ShortTail, 9, 1080));
        assert!(!validate_geometry(GeometryId::EvenRowBoundaries, 9, 1081));
        assert!(!validate_geometry(GeometryId::EvenRowBoundaries, 0, 1080));
        assert!(validate_geometry(GeometryId::EvenRowBoundaries, 1, 720));
    }

    #[test]
    fn should_code_idr_follows_the_staggered_refresh_rule() {
        assert!(should_code_idr(0, 5, 8, 0));
        assert!(should_code_idr(3, 3, 8, 0));
        assert!(!should_code_idr(3, 4, 8, 0));
        assert!(should_code_idr(3, 4, 8, 1 << 4));
        assert!(!should_code_idr(1, 2, 0, 0));
        assert!(should_code_idr(1, 2, 0, 1 << 2));
        assert!(!should_code_idr(1, 64, 0, u64::MAX));
        assert!(should_code_idr(1, 63, 0, 1 << 63));
    }

    #[test]
    fn lossless_max_bytes_bounds_and_registry_values() {
        assert_eq!(561_603, EVEN_ROWS_PLANAR_MAX_STRIP_BYTES);
        assert_eq!(581_103, SHORT_TAIL_PLANAR_MAX_STRIP_BYTES);
        assert_eq!(3 + 144 * 60 * 65, EVEN_ROWS_PLANAR_MAX_STRIP_BYTES);
        assert_eq!(3 + 149 * 60 * 65, SHORT_TAIL_PLANAR_MAX_STRIP_BYTES);

        assert_eq!(
            EVEN_ROWS_PLANAR_MAX_STRIP_BYTES,
            lossless_max_bytes(LosslessCodec::PredictiveBlocks)
        );
        assert_eq!(
            EVEN_ROWS_PLANAR_MAX_STRIP_BYTES,
            lossless_max_bytes(LosslessCodec::SplitBlocks)
        );
        assert_eq!(
            EVEN_ROWS_PLANAR_MAX_STRIP_BYTES,
            lossless_max_bytes(LosslessCodec::Radix10)
        );
        assert_eq!(
            SHORT_TAIL_PLANAR_MAX_STRIP_BYTES,
            lossless_max_bytes(LosslessCodec::Radix10ShortTail)
        );
        assert_eq!(
            SHORT_TAIL_PLANAR_MAX_STRIP_BYTES,
            lossless_max_bytes(LosslessCodec::RowRuns)
        );
        assert_eq!(None, LosslessCodec::from_u8(5));
        assert_eq!(Err(Status::Invalid), LosslessCodec::try_from(5));
        assert_eq!(Ok(LosslessCodec::RowRuns), LosslessCodec::try_from(4));
    }

    #[test]
    fn lossless_profile_uses_short_tail_geometry() {
        assert_eq!(
            GeometryId::ShortTail,
            geometry_for_profile(CodecProfile::Lossless)
        );
        for profile in [
            CodecProfile::Raw,
            CodecProfile::Avc422,
            CodecProfile::Hevc422,
            CodecProfile::Radix10,
            CodecProfile::SplitBlocks,
            CodecProfile::JpegXs422,
        ] {
            assert_eq!(GeometryId::EvenRowBoundaries, geometry_for_profile(profile));
        }
    }
}
