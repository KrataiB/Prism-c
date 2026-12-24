//! Decoding for the native lossless strip codecs (specification 6.6).

use super::radix10::unpack_radix10_digits;
use super::{
    BLOCK_SAMPLES, GROUP_SAMPLES, LosslessCodec, MAX_RADIX10_RUN, PlaneSpec, RADIX10_RUN_TAG,
    RADIX10_SPLIT_TAG, SPLIT_BLOCKS_TAG, Scratch,
};

fn decode_simple_block(
    codec: LosslessCodec,
    tag: u8,
    input: &[u8],
    io_pos: &mut usize,
    pred: &[u8],
    dst: &mut [u8],
) -> bool {
    let n = dst.len();
    let q = n / 4;
    let h = n / 2;
    let allow_base = codec != LosslessCodec::PredictiveBlocks;
    let allow_radix = matches!(
        codec,
        LosslessCodec::Radix10 | LosslessCodec::Radix10ShortTail | LosslessCodec::RowRuns
    );
    debug_assert!(*io_pos <= input.len());

    match tag {
        0 => dst.copy_from_slice(pred),
        1 => {
            if input.len() - *io_pos < 1 {
                return false;
            }
            dst.fill(input[*io_pos]);
            *io_pos += 1;
        }
        2 => {
            if input.len() - *io_pos < q {
                return false;
            }
            for i in 0..q {
                let byte = input[*io_pos];
                *io_pos += 1;
                dst[i] = pred[i].wrapping_add((byte & 3).wrapping_sub(2));
                dst[i + q] = pred[i + q].wrapping_add(((byte >> 2) & 3).wrapping_sub(2));
                dst[i + 2 * q] = pred[i + 2 * q].wrapping_add(((byte >> 4) & 3).wrapping_sub(2));
                dst[i + 3 * q] = pred[i + 3 * q].wrapping_add(((byte >> 6) & 3).wrapping_sub(2));
            }
        }
        4 => {
            if input.len() - *io_pos < h {
                return false;
            }
            for i in 0..h {
                let byte = input[*io_pos];
                *io_pos += 1;
                dst[i] = pred[i].wrapping_add((byte & 0x0F).wrapping_sub(8));
                dst[i + h] = pred[i + h].wrapping_add(((byte >> 4) & 0x0F).wrapping_sub(8));
            }
        }
        5 if allow_base => {
            if input.len() - *io_pos < 1 + h {
                return false;
            }
            let base = input[*io_pos];
            *io_pos += 1;
            for i in 0..h {
                let byte = input[*io_pos];
                *io_pos += 1;
                dst[i] = base.wrapping_add(byte & 0x0F);
                dst[i + h] = base.wrapping_add((byte >> 4) & 0x0F);
            }
        }
        8 => {
            if input.len() - *io_pos < n {
                return false;
            }
            dst.copy_from_slice(&input[*io_pos..][..n]);
            *io_pos += n;
        }
        _ if tag >= 9 && allow_radix => {
            let payload = if n == BLOCK_SAMPLES { 27 } else { 7 };
            if input.len() - *io_pos < payload {
                return false;
            }
            let ok = unpack_radix10_digits(&input[*io_pos..], tag - 9, dst);
            *io_pos += payload;
            return ok;
        }
        _ => return false,
    }
    true
}

/// Decodes one plane row by row. Returns false on malformed input or scratch
/// allocation failure. The caller discards partial output on failure.
pub(super) fn decode_plane<const REUSE: bool>(
    codec: LosslessCodec,
    input: &[u8],
    io_pos: &mut usize,
    plane: &mut [u8],
    spec: PlaneSpec,
    scratch: &mut Scratch,
) -> bool {
    let PlaneSpec {
        stride,
        width,
        height,
    } = spec;
    let blocks_per_row = usize::from(width) / BLOCK_SAMPLES;
    let zero_row = [0u8; BLOCK_SAMPLES];
    let supports_radix10_runs = codec == LosslessCodec::RowRuns;
    let supports_split_blocks = codec == LosslessCodec::SplitBlocks;
    let supports_radix10 = matches!(
        codec,
        LosslessCodec::Radix10 | LosslessCodec::Radix10ShortTail | LosslessCodec::RowRuns
    );
    let max_k = u8::try_from(blocks_per_row.min(usize::from(MAX_RADIX10_RUN))).unwrap();

    if supports_radix10_runs && scratch.prepare_decode(blocks_per_row).is_err() {
        return false;
    }

    let mut history = super::repeat::Rows::default();
    let tags = if supports_radix10_runs {
        blocks_per_row
    } else {
        0
    };
    for r in 0..height {
        let row_start = usize::from(r) * stride;
        // Replay only a complete, already validated sequence. Trailing
        // bytes, short input and changed predictors take the normal path.
        if REUSE
            && let Some((index, range)) = history.find(
                usize::from(r),
                *io_pos,
                &mut scratch.prev_tags[..tags],
                plane,
                spec,
                |_, bytes| input[*io_pos..].starts_with(&input[bytes]),
            )
        {
            let start = index * stride;
            plane.copy_within(start..start + usize::from(width), row_start);
            *io_pos += range.len();
            continue;
        }
        let (head, row) = plane.split_at_mut(row_start);
        let pred_row: Option<&[u8]> = if r > 0 {
            Some(&head[(usize::from(r) - 1) * stride..])
        } else {
            None
        };
        let mut c = 0usize;

        while c < blocks_per_row {
            if *io_pos >= input.len() {
                return false;
            }
            let tag = input[*io_pos];
            *io_pos += 1;

            if supports_radix10_runs && tag == RADIX10_RUN_TAG {
                if *io_pos >= input.len() {
                    return false;
                }
                let count = input[*io_pos];
                *io_pos += 1;
                if count < 2 || count > max_k || c + usize::from(count) > blocks_per_row {
                    return false;
                }
                if input.len() - *io_pos < 27 * usize::from(count) {
                    return false;
                }
                for k in 0..count {
                    let ptag = scratch.prev_tags[c + usize::from(k)];
                    if ptag < 9 {
                        return false;
                    }
                    let base = ptag - 9;
                    if !unpack_radix10_digits(
                        &input[*io_pos..],
                        base,
                        &mut row[(c + usize::from(k)) * BLOCK_SAMPLES..][..BLOCK_SAMPLES],
                    ) {
                        return false;
                    }
                    *io_pos += 27;
                    scratch.cur_tags[c + usize::from(k)] = ptag;
                }
                c += usize::from(count);
                continue;
            }

            let pred = pred_row.map_or(&zero_row[..], |pr| {
                &pr[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES]
            });
            let dst = &mut row[c * BLOCK_SAMPLES..][..BLOCK_SAMPLES];

            if (supports_split_blocks && tag == SPLIT_BLOCKS_TAG)
                || (supports_radix10 && tag == RADIX10_SPLIT_TAG)
            {
                for g in 0..4 {
                    if *io_pos >= input.len() {
                        return false;
                    }
                    let group_tag = input[*io_pos];
                    *io_pos += 1;
                    if (supports_split_blocks && group_tag == SPLIT_BLOCKS_TAG)
                        || (supports_radix10 && group_tag == RADIX10_SPLIT_TAG)
                    {
                        return false;
                    }
                    if !decode_simple_block(
                        codec,
                        group_tag,
                        input,
                        io_pos,
                        &pred[g * GROUP_SAMPLES..][..GROUP_SAMPLES],
                        &mut dst[g * GROUP_SAMPLES..][..GROUP_SAMPLES],
                    ) {
                        return false;
                    }
                }
                if supports_radix10_runs {
                    scratch.cur_tags[c] = 0;
                }
                c += 1;
                continue;
            }

            if !decode_simple_block(codec, tag, input, io_pos, pred, dst) {
                return false;
            }
            if supports_radix10_runs {
                scratch.cur_tags[c] = if tag >= 9 { tag } else { 0 };
            }
            c += 1;
        }
        if supports_radix10_runs {
            scratch.prev_tags[..blocks_per_row]
                .copy_from_slice(&scratch.cur_tags[..blocks_per_row]);
        }
    }
    true
}
