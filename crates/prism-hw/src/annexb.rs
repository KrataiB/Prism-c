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
