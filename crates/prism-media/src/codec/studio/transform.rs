//! Separable 5/3 lifting. All dimensions are even at every split.
//! Horizontal bands are packed from lowest to highest frequency.

use super::WIDTH;

pub(super) fn split(line: &mut [i32], scratch: &mut [i32]) {
    let n = line.len() / 2;
    let (low, high) = scratch[..line.len()].split_at_mut(n);
    let pairs = line.as_chunks::<2>().0;
    for (out, pair) in high.iter_mut().zip(pairs.windows(2)) {
        *out = pair[0][1] - ((pair[0][0] + pair[1][0]) >> 1);
    }
    high[n - 1] = line[2 * n - 1] - line[2 * n - 2];
    low[0] = line[0] + ((high[0] + 1) >> 1);
    for ((out, pair), taps) in low[1..].iter_mut().zip(&pairs[1..]).zip(high.windows(2)) {
        *out = pair[0] + ((taps[0] + taps[1] + 2) >> 2);
    }
    line.copy_from_slice(&scratch[..line.len()]);
}

// Four fractional input bits keep the integer transform small. The encoder
// can round coefficients before quantization. The decoder reconstructs the
// specified 20-bit working precision before inverse lifting.
pub(super) fn forward(
    plane: &[u8],
    row: usize,
    previous: &mut [i32],
    out: &mut [i32],
    scratch: &mut [i32; WIDTH],
) {
    let w = previous.len();
    let (low, high) = out.split_at_mut(w);
    let [a, b, c] =
        [row, row + 1, (row + 2).min(plane.len() / w - 2)].map(|r| &plane[r * w..][..w]);
    for (((value, &left), &odd), &right) in high.iter_mut().zip(a).zip(b).zip(c) {
        *value = (i32::from(odd) << 4) - ((i32::from(left) + i32::from(right)) << 3);
    }
    if row == 0 {
        previous.copy_from_slice(high);
    }
    for (((value, &even), &before), &after) in low.iter_mut().zip(a).zip(&*previous).zip(&*high) {
        *value = ((i32::from(even) - 128) << 4) + ((before + after + 2) >> 2);
    }
    previous.copy_from_slice(high);
    split(high, scratch);
    for i in 0..5 {
        split(&mut low[..w >> i], scratch);
    }
}
