//! Conversion between `VideoToolbox` length-prefixed HVCC/AVCC NALUs and
//! self-describing Annex B byte streams (used on Prism transport and for
//! zero-re-encode `.mp4`/`.mkv`/`.mov` remuxing).

/// 4-byte Annex B start code (`0x00 0x00 0x00 0x01`).
pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Converts length-prefixed AVCC/HVCC NAL units (plus parameter sets on keyframes)
/// into an Annex B byte stream.
#[must_use]
pub fn length_prefixed_to_annexb(
    param_sets: &[Vec<u8>],
    avcc_data: &[u8],
    nal_len_size: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(avcc_data.len() + param_sets.len() * 64 + 64);
    for ps in param_sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(ps);
    }
    if nal_len_size == 0 || nal_len_size > 4 {
        return out;
    }
    let mut pos = 0usize;
    while pos + nal_len_size <= avcc_data.len() {
        let mut nal_len = 0usize;
        for &b in &avcc_data[pos..pos + nal_len_size] {
            nal_len = (nal_len << 8) | usize::from(b);
        }
        pos += nal_len_size;
        if nal_len == 0 || pos + nal_len > avcc_data.len() {
            break;
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&avcc_data[pos..pos + nal_len]);
        pos += nal_len;
    }
    out
}

/// Splits an Annex B byte stream into individual NAL units (without start codes).
#[must_use]
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut i = 0usize;
    let mut start: Option<usize> = None;

    while i + 3 <= data.len() {
        let sc_len = if i + 4 <= data.len() && data[i..i + 4] == START_CODE {
            4
        } else if data[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(s) = start
                && i > s
            {
                units.push(&data[s..i]);
            }
            i += sc_len;
            start = Some(i);
            continue;
        }
        i += 1;
    }
    if let Some(s) = start
        && s < data.len()
    {
        units.push(&data[s..]);
    }
    units
}

fn is_refresh_nal(header: u8, is_hevc: bool) -> bool {
    if is_hevc {
        matches!((header >> 1) & 0x3F, 16..=21)
    } else {
        header & 0x1F == 5
    }
}

/// Returns whether the bitstream contains an independently decodable picture.
#[must_use]
pub fn contains_refresh(data: &[u8], is_hevc: bool) -> bool {
    split_annexb(data).into_iter().any(|nal| {
        nal.first()
            .is_some_and(|header| is_refresh_nal(*header, is_hevc))
    })
}

/// Converts Annex B NAL units into 4-byte big-endian length-prefixed HVCC/AVCC
/// slice data, extracting HEVC VPS/SPS/PPS (types 32/33/34) or H.264 SPS/PPS
/// (types 7/8).
#[must_use]
pub fn annexb_to_length_prefixed(data: &[u8], is_hevc: bool) -> (Vec<Vec<u8>>, Vec<u8>, bool) {
    let mut param_sets = Vec::new();
    let mut slices = Vec::with_capacity(data.len());
    let mut is_idr = false;
    for nal in split_annexb(data) {
        if nal.is_empty() {
            continue;
        }
        if is_hevc {
            let nal_type = (nal[0] >> 1) & 0x3F;
            if matches!(nal_type, 32..=34) {
                param_sets.push(nal.to_vec());
                continue;
            }
        } else {
            let nal_type = nal[0] & 0x1F;
            if matches!(nal_type, 7 | 8) {
                param_sets.push(nal.to_vec());
                continue;
            }
        }
        is_idr |= is_refresh_nal(nal[0], is_hevc);
        if let Ok(len) = u32::try_from(nal.len()) {
            slices.extend_from_slice(&len.to_be_bytes());
            slices.extend_from_slice(nal);
        }
    }
    (param_sets, slices, is_idr)
}

/// Normalize one complete AVCC/HVCC sample, rejecting partial output.
///
/// # Errors
/// Rejects absent, empty or truncated NAL units and invalid length widths.
pub fn try_to_annexb(
    sets: &[Vec<u8>],
    mut sample: &[u8],
    width: usize,
) -> Result<Vec<u8>, crate::VtError> {
    if !(1..=4).contains(&width) || sample.is_empty() || sets.iter().any(Vec::is_empty) {
        return Err(INVALID);
    }
    let mut out = Vec::with_capacity(sample.len());
    for set in sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(set);
    }
    while !sample.is_empty() {
        let (prefix, rest) = sample.split_at_checked(width).ok_or(INVALID)?;
        let len = prefix.iter().fold(0usize, |n, &b| n << 8 | usize::from(b));
        let (nal, tail) = rest
            .split_at_checked(len)
            .filter(|(nal, _)| !nal.is_empty())
            .ok_or(INVALID)?;
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(nal);
        sample = tail;
    }
    Ok(out)
}

const INVALID: crate::VtError =
    crate::VtError::InvalidConfig("malformed or unsupported live access unit");

fn unsigned_code(bits: &mut impl Iterator<Item = u8>) -> Option<u32> {
    let mut zeros = 0;
    while bits.next()? == 0 {
        zeros += 1;
        if zeros > 31 {
            return None;
        }
    }
    let mut value = 1u32;
    for _ in 0..zeros {
        value = value << 1 | u32::from(bits.next()?);
    }
    Some(value - 1)
}

/// Check Annex B framing, inline refresh headers and picture boundaries.
/// Returns true for an IDR. AVC B slices and HEVC open-GOP refresh pictures
/// are rejected. HEVC slice types, profiles and dimensions need a decoder.
///
/// # Errors
/// Rejects invalid framing, missing parameter sets and mixed pictures.
pub fn inspect_live(mut data: &[u8], hevc: bool) -> Result<bool, crate::VtError> {
    let mut sets = u8::from(!hevc);
    let mut picture = None;
    loop {
        let bytes = data
            .strip_prefix(&START_CODE)
            .or_else(|| data.strip_prefix(&[0, 0, 1]))
            .ok_or(INVALID)?;
        let end = bytes
            .windows(3)
            .position(|p| p == [0, 0, 1])
            .map_or(bytes.len(), |i| {
                if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i }
            });
        let (nal, next) = bytes.split_at(end);
        if nal.len() < 2 + usize::from(hevc) || nal[0] & 128 != 0 {
            return Err(INVALID);
        }
        let slice = if hevc {
            if nal[1].trailing_zeros() >= 3 {
                return Err(INVALID);
            }
            match (nal[0] >> 1) & 63 {
                kind @ 32..=34 => {
                    sets |= 1 << (kind - 32);
                    None
                }
                kind @ (0..=1 | 19..=20) => Some((kind >= 19, nal[2] & 128 != 0)),
                35..=40 => None,
                _ => return Err(INVALID),
            }
        } else {
            match nal[0] & 31 {
                kind @ 7..=8 => {
                    sets |= 1 << (kind - 6);
                    None
                }
                kind @ (1 | 5) => {
                    let mut zeros = 0;
                    let mut bits = nal[1..]
                        .iter()
                        .copied()
                        .filter(|&b| {
                            let skip = zeros >= 2 && b == 3;
                            zeros = if b == 0 { zeros + 1 } else { 0 };
                            !skip
                        })
                        .flat_map(|b| (0..8).rev().map(move |n| (b >> n) & 1));
                    let first = unsigned_code(&mut bits).ok_or(INVALID)? == 0;
                    let ty = unsigned_code(&mut bits).ok_or(INVALID)?;
                    if !matches!(ty, 0 | 2 | 5 | 7) || (kind == 5 && ty % 5 != 2) {
                        return Err(INVALID);
                    }
                    Some((kind == 5, first))
                }
                6 | 9..=12 => None,
                _ => return Err(INVALID),
            }
        };
        if let Some((idr, first)) = slice {
            if first != picture.is_none()
                || picture.is_some_and(|prior| prior != idr)
                || (idr && sets != 7)
            {
                return Err(INVALID);
            }
            picture = Some(idr);
        }
        if next.is_empty() {
            return picture.ok_or(INVALID);
        }
        data = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_round_trip_hevc_params_and_idr() {
        let vps = vec![0x40, 0x01, 0x0C]; // type 32
        let sps = vec![0x42, 0x01, 0x01]; // type 33
        let pps = vec![0x44, 0x01, 0xC0]; // type 34
        let idr = vec![0x26, 0x01, 0xAA, 0xBB]; // type 19 (IDR_W_RADL)

        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&idr);

        let annexb = length_prefixed_to_annexb(&[vps.clone(), sps.clone(), pps.clone()], &avcc, 4);
        let (got_ps, got_avcc, is_idr) = annexb_to_length_prefixed(&annexb, true);
        assert!(is_idr);
        assert_eq!(got_ps, vec![vps, sps, pps]);
        assert_eq!(got_avcc, avcc);
    }

    #[test]
    fn annexb_round_trip_h264_non_idr() {
        let sps = vec![0x67, 0x64, 0x00]; // type 7
        let pps = vec![0x68, 0xEE, 0x3C]; // type 8
        let p_slice = vec![0x41, 0x9A, 0x22]; // type 1

        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(p_slice.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&p_slice);

        let annexb = length_prefixed_to_annexb(&[sps.clone(), pps.clone()], &avcc, 4);
        let (got_ps, got_avcc, is_idr) = annexb_to_length_prefixed(&annexb, false);
        assert!(!is_idr);
        assert_eq!(got_ps, vec![sps, pps]);
        assert_eq!(got_avcc, avcc);
    }
}
