use super::{
    BANDS, EOC, GROUPS, HEADER, LAYOUT, PACKETS, PRECINCT_HEADER, Quantizer, SLICE_ROWS, WIDTH,
    WIDTHS, main_header, significance_bytes, slice_header, transform,
};
use prism_core::Status;
mod high;
pub use high::HighEncoder;

// At most 482 groups in a packet and at most 15 planes per group.
#[derive(Clone, Copy, Default)]
struct Bits {
    count: u16,
    predicted: u16,
    data: u16,
    sign: u16,
}

impl Bits {
    fn bytes(self) -> [usize; 3] {
        [self.count, self.data, self.sign].map(|n| usize::from(n).div_ceil(8))
    }
}

type BandCost = [Bits; 16];

#[derive(Default)]
struct Precinct {
    costs: [BandCost; BANDS],
}

// The first precinct in each slice has no predecessor. For repeated
// coefficients the previous widths already contain all the required
// information. Otherwise choose the cheaper unary stream for each band.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prediction {
    Independent,
    Repeated,
    Adaptive,
}

impl Prediction {
    fn count(self, cost: Bits) -> u16 {
        match self {
            Self::Independent => cost.count,
            Self::Repeated => 0,
            Self::Adaptive => cost.count.min(cost.predicted),
        }
    }
}

#[derive(Clone, Copy)]
struct Coding<'a> {
    quant: Quantizer<'a>,
    prediction: Prediction,
}

// Invert the signed mapping of Table C.13. Negative steps stop at t,
// after which larger positive differences use consecutive symbols.
pub(super) const fn delta_symbol(above: u8, width: u8, t: u8) -> u8 {
    let top = if above > t { above } else { t };
    let value = if width > t { width } else { t };
    if value < top {
        2 * (top - value) - 1
    } else if 2 * (value - top) < value - t {
        2 * (value - top)
    } else {
        value - t
    }
}

// A byte per possible truncation. The largest unary symbol is 29,
// so adding the eight symbols in a significance group cannot carry
// into the next byte, even after their terminators are included.
static SYMBOL_BITS: [[u128; 16]; 16] = {
    let mut table = [[0; 16]; 16];
    let mut a = 0;
    while a < 16 {
        let mut m = 0;
        while m < 16 {
            let mut bits = [0; 16];
            let mut t = 0;
            while t < 16 {
                bits[t] = delta_symbol(a as u8, m as u8, t as u8);
                t += 1;
            }
            table[a][m] = u128::from_le_bytes(bits);
            m += 1;
        }
        a += 1;
    }
    table
};

pub(super) fn prediction_cost(top: &[u8], current: &[u8]) -> [u16; 16] {
    let mut costs = [0; 16];
    for (before, after) in top.chunks(8).zip(current.chunks(8)) {
        if before == after {
            continue;
        }
        let mut symbols = 0_u128;
        for (&a, &m) in before.iter().zip(after) {
            symbols += SYMBOL_BITS[usize::from(a)][usize::from(m)];
        }
        let terminators = after.len() as u16;
        for (total, n) in costs.iter_mut().zip(symbols.to_le_bytes()) {
            if n != 0 {
                *total += u16::from(n) + terminators;
            }
        }
    }
    costs
}

impl Precinct {
    fn packet(&self, start: usize, end: usize, coding: Coding<'_>) -> [usize; 3] {
        let mut bits = Bits::default();
        for band in start..end {
            let delta = self.costs[band][usize::from(coding.quant.truncation(band))];
            bits.count += coding.prediction.count(delta);
            bits.data += delta.data;
            bits.sign += delta.sign;
        }
        bits.bytes()
    }

    fn bytes(&self, rank: usize, gains: &[u8; BANDS], prediction: Prediction) -> usize {
        let coding = Coding {
            quant: Quantizer::from_rank(rank, gains),
            prediction,
        };
        let mut len = PRECINCT_HEADER;
        for (start, end) in PACKETS {
            let [count, data, sign] = self.packet(start, end, coding);
            len += 5 + significance_bytes(&LAYOUT[start..end]) + count + data + sign;
        }
        len
    }
}

fn magnitude(v: u32) -> u8 {
    (32 - v.leading_zeros()) as u8
}

pub(super) fn quantize(value: u32, m: u8, t: u8) -> u32 {
    // Uniform quantization, ISO/IEC 21122-1 Annex D. m is at most 15.
    ((value << (m - t + 1)) + (1 << m) - value) >> (m + 1)
}

pub(super) fn sign_limit(value: u32, m: u8) -> u8 {
    // A value with b bits always survives below t=b. Rounding can
    // retain it at t=b, but never above. Count its sign exactly once.
    let b = magnitude(value);
    b + u8::from(b < m && quantize(value, m, b) != 0)
}

// Build byte costs for every possible truncation in one pass. Each active
// significance group contributes one terminating VLC bit per code group.
// Every surviving plane adds one unary bit and four bits of data.
fn classify(samples: &[i32], codes: &mut [[i16; 4]], widths: &mut [u8]) -> BandCost {
    let mut signs = [0u16; 16];
    let mut groups = [0u16; 16];
    let mut active = [0u16; 16];
    for ((block, out), levels) in samples
        .chunks(32)
        .zip(codes.chunks_mut(8))
        .zip(widths.chunks_mut(8))
    {
        // An all-zero significance group has no VLC, data or signs at any
        // truncation. Its previous coefficient storage remains unreachable.
        if block == [0; 32] {
            levels.fill(0);
            continue;
        }
        let mut max = 0;
        for ((values, output), m) in block.chunks(4).zip(out).zip(&mut *levels) {
            let group = if let &[a, b, c, d] = values {
                [a, b, c, d]
            } else {
                // Only the two 30-sample chroma bands have a short group.
                [values[0], values[1], 0, 0]
            }
            .map(|x| x.clamp(-32767, 32767) as i16);
            let unsigned = group.map(|x| u32::from(x.unsigned_abs()));
            let mask = unsigned[0] | unsigned[1] | unsigned[2] | unsigned[3];
            *m = magnitude(mask);
            if mask != 0 {
                *output = group;
                max = max.max(*m);
                groups[usize::from(*m)] += 1;
                for value in unsigned {
                    let limit = sign_limit(value, *m);
                    signs[usize::from(limit)] += 1;
                }
            }
        }
        active[usize::from(max)] += levels.len() as u16;
    }
    let mut costs = [Bits::default(); 16];
    let (mut nonzero, mut planes, mut vlcs, mut sign) = (0, 0, 0, 0);
    for i in (1..16).rev() {
        nonzero += groups[i];
        planes += nonzero;
        vlcs += active[i];
        sign += signs[i];
        costs[i - 1] = Bits {
            count: vlcs + planes,
            predicted: 0,
            data: planes * 4,
            sign,
        };
    }
    costs
}

/// Reusable single-owner JPEG XS encoder scratch for one Studio worker.
/// No input samples are borrowed after [`Self::encode`] returns.
#[derive(Default)]
pub struct Encoder {
    groups: Vec<[i16; 4]>,
    widths: Vec<u8>,
    rows: Vec<Precinct>,
    previous: Vec<i32>,
    work: Vec<i32>,
}

impl Encoder {
    /// Encode a tightly packed planar 1920-wide 8-bit 4:2:2 strip to
    /// exactly `target` bytes, including all marker segments and filler.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for a non-Studio geometry or an oversized
    /// budget and [`Status::BufferTooSmall`] if even empty packets cannot fit.
    pub fn encode(
        &mut self,
        planes: [&[u8]; 3],
        height: u16,
        target: usize,
    ) -> Result<Vec<u8>, Status> {
        self.encode_with_gains(planes, height, target, &super::GAIN)
    }

    /// As [`Self::encode`], with explicit wavelet gains in JPEG XS band
    /// order. Each group of three sets Y, Cb and Cr for one band. Larger
    /// gains protect more bitplanes. Priorities retain their Annex H order.
    /// The encoder writes these values to WGT.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for a gain outside 0..=6 or invalid
    /// geometry and the same byte budget errors as [`Self::encode`].
    pub fn encode_with_gains(
        &mut self,
        planes: [&[u8]; 3],
        height: u16,
        target: usize,
        gains: &[u8; BANDS],
    ) -> Result<Vec<u8>, Status> {
        self.encode_inner::<true>(planes, height, target, gains)
    }

    pub(super) fn encode_inner<const REUSE: bool>(
        &mut self,
        planes: [&[u8]; 3],
        height: u16,
        target: usize,
        gains: &[u8; BANDS],
    ) -> Result<Vec<u8>, Status> {
        if !matches!(height, 16 | 128 | 136 | 144)
            || gains.iter().any(|&g| g > 6)
            || target > 250_000
            || planes
                .iter()
                .zip(WIDTHS)
                .any(|(p, w)| p.len() != w * usize::from(height))
        {
            return Err(Status::Invalid);
        }
        let rows = usize::from(height) / 2;
        let fixed = HEADER + rows.div_ceil(SLICE_ROWS) * 6 + EOC.len();
        let minimum = Precinct::default().bytes(0, gains, Prediction::Independent);
        if target < fixed + rows * minimum {
            return Err(Status::BufferTooSmall);
        }

        // Keep the largest scratch extent seen on this worker. Each live
        // group is overwritten before use. Short strips never read the tail.
        if self.rows.len() < rows {
            self.groups.resize(rows * GROUPS, [0; 4]);
            self.widths.resize(rows * GROUPS, 0);
            self.rows.resize_with(rows, Precinct::default);
        }
        self.previous.resize(WIDTH * 2, 0);
        self.work.resize(WIDTH * 4, 0);
        let mut scratch = [0; WIDTH];
        let positions = [0, 2 * WIDTH, 3 * WIDTH];
        let mut sources = [0usize; 72];
        let mut prediction = [Prediction::Independent; 72];
        let mut source = 0;
        let mut components = [[0usize; 3]; 72];
        let mut active = [0usize; 3];
        for (row, source_slot) in sources[..rows].iter_mut().enumerate() {
            // The vertical 5/3 transform depends on rows r-2 through r+2.
            // If that whole neighbourhood repeats at distance two, its high
            // row (the state for the next transform) is unchanged too.
            let above = active;
            for (c, (&plane, w)) in planes.iter().zip(WIDTHS).enumerate() {
                if REUSE && row > 0 {
                    let start = (2 * row).saturating_sub(4) * w;
                    let end = ((2 * row + 3) * w).min(plane.len());
                    if plane[start..end - 2 * w] == plane[start + 2 * w..end] {
                        continue;
                    }
                }
                active[c] = row;
                source = row;
            }
            *source_slot = source;
            components[row] = active;
            if source != row {
                if !row.is_multiple_of(SLICE_ROWS) {
                    prediction[row] = Prediction::Repeated;
                }
                continue;
            }
            if !row.is_multiple_of(SLICE_ROWS) {
                prediction[row] = Prediction::Adaptive;
            }
            for c in 0..3 {
                if active[c] != row {
                    continue;
                }
                let w = WIDTHS[c];
                let offset = positions[c];
                transform::forward(
                    planes[c],
                    row * 2,
                    &mut self.previous[offset / 2..][..w],
                    &mut self.work[offset..][..2 * w],
                    &mut scratch,
                );
            }
            for (b, shape) in LAYOUT.iter().enumerate() {
                let c = b % 3;
                if active[c] != row {
                    // Keep each component's original groups and costs. A
                    // moving luma plane need not recompute unchanged chroma.
                    self.rows[row].costs[b] = self.rows[active[c]].costs[b].map(|cost| Bits {
                        predicted: 0,
                        ..cost
                    });
                    continue;
                }
                let pos = positions[c] + shape.pos;
                let range = row * GROUPS + shape.start..row * GROUPS + shape.end;
                self.rows[row].costs[b] = classify(
                    &self.work[pos..][..shape.width],
                    &mut self.groups[range.clone()],
                    &mut self.widths[range.clone()],
                );
                if prediction[row] == Prediction::Adaptive {
                    let start = above[c] * GROUPS;
                    let before = &self.widths[start + shape.start..start + shape.end];
                    let current = &self.widths[range];
                    if current != before {
                        let differences = prediction_cost(before, current);
                        for (cost, predicted) in self.rows[row].costs[b].iter_mut().zip(differences)
                        {
                            cost.predicted = predicted;
                        }
                    }
                }
            }
        }
        // Count repeated complete rows once, keeping independent slice heads
        // separate from rows that use their vertical predecessor.
        let mut runs = [(0usize, Prediction::Independent, 0usize); 72];
        let mut count = 0;
        for i in 0..rows {
            if count == 0 || sources[i] != sources[i - 1] || prediction[i] != prediction[i - 1] {
                runs[count] = (sources[i], prediction[i], 1);
                count += 1;
            } else {
                runs[count - 1].2 += 1;
            }
        }
        let budget = target - fixed;
        let cost = |rank| {
            runs[..count]
                .iter()
                .map(|&(source, vertical, len)| {
                    self.rows[source].bytes(rank, gains, vertical) * len
                })
                .sum::<usize>()
        };
        let rank = select_rank(0, Quantizer::MAX_RANK, |r| cost(r) <= budget);
        let mut spare = budget - cost(rank);
        let mut out = vec![0; target];
        out[..HEADER].copy_from_slice(&main_header(height, target, gains));
        let mut position = HEADER;
        let mut last = None;
        for (i, &source) in sources[..rows].iter().enumerate() {
            let row = &self.rows[source];
            if i.is_multiple_of(SLICE_ROWS) {
                out[position..position + 6].copy_from_slice(&slice_header(i / SLICE_ROWS));
                position += 6;
            }
            // A refined predecessor always carries at least the base
            // precision. A refinement of this row is costed independently,
            // so it never relies on bits its predecessor may have discarded.
            let base = row.bytes(rank, gains, prediction[i]);
            let limit = base + spare / (rows - i);
            let choice = if limit == base
                || rank == Quantizer::MAX_RANK
                || row.bytes(rank + 1, gains, Prediction::Independent) > limit
            {
                rank
            } else {
                select_rank(rank + 1, Quantizer::MAX_RANK, |r| {
                    row.bytes(r, gains, Prediction::Independent) <= limit
                })
            };
            let vertical = if choice == rank {
                prediction[i]
            } else {
                Prediction::Independent
            };
            let used = if choice == rank {
                base
            } else {
                row.bytes(choice, gains, Prediction::Independent)
            };
            spare -= used - base;
            let len = if i + 1 == rows { used + spare } else { used };
            // Copy only identical coefficients with matching Q/R and
            // prediction modes. The final length may include filler.
            if let Some((previous, old_choice, old_vertical, start)) = last
                && previous == source
                && old_choice == choice
                && old_vertical == vertical
            {
                out.copy_within(start..start + used, position);
                out[position..position + 3]
                    .copy_from_slice(&((len - PRECINCT_HEADER) as u32).to_be_bytes()[1..]);
                position += len;
                continue;
            }
            last = Some((source, choice, vertical, position));
            let precinct = &mut out[position..][..len];
            precinct[..3].copy_from_slice(&((len - PRECINCT_HEADER) as u32).to_be_bytes()[1..]);
            let q = Quantizer::from_rank(choice, gains);
            precinct[3] = q.q;
            precinct[4] = q.r;
            // D=10 predicts from zero, D=11 from above. Keep zero-width
            // bands independent, since they have no unary codes to save.
            precinct[5..PRECINCT_HEADER].fill(0xaa);
            let coding = Coding {
                quant: q,
                prediction: vertical,
            };
            let mut modes = 0u32;
            for b in 0..BANDS {
                let bits = row.costs[b][usize::from(q.truncation(b))];
                if vertical.count(bits) < bits.count {
                    modes |= 1 << b;
                    precinct[5 + b / 4] |= 1 << (6 - 2 * (b % 4));
                }
            }
            let mut cursor = PRECINCT_HEADER;
            for (start, end) in PACKETS {
                let sizes = row.packet(start, end, coding);
                cursor += self.write_packet(
                    [components[i.saturating_sub(1)], components[i]],
                    (start, end),
                    sizes,
                    (q, modes),
                    &mut precinct[cursor..],
                );
            }
            debug_assert_eq!(cursor, used);
            position += len;
        }
        out[position..].copy_from_slice(&EOC);
        Ok(out)
    }

    fn write_packet(
        &self,
        [above, components]: [[usize; 3]; 2],
        (start, end): (usize, usize),
        sizes: [usize; 3],
        (quant, modes): (Quantizer<'_>, u32),
        out: &mut [u8],
    ) -> usize {
        write_packet(&LAYOUT[start..end], sizes, out, |offset, shape| {
            let band = start + offset;
            let c = band % 3;
            let range = |index: usize| index * GROUPS + shape.start..index * GROUPS + shape.end;
            let current = range(components[c]);
            PacketBand {
                t: quant.truncation(band),
                vertical: modes & (1 << band) != 0,
                top: &self.widths[range(above[c])],
                widths: &self.widths[current.clone()],
                codes: &self.groups[current],
            }
        })
    }
}

struct PacketBand<'a> {
    t: u8,
    vertical: bool,
    top: &'a [u8],
    widths: &'a [u8],
    codes: &'a [[i16; 4]],
}

fn write_packet<'a>(
    layout: &[super::Band],
    sizes: [usize; 3],
    out: &mut [u8],
    band: impl Fn(usize, &super::Band) -> PacketBand<'a>,
) -> usize {
    let [count, data, sign] = sizes;
    let flags = significance_bytes(layout);
    let header = ((data as u64) << 24) | ((count as u64) << 11) | sign as u64;
    out[..5].copy_from_slice(&header.to_be_bytes()[3..]);
    let (mut sig, rest) = Writer::take(&mut out[5..], flags);
    let (mut counts, rest) = Writer::take(rest, count);
    let (mut values, rest) = Writer::take(rest, data);
    let (mut signs, _) = Writer::take(rest, sign);
    for (offset, shape) in layout.iter().enumerate() {
        let PacketBand {
            t,
            vertical,
            top,
            widths,
            codes,
        } = band(offset, shape);
        for ((magnitudes, groups), before) in
            widths.chunks(8).zip(codes.chunks(8)).zip(top.chunks(8))
        {
            let skip = if vertical {
                magnitudes
                    .iter()
                    .zip(before)
                    .all(|(&m, &a)| m.max(t) == a.max(t))
            } else {
                magnitudes.iter().all(|&m| m <= t)
            };
            sig.put(u32::from(skip), 1);
            if skip && !vertical {
                continue;
            }
            for ((&m, group), &a) in magnitudes.iter().zip(groups).zip(before) {
                let n = m.saturating_sub(t);
                if !skip {
                    let symbol = if vertical { delta_symbol(a, m, t) } else { n };
                    counts.put((2 << symbol) - 2, symbol + 1);
                }
                if n == 0 {
                    continue;
                }
                let v = group.map(|x| quantize(u32::from(x.unsigned_abs()), m, t));
                for bit in (0..n).rev() {
                    values.put(
                        ((v[0] >> bit & 1) << 3)
                            | ((v[1] >> bit & 1) << 2)
                            | ((v[2] >> bit & 1) << 1)
                            | (v[3] >> bit & 1),
                        4,
                    );
                }
                for (code, &value) in v.into_iter().zip(group) {
                    if code != 0 {
                        signs.put(u32::from(value < 0), 1);
                    }
                }
            }
        }
    }
    sig.finish();
    counts.finish();
    values.finish();
    signs.finish();
    5 + flags + count + data + sign
}

fn select_rank(mut floor: usize, max: usize, fits: impl Fn(usize) -> bool) -> usize {
    let mut top = max + 1;
    while floor + 1 < top {
        let mid = usize::midpoint(floor, top);
        if fits(mid) {
            floor = mid;
        } else {
            top = mid;
        }
    }
    floor
}

struct Writer<'a> {
    bytes: &'a mut [u8],
    pos: usize,
    buffer: u64,
    bits: u8,
}

impl<'a> Writer<'a> {
    fn take(out: &'a mut [u8], n: usize) -> (Self, &'a mut [u8]) {
        let (bytes, rest) = out.split_at_mut(n);
        (
            Self {
                bytes,
                pos: 0,
                buffer: 0,
                bits: 0,
            },
            rest,
        )
    }
    fn put(&mut self, value: u32, n: u8) {
        self.buffer = (self.buffer << n) | u64::from(value);
        self.bits += n;
        while self.bits >= 8 {
            self.bits -= 8;
            self.bytes[self.pos] = (self.buffer >> self.bits) as u8;
            self.pos += 1;
        }
    }
    fn finish(mut self) {
        if self.bits > 0 {
            self.put(0, 8 - self.bits);
        }
        debug_assert_eq!(self.pos, self.bytes.len());
    }
}
