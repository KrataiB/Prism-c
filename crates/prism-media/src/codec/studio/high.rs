//! Two vertical levels with a 4:2:2 component table. The High 444.12
//! profile permits both 4:2:2 and 4:4:4. Each slice still spans 16 rows.
use super::{Band, WIDTHS, main_header};

pub(super) const HEADER: usize = 110;
pub(super) const BANDS: usize = 30;
pub(super) const PRECINCT_HEADER: usize = 13;
pub(super) const SLICE_ROWS: usize = 4;
// The last nine bands each contribute a second line. Line-specific
// storage is separate but the predictor and truncation are shared.
pub(super) const LINES: usize = 39;
pub(super) const PACKETS: [(usize, usize); 10] = [
    (0, 12),
    (12, 15),
    (15, 18),
    (18, 21),
    (21, 24),
    (24, 27),
    (27, 30),
    (30, 33),
    (33, 36),
    (36, 39),
];
pub(super) const GAIN: [u8; BANDS] = [
    3, 3, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub(super) const PRIORITY: [u8; BANDS] = [
    14, 13, 12, 9, 11, 10, 25, 24, 26, 0, 1, 2, 19, 20, 18, 23, 22, 21, 17, 15, 16, 4, 8, 5, 3, 6,
    7, 28, 27, 29,
];

pub(super) const LAYOUT: [Band; LINES] = {
    let mut layout = [Band {
        pos: 0,
        width: 0,
        start: 0,
        end: 0,
    }; LINES];
    let mut pos = [0; 3];
    let mut start = 0;
    let mut i = 0;
    while i < LINES {
        let c = i % 3;
        let width = WIDTHS[c] >> [5, 5, 4, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1][i / 3];
        let end = start + width.div_ceil(4);
        layout[i] = Band {
            pos: pos[c],
            width,
            start,
            end,
        };
        start = end;
        pos[c] += width;
        i += 1;
    }
    layout
};
pub(super) const GROUPS: usize = LAYOUT[LINES - 1].end;
pub(super) const fn band(line: usize) -> usize {
    if line < BANDS { line } else { line - 9 }
}

pub(super) fn header(height: u16, length: usize, gains: &[u8; BANDS]) -> [u8; HEADER] {
    let mut out = [0; HEADER];
    out[..50].copy_from_slice(&main_header(height, length, &super::GAIN)[..50]);
    out[16..18].copy_from_slice(&[0x4a, 0x40]);
    out[27] = 4;
    out[34] = 0x52;
    out[49] = 62;
    for (i, pair) in out[50..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
        *pair = [gains[i], PRIORITY[i]];
    }
    out
}
