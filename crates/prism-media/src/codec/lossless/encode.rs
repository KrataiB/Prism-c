//! Encoding for the native lossless strip codecs (specification 6.6).

use prism_core::{Result, Status};

use super::radix10::pack_radix10_digits;
use super::{
    BLK_SLOT, BLOCK_SAMPLES, GROUP_SAMPLES, LosslessCodec, MAX_BLOCK_BYTES, MAX_RADIX10_RUN,
    MAX_SPLIT_BYTES, PlaneSpec, RADIX10_RUN_TAG, RADIX10_SPLIT_TAG, SPLIT_BLOCKS_TAG, Scratch,
};

struct BlockStats {
    all_eq_pred: bool,
    all_const: bool,
    fits_2bit: bool,
    fits_4bit: bool,
    min_val: u8,
    max_val: u8,
}

const fn diff8(s: u8, p: u8) -> i8 {
    s.wrapping_sub(p).cast_signed()
}

fn analyze_block(s: &[u8], p: &[u8]) -> BlockStats {
    let first = s[0];
    let mut st = BlockStats {
        all_eq_pred: true,
        all_const: true,
        fits_2bit: true,
        fits_4bit: true,
        min_val: first,
        max_val: first,
    };
    for (&sv, &pv) in s.iter().zip(p) {
        if sv != pv {
            st.all_eq_pred = false;
        }
        if sv != first {
            st.all_const = false;
        }
        st.min_val = st.min_val.min(sv);
        st.max_val = st.max_val.max(sv);
        let diff = diff8(sv, pv);
        if !(-2..=1).contains(&diff) {
            st.fits_2bit = false;
        }
        if !(-8..=7).contains(&diff) {
            st.fits_4bit = false;
        }
    }
    st
}

fn encode_simple_block(codec: LosslessCodec, s: &[u8], p: &[u8], out: &mut [u8]) -> (usize, u8) {
    let st = analyze_block(s, p);
    let n = s.len();
    let q = n / 4;
    let h = n / 2;
    let allow_base = codec != LosslessCodec::PredictiveBlocks;
    let allow_radix = matches!(
        codec,
        LosslessCodec::Radix10 | LosslessCodec::Radix10ShortTail | LosslessCodec::RowRuns
    );

    if st.all_eq_pred {
        out[0] = 0;
        return (1, 0);
    }
    if st.all_const {
        out[0] = 1;
        out[1] = s[0];
        return (2, 1);
    }
    if st.fits_2bit {
        out[0] = 2;
        for i in 0..q {
            let d = |j: usize| (i16::from(diff8(s[j], p[j])) + 2) as u8;
            let (d0, d1, d2, d3) = (d(i), d(i + q), d(i + 2 * q), d(i + 3 * q));
            out[1 + i] = (d0 & 3) | ((d1 & 3) << 2) | ((d2 & 3) << 4) | ((d3 & 3) << 6);
        }
        return (1 + q, 2);
    }
    let range = st.max_val - st.min_val;
    if allow_radix && range <= 9 {
        let base = st.min_val.min(246);
        let tag = base + 9;
        out[0] = tag;
        pack_radix10_digits(s, base, &mut out[1..]);
        return (if n == BLOCK_SAMPLES { 28 } else { 8 }, tag);
    }
    if st.fits_4bit {
        out[0] = 4;
        for i in 0..h {
            let lo = (i16::from(diff8(s[i], p[i])) + 8) as u8;
            let hi = (i16::from(diff8(s[i + h], p[i + h])) + 8) as u8;
            out[1 + i] = (lo & 0x0F) | ((hi & 0x0F) << 4);
        }
        return (1 + h, 4);
    }
    if allow_base && range <= 15 {
        out[0] = 5;
        out[1] = st.min_val;
        for i in 0..h {
            let lo = s[i] - st.min_val;
            let hi = s[i + h] - st.min_val;
            out[2 + i] = (lo & 0x0F) | ((hi & 0x0F) << 4);
        }
        return (2 + h, 5);
    }
    out[0] = 8;
    out[1..=n].copy_from_slice(s);
    (1 + n, 8)
}

fn encode_top_block(codec: LosslessCodec, s: &[u8], p: &[u8], out: &mut [u8]) -> (usize, u8) {
    let (cost, tag) = encode_simple_block(codec, s, p, out);
    if tag == 8 && codec != LosslessCodec::PredictiveBlocks {
        let mut split_buf = [0u8; MAX_SPLIT_BYTES];
        split_buf[0] = if codec == LosslessCodec::SplitBlocks {
            SPLIT_BLOCKS_TAG
        } else {
            RADIX10_SPLIT_TAG
        };
        let mut pos = 1;
        for g in 0..4 {
            let (len, _) = encode_simple_block(
                codec,
                &s[g * GROUP_SAMPLES..][..GROUP_SAMPLES],
                &p[g * GROUP_SAMPLES..][..GROUP_SAMPLES],
                &mut split_buf[pos..],
            );
            pos += len;
        }
        if pos < 1 + BLOCK_SAMPLES {
            out[..pos].copy_from_slice(&split_buf[..pos]);
            return (pos, split_buf[0]);
        }
    }
    (cost, tag)
}

fn advance_checked(io_pos: &mut usize, add: usize, out_cap: usize) -> Result<()> {
    let next = io_pos.checked_add(add).ok_or(Status::BufferTooSmall)?;
    if next > out_cap {
        return Err(Status::BufferTooSmall.into());
    }
    *io_pos = next;
    Ok(())
}

/// Encodes one plane row by row, predicting from the previous row (zero on
/// the first). With `out == None` it only measures, advancing `io_pos`.
pub(super) fn encode_plane<const REUSE: bool>(
    codec: LosslessCodec,
    plane: &[u8],
    spec: PlaneSpec,
    mut out: Option<&mut [u8]>,
    io_pos: &mut usize,
    scratch: &mut Scratch,
) -> Result<()> {
    let PlaneSpec {
        stride,
        width,
        height,
    } = spec;
    let out_cap = out.as_ref().map_or(usize::MAX, |o| o.len());
    let blocks_per_row = usize::from(width) / BLOCK_SAMPLES;
    let zero_row = [0u8; BLOCK_SAMPLES];
    let supports_radix10_runs = codec == LosslessCodec::RowRuns;
    let max_run = blocks_per_row.min(usize::from(MAX_RADIX10_RUN));

    if supports_radix10_runs {
        scratch
            .prepare_encode(blocks_per_row)
            .map_err(|()| Status::OutOfMemory)?;
    }

    let mut history = super::repeat::Rows::default();
    let tags = if supports_radix10_runs {
        blocks_per_row
    } else {
        0
    };
    let samples = |r: usize| &plane[r * stride..][..usize::from(width)];
    for r in 0..height {
        let row = samples(usize::from(r));
        if REUSE
            && let Some((_, range)) = history.find(
                usize::from(r),
                *io_pos,
                &mut scratch.prev_tags[..tags],
                plane,
                spec,
                |i, _| samples(i) == row,
            )
        {
            let start = *io_pos;
            advance_checked(io_pos, range.len(), out_cap)?;
            if let Some(o) = out.as_deref_mut() {
                o.copy_within(range, start);
            }
            continue;
        }
        let pred_row: Option<&[u8]> = if r > 0 {
            Some(&plane[usize::from(r - 1) * stride..])
        } else {
            None
        };

        if !supports_radix10_runs {
            for c in 0..blocks_per_row {
                let mut tmp = [0u8; MAX_BLOCK_BYTES];
                let s = &row[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES];
                let p = pred_row.map_or(&zero_row[..], |pr| {
                    &pr[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES]
                });
                let (len, _) = encode_top_block(codec, s, p, &mut tmp);
                let start = *io_pos;
                advance_checked(io_pos, len, out_cap)?;
                if let Some(o) = out.as_deref_mut() {
                    o[start..][..len].copy_from_slice(&tmp[..len]);
                }
            }
            continue;
        }

        for c in 0..blocks_per_row {
            let s = &row[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES];
            let p = pred_row.map_or(&zero_row[..], |pr| {
                &pr[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES]
            });
            let (len, tag) = encode_top_block(
                codec,
                s,
                p,
                &mut scratch.blk_bufs[c * BLK_SLOT..][..MAX_BLOCK_BYTES],
            );
            scratch.lens[c] = len;
            scratch.cur_tags[c] = tag;
        }
        let mut c = 0;
        while c < blocks_per_row {
            let mut run = 0usize;
            while c + run < blocks_per_row && run < max_run {
                let ct = scratch.cur_tags[c + run];
                let pt = scratch.prev_tags[c + run];
                if ct >= 9 && ct == pt {
                    run += 1;
                } else {
                    break;
                }
            }
            if run >= 2 {
                let header_start = *io_pos;
                advance_checked(io_pos, 2 + 27 * run, out_cap)?;
                if let Some(o) = out.as_deref_mut() {
                    o[header_start] = RADIX10_RUN_TAG;
                    o[header_start + 1] = run as u8;
                    let mut p = header_start + 2;
                    for k in 0..run {
                        let payload = &scratch.blk_bufs[(c + k) * BLK_SLOT..][1..28];
                        o[p..][..27].copy_from_slice(payload);
                        p += 27;
                    }
                }
                c += run;
            } else {
                let len = scratch.lens[c];
                let start = *io_pos;
                advance_checked(io_pos, len, out_cap)?;
                if let Some(o) = out.as_deref_mut() {
                    let blk = &scratch.blk_bufs[c * BLK_SLOT..];
                    o[start..][..len].copy_from_slice(&blk[..len]);
                }
                c += 1;
            }
        }
        scratch.prev_tags[..blocks_per_row].copy_from_slice(&scratch.cur_tags[..blocks_per_row]);
    }
    Ok(())
}
