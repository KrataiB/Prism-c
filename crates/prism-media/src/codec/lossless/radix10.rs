//! Radix-10 decimal lane packing and unpacking for L3/T3/T4 (specification 6.6).

const POW10: [u32; 8] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000];

/// Packs `samples.len()` digits (each `sample - base`, all below 10) into
/// radix-10 lanes: lane `i` is `sum((sample[i + k*m] - base) * 10^k)` with
/// `m = len / 8`. Writes the low byte of every lane, then the second, then the
/// third, then the 3-bit trailer (one byte for two lanes, three for eight).
pub(super) fn pack_radix10_digits(samples: &[u8], base: u8, out: &mut [u8]) {
    let m = samples.len() / 8;
    let mut lanes = [0u32; 8];
    for (i, lane) in lanes.iter_mut().enumerate().take(m) {
        let mut val = 0u32;
        for (k, &p10) in POW10.iter().enumerate() {
            val += u32::from(samples[i + k * m].wrapping_sub(base)) * p10;
        }
        *lane = val;
    }
    let mut pos = 0;
    for b in 0..3 {
        for lane in &lanes[..m] {
            out[pos] = (lane >> (b * 8)) as u8;
            pos += 1;
        }
    }
    let mut trailer = 0u32;
    for (i, lane) in lanes[..m].iter().enumerate() {
        trailer |= ((lane >> 24) & 0x07) << (i * 3);
    }
    let trailer_bytes = if m == 8 { 3 } else { 1 };
    for b in 0..trailer_bytes {
        out[pos] = (trailer >> (b * 8)) as u8;
        pos += 1;
    }
}

/// Inverse of [`pack_radix10_digits`]. Rejects nonzero spare trailer bits
/// (two lanes) and lane values of 100,000,000 or more.
pub(super) fn unpack_radix10_digits(input: &[u8], base: u8, samples: &mut [u8]) -> bool {
    let m = samples.len() / 8;
    let trailer_bytes = if m == 8 { 3 } else { 1 };
    if input.len() < 3 * m + trailer_bytes {
        return false;
    }
    let mut lanes = [0u32; 8];
    let mut pos = 0;
    for b in 0..3 {
        for lane in &mut lanes[..m] {
            *lane |= u32::from(input[pos]) << (b * 8);
            pos += 1;
        }
    }
    let mut trailer = 0u32;
    for b in 0..trailer_bytes {
        trailer |= u32::from(input[pos]) << (b * 8);
        pos += 1;
    }
    if m == 2 && (trailer & 0xC0) != 0 {
        return false;
    }
    for (i, lane) in lanes[..m].iter().enumerate() {
        let lane = lane | (((trailer >> (i * 3)) & 0x07) << 24);
        if lane >= 100_000_000 {
            return false;
        }
        let mut val = lane;
        for k in 0..8 {
            let digit = (val % 10) as u8;
            val /= 10;
            samples[i + k * m] = base.wrapping_add(digit);
        }
    }
    true
}
