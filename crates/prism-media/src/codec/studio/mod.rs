//! Fixed-budget JPEG XS for the 4:2:2 geometry of Prism Studio.
//!
//! Each strip is a complete codestream. In Main 422.10 one precinct spans two rows and
//! contains four packets. The first carries the low vertical frequencies
//! through horizontal level two. Each remaining band has its own packet
//! with all three components in Y, Cb, Cr order. High 444.12 with 4:2:2
//! samples uses four rows per precinct and ten packets.

mod decode;
mod encode;
mod high;
#[cfg(test)]
mod tests;
mod transform;

pub use decode::Decoder;
pub use encode::{Encoder, HighEncoder};

const WIDTH: usize = 1920;
const WIDTHS: [usize; 3] = [WIDTH, WIDTH / 2, WIDTH / 2];
const BANDS: usize = 24;
const PRECINCT_HEADER: usize = 11;
const SLICE_ROWS: usize = 8; // precinct rows
const PACKETS: [(usize, usize); 4] = [(0, 15), (15, 18), (18, 21), (21, 24)];
const HEADER: usize = 98;
const EOC: [u8; 2] = [0xff, 0x11];

// Annex H distortion weights for five horizontal levels and one vertical
// level. A smaller priority number refines that band earlier.
const GAIN: [u8; BANDS] = [
    2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const PRIORITY: [u8; BANDS] = [
    0, 1, 2, 18, 19, 20, 6, 7, 8, 15, 16, 17, 3, 4, 5, 10, 12, 14, 9, 11, 13, 21, 22, 23,
];

#[derive(Clone, Copy)]
struct Band {
    // Offset into a pair of transformed rows of the component.
    pos: usize,
    width: usize,
    // Group indices within the precinct, including right-edge padding.
    start: usize,
    end: usize,
}

const LAYOUT: [Band; BANDS] = {
    let mut layout = [Band {
        pos: 0,
        width: 0,
        start: 0,
        end: 0,
    }; BANDS];
    let mut pos = [0; 3];
    let mut start = 0;
    let mut band = 0;
    while band < BANDS {
        let c = band % 3;
        let width = WIDTHS[c] >> [5, 5, 4, 3, 2, 1, 1, 1][band / 3];
        let end = start + width.div_ceil(4);
        layout[band] = Band {
            pos: pos[c],
            width,
            start,
            end,
        };
        pos[c] += width;
        start = end;
        band += 1;
    }
    layout
};

const GROUPS: usize = LAYOUT[BANDS - 1].end;

fn significance_bytes(bands: &[Band]) -> usize {
    bands
        .iter()
        .map(|b| (b.end - b.start).div_ceil(8))
        .sum::<usize>()
        .div_ceil(8)
}

#[derive(Clone, Copy)]
struct Quantizer<'a> {
    q: u8,
    r: u8,
    gains: &'a [u8; BANDS],
}

impl<'a> Quantizer<'a> {
    // Each step reintroduces at most one bitplane in one band.
    const MAX_RANK: usize = 22 * BANDS;

    const fn from_rank(rank: usize, gains: &'a [u8; BANDS]) -> Self {
        Self {
            q: 22 - (rank / BANDS) as u8,
            r: (rank % BANDS) as u8,
            gains,
        }
    }

    fn truncation(self, band: usize) -> u8 {
        self.q
            .saturating_sub(self.gains[band] + u8::from(PRIORITY[band] < self.r))
            .min(15)
    }
}

fn main_header(height: u16, length: usize, gains: &[u8; BANDS]) -> [u8; HEADER] {
    let mut bytes = [0u8; HEADER];
    // SOC, CAP with packet raw-mode signalling, PIH with exact Lcod.
    bytes[..12].copy_from_slice(&[0xff, 0x10, 0xff, 0x50, 0, 4, 0, 0x80, 0xff, 0x12, 0, 26]);
    bytes[12..16].copy_from_slice(&(length as u32).to_be_bytes());
    bytes[16..22].copy_from_slice(&[0x35, 0x40, 0x10, 4, 7, 0x80]);
    bytes[22..24].copy_from_slice(&height.to_be_bytes());
    // One full-width column. Br=4, uniform quantization, separate sign data.
    bytes[24..36].copy_from_slice(&[0, 0, 0, 8, 3, 4, 8, 20, 0x84, 0, 0x51, 0x54]);
    // Component table, then one gain and priority per band.
    bytes[36..50].copy_from_slice(&[
        0xff, 0x13, 0, 8, 8, 0x11, 8, 0x21, 8, 0x21, 0xff, 0x14, 0, 50,
    ]);
    for (i, pair) in bytes[50..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
        *pair = [gains[i], PRIORITY[i]];
    }
    bytes
}

const fn slice_header(index: usize) -> [u8; 6] {
    [0xff, 0x20, 0, 4, 0, index as u8]
}
