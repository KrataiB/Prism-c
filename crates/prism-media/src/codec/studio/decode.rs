use super::{
    BANDS, EOC, HEADER, LAYOUT, PACKETS, PRECINCT_HEADER, Quantizer, SLICE_ROWS, WIDTH, WIDTHS,
    main_header, significance_bytes, slice_header, transform,
};
use prism_core::Status;

/// Line storage for one Studio decoder. Reuse it across successive strips.
#[derive(Default)]
pub struct Decoder {
    previous: Vec<i32>,
    work: Vec<i32>,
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
        let mut scratch = [0; WIDTH];
        let mut last = None;
        let mut run = 0;
        for row in 0..usize::from(height) / 2 {
            if row.is_multiple_of(SLICE_ROWS)
                && take(&mut data, 6)? != slice_header(row / SLICE_ROWS)
            {
                return Err(Status::Invalid);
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
            if header[5..] != [0xaa; 6] {
                return Ok(false);
            }
            let mut body = take(&mut data, size)?;
            // D=10 has no dependency on the previous entropy state. With
            // four identical precincts, the two current inverse 5/3 outputs
            // have the same neighbours as the previous pair. The retained
            // even row and detail are already current.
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
            for (start, end) in PACKETS {
                if body.first().is_some_and(|&v| v & 0x80 != 0) {
                    return Ok(false);
                }
                decode_packet(&mut body, &mut self.work, start, end, q)?;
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
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], Status> {
    bytes.split_off(..n).ok_or(Status::Invalid)
}

fn decode_packet(
    data: &mut &[u8],
    work: &mut [i32],
    start: usize,
    end: usize,
    q: Quantizer<'_>,
) -> Result<(), Status> {
    let header = take(data, 5)?;
    let values = usize::from(u16::from_be_bytes([header[0], header[1]]));
    let lengths = usize::from(u16::from_be_bytes([header[2], header[3]]) >> 3);
    let signs = usize::from(u16::from_be_bytes([header[3], header[4]]) & 0x7ff);
    let mut flags = Reader::new(take(data, significance_bytes(&LAYOUT[start..end]))?);
    let mut counts = Reader::new(take(data, lengths)?);
    let mut coeff = Reader::new(take(data, values)?);
    let mut sign = Reader::new(take(data, signs)?);
    for (i, b) in LAYOUT[start..end].iter().enumerate() {
        let band = start + i;
        let t = q.truncation(band);
        let pos = [0, 2 * WIDTH, 3 * WIDTH][band % 3] + b.pos;
        for chunk in work[pos..][..b.width].chunks_mut(32) {
            if flags.read(1)? != 0 {
                continue;
            }
            for group in chunk.chunks_mut(4) {
                let mut n = 0;
                while counts.read(1)? != 0 {
                    n += 1;
                    if n + t > 15 {
                        return Err(Status::Invalid);
                    }
                }
                if n == 0 {
                    continue;
                }
                let mut codes = [0i32; 4];
                for _ in 0..n {
                    let bits = coeff.read(4)?;
                    for (j, code) in codes.iter_mut().enumerate() {
                        *code = (*code << 1) | i32::from((bits >> (3 - j)) & 1);
                    }
                }
                // The rightmost group can have two padding coefficients.
                // Read all four signs even when a sample is outside the plane.
                for (j, code) in codes.into_iter().enumerate() {
                    if code == 0 {
                        continue;
                    }
                    let mut value = code << t;
                    let mut term = value >> (n + 1);
                    while term != 0 {
                        value += term;
                        term >>= n + 1;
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

struct Reader<'a> {
    bytes: &'a [u8],
    byte: u8,
    bits: u8,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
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

    fn finish(self) -> Result<(), Status> {
        if self.bytes.is_empty() && self.byte == 0 {
            Ok(())
        } else {
            Err(Status::Invalid)
        }
    }
}
