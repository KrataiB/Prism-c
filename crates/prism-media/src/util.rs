//! Internal helpers shared across `prism-media` layers (P1, audio, P2.1).

/// Fixed-size fragment bitmap covering indices `0..N*8`.
#[derive(Clone, Copy)]
pub(crate) struct FragBitmap<const N: usize> {
    bits: [u8; N],
}

impl<const N: usize> Default for FragBitmap<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FragBitmap<N> {
    pub(crate) const fn new() -> Self {
        Self { bits: [0; N] }
    }

    pub(crate) fn clear(&mut self) {
        self.bits.fill(0);
    }

    pub(crate) fn get(&self, idx: usize) -> bool {
        let byte = idx >> 3;
        byte < N && (self.bits[byte] & (1 << (idx & 7))) != 0
    }

    pub(crate) fn set(&mut self, idx: usize) {
        let byte = idx >> 3;
        if byte < N {
            self.bits[byte] |= 1 << (idx & 7);
        }
    }
}

/// XORs `src` into `dst` over the overlapping prefix.
pub(crate) fn xor_into(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    for (d, &s) in dst[..n].iter_mut().zip(&src[..n]) {
        *d ^= s;
    }
}
