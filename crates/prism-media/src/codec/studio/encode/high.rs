//! Rate allocation for four-row precincts. Each fine band has a single
//! D value for both lines. The second line predicts from the first.
use super::super::{
    EOC, WIDTH, WIDTHS,
    high::{
        self, BANDS, GROUPS, HEADER, LAYOUT, LINES, PACKETS, PRECINCT_HEADER, SLICE_ROWS, band,
    },
    significance_bytes, slice_header, transform,
};
use super::{BandCost, Bits, PacketBand, classify, prediction_cost, write_packet};
use prism_core::Status;
use std::ops::Range;

const MAX_RANK: usize = 22 * BANDS;

#[derive(Clone, Copy)]
struct Precision {
    q: u8,
    r: u8,
    levels: [u8; BANDS],
}

impl Precision {
    fn new(rank: usize, gains: &[u8; BANDS]) -> Self {
        let q = 22 - (rank / BANDS) as u8;
        let r = (rank % BANDS) as u8;
        Self {
            q,
            r,
            levels: std::array::from_fn(|b| {
                q.saturating_sub(gains[b] + u8::from(high::PRIORITY[b] < r))
                    .min(15)
            }),
        }
    }
}

struct Row {
    costs: [BandCost; LINES],
}

impl Row {
    fn new() -> Self {
        Self {
            costs: [[Bits::default(); 16]; LINES],
        }
    }

    fn vertical(&self, precision: &Precision, above: Option<&Precision>) -> u32 {
        let Some(above) = above else { return 0 };
        let mut mask = 0;
        for (b, &t) in precision.levels.iter().enumerate() {
            if t < above.levels[b] {
                continue;
            }
            let mut cost = self.costs[b][usize::from(t)];
            if b >= 21 {
                let lower = self.costs[b + 9][usize::from(t)];
                cost.count += lower.count;
                cost.predicted += lower.predicted;
            }
            if cost.predicted < cost.count {
                mask |= 1 << b;
            }
        }
        mask
    }

    fn packet(&self, lines: Range<usize>, precision: &Precision, modes: u32) -> [usize; 3] {
        let mut sum = Bits::default();
        for line in lines {
            let b = band(line);
            let cost = self.costs[line][usize::from(precision.levels[b])];
            sum.count += if modes & (1 << b) == 0 {
                cost.count
            } else {
                cost.predicted
            };
            sum.data += cost.data;
            sum.sign += cost.sign;
        }
        sum.bytes()
    }

    fn bytes(&self, precision: &Precision, above: Option<&Precision>) -> usize {
        let modes = self.vertical(precision, above);
        let mut n = PRECINCT_HEADER;
        for (start, end) in PACKETS {
            let [count, data, sign] = self.packet(start..end, precision, modes);
            n += 5 + significance_bytes(&LAYOUT[start..end]) + count + data + sign;
        }
        n
    }
}

fn groups(row: usize, line: usize) -> Range<usize> {
    let band = LAYOUT[line];
    row * GROUPS + band.start..row * GROUPS + band.end
}

fn previous(row: usize, line: usize) -> Range<usize> {
    if line >= BANDS {
        groups(row, line - 9)
    } else if row == 0 {
        groups(0, line)
    } else {
        groups(row - 1, if line >= 21 { line + 9 } else { line })
    }
}

fn select_rank(mut floor: usize, fits: impl Fn(usize) -> bool) -> usize {
    let mut top = MAX_RANK + 1;
    while top > floor + 1 {
        let mid = usize::midpoint(floor, top);
        if fits(mid) {
            floor = mid;
        } else {
            top = mid;
        }
    }
    floor
}

/// Reusable fixed-budget High 444.12 encoder for 8-bit planar 4:2:2.
/// Each precinct represents four source rows. A complete codestream
/// includes its own component, weight and slice headers.
#[derive(Default)]
pub struct HighEncoder {
    groups: Vec<[i16; 4]>,
    widths: Vec<u8>,
    rows: Vec<Row>,
    state: Vec<i32>,
    work: Vec<i32>,
}

impl HighEncoder {
    /// Encode a 1920-wide Studio strip with Annex H wavelet gains.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for invalid dimensions or a budget above
    /// 250,000 bytes. Returns [`Status::BufferTooSmall`] when the headers
    /// and empty packets alone would exceed the budget.
    pub fn encode(
        &mut self,
        planes: [&[u8]; 3],
        height: u16,
        target: usize,
    ) -> Result<Vec<u8>, Status> {
        self.encode_with_gains(planes, height, target, &high::GAIN)
    }

    /// As [`Self::encode`], with a gain in 0..=6 for each of 30 bands.
    /// Weights are stored in the JPEG XS WGT marker in Y, Cb, Cr order.
    ///
    /// # Errors
    /// Invalid gains return [`Status::Invalid`]. The same geometry and
    /// capacity checks apply as in [`Self::encode`].
    pub fn encode_with_gains(
        &mut self,
        planes: [&[u8]; 3],
        height: u16,
        target: usize,
        gains: &[u8; BANDS],
    ) -> Result<Vec<u8>, Status> {
        if !matches!(height, 16 | 128 | 136 | 144)
            || target > 250_000
            || gains.iter().any(|&v| v > 6)
            || planes
                .iter()
                .zip(WIDTHS)
                .any(|(p, w)| p.len() != w * usize::from(height))
        {
            return Err(Status::Invalid);
        }
        let rows = usize::from(height) / 4;
        let fixed = HEADER + 6 * rows.div_ceil(SLICE_ROWS) + EOC.len();
        let minimum = PACKETS.iter().fold(PRECINCT_HEADER, |n, &(a, b)| {
            n + 5 + significance_bytes(&LAYOUT[a..b])
        });
        if target < fixed + minimum * rows {
            return Err(Status::BufferTooSmall);
        }

        if self.rows.len() < rows {
            self.rows.resize_with(rows, Row::new);
            self.groups.resize(rows * GROUPS, [0; 4]);
            self.widths.resize(rows * GROUPS, 0);
        }
        self.state.resize(7 * WIDTH, 0);
        self.work.resize(4 * WIDTH, 0);
        let mut scratch = [0; WIDTH];
        for row in 0..rows {
            let mut offset = 0;
            for (c, (&plane, w)) in planes.iter().zip(WIDTHS).enumerate() {
                transform::forward_high(
                    plane,
                    4 * row,
                    &mut self.state[offset..][..7 * w / 2],
                    &mut self.work[..4 * w],
                    &mut scratch,
                );
                offset += 7 * w / 2;
                for line in (c..LINES).step_by(3) {
                    let shape = LAYOUT[line];
                    let current = groups(row, line);
                    let mut costs = classify(
                        &self.work[shape.pos..][..shape.width],
                        &mut self.groups[current.clone()],
                        &mut self.widths[current.clone()],
                    );
                    if !row.is_multiple_of(SLICE_ROWS) {
                        let above = &self.widths[previous(row, line)];
                        let widths = &self.widths[current];
                        if above != widths {
                            for (bits, count) in
                                costs.iter_mut().zip(prediction_cost(above, widths))
                            {
                                bits.predicted = count;
                            }
                        }
                    }
                    self.rows[row].costs[line] = costs;
                }
            }
        }
        let budget = target - fixed;
        let costs = |precision: &Precision| {
            self.rows[..rows]
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    r.bytes(
                        precision,
                        (!i.is_multiple_of(SLICE_ROWS)).then_some(precision),
                    )
                })
                .sum::<usize>()
        };
        let base = select_rank(0, |r| costs(&Precision::new(r, gains)) <= budget);
        let floor = Precision::new(base, gains);
        let mut spare = budget - costs(&floor);
        let mut position = HEADER;
        let mut out = vec![0; target];
        out[..HEADER].copy_from_slice(&high::header(height, target, gains));
        let mut prior = None;
        for (i, row) in self.rows[..rows].iter().enumerate() {
            if i.is_multiple_of(SLICE_ROWS) {
                out[position..position + 6].copy_from_slice(&slice_header(i / SLICE_ROWS));
                position += 6;
                prior = None;
            }
            let initial = row.bytes(&floor, prior.as_ref());
            let limit = initial + spare / (rows - i);
            let choice = if base < MAX_RANK
                && row.bytes(&Precision::new(base + 1, gains), prior.as_ref()) <= limit
            {
                select_rank(base + 1, |r| {
                    row.bytes(&Precision::new(r, gains), prior.as_ref()) <= limit
                })
            } else {
                base
            };
            let precision = Precision::new(choice, gains);
            let used = row.bytes(&precision, prior.as_ref());
            spare = spare + initial - used;
            let len = if i + 1 == rows { used + spare } else { used };
            let modes = row.vertical(&precision, prior.as_ref());
            prior = Some(precision);
            let bytes = &mut out[position..][..len];
            bytes[..3].copy_from_slice(&((len - PRECINCT_HEADER) as u32).to_be_bytes()[1..]);
            bytes[3] = precision.q;
            bytes[4] = precision.r;
            for b in 0..BANDS {
                let d = 2 + u8::from(modes & (1 << b) != 0);
                bytes[5 + b / 4] |= d << (6 - 2 * (b % 4));
            }
            let mut at = PRECINCT_HEADER;
            for (start, end) in PACKETS {
                let sizes = row.packet(start..end, &precision, modes);
                at += write_packet(&LAYOUT[start..end], sizes, &mut bytes[at..], |j, _| {
                    let line = start + j;
                    let b = band(line);
                    let current = groups(i, line);
                    PacketBand {
                        t: precision.levels[b],
                        vertical: modes & (1 << b) != 0,
                        top: &self.widths[previous(i, line)],
                        widths: &self.widths[current.clone()],
                        codes: &self.groups[current],
                    }
                });
            }
            debug_assert_eq!(at, used);
            position += len;
        }
        out[position..].copy_from_slice(&EOC);
        Ok(out)
    }
}
