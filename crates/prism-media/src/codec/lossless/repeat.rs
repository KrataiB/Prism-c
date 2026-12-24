//! Within-plane reuse for short, repeating patterns in graphics and still
//! regions. The row codec depends on the preceding samples and, in T4,
//! the preceding tags. Both must agree before replaying any bytes.
use super::{BLOCK_SAMPLES, PlaneSpec, WIDTH_1080P};
use std::ops::Range;

const MAX_BLOCKS: usize = WIDTH_1080P as usize / BLOCK_SAMPLES;
const DEPTH: usize = 9;

#[derive(Default)]
struct Entry {
    end: usize,
    tags: [u8; MAX_BLOCKS],
}

#[derive(Default)]
pub(super) struct Rows {
    entries: [Entry; DEPTH],
}

impl Rows {
    /// Record the preceding row even after a replay. Candidate rows
    /// always have a real predecessor. The first row of each plane has
    /// a special zero predictor and is never used as a candidate.
    pub(super) fn find(
        &mut self,
        row: usize,
        pos: usize,
        tags: &mut [u8],
        plane: &[u8],
        spec: PlaneSpec,
        same: impl Fn(usize, Range<usize>) -> bool,
    ) -> Option<(usize, Range<usize>)> {
        if row == 0 || tags.len() > MAX_BLOCKS {
            return None;
        }
        let preceding = &mut self.entries[(row - 1) % DEPTH];
        preceding.end = pos;
        preceding.tags[..tags.len()].copy_from_slice(tags);
        let samples = |index: usize| &plane[index * spec.stride..][..usize::from(spec.width)];
        for distance in [1, 2, 3, 4, 8] {
            if row <= distance {
                break;
            }
            let index = row - distance;
            let before = &self.entries[(index - 1) % DEPTH];
            let after = &self.entries[index % DEPTH];
            let range = before.end..after.end;
            if before.tags[..tags.len()] == *tags
                && samples(index - 1) == samples(row - 1)
                && same(index, range.clone())
            {
                tags.copy_from_slice(&after.tags[..tags.len()]);
                return Some((index, range));
            }
        }
        None
    }
}
