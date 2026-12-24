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
    first_level(plane, row, previous, out, scratch);
    for i in 1..5 {
        split(&mut out[..previous.len() >> i], scratch);
    }
}

fn first_level(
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
    split(low, scratch);
}

pub(super) fn join(line: &mut [i32], scratch: &mut [i32]) {
    let n = line.len() / 2;
    let (low, high) = line.split_at(n);
    let pairs = scratch[..line.len()].as_chunks_mut::<2>().0;
    pairs[0][0] = low[0] - ((high[0] + 1) >> 1);
    for ((pair, &value), taps) in pairs[1..].iter_mut().zip(&low[1..]).zip(high.windows(2)) {
        pair[0] = value - ((taps[0] + taps[1] + 2) >> 2);
    }
    for i in 0..n - 1 {
        pairs[i][1] = high[i] + ((pairs[i][0] + pairs[i + 1][0]) >> 1);
    }
    pairs[n - 1][1] = high[n - 1] + pairs[n - 1][0];
    line.copy_from_slice(&scratch[..line.len()]);
}

fn sample(x: i32) -> u8 {
    (((x + 2048) >> 12) + 128).clamp(0, 255) as u8
}

// Resolve the preceding odd row once both neighbouring even samples
// are known. Keep just the previous low/high pair for each component.
pub(super) fn inverse(
    plane: &mut [u8],
    row: usize,
    previous: &mut [i32],
    input: &mut [i32],
    scratch: &mut [i32; WIDTH],
) {
    let w = input.len() / 2;
    let (low, high) = input.split_at_mut(w);
    for i in (0..5).rev() {
        join(&mut low[..w >> i], scratch);
    }
    join(high, scratch);
    output_pair(plane, row, previous, input);
}

fn output_pair(plane: &mut [u8], row: usize, previous: &mut [i32], input: &mut [i32]) {
    let w = input.len() / 2;
    let (low, high) = input.split_at_mut(w);
    let (even, detail) = previous.split_at_mut(w);
    if row == 0 {
        detail.copy_from_slice(high);
    }
    for ((value, &before), &after) in low.iter_mut().zip(&*detail).zip(&*high) {
        *value -= (before + after + 2) >> 2;
    }
    if row > 0 {
        let odd = &mut plane[(row - 1) * w..][..w];
        for (((out, &d), &a), &b) in odd.iter_mut().zip(&*detail).zip(&*even).zip(&*low) {
            *out = sample(d + ((a + b) >> 1));
        }
    }
    for (out, &value) in plane[row * w..][..w].iter_mut().zip(&*low) {
        *out = sample(value);
    }
    if (row + 2) * w == plane.len() {
        for ((out, &a), &d) in plane[(row + 1) * w..].iter_mut().zip(&*low).zip(&*high) {
            *out = sample(d + a);
        }
    } else {
        previous.copy_from_slice(input);
    }
}

// The second vertical split operates only on the first LL band. Store
// one lookahead pair along with one prior residual at each resolution.
// The seven coarse bands occupy one line, followed by two sets of
// three half-width bands in packet order.
pub(super) fn forward_high(
    plane: &[u8],
    row: usize,
    state: &mut [i32],
    out: &mut [i32],
    scratch: &mut [i32; WIDTH],
) {
    let w = out.len() / 4;
    let (first, state) = state.split_at_mut(w);
    let (previous, pair) = state.split_at_mut(w / 2);
    let (coarse, fine) = out.split_at_mut(w);
    let (low, high) = coarse.split_at_mut(w / 2);
    let (upper, lower) = fine.split_at_mut(3 * w / 2);
    if row == 0 {
        first_level(plane, 0, first, pair, scratch);
    }
    low.copy_from_slice(&pair[..w / 2]);
    upper.copy_from_slice(&pair[w / 2..]);
    first_level(plane, row + 2, first, pair, scratch);
    high.copy_from_slice(&pair[..w / 2]);
    lower.copy_from_slice(&pair[w / 2..]);
    if (row + 4) * w < plane.len() {
        first_level(plane, row + 4, first, pair, scratch);
        for ((d, &a), &b) in high.iter_mut().zip(&*low).zip(&*pair) {
            *d -= (a + b) >> 1;
        }
    } else {
        for (d, &a) in high.iter_mut().zip(&*low) {
            *d -= a;
        }
    }
    if row == 0 {
        previous.copy_from_slice(high);
    }
    for ((v, &a), &b) in low.iter_mut().zip(&*previous).zip(&*high) {
        *v += (a + b + 2) >> 2;
    }
    previous.copy_from_slice(high);
    split(high, scratch);
    for i in 0..4 {
        split(&mut low[..w >> (i + 1)], scratch);
    }
}

// Restore a first-level LL line, its horizontal details and both
// vertical detail bands. Only one output pair needs temporary storage.
fn restore_pair(
    plane: &mut [u8],
    row: usize,
    previous: &mut [i32],
    low: &[i32],
    fine: &[i32],
    scratch: &mut [i32; WIDTH],
) {
    let w = previous.len() / 2;
    let mut pair = [0; WIDTH * 2];
    let pair = &mut pair[..2 * w];
    pair[..w / 2].copy_from_slice(low);
    pair[w / 2..].copy_from_slice(fine);
    join(&mut pair[..w], scratch);
    join(&mut pair[w..], scratch);
    output_pair(plane, row, previous, pair);
}

// The earlier odd low-frequency row needs the next even neighbour.
// Retain its three fine bands until that neighbour is available.
pub(super) fn inverse_high(
    plane: &mut [u8],
    row: usize,
    state: &mut [i32],
    input: &mut [i32],
    scratch: &mut [i32; WIDTH],
) {
    let w = input.len() / 4;
    let (first, state) = state.split_at_mut(2 * w);
    let (coarse, pending) = state.split_at_mut(w);
    let (even, detail) = coarse.split_at_mut(w / 2);
    let (base, fine) = input.split_at_mut(w);
    let (low, high) = base.split_at_mut(w / 2);
    let (upper, lower) = fine.split_at_mut(3 * w / 2);
    for i in (0..4).rev() {
        join(&mut low[..w >> (i + 1)], scratch);
    }
    join(high, scratch);
    if row == 0 {
        detail.copy_from_slice(high);
    }
    for ((v, &a), &b) in low.iter_mut().zip(&*detail).zip(&*high) {
        *v -= (a + b + 2) >> 2;
    }
    if row > 0 {
        for ((d, &a), &b) in detail.iter_mut().zip(&*even).zip(&*low) {
            *d += (a + b) >> 1;
        }
        restore_pair(plane, row - 2, first, detail, pending, scratch);
    }
    restore_pair(plane, row, first, low, upper, scratch);
    if (row + 4) * w == plane.len() {
        for (d, &a) in high.iter_mut().zip(&*low) {
            *d += a;
        }
        restore_pair(plane, row + 2, first, high, lower, scratch);
    } else {
        even.copy_from_slice(low);
        detail.copy_from_slice(high);
        pending.copy_from_slice(lower);
    }
}
