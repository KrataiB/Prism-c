use super::{
    BANDS, EOC, GROUPS, HEADER, LAYOUT, PACKETS, PRECINCT_HEADER, Quantizer, SLICE_ROWS, WIDTH,
    WIDTHS, high, main_header, significance_bytes, slice_header, transform,
};
use prism_core::Status;

/// Line storage for one Studio decoder. Reuse it across successive strips.
#[derive(Default)]
pub struct Decoder {
    previous: Vec<i32>,
    work: Vec<i32>,
    // Per-group magnitude width after truncation, including zero groups.
    widths: Vec<u8>,
}

impl Decoder {
    /// Decode the independent, uniformly quantized Studio packet layout.
    /// Returns packed Y, Cb and Cr planes or `Ok(None)` for other JPEG XS
    /// configurations. Applications can send other layouts to a general decoder.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for malformed Studio packet data. The
    /// extent of every plane is fixed by the caller's validated strip geometry.
    pub fn decode(&mut self, bytes: &[u8], height: u16) -> Result<Option<[Vec<u8>; 3]>, Status> {
        let mut planes = [const { Vec::new() }; 3];
        Ok(self
            .decode_reusing(bytes, height, &mut planes)?
            .then_some(planes))
    }

    /// Decode a Studio strip, reusing caller-owned tight Y, Cb and Cr storage.
    /// Only use the output after `Ok(true)`. A different JPEG XS layout
    /// returns `Ok(false)` so the caller can invoke its general decoder.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for malformed Studio data. A failed or
    /// unsupported decode may have written a partial strip.
    pub fn decode_reusing(
        &mut self,
        bytes: &[u8],
        height: u16,
        planes: &mut [Vec<u8>; 3],
    ) -> Result<bool, Status> {
        if !matches!(height, 16 | 128 | 136 | 144) || !(HEADER..=250_000).contains(&bytes.len()) {
            return Ok(false);
        }
        if bytes[16..18] == [0x4a, 0x40] && bytes.len() >= high::HEADER {
            return self.decode_high::<true>(bytes, height, planes);
        }
        let gains = std::array::from_fn(|i| bytes[50 + i * 2]);
        if gains.iter().any(|&g| g > 6)
            || bytes[..HEADER] != main_header(height, bytes.len(), &gains)
        {
            return Ok(false);
        }
        let mut data = &bytes[HEADER..];
        if data.starts_with(&[0xff, 0x15]) {
            return Ok(false);
        }
        for (plane, w) in planes.iter_mut().zip(WIDTHS) {
            plane.resize(w * usize::from(height), 0);
        }
        self.previous.resize(WIDTH * 4, 0);
        self.work.resize(WIDTH * 4, 0);
        self.widths.resize(GROUPS, 0);
        let mut scratch = [0; WIDTH];
        let mut last = None;
        let mut run = 0;
        let rows = usize::from(height) / 2;
        let mut skip_to = 0;
        let mut slice_start = data;
        let mut prior = None;
        for row in 0..rows {
            if row < skip_to {
                continue;
            }
            if row.is_multiple_of(SLICE_ROWS) {
                let previous = &slice_start[..slice_start.len() - data.len()];
                let stable = prior == Some(previous);
                prior = Some(previous);
                if take(&mut data, 6)? != slice_header(row / SLICE_ROWS) {
                    return Err(Status::Invalid);
                }
                slice_start = data;
                // Every slice restarts entropy prediction. After two equal
                // slices, the preceding pair for inverse lifting also agrees.
                // Keep the final slice on the normal bottom-extension path.
                if stable
                    && row + SLICE_ROWS < rows
                    && let Some(tail) = data.strip_prefix(previous)
                {
                    for (plane, w) in planes.iter_mut().zip(WIDTHS) {
                        let pos = (2 * row - 1) * w;
                        plane.copy_within(pos - 2 * SLICE_ROWS * w..pos, pos);
                    }
                    data = tail;
                    skip_to = row + SLICE_ROWS;
                    last = None;
                    continue;
                }
            }
            let header = take(&mut data, PRECINCT_HEADER)?;
            let size = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            let q = Quantizer {
                q: header[3],
                r: header[4],
                gains: &gains,
            };
            if size >= 1 << 20 || q.q > 31 || usize::from(q.r) >= BANDS {
                return Err(Status::Invalid);
            }
            if header[5..].iter().any(|&v| v & 0xaa != 0xaa) {
                return Ok(false);
            }
            if row.is_multiple_of(SLICE_ROWS) && header[5..] != [0xaa; 6] {
                return Err(Status::Invalid);
            }
            let mut body = take(&mut data, size)?;
            // D=10 replaces the previous widths. D=11 with only skipped
            // groups raises them to max(previous, t), which is idempotent.
            // With four equal precincts the inverse lifting neighbourhood
            // also repeats. Explicit vertical deltas invalidate this shortcut.
            let coded = (header, body);
            if last == Some(coded) {
                run += 1;
            } else {
                last = Some(coded);
                run = 1;
            }
            if run >= 4 {
                for (plane, w) in planes.iter_mut().zip(WIDTHS) {
                    let pos = (2 * row - 1) * w;
                    plane.copy_within(pos - 2 * w..pos, pos);
                    if pos + 3 * w == plane.len() {
                        plane.copy_within(pos..pos + w, pos + 2 * w);
                    }
                }
                continue;
            }
            self.work.fill(0);
            let mut prediction = Prediction {
                modes: &header[5..],
                widths: &mut self.widths,
                relative: false,
            };
            for (start, end) in PACKETS {
                if body.first().is_some_and(|&v| v & 0x80 != 0) {
                    return Ok(false);
                }
                decode_packet::<false>(
                    &mut body,
                    &mut self.work,
                    start..end,
                    |b| q.truncation(b),
                    &mut prediction,
                )?;
            }
            if prediction.relative {
                last = None;
            }
            // Lprc includes any remaining filler bytes.
            let mut pos = 0;
            for (component, w) in planes.iter_mut().zip(WIDTHS) {
                let range = pos..pos + 2 * w;
                transform::inverse(
                    component,
                    row * 2,
                    &mut self.previous[range.clone()],
                    &mut self.work[range],
                    &mut scratch,
                );
                pos += 2 * w;
            }
        }
        if data != EOC {
            return Err(Status::Invalid);
        }
        Ok(true)
    }

    pub(super) fn decode_high<const REUSE: bool>(
        &mut self,
        bytes: &[u8],
        height: u16,
        planes: &mut [Vec<u8>; 3],
    ) -> Result<bool, Status> {
        let gains = std::array::from_fn(|i| bytes[50 + 2 * i]);
        if gains.iter().any(|&g| g > 6)
            || bytes[..high::HEADER] != high::header(height, bytes.len(), &gains)
        {
            return Ok(false);
        }
        let mut data = &bytes[high::HEADER..];
        if data.starts_with(&[0xff, 0x15]) {
            return Ok(false);
        }
        for (plane, w) in planes.iter_mut().zip(WIDTHS) {
            plane.resize(usize::from(height) * w, 0);
        }
        self.previous.resize(9 * WIDTH, 0);
        self.work.resize(8 * WIDTH, 0);
        self.widths.resize(high::GROUPS, 0);
        let mut scratch = [0; WIDTH];
        let mut skip_to = 0;
        let mut slice_start = data;
        let mut prior = None;
        let rows = usize::from(height) / 4;
        for row in 0..rows {
            if row < skip_to {
                continue;
            }
            let head = row.is_multiple_of(high::SLICE_ROWS);
            if head {
                let previous = &slice_start[..slice_start.len() - data.len()];
                let stable = prior == Some(previous);
                prior = Some(previous);
                if take(&mut data, 6)? != slice_header(row / high::SLICE_ROWS) {
                    return Err(Status::Invalid);
                }
                slice_start = data;
                // Each full slice restarts the entropy predictor. Two equal
                // slices also restore the same lifting state. Three output
                // lines await the even neighbour from the next slice.
                if REUSE
                    && stable
                    && row + high::SLICE_ROWS < rows
                    && let Some(tail) = data.strip_prefix(previous)
                {
                    for (plane, w) in planes.iter_mut().zip(WIDTHS) {
                        let pos = (4 * row - 3) * w;
                        plane.copy_within(pos - 4 * high::SLICE_ROWS * w..pos, pos);
                    }
                    data = tail;
                    skip_to = row + high::SLICE_ROWS;
                    continue;
                }
            }
            let header = take(&mut data, high::PRECINCT_HEADER)?;
            let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            let (q, r) = (header[3], header[4]);
            if len >= 1 << 20 || q > 31 || usize::from(r) >= high::BANDS || header[12] & 15 != 0 {
                return Err(Status::Invalid);
            }
            for b in 0..high::BANDS {
                let mode = (header[5 + b / 4] >> (6 - 2 * (b % 4))) & 3;
                if mode < 2 {
                    return Ok(false);
                }
                if head && mode != 2 {
                    return Err(Status::Invalid);
                }
            }
            let mut body = take(&mut data, len)?;
            self.work.fill(0);
            let mut prediction = Prediction {
                modes: &header[5..],
                widths: &mut self.widths,
                relative: false,
            };
            for (start, end) in high::PACKETS {
                if body.first().is_some_and(|&v| v & 0x80 != 0) {
                    return Ok(false);
                }
                decode_packet::<true>(
                    &mut body,
                    &mut self.work,
                    start..end,
                    |b| {
                        q.saturating_sub(gains[b] + u8::from(high::PRIORITY[b] < r))
                            .min(15)
                    },
                    &mut prediction,
                )?;
            }
            let (mut state, mut work) = (0, 0);
            for (component, w) in planes.iter_mut().zip(WIDTHS) {
                transform::inverse_high(
                    component,
                    4 * row,
                    &mut self.previous[state..][..9 * w / 2],
                    &mut self.work[work..][..4 * w],
                    &mut scratch,
                );
                state += 9 * w / 2;
                work += 4 * w;
            }
        }
        if data != EOC {
            return Err(Status::Invalid);
        }
        Ok(true)
    }
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], Status> {
    bytes.split_off(..n).ok_or(Status::Invalid)
}

struct Prediction<'a> {
    modes: &'a [u8],
    widths: &'a mut [u8],
    relative: bool,
}

// Table C.13. Negative deltas stop at the current truncation. Symbols
// beyond that point describe increasing positive deltas without gaps.
pub(super) fn relative_width(above: u8, t: u8, code: u8) -> Result<u8, Status> {
    let top = above.max(t);
    if top > 15 || code > 30 {
        return Err(Status::Invalid);
    }
    let width = if code > 2 * (top - t) {
        t + code
    } else if code.is_multiple_of(2) {
        top + code / 2
    } else {
        top - code.div_ceil(2)
    };
    if width > 15 {
        return Err(Status::Invalid);
    }
    Ok(width)
}

fn decode_packet<const HIGH: bool>(
    data: &mut &[u8],
    work: &mut [i32],
    lines: std::ops::Range<usize>,
    truncation: impl Fn(usize) -> u8,
    prediction: &mut Prediction<'_>,
) -> Result<(), Status> {
    let header = take(data, 5)?;
    let values = usize::from(u16::from_be_bytes([header[0], header[1]]));
    let lengths = usize::from(u16::from_be_bytes([header[2], header[3]]) >> 3);
    let signs = usize::from(u16::from_be_bytes([header[3], header[4]]) & 0x7ff);
    let layout = if HIGH { &high::LAYOUT[..] } else { &LAYOUT[..] };
    let mut flags = Reader::new(take(data, significance_bytes(&layout[lines.clone()]))?);
    let mut counts = Reader::new(take(data, lengths)?);
    let mut coeff = Reader::new(take(data, values)?);
    let mut sign = Reader::new(take(data, signs)?);
    for line in lines {
        let b = layout[line];
        let band = if HIGH { high::band(line) } else { line };
        let t = truncation(band);
        let stride = if HIGH { 2 } else { 1 };
        let pos = [0, 2 * WIDTH, 3 * WIDTH][band % 3] * stride + b.pos;
        let vertical = prediction.modes[band / 4] & (1 << (6 - 2 * (band % 4))) != 0;
        // Both fine lines update the same predictor. The second line
        // becomes the reference for the next precinct in this slice.
        let predictor = layout[band];
        let widths = &mut prediction.widths[predictor.start..predictor.end];
        for (chunk, levels) in work[pos..][..b.width]
            .chunks_mut(32)
            .zip(widths.chunks_mut(8))
        {
            let skip = flags.read(1)? != 0;
            if skip && !vertical {
                levels.fill(t);
                continue;
            }
            prediction.relative |= vertical && !skip;
            for (group, width) in chunk.chunks_mut(4).zip(levels) {
                let symbol = if skip { 0 } else { counts.unary()? };
                *width = if vertical {
                    relative_width(*width, t, symbol)?
                } else if t + symbol <= 15 {
                    t + symbol
                } else {
                    return Err(Status::Invalid);
                };
                let n = *width - t;
                if n == 0 {
                    continue;
                }
                // The rightmost group can have two padding coefficients.
                // Read all four signs even when a sample is outside the plane.
                let values = coeff.magnitudes(n, t)?;
                for (j, mut value) in values.into_iter().enumerate() {
                    if value == 0 {
                        continue;
                    }
                    if sign.read(1)? != 0 {
                        value = -value;
                    }
                    if let Some(out) = group.get_mut(j) {
                        *out = value << 8;
                    }
                }
            }
        }
    }
    flags.finish()?;
    counts.finish()?;
    coeff.finish()?;
    sign.finish()
}

// Bit 3 of a nibble is the first coefficient in a group. Expanding each
// plane this way transposes all four codes without four serial bit loops.
const EXPAND: [u64; 16] = {
    let mut table = [0; 16];
    let mut i = 0;
    while i < 16 {
        let x = i as u64;
        table[i] = ((x & 8) >> 3) | ((x & 4) << 14) | ((x & 2) << 31) | ((x & 1) << 48);
        i += 1;
    }
    table
};

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    byte: u8,
    bits: u8,
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            byte: 0,
            bits: 0,
        }
    }

    // Counts, signs and significance flags use single bits. Coefficient
    // bitplanes use nibbles and start on a fresh subpacket byte.
    fn read(&mut self, n: u8) -> Result<u8, Status> {
        if self.bits == 0 {
            self.byte = self
                .bytes
                .split_off_first()
                .copied()
                .ok_or(Status::Invalid)?;
            self.bits = 8;
        }
        self.bits -= n;
        let value = self.byte >> (8 - n);
        self.byte <<= n;
        Ok(value)
    }

    pub(super) fn unary(&mut self) -> Result<u8, Status> {
        let mut ones = 0;
        loop {
            if self.bits == 0 {
                self.byte = self
                    .bytes
                    .split_off_first()
                    .copied()
                    .ok_or(Status::Invalid)?;
                self.bits = 8;
            }
            // Consumed bits were shifted out and zero-filled at the bottom.
            let run = self.byte.leading_ones() as u8;
            ones += run;
            if ones > 30 {
                return Err(Status::Invalid);
            }
            if run < self.bits {
                self.bits -= run + 1;
                self.byte = (u16::from(self.byte) << (run + 1)) as u8;
                return Ok(ones);
            }
            self.bits = 0;
        }
    }

    pub(super) fn magnitudes(&mut self, n: u8, t: u8) -> Result<[i32; 4], Status> {
        debug_assert!(n > 0 && n + t <= 15);
        let mut lanes = 0;
        for _ in 0..n {
            lanes = (lanes << 1) | EXPAND[usize::from(self.read(4)?)];
        }
        // Inverse uniform quantization is a geometric sum of right shifts
        // by n+1. Each term stays within the original 15 magnitude bits.
        // Mask at every shift so adjacent 16-bit lanes remain independent.
        if n == 1 {
            // A one-bit code reconstructs as zero or 2^t + 2^(t-2) + ...
            lanes *= 0x5555 >> (14 - t);
        } else {
            lanes <<= t;
            if t > 1 {
                let mask = (0xffff_u64 >> (n + 1)) * 0x0001_0001_0001_0001;
                let mut term = lanes;
                loop {
                    term = (term >> (n + 1)) & mask;
                    if term == 0 {
                        break;
                    }
                    lanes += term;
                }
            }
        }
        Ok(std::array::from_fn(|i| {
            i32::from((lanes >> (16 * i)) as u16)
        }))
    }

    fn finish(self) -> Result<(), Status> {
        if self.bytes.is_empty() && self.byte == 0 {
            Ok(())
        } else {
            Err(Status::Invalid)
        }
    }
}
