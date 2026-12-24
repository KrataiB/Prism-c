//! Native lossless strip codecs (specification 6.6).
//!
//! Strips use planar 8-bit 4:2:2 or tightly packed 8-bit NV12 with `RowRuns`.
//! The caller keeps ownership of every input and output buffer. Encoders borrow
//! their input and output for the duration of the call; decoders write only
//! into the caller's output planes. The `RowRuns` scratch buffers are reused
//! across planes and passes and never escape.
//!
//! Thread expectations: no global mutable state (the test-only scratch-failure
//! hook is thread-local and compiled out of non-test builds), so concurrent
//! calls on disjoint buffers are safe; a single strip's buffers must not be
//! shared between an in-flight encode and decode.

mod decode;
mod encode;
mod radix10;
mod repeat;

pub use super::geometry::LosslessCodec;

use super::geometry::{STRIPS_1080P, WIDTH_1080P, strip_geom};
use prism_core::protocol::GeometryId;
use prism_core::{Result, Status};

/// Borrowed input planes of one strip. `width` must be a multiple of 128 and
/// each stride at least its plane width; all addressed rows must lie inside
/// the plane slice.
#[derive(Clone, Copy)]
pub struct Strip<'a> {
    pub width: u16,
    pub height: u16,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
}

/// Caller-owned output planes of one strip, same layout rules as [`Strip`].
pub struct StripMut<'a> {
    pub width: u16,
    pub height: u16,
    pub y: &'a mut [u8],
    pub u: &'a mut [u8],
    pub v: &'a mut [u8],
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
}

/// Maximum run length of a vertical radix-10 run (6.6).
pub const MAX_RADIX10_RUN: u8 = 30;

const BLOCK_SAMPLES: usize = 64;
const GROUP_SAMPLES: usize = 16;
const MAX_BLOCK_BYTES: usize = 1 + BLOCK_SAMPLES;
const MAX_SPLIT_BYTES: usize = 1 + 4 * (1 + GROUP_SAMPLES);
const SPLIT_BLOCKS_TAG: u8 = 16;
const RADIX10_SPLIT_TAG: u8 = 6;
const RADIX10_RUN_TAG: u8 = 3;
/// Per-block encoded scratch: block bytes plus room for the run header.
const BLK_SLOT: usize = MAX_BLOCK_BYTES + 4;

// ── Scratch allocation ──────────────────────────────────────────────────────

#[cfg(test)]
mod scratch_hook {
    use std::cell::Cell;

    thread_local! {
        static FAIL_AT: Cell<Option<usize>> = const { Cell::new(None) };
        static CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn set(fail_at: Option<usize>) {
        FAIL_AT.with(|f| f.set(fail_at));
        CALLS.with(|c| c.set(0));
    }

    pub fn should_fail() -> bool {
        FAIL_AT.with(|f| {
            f.get().is_some_and(|at| {
                let n = CALLS.with(|c| {
                    let n = c.get();
                    c.set(n + 1);
                    n
                });
                n == at
            })
        })
    }
}

fn grow_scratch<T: Default + Clone>(buf: &mut Vec<T>, len: usize) -> core::result::Result<(), ()> {
    if buf.len() < len {
        #[cfg(test)]
        if scratch_hook::should_fail() {
            return Err(());
        }
        buf.try_reserve_exact(len - buf.len()).map_err(|_| ())?;
        buf.resize(len, T::default());
    }
    Ok(())
}

fn ensure_scratch<T: Default + Clone>(
    buf: &mut Vec<T>,
    len: usize,
) -> core::result::Result<(), ()> {
    if buf.len() < len {
        grow_scratch(buf, len)
    } else {
        buf[..len].fill(T::default());
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct PlaneSpec {
    stride: usize,
    width: u16,
    height: u16,
}

/// Caller-owned scratch storage reused across `RowRuns` strips and pictures.
#[derive(Default)]
pub struct Scratch {
    prev_tags: Vec<u8>,
    cur_tags: Vec<u8>,
    blk_bufs: Vec<u8>,
    lens: Vec<usize>,
}

impl Scratch {
    fn prepare_encode(&mut self, blocks_per_row: usize) -> core::result::Result<(), ()> {
        ensure_scratch(&mut self.prev_tags, blocks_per_row)?;
        ensure_scratch(&mut self.cur_tags, blocks_per_row)?;
        ensure_scratch(&mut self.blk_bufs, blocks_per_row * BLK_SLOT)?;
        ensure_scratch(&mut self.lens, blocks_per_row)
    }

    fn prepare_decode(&mut self, blocks_per_row: usize) -> core::result::Result<(), ()> {
        ensure_scratch(&mut self.prev_tags, blocks_per_row)?;
        ensure_scratch(&mut self.cur_tags, blocks_per_row)
    }
}

const fn codec_magic(codec: LosslessCodec) -> [u8; 2] {
    match codec {
        LosslessCodec::PredictiveBlocks => *b"L1",
        LosslessCodec::SplitBlocks => *b"L2",
        LosslessCodec::Radix10 => *b"L3",
        LosslessCodec::Radix10ShortTail => *b"T3",
        LosslessCodec::RowRuns => *b"T4",
    }
}

pub(super) const fn worst_case_bytes(width: u16, height: u16, chroma_height: u16) -> u64 {
    let blocks = (width as u64 / BLOCK_SAMPLES as u64) * (height as u64 + chroma_height as u64);
    blocks * MAX_BLOCK_BYTES as u64 + 3
}

fn plane_fits(plane: &[u8], stride: usize, plane_width: usize, height: u16) -> bool {
    debug_assert!(height > 0);
    if stride < plane_width {
        return false;
    }
    let Some(last_row_start) = usize::from(height - 1).checked_mul(stride) else {
        return false;
    };
    let Some(end) = last_row_start.checked_add(plane_width) else {
        return false;
    };
    end <= plane.len()
}

struct Layout<'a> {
    width: u16,
    height: u16,
    y: &'a [u8],
    u: &'a [u8],
    v: &'a [u8],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
}

impl Layout<'_> {
    fn is_valid(&self) -> bool {
        if self.width == 0 || !self.width.is_multiple_of(128) || self.height == 0 {
            return false;
        }
        let chroma_width = usize::from(self.width) / 2;
        if !plane_fits(self.y, self.y_stride, usize::from(self.width), self.height)
            || !plane_fits(self.u, self.u_stride, chroma_width, self.height)
            || !plane_fits(self.v, self.v_stride, chroma_width, self.height)
        {
            return false;
        }
        i32::try_from(worst_case_bytes(self.width, self.height, self.height)).is_ok()
    }
}

/// Encodes one strip of planar 8-bit 4:2:2 with a native lossless codec and
/// returns the encoded length, which never exceeds `out.len()`.
///
/// # Errors
/// [`Status::Invalid`] for a strip ID outside `0..8` or an invalid layout,
/// [`Status::BufferTooSmall`] (leaving `out` untouched) when `out` cannot
/// hold the stream, [`Status::OutOfMemory`] when `RowRuns` scratch cannot be
/// allocated. Input and output must not overlap.
pub fn encode(
    codec: LosslessCodec,
    strip_id: u8,
    strip: Strip<'_>,
    out: &mut [u8],
) -> Result<usize> {
    encode_with_scratch(codec, strip_id, strip, out, &mut Scratch::default())
}

/// Encodes one strip with caller-owned reusable scratch buffers.
///
/// # Errors
/// Returns the same errors as [`encode`].
pub fn encode_with_scratch(
    codec: LosslessCodec,
    strip_id: u8,
    strip: Strip<'_>,
    out: &mut [u8],
    scratch: &mut Scratch,
) -> Result<usize> {
    let layout = Layout {
        width: strip.width,
        height: strip.height,
        y: strip.y,
        u: strip.u,
        v: strip.v,
        y_stride: strip.y_stride,
        u_stride: strip.u_stride,
        v_stride: strip.v_stride,
    };
    if strip_id >= STRIPS_1080P || !layout.is_valid() {
        return Err(Status::Invalid.into());
    }
    encode_planes(
        codec,
        strip_id,
        [strip.y, strip.u, strip.v],
        plane_specs(
            strip.width,
            strip.height,
            strip.height,
            [strip.y_stride, strip.u_stride, strip.v_stride],
        ),
        out,
        scratch,
    )
}

fn plane_specs(width: u16, height: u16, chroma_height: u16, strides: [usize; 3]) -> [PlaneSpec; 3] {
    [
        PlaneSpec {
            stride: strides[0],
            width,
            height,
        },
        PlaneSpec {
            stride: strides[1],
            width: width / 2,
            height: chroma_height,
        },
        PlaneSpec {
            stride: strides[2],
            width: width / 2,
            height: chroma_height,
        },
    ]
}

fn encode_planes(
    codec: LosslessCodec,
    strip_id: u8,
    planes: [&[u8]; 3],
    specs: [PlaneSpec; 3],
    out: &mut [u8],
    scratch: &mut Scratch,
) -> Result<usize> {
    if out.len() < 3 {
        return Err(Status::BufferTooSmall.into());
    }
    let worst = worst_case_bytes(specs[0].width, specs[0].height, specs[1].height);
    if (out.len() as u64) < worst {
        let mut required = 3;
        for (plane, spec) in planes.into_iter().zip(specs) {
            encode::encode_plane::<true>(codec, plane, spec, None, &mut required, scratch)?;
        }
        if out.len() < required {
            return Err(Status::BufferTooSmall.into());
        }
    }
    out[..2].copy_from_slice(&codec_magic(codec));
    out[2] = strip_id;
    let mut pos = 3;
    for (plane, spec) in planes.into_iter().zip(specs) {
        encode::encode_plane::<true>(codec, plane, spec, Some(out), &mut pos, scratch)?;
    }
    Ok(pos)
}

/// Decodes one strip into caller-owned planes.
///
/// # Errors
/// [`Status::Invalid`], after zeroing every declared output row, for a wrong
/// magic (codec mismatch), wrong strip ID, unknown tag, truncation, trailing
/// data, nonzero spare bits, invalid lanes or a radix-10 run without an eligible
/// prior decimal tag. An invalid output layout or strip ID is rejected before
/// anything is written.
pub fn decode(
    codec: LosslessCodec,
    expected_strip_id: u8,
    input: &[u8],
    out_strip: StripMut<'_>,
) -> Result<()> {
    decode_with_scratch(
        codec,
        expected_strip_id,
        input,
        out_strip,
        &mut Scratch::default(),
    )
}

/// Decodes one strip with caller-owned reusable scratch buffers.
///
/// # Errors
/// Returns the same errors as [`decode`].
pub fn decode_with_scratch(
    codec: LosslessCodec,
    expected_strip_id: u8,
    input: &[u8],
    out_strip: StripMut<'_>,
    scratch: &mut Scratch,
) -> Result<()> {
    let layout = Layout {
        width: out_strip.width,
        height: out_strip.height,
        y: out_strip.y,
        u: out_strip.u,
        v: out_strip.v,
        y_stride: out_strip.y_stride,
        u_stride: out_strip.u_stride,
        v_stride: out_strip.v_stride,
    };
    if expected_strip_id >= STRIPS_1080P || !layout.is_valid() {
        return Err(Status::Invalid.into());
    }
    let StripMut {
        width,
        height,
        y,
        u,
        v,
        y_stride,
        u_stride,
        v_stride,
    } = out_strip;
    let planes = [y, u, v];
    decode_planes(
        codec,
        expected_strip_id,
        input,
        planes,
        plane_specs(width, height, height, [y_stride, u_stride, v_stride]),
        scratch,
    )
}

fn decode_planes(
    codec: LosslessCodec,
    strip_id: u8,
    input: &[u8],
    mut planes: [&mut [u8]; 3],
    specs: [PlaneSpec; 3],
    scratch: &mut Scratch,
) -> Result<()> {
    let [a, b] = codec_magic(codec);
    let mut pos = 3;
    if input.starts_with(&[a, b, strip_id])
        && planes.iter_mut().zip(specs).all(|(plane, spec)| {
            decode::decode_plane::<true>(codec, input, &mut pos, plane, spec, scratch)
        })
        && pos == input.len()
    {
        return Ok(());
    }
    for (plane, spec) in planes.into_iter().zip(specs) {
        for row in 0..usize::from(spec.height) {
            plane[row * spec.stride..][..usize::from(spec.width)].fill(0);
        }
    }
    Err(Status::Invalid.into())
}

/// Reusable planar chroma and `RowRuns` block storage for tightly packed NV12 strips.
#[derive(Default)]
pub struct Nv12Scratch {
    u: Vec<u8>,
    v: Vec<u8>,
    blocks: Scratch,
}

fn nv12_specs(strip_id: u8, y_len: usize, uv_len: usize) -> Result<([PlaneSpec; 3], usize)> {
    let height = strip_geom(GeometryId::EvenRowBoundaries, strip_id)?.height;
    let width = usize::from(WIDTH_1080P);
    if y_len != width * usize::from(height) || uv_len != y_len / 2 {
        return Err(Status::Invalid.into());
    }
    let specs = plane_specs(
        WIDTH_1080P,
        height,
        height / 2,
        [width, width / 2, width / 2],
    );
    Ok((specs, uv_len / 2))
}

/// Encodes the tightly packed luma and interleaved U,V rows of one 1080p
/// Standard-geometry strip. The bitstream holds separate Y, U and V planes.
///
/// # Errors
/// Returns [`Status::Invalid`] for a bad strip ID or input size,
/// [`Status::BufferTooSmall`] if the output cannot hold the stream, or
/// [`Status::OutOfMemory`] if scratch storage cannot grow.
pub fn encode_lossless_nv12(
    strip_id: u8,
    y: &[u8],
    uv: &[u8],
    out: &mut [u8],
    scratch: &mut Nv12Scratch,
) -> Result<usize> {
    let (specs, chroma_len) = nv12_specs(strip_id, y.len(), uv.len())?;
    grow_scratch(&mut scratch.u, chroma_len).map_err(|()| Status::OutOfMemory)?;
    grow_scratch(&mut scratch.v, chroma_len).map_err(|()| Status::OutOfMemory)?;
    for ((u, v), pair) in scratch
        .u
        .iter_mut()
        .zip(&mut scratch.v)
        .zip(uv.as_chunks::<2>().0)
    {
        *u = pair[0];
        *v = pair[1];
    }
    encode_planes(
        LosslessCodec::RowRuns,
        strip_id,
        [y, &scratch.u[..chroma_len], &scratch.v[..chroma_len]],
        specs,
        out,
        &mut scratch.blocks,
    )
}

/// Decodes a 1080p lossless NV12 strip into tightly packed luma and interleaved
/// U,V rows. Both destination slices are borrowed for this call.
///
/// # Errors
/// Returns [`Status::Invalid`] for an invalid strip ID or destination layout
/// without writing output. A malformed stream clears both output slices.
/// Returns [`Status::OutOfMemory`] if chroma scratch storage cannot grow.
pub fn decode_lossless_nv12(
    strip_id: u8,
    input: &[u8],
    y: &mut [u8],
    uv: &mut [u8],
    scratch: &mut Nv12Scratch,
) -> Result<()> {
    let (specs, chroma_len) = nv12_specs(strip_id, y.len(), uv.len())?;
    grow_scratch(&mut scratch.u, chroma_len).map_err(|()| Status::OutOfMemory)?;
    grow_scratch(&mut scratch.v, chroma_len).map_err(|()| Status::OutOfMemory)?;
    let result = decode_planes(
        LosslessCodec::RowRuns,
        strip_id,
        input,
        [
            y,
            &mut scratch.u[..chroma_len],
            &mut scratch.v[..chroma_len],
        ],
        specs,
        &mut scratch.blocks,
    );
    for (pair, (&u, &v)) in uv
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(scratch.u.iter().zip(&scratch.v))
    {
        *pair = [u, v];
    }
    result
}

#[cfg(test)]
mod tests {
    use super::radix10::{pack_radix10_digits, unpack_radix10_digits};
    use super::*;
    use crate::codec::geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES;

    fn make_dst<'a>(
        y: &'a mut [u8],
        u: &'a mut [u8],
        v: &'a mut [u8],
        width: u16,
        height: u16,
    ) -> StripMut<'a> {
        StripMut {
            width,
            height,
            y,
            u,
            v,
            y_stride: usize::from(width),
            u_stride: usize::from(width / 2),
            v_stride: usize::from(width / 2),
        }
    }

    #[test]
    fn radix10_packing_writes_lane_bytes_then_the_trailer() {
        let mut samples = [0u8; 16];
        let mut packed_bytes = [0u8; 7];
        pack_radix10_digits(&samples, 0, &mut packed_bytes);
        assert_eq!([0, 0, 0, 0, 0, 0, 0], packed_bytes);

        samples[2] = 1;
        pack_radix10_digits(&samples, 0, &mut packed_bytes);
        assert_eq!([10, 0, 0, 0, 0, 0, 0], packed_bytes);

        samples = [0u8; 16];
        for i in [0, 2, 4, 6, 8, 10, 12, 14] {
            samples[i] = 9;
        }
        pack_radix10_digits(&samples, 0, &mut packed_bytes);
        assert_eq!([0xFF, 0x00, 0xE0, 0x00, 0xF5, 0x00, 0x05], packed_bytes);
    }

    struct Rng(u64);

    impl Rng {
        fn next_u8(&mut self) -> u8 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        }
    }

    #[test]
    fn radix10_round_trip_for_16_and_64_samples() {
        let mut rng = Rng(0x5052_4953_4D43_4F44);
        for n in [16usize, 64] {
            let mut samples = [0u8; 64];
            for s in &mut samples[..n] {
                *s = 100 + rng.next_u8() % 10;
            }
            let mut packed_bytes = [0u8; 28];
            pack_radix10_digits(&samples[..n], 100, &mut packed_bytes);
            let mut back = [0u8; 64];
            assert!(unpack_radix10_digits(&packed_bytes, 100, &mut back[..n]));
            assert_eq!(samples[..n], back[..n]);
        }
    }

    #[test]
    fn radix10_unpack_rejects_spare_bits_and_lane_overflow() {
        let mut samples = [0u8; 16];
        let bad_spare = [0u8, 0, 0, 0, 0, 0, 0xC0, 0];
        assert!(!unpack_radix10_digits(&bad_spare, 0, &mut samples));

        let bad_lane = [0xFFu8; 27];
        let mut block = [0u8; 64];
        assert!(!unpack_radix10_digits(&bad_lane, 0, &mut block));
        let ok_lane = [0u8; 27];
        assert!(unpack_radix10_digits(&ok_lane, 0, &mut block));
        assert_eq!([0u8; 64], block);
    }

    #[test]
    fn native_repeated_rows_match_full_coding_and_preserve_padding() {
        for codec in [
            LosslessCodec::PredictiveBlocks,
            LosslessCodec::SplitBlocks,
            LosslessCodec::Radix10,
            LosslessCodec::Radix10ShortTail,
            LosslessCodec::RowRuns,
        ] {
            for period in [1, 2, 3, 4, 8] {
                let spec = PlaneSpec {
                    stride: 135,
                    width: 128,
                    height: 27,
                };
                let mut source = vec![0; spec.stride * usize::from(spec.height)];
                for (i, row) in source.chunks_mut(spec.stride).enumerate() {
                    for (x, value) in row[..128].iter_mut().enumerate() {
                        *value = 50 + ((x + 3 * (i % period)) % 10) as u8;
                    }
                    row[128..].fill(i as u8);
                }
                source[14 * 135 + 27] = 220;
                let mut scratch = Scratch::default();
                let mut full = vec![0; 27 * 130];
                let mut fast = full.clone();
                let (mut end, mut n) = (0, 0);
                encode::encode_plane::<false>(
                    codec,
                    &source,
                    spec,
                    Some(&mut full),
                    &mut end,
                    &mut scratch,
                )
                .unwrap();
                encode::encode_plane::<true>(
                    codec,
                    &source,
                    spec,
                    Some(&mut fast),
                    &mut n,
                    &mut scratch,
                )
                .unwrap();
                assert_eq!(end, n);
                assert!(full.iter().eq(&fast));
                n = 0;
                encode::encode_plane::<true>(codec, &source, spec, None, &mut n, &mut scratch)
                    .unwrap();
                assert_eq!(n, end);
                let mut output = vec![0xbd; source.len()];
                let mut pos = 0;
                assert!(decode::decode_plane::<true>(
                    codec,
                    &fast[..n],
                    &mut pos,
                    &mut output,
                    spec,
                    &mut scratch
                ));
                assert_eq!(n, pos);
                for (a, b) in output.chunks(135).zip(source.chunks(135)) {
                    assert_eq!(&a[..128], &b[..128]);
                    assert_eq!(&a[128..], &[0xbd; 7]);
                }
                assert!(!decode::decode_plane::<true>(
                    codec,
                    &fast[..n - 1],
                    &mut 0,
                    &mut output,
                    spec,
                    &mut scratch
                ));
            }
        }
    }

    #[test]
    fn native_reuse_requires_matching_pixels_and_previous_decimal_tags() {
        // Raw, decimal, and predictive blocks can have identical pixels
        // but different eligibility for a following decimal run.
        let mut input = vec![];
        for _ in 0..2 {
            input.push(9 + 60);
            input.extend_from_slice(&[0; 27]);
        }
        let decimal = input.clone();
        input.extend_from_slice(&[RADIX10_RUN_TAG, 2]);
        input.extend_from_slice(&[0; 54]);
        input.extend_from_slice(&decimal);
        input.extend_from_slice(&[0, 0]);
        input.extend_from_slice(&[RADIX10_RUN_TAG, 2]);
        input.extend_from_slice(&[0; 54]);
        let spec = PlaneSpec {
            width: 128,
            height: 5,
            stride: 128,
        };
        for value in [false, true] {
            let mut pixels = [0; 5 * 128];
            let mut scratch = Scratch::default();
            let mut pos = 0;
            let valid = if value {
                decode::decode_plane::<true>(
                    LosslessCodec::RowRuns,
                    &input,
                    &mut pos,
                    &mut pixels,
                    spec,
                    &mut scratch,
                )
            } else {
                decode::decode_plane::<false>(
                    LosslessCodec::RowRuns,
                    &input,
                    &mut pos,
                    &mut pixels,
                    spec,
                    &mut scratch,
                )
            };
            assert!(!valid);
            assert_eq!(pos, input.len() - 54);
        }
        // Repeating residual bytes still advance their predictor.
        let spec = PlaneSpec {
            width: 64,
            height: 6,
            stride: 64,
        };
        let mut row = vec![2];
        row.extend_from_slice(&[0xff; 16]);
        let mut pixels = [0; 384];
        assert!(decode::decode_plane::<true>(
            LosslessCodec::PredictiveBlocks,
            &row.repeat(6),
            &mut 0,
            &mut pixels,
            spec,
            &mut Scratch::default()
        ));
        for (i, row) in pixels.as_chunks::<64>().0.iter().enumerate() {
            assert_eq!(row, &[i as u8 + 1; 64]);
        }
    }

    #[test]
    fn native_codec_fixture_streams_match_literal_bytes() {
        let streams: [[u8; 15]; 5] = [
            *b"L1\x02\x01\x28\x01\x28\x00\x00\x01\x32\x00\x01\x3C\x00",
            *b"L2\x02\x01\x28\x01\x28\x00\x00\x01\x32\x00\x01\x3C\x00",
            *b"L3\x02\x01\x28\x01\x28\x00\x00\x01\x32\x00\x01\x3C\x00",
            *b"T3\x02\x01\x28\x01\x28\x00\x00\x01\x32\x00\x01\x3C\x00",
            *b"T4\x02\x01\x28\x01\x28\x00\x00\x01\x32\x00\x01\x3C\x00",
        ];
        let codecs = [
            LosslessCodec::PredictiveBlocks,
            LosslessCodec::SplitBlocks,
            LosslessCodec::Radix10,
            LosslessCodec::Radix10ShortTail,
            LosslessCodec::RowRuns,
        ];
        let y = [40u8; 256];
        let u = [50u8; 128];
        let v = [60u8; 128];
        let src = Strip {
            width: 128,
            height: 2,
            y: &y,
            u: &u,
            v: &v,
            y_stride: 128,
            u_stride: 64,
            v_stride: 64,
        };
        let mut dy = [0xAAu8; 256];
        let mut du = [0xAAu8; 128];
        let mut dv = [0xAAu8; 128];

        for (&expected, codec) in streams.iter().zip(codecs) {
            let mut enc = [0u8; 1024];
            let len = encode(codec, 2, src, &mut enc).unwrap();
            assert_eq!(15, len);
            assert_eq!(&expected, &enc[..len]);
            decode(
                codec,
                2,
                &expected,
                make_dst(&mut dy, &mut du, &mut dv, 128, 2),
            )
            .unwrap();
            assert_eq!(y, dy);
            assert_eq!(u, du);
            assert_eq!(v, dv);
        }
    }

    #[test]
    fn lossless_nv12_preserves_chroma_order_and_rejects_invalid_buffers() {
        // Strip 0 has 16 luma rows, eight UV rows and 30/15 blocks per row.
        let y = vec![40; 1920 * 16];
        let uv: Vec<_> = [50, 201].repeat(960 * 8);
        let mut expected = b"T4\0".to_vec();
        for (sample, columns, rows) in [(40, 30, 16), (50, 15, 8), (201, 15, 8)] {
            expected.extend([1, sample].repeat(columns));
            expected.extend(vec![0; columns * (rows - 1)]);
        }
        let mut scratch = Nv12Scratch::default();
        let mut coded = vec![0xcc; expected.len()];
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            encode_lossless_nv12(0, &y, &uv, &mut coded[..expected.len() - 1], &mut scratch)
        );
        assert!(coded.iter().all(|&b| b == 0xcc));
        assert_eq!(
            expected.len(),
            encode_lossless_nv12(0, &y, &uv, &mut coded, &mut scratch).unwrap()
        );
        assert_eq!(expected, coded);
        let mut back_y = vec![0; y.len()];
        let mut back_uv = vec![0; uv.len()];
        decode_lossless_nv12(0, &expected, &mut back_y, &mut back_uv, &mut scratch).unwrap();
        assert_eq!((y, uv), (back_y.clone(), back_uv.clone()));
        let short = back_uv.len() - 1;
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_lossless_nv12(
                0,
                &expected,
                &mut back_y,
                &mut back_uv[..short],
                &mut scratch
            )
        );
        assert_eq!(
            (40, [50, 201]),
            (back_y[0], back_uv[..2].try_into().unwrap())
        );
        expected[1] = b'3';
        assert_eq!(
            Err(Status::Invalid.into()),
            decode_lossless_nv12(0, &expected, &mut back_y, &mut back_uv, &mut scratch)
        );
        assert!(back_y.iter().chain(&back_uv).all(|&b| b == 0));
        assert_eq!(
            421_203,
            super::super::geometry::LOSSLESS_NV12_MAX_STRIP_BYTES
        );
    }

    #[test]
    fn lossless_nv12_buffers_fit_incompressible_samples() {
        let mut rng = Rng(0x5052_4953_4D43_4F44);
        let y: Vec<_> = (0..1920 * 144).map(|_| rng.next_u8()).collect();
        let uv: Vec<_> = (0..1920 * 72).map(|_| rng.next_u8()).collect();
        let mut coded = vec![0; super::super::geometry::LOSSLESS_NV12_MAX_STRIP_BYTES];
        let mut scratch = Nv12Scratch::default();
        let n = encode_lossless_nv12(2, &y, &uv, &mut coded, &mut scratch).unwrap();
        assert_eq!(421_203, n);
        let (mut back_y, mut back_uv) = (vec![0; y.len()], vec![0; uv.len()]);
        decode_lossless_nv12(2, &coded[..n], &mut back_y, &mut back_uv, &mut scratch).unwrap();
        assert_eq!((y, uv), (back_y, back_uv));
    }

    fn fill_mixed_strip(y: &mut [u8], u: &mut [u8], v: &mut [u8], w: u16, h: u16) {
        let cw = usize::from(w / 2);
        for r in 0..h {
            for c in 0..w {
                let blk = u32::from(c / 64);
                let val: u8 = match blk {
                    0 => 0,
                    1 => 123,
                    2 => (100 + u32::from(r & 1) + u32::from((c & 3) != 0)) as u8,
                    3 => (248 + u32::from((c + r) % 8)) as u8,
                    4..=6 => (50 + u32::from((c * 3 + r * 7) % 10)) as u8,
                    7 => (10 + u32::from((c + r * 3) % 15)) as u8,
                    8 => {
                        if (c & 63) >= 16 && (c & 63) < 32 {
                            (u32::from(c) * 73 + u32::from(r) * 41) as u8
                        } else {
                            200
                        }
                    }
                    _ => (u32::from(c) * 193 + u32::from(r) * 97 + blk * 31) as u8,
                };
                y[usize::from(r) * usize::from(w) + usize::from(c)] = val;
            }
            for c in 0..cw {
                let cc = c as u16;
                let blk = c / 64;
                u[usize::from(r) * cw + c] = if blk < 4 {
                    (120 + u32::from((cc * 5 + r) % 9)) as u8
                } else {
                    (u32::from(cc) * 29 + u32::from(r) * 17) as u8
                };
                v[usize::from(r) * cw + c] = (128 + u32::from((blk as u16 * 7 + r) % 6)) as u8;
            }
        }
    }

    #[test]
    fn all_codecs_round_trip_a_mixed_strip_and_runs_reduce_size() {
        let (w, h) = (1920u16, 16u16);
        let cw = usize::from(w / 2);
        let mut y = vec![0u8; usize::from(w) * usize::from(h)];
        let mut u = vec![0u8; cw * usize::from(h)];
        let mut v = vec![0u8; cw * usize::from(h)];
        let mut dy = vec![0u8; usize::from(w) * usize::from(h)];
        let mut du = vec![0u8; cw * usize::from(h)];
        let mut dv = vec![0u8; cw * usize::from(h)];
        let mut enc = vec![0u8; SHORT_TAIL_PLANAR_MAX_STRIP_BYTES];

        fill_mixed_strip(&mut y, &mut u, &mut v, w, h);
        let src = Strip {
            width: w,
            height: h,
            y: &y,
            u: &u,
            v: &v,
            y_stride: usize::from(w),
            u_stride: cw,
            v_stride: cw,
        };

        let codecs = [
            LosslessCodec::PredictiveBlocks,
            LosslessCodec::SplitBlocks,
            LosslessCodec::Radix10,
            LosslessCodec::Radix10ShortTail,
            LosslessCodec::RowRuns,
        ];
        let mut sizes = [0usize; 5];
        for (i, codec) in codecs.into_iter().enumerate() {
            let len = encode(codec, 0, src, &mut enc).unwrap();
            sizes[i] = len;
            dy.fill(0xAA);
            du.fill(0xAA);
            dv.fill(0xAA);
            decode(
                codec,
                0,
                &enc[..len],
                make_dst(&mut dy, &mut du, &mut dv, w, h),
            )
            .unwrap();
            assert_eq!(y, dy);
            assert_eq!(u, du);
            assert_eq!(v, dv);
        }
        assert!(sizes[4] < sizes[3]);
    }

    #[test]
    fn lossless_decoder_rejects_malformed_streams() {
        let (w, h) = (256u16, 4u16);
        let cw = usize::from(w / 2);
        let mut y = vec![0u8; 256 * 4];
        let u = vec![50u8; 128 * 4];
        let v = vec![60u8; 128 * 4];
        for r in 0..usize::from(h) {
            for c in 0..usize::from(w) {
                y[r * usize::from(w) + c] = (100 + (c + r) % 8) as u8;
            }
        }
        let src = Strip {
            width: w,
            height: h,
            y: &y,
            u: &u,
            v: &v,
            y_stride: usize::from(w),
            u_stride: cw,
            v_stride: cw,
        };
        let mut dy = vec![0u8; 256 * 4];
        let mut du = vec![0u8; 128 * 4];
        let mut dv = vec![0u8; 128 * 4];

        let mut enc = [0u8; 8192];
        let len = encode(LosslessCodec::Radix10, 0, src, &mut enc).unwrap();

        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10ShortTail,
                0,
                &enc[..len],
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10,
                1,
                &enc[..len],
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10,
                0,
                &enc[..len - 1],
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );
        enc[len] = 0;
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10,
                0,
                &enc[..=len],
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );

        let mut bad_run = [0u8; 64];
        bad_run[..5].copy_from_slice(b"T4\x00\x03\x02");
        dy.fill(0xFF);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::RowRuns,
                0,
                &bad_run,
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );
        assert_eq!(0, dy[0]);

        let mut bad_spare = [0u8; 128];
        bad_spare[..12].copy_from_slice(&[b'L', b'3', 0, 6, 9, 0, 0, 0, 0, 0, 0, 0xC0]);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10,
                0,
                &bad_spare,
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );

        let mut bad_nest = [0u8; 128];
        bad_nest[..5].copy_from_slice(&[b'L', b'2', 0, 16, 16]);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::SplitBlocks,
                0,
                &bad_nest,
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );

        let mut bad_lane = [0u8; 128];
        bad_lane[0] = b'L';
        bad_lane[1] = b'3';
        bad_lane[3] = 9;
        bad_lane[4..31].fill(0xFF);
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::Radix10,
                0,
                &bad_lane,
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );

        let mut bad_count = [0u8; 64];
        bad_count[..5].copy_from_slice(b"T4\x00\x03\x01");
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::RowRuns,
                0,
                &bad_count,
                make_dst(&mut dy, &mut du, &mut dv, w, h)
            )
        );
    }

    #[test]
    fn invalid_layout_leaves_output_untouched() {
        let mut y = [0x42u8; 256];
        let mut u = [0u8; 128];
        let mut v = [0u8; 128];
        let mut encoded = [0xA5u8; 1024];
        let before = encoded;

        let mut src = Strip {
            width: 128,
            height: 2,
            y: &y,
            u: &u,
            v: &v,
            y_stride: 127,
            u_stride: 64,
            v_stride: 64,
        };
        assert_eq!(
            Err(Status::Invalid.into()),
            encode(LosslessCodec::SplitBlocks, 0, src, &mut encoded)
        );
        assert_eq!(before, encoded);

        src.y_stride = 128;
        src.height = 0;
        assert_eq!(
            Err(Status::Invalid.into()),
            encode(LosslessCodec::SplitBlocks, 0, src, &mut encoded)
        );
        src.height = 2;
        src.u_stride = usize::MAX;
        assert_eq!(
            Err(Status::Invalid.into()),
            encode(LosslessCodec::SplitBlocks, 0, src, &mut encoded)
        );
        src.u_stride = 64;
        assert_eq!(
            Err(Status::Invalid.into()),
            encode(LosslessCodec::SplitBlocks, 9, src, &mut encoded)
        );

        let empty_stream = *b"L2\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        assert_eq!(
            Err(Status::Invalid.into()),
            decode(
                LosslessCodec::SplitBlocks,
                0,
                &empty_stream,
                StripMut {
                    width: 128,
                    height: 2,
                    y: &mut y,
                    u: &mut u,
                    v: &mut v,
                    y_stride: 127,
                    u_stride: 64,
                    v_stride: 64,
                }
            )
        );
        assert_eq!([0x42u8; 256], y);
    }

    #[test]
    fn encode_capacity_is_transactional() {
        let y = [40u8; 128];
        let u = [50u8; 64];
        let v = [60u8; 64];
        let src = Strip {
            width: 128,
            height: 1,
            y: &y,
            u: &u,
            v: &v,
            y_stride: 128,
            u_stride: 64,
            v_stride: 64,
        };
        let mut encoded = [0xA5u8; 32];
        let before = encoded;

        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            encode(LosslessCodec::SplitBlocks, 0, src, &mut encoded[0..10])
        );
        assert_eq!(before, encoded);

        let len = encode(LosslessCodec::SplitBlocks, 0, src, &mut encoded[0..11]).unwrap();
        assert_eq!(11, len);
    }

    #[test]
    fn lossless_scratch_allocation_failure_is_clean() {
        let (w, h) = (512u16, 4u16);
        let cw = usize::from(w / 2);
        let mut y = [0u8; 512 * 4];
        for (i, b) in y.iter_mut().enumerate() {
            *b = i.wrapping_mul(7).wrapping_add((i / 512).wrapping_mul(3)) as u8;
        }
        let u = [60u8; 256 * 4];
        let v = [70u8; 256 * 4];
        let src = Strip {
            width: w,
            height: h,
            y: &y,
            u: &u,
            v: &v,
            y_stride: usize::from(w),
            u_stride: cw,
            v_stride: cw,
        };
        let mut enc = [0u8; 4096];
        let len = encode(LosslessCodec::RowRuns, 0, src, &mut enc).unwrap();

        for fail_index in 0..4 {
            scratch_hook::set(Some(fail_index));
            assert_eq!(
                Err(Status::OutOfMemory.into()),
                encode(LosslessCodec::RowRuns, 0, src, &mut enc)
            );
        }
        scratch_hook::set(None);

        let mut dy = [0u8; 512 * 4];
        let mut du = [0u8; 256 * 4];
        let mut dv = [0u8; 256 * 4];
        for fail_index in 0..2 {
            scratch_hook::set(Some(fail_index));
            assert_eq!(
                Err(Status::Invalid.into()),
                decode(
                    LosslessCodec::RowRuns,
                    0,
                    &enc[..len],
                    make_dst(&mut dy, &mut du, &mut dv, w, h)
                )
            );
        }
        scratch_hook::set(None);
    }
    /// Seeded property test: random strips across all codecs must round-trip
    /// exactly, and arbitrary bytes fed to `decode` must return `Ok` or a
    /// clean `Err` without touching memory outside the output planes.
    #[test]
    fn seeded_round_trip_and_garbage_decode() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let codecs = [
            LosslessCodec::PredictiveBlocks,
            LosslessCodec::SplitBlocks,
            LosslessCodec::Radix10,
            LosslessCodec::Radix10ShortTail,
            LosslessCodec::RowRuns,
        ];
        let mut out = vec![0u8; 1 << 20];
        // The interpreter runs a bounded sample of every codec; native tests run all 2,000 cases.
        let cases = if cfg!(miri) { 40 } else { 2000 };
        for case in 0..cases {
            let codec = codecs[case % codecs.len()];
            let width: u16 = 128 * (1 + u16::from(rng.next_u8() % 4));
            let height: u16 = 1 + u16::from(rng.next_u8() % 16);
            let (w, h) = (usize::from(width), usize::from(height));
            let mut y = vec![0u8; w * h];
            let mut u = vec![0u8; w / 2 * h];
            let mut v = vec![0u8; w / 2 * h];
            for plane in [&mut y, &mut u, &mut v] {
                for sample in plane.iter_mut() {
                    *sample = rng.next_u8();
                }
            }
            let strip_id = rng.next_u8() % STRIPS_1080P;
            let src = Strip {
                width,
                height,
                y: &y,
                u: &u,
                v: &v,
                y_stride: w,
                u_stride: w / 2,
                v_stride: w / 2,
            };
            let n = encode(codec, strip_id, src, &mut out).expect("encode random strip");

            let (mut dy, mut du, mut dv) =
                (vec![0u8; w * h], vec![0u8; w / 2 * h], vec![0u8; w / 2 * h]);
            let dst = make_dst(&mut dy, &mut du, &mut dv, width, height);
            decode(codec, strip_id, &out[..n], dst).expect("decode own encoding");
            assert_eq!(
                (y, u, v),
                (dy, du, dv),
                "case {case} {codec:?} {width}x{height}"
            );

            // Garbage with a valid magic and strip id must fail cleanly.
            let mut garbage = out[..n].to_vec();
            for byte in garbage.iter_mut().skip(3) {
                *byte ^= rng.next_u8();
            }
            let (mut gy, mut gu, mut gv) =
                (vec![0u8; w * h], vec![0u8; w / 2 * h], vec![0u8; w / 2 * h]);
            let gdst = make_dst(&mut gy, &mut gu, &mut gv, width, height);
            let _ = decode(codec, strip_id, &garbage, gdst);
        }
    }
}
