//! P1 receiver (specification section 5.4-5.5): per-strip reassembly with
//! inline or caller-supplied storage, exact-once completion, and wait/bad
//! results.
//!
//! Ownership: a [`Receiver`] owns one inline buffer per strip or, with a
//! [`Reserve`] callback, takes ownership of the span provided on the first
//! validated fragment of a strip and releases it on reset. A completed strip
//! stays readable through [`Receiver::strip_out`] until the next reset.

use prism_core::{Result, Status};

use super::wire::{self, HEADER_SIZE, MAX_PACKET, MAX_PAYLOAD, MAX_STRIP_SIZE, MAX_STRIPS};
use crate::util::{FragBitmap, xor_into};

/// Outcome of feeding one packet (wire values WAIT=0, COMPLETE=1, BAD=-1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
pub enum ResultCode {
    Wait = 0,
    Complete = 1,
    Bad = -1,
}

/// One completed strip; `data` borrows the receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripOut<'a> {
    pub strip_id: u8,
    pub picture_num: u32,
    pub data: &'a [u8],
    pub repaired: bool,
}

/// Storage callback for direct reassembly (5.5). Called exactly once per
/// strip, on its first validated fragment (which may be the parity
/// datagram), with the minimum span size. Returning `None` or a shorter span
/// rejects the fragment.
pub trait Reserve {
    fn reserve(&mut self, strip_id: u8, min_size: usize) -> Option<Vec<u8>>;
}

/// Function-pointer adapter for [`Reserve`], for plain functions.
pub type ReserveFn = fn(strip_id: u8, min_size: usize) -> Option<Vec<u8>>;

impl Reserve for ReserveFn {
    fn reserve(&mut self, strip_id: u8, min_size: usize) -> Option<Vec<u8>> {
        self(strip_id, min_size)
    }
}

const STRIPS: usize = MAX_STRIPS as usize;
const INLINE_SIZE: usize = MAX_STRIP_SIZE as usize;

struct StripState {
    active: bool,
    complete: bool,
    has_parity: bool,
    uses_direct: bool,
    repaired: bool,
    frag_count: u8,
    received: u8,
    strip_size: u32,
    direct_buf: Option<Vec<u8>>,
    seen: FragBitmap<32>,
    parity: [u8; MAX_PAYLOAD],
}

impl Default for StripState {
    fn default() -> Self {
        Self {
            active: false,
            complete: false,
            has_parity: false,
            uses_direct: false,
            repaired: false,
            frag_count: 0,
            received: 0,
            strip_size: 0,
            direct_buf: None,
            seen: FragBitmap::new(),
            parity: [0; MAX_PAYLOAD],
        }
    }
}

impl StripState {
    /// Resets per-picture metadata without zeroing the 1,390-byte parity
    /// buffer (it is always overwritten before `has_parity` becomes true).
    fn reset(&mut self) {
        self.active = false;
        self.complete = false;
        self.has_parity = false;
        self.uses_direct = false;
        self.repaired = false;
        self.frag_count = 0;
        self.received = 0;
        self.strip_size = 0;
        self.direct_buf = None;
        self.seen.clear();
    }
}

pub struct Receiver {
    picture_num: u32,
    reserve: Option<Box<dyn Reserve>>,
    storage: Vec<u8>,
    strips: [StripState; STRIPS],
}

impl Receiver {
    /// Creates a receiver with inline storage.
    ///
    /// # Errors
    /// [`Status::OutOfMemory`] when the inline storage cannot be allocated.
    pub fn new() -> Result<Self> {
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(STRIPS * INLINE_SIZE)
            .map_err(|_| Status::OutOfMemory)?;
        storage.resize(STRIPS * INLINE_SIZE, 0);
        Ok(Self {
            picture_num: 0,
            reserve: None,
            storage,
            strips: std::array::from_fn(|_| StripState::default()),
        })
    }

    /// Creates a receiver that takes strip storage from `reserve`.
    #[must_use]
    pub fn with_reserve(reserve: Box<dyn Reserve>) -> Self {
        Self {
            picture_num: 0,
            reserve: Some(reserve),
            storage: Vec::new(),
            strips: std::array::from_fn(|_| StripState::default()),
        }
    }

    #[must_use]
    pub const fn picture_num(&self) -> u32 {
        self.picture_num
    }

    /// Resets per-picture state before every picture, abandoning incomplete
    /// strips and releasing reserved storage.
    pub fn reset(&mut self, picture_num: u32) {
        self.picture_num = picture_num;
        for s in &mut self.strips {
            s.reset();
        }
    }

    /// Reads back a completed strip (valid until the next reset).
    #[must_use]
    pub fn strip_out(&self, strip_id: u8) -> Option<StripOut<'_>> {
        let s = self.strips.get(usize::from(strip_id))?;
        if !s.complete {
            return None;
        }
        let len = s.strip_size as usize;
        let data: &[u8] = match &s.direct_buf {
            Some(buf) => &buf[..len],
            None => &self.storage[usize::from(strip_id) * INLINE_SIZE..][..len],
        };
        Some(StripOut {
            strip_id,
            picture_num: self.picture_num,
            data,
            repaired: s.repaired,
        })
    }

    /// Feeds one borrowed packet. A late duplicate after completion returns
    /// [`ResultCode::Wait`] and never overwrites published bytes (5.4).
    pub fn feed(&mut self, pkt: &[u8]) -> ResultCode {
        if pkt.len() < HEADER_SIZE || pkt.len() > MAX_PACKET {
            return ResultCode::Bad;
        }
        let Some(h) = wire::parse_header(pkt) else {
            return ResultCode::Bad;
        };
        let pay_len = pkt.len() - HEADER_SIZE;

        if h.strip_id >= MAX_STRIPS || h.picture_num != self.picture_num {
            return ResultCode::Bad;
        }
        let n = wire::frag_count(h.strip_size);
        if n == 0 || h.frag_idx > n || pay_len != wire::payload_len(h.strip_size, h.frag_idx) {
            return ResultCode::Bad;
        }

        let is_parity = h.frag_idx == n;
        let strip_idx = usize::from(h.strip_id);
        {
            let s = &self.strips[strip_idx];
            if s.active && s.strip_size != h.strip_size {
                return ResultCode::Bad;
            }
            if s.complete || (s.active && s.seen.get(usize::from(h.frag_idx))) {
                return ResultCode::Wait;
            }
        }

        if !self.strips[strip_idx].active {
            let reserved = match self.reserve.as_mut() {
                Some(reserve) => {
                    let need = usize::from(n) * MAX_PAYLOAD;
                    match reserve.reserve(h.strip_id, need) {
                        Some(buf) if buf.len() >= need => Some(buf),
                        _ => return ResultCode::Bad,
                    }
                }
                None => None,
            };
            let s = &mut self.strips[strip_idx];
            s.active = true;
            s.frag_count = n;
            s.strip_size = h.strip_size;
            if let Some(buf) = reserved {
                s.direct_buf = Some(buf);
                s.uses_direct = true;
            }
        }

        let s = &mut self.strips[strip_idx];
        let pay = &pkt[HEADER_SIZE..];
        if is_parity {
            s.parity[..pay_len].copy_from_slice(pay);
            s.has_parity = true;
        } else if s.uses_direct {
            let offset = usize::from(h.frag_idx) * MAX_PAYLOAD;
            s.direct_buf.as_mut().expect("direct strip reserved")[offset..offset + pay_len]
                .copy_from_slice(pay);
        } else {
            let offset = usize::from(h.frag_idx) * MAX_PAYLOAD;
            self.storage[strip_idx * INLINE_SIZE + offset..][..pay_len].copy_from_slice(pay);
        }
        s.seen.set(usize::from(h.frag_idx));
        s.received += 1;

        if s.received < s.frag_count {
            return ResultCode::Wait;
        }

        let frag_count = s.frag_count;
        let strip_size = s.strip_size;
        let missing = if s.has_parity {
            (0..frag_count).find(|&i| !s.seen.get(usize::from(i)))
        } else {
            None
        };

        let mut repaired = false;
        if let Some(missing) = missing {
            let parity_len = (strip_size as usize).min(MAX_PAYLOAD);
            let miss_off = usize::from(missing) * MAX_PAYLOAD;
            let miss_len = (strip_size as usize - miss_off)
                .min(MAX_PAYLOAD)
                .min(parity_len);
            let dest: &mut [u8] = match s.direct_buf.as_mut() {
                Some(buf) => buf,
                None => &mut self.storage[strip_idx * INLINE_SIZE..],
            };
            let mut scratch = [0u8; MAX_PAYLOAD];
            let miss_dst = &mut scratch[..miss_len];
            miss_dst.copy_from_slice(&s.parity[..miss_len]);
            for i in 0..frag_count {
                if i == missing {
                    continue;
                }
                let off = usize::from(i) * MAX_PAYLOAD;
                let chunk = (strip_size as usize - off).min(parity_len).min(miss_len);
                xor_into(miss_dst, &dest[off..off + chunk]);
            }
            dest[miss_off..miss_off + miss_len].copy_from_slice(miss_dst);
            repaired = true;
        }

        s.complete = true;
        s.repaired = repaired;
        ResultCode::Complete
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p1::wire::{MAX_PACKET, encode_original, encode_parity, frag_count};
    use prism_core::bytes::write_be32;
    use std::cell::Cell;
    use std::rc::Rc;

    fn fill_pattern(buf: &mut [u8], seed: u8) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i.wrapping_mul(37).wrapping_add(usize::from(seed) * 13)) as u8;
        }
    }

    #[test]
    fn p1_lifecycle_and_picture_number_wrap() {
        let mut rx = Receiver::new().unwrap();
        let mut pkt = [0u8; 32];
        let value = 0x42u8;
        for picture in [u32::MAX, 0, 1] {
            rx.reset(picture);
            let len = encode_original(0, 0, picture, &[value], 1, &mut pkt).unwrap();
            assert_eq!(ResultCode::Complete, rx.feed(&pkt[..len]));
            let out = rx.strip_out(0).unwrap();
            assert_eq!(picture, out.picture_num);
            assert_eq!(value, out.data[0]);
            pkt[12] = 0x99;
            assert_eq!(ResultCode::Wait, rx.feed(&pkt[..len]));
            assert_eq!(value, rx.strip_out(0).unwrap().data[0]);
        }
    }

    #[test]
    fn p1_single_loss_at_every_position_is_repaired_exactly_once() {
        let sizes = [1u32, 1389, 1390, 1391, 4000, 5560, 10001];
        let mut rx = Receiver::new().unwrap();
        let mut strip = [0u8; 12000];

        for (si, &sz) in sizes.iter().enumerate() {
            let n = frag_count(sz);
            fill_pattern(&mut strip[..sz as usize], (si + 1) as u8);
            for drop in 0..=n {
                let picture = si as u32 * 100 + u32::from(drop);
                rx.reset(picture);
                let mut pkt = [0u8; MAX_PACKET];
                let mut completions = 0u32;

                for idx in 0..=n {
                    if idx == drop {
                        continue;
                    }
                    let plen = if idx == n {
                        encode_parity(2, picture, &strip[..sz as usize], sz, &mut pkt).unwrap()
                    } else {
                        encode_original(2, idx, picture, &strip[..sz as usize], sz, &mut pkt)
                            .unwrap()
                    };
                    let r = rx.feed(&pkt[..plen]);
                    assert_ne!(ResultCode::Bad, r);
                    if r == ResultCode::Complete {
                        completions += 1;
                        let out = rx.strip_out(2).unwrap();
                        assert_eq!(2, out.strip_id);
                        assert_eq!(sz as usize, out.data.len());
                        assert_eq!(&strip[..sz as usize], out.data);
                        assert_eq!(drop < n, out.repaired);
                    }
                }
                assert_eq!(1, completions);
            }
        }
    }

    #[test]
    fn p1_double_loss_does_not_complete_duplicates_and_reorder_ignored() {
        let mut rx = Receiver::new().unwrap();
        let mut strip = [0u8; 4200];
        fill_pattern(&mut strip, 0x5A);
        let n = frag_count(strip.len() as u32);
        assert_eq!(4, n);

        let mut pkts = [[0u8; MAX_PACKET]; 5];
        let mut lens = [0usize; 5];
        for i in 0..n {
            lens[usize::from(i)] = encode_original(
                0,
                i,
                7,
                &strip,
                strip.len() as u32,
                &mut pkts[usize::from(i)],
            )
            .unwrap();
        }
        lens[usize::from(n)] =
            encode_parity(0, 7, &strip, strip.len() as u32, &mut pkts[usize::from(n)]).unwrap();

        rx.reset(7);
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[1][..lens[1]]));
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[3][..lens[3]]));
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[4][..lens[4]]));
        assert!(rx.strip_out(0).is_none());

        rx.reset(7);
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[4][..lens[4]]));
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[4][..lens[4]]));
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[3][..lens[3]]));
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[0][..lens[0]]));
        assert_eq!(ResultCode::Complete, rx.feed(&pkts[2][..lens[2]]));
        let out = rx.strip_out(0).unwrap();
        assert_eq!(&strip, out.data);
        assert!(out.repaired);
        assert_eq!(ResultCode::Wait, rx.feed(&pkts[1][..lens[1]]));
        assert_eq!(&strip, rx.strip_out(0).unwrap().data);
    }

    struct CountingReserve {
        calls: Rc<Cell<u32>>,
        last_need: Rc<Cell<usize>>,
        mode: ReserveMode,
    }

    #[derive(Clone, Copy)]
    enum ReserveMode {
        Full,
        Null,
        Short,
    }

    impl Reserve for CountingReserve {
        fn reserve(&mut self, _strip_id: u8, min_size: usize) -> Option<Vec<u8>> {
            self.calls.set(self.calls.get() + 1);
            self.last_need.set(min_size);
            match self.mode {
                ReserveMode::Full => Some(vec![0; min_size]),
                ReserveMode::Null => None,
                ReserveMode::Short => Some(vec![0; min_size.min(8)]),
            }
        }
    }

    fn counting_receiver(mode: ReserveMode) -> (Receiver, Rc<Cell<u32>>, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let last_need = Rc::new(Cell::new(0));
        let rx = Receiver::with_reserve(Box::new(CountingReserve {
            calls: calls.clone(),
            last_need: last_need.clone(),
            mode,
        }));
        (rx, calls, last_need)
    }

    #[test]
    fn p1_direct_reassembly_reserves_exactly_once() {
        let mut strip = [0u8; 3000];
        fill_pattern(&mut strip, 0x77);
        let n = frag_count(strip.len() as u32);
        let mut pkt = [0u8; MAX_PACKET];

        let (mut rx, calls, last_need) = counting_receiver(ReserveMode::Null);
        rx.reset(1);
        let plen = encode_parity(1, 1, &strip, strip.len() as u32, &mut pkt).unwrap();
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..plen]));
        assert_eq!(1, calls.get());
        assert_eq!(usize::from(n) * MAX_PAYLOAD, last_need.get());

        let (mut rx, calls, _) = counting_receiver(ReserveMode::Full);
        rx.reset(1);
        assert_eq!(ResultCode::Wait, rx.feed(&pkt[..plen]));
        assert_eq!(1, calls.get());
        for i in 1..n {
            let plen = encode_original(1, i, 1, &strip, strip.len() as u32, &mut pkt).unwrap();
            let r = rx.feed(&pkt[..plen]);
            if i + 1 == n {
                assert_eq!(ResultCode::Complete, r);
                assert_eq!(&strip, rx.strip_out(1).unwrap().data);
            } else {
                assert_eq!(ResultCode::Wait, r);
            }
        }
        assert_eq!(1, calls.get());
    }

    #[test]
    fn p1_reserve_span_smaller_than_requested_is_rejected() {
        let (mut rx, calls, _) = counting_receiver(ReserveMode::Short);
        rx.reset(0);
        let mut strip = [0u8; 2000];
        fill_pattern(&mut strip, 2);
        let mut pkt = [0u8; MAX_PACKET];
        let len = encode_original(0, 0, 0, &strip, strip.len() as u32, &mut pkt).unwrap();
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..len]));
        assert_eq!(1, calls.get());
    }

    #[test]
    fn p1_malformed_packets_are_rejected() {
        let mut rx = Receiver::new().unwrap();
        rx.reset(10);

        let mut strip = [0u8; 2000];
        fill_pattern(&mut strip, 0x33);
        let mut pkt = [0u8; MAX_PACKET];

        let plen = encode_original(0, 0, 10, &strip, strip.len() as u32, &mut pkt).unwrap();

        pkt[0] = b'X';
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..plen]));
        pkt[0] = b'P';

        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..plen - 1]));

        pkt[2] = 9;
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..plen]));
        pkt[2] = 0;

        assert_eq!(ResultCode::Wait, rx.feed(&pkt[..plen]));
        let mut pkt2 = [0u8; MAX_PACKET];
        let plen2 = encode_original(0, 1, 10, &strip, strip.len() as u32, &mut pkt2).unwrap();
        write_be32((&mut pkt2[8..12]).try_into().unwrap(), 2001);
        assert_eq!(ResultCode::Bad, rx.feed(&pkt2[..plen2]));
    }

    #[test]
    fn p1_rejects_oversized_datagrams_and_out_of_window_picture_numbers() {
        let mut rx = Receiver::new().unwrap();
        rx.reset(5);
        let strip = [0x42u8];
        let mut pkt = [0u8; MAX_PACKET + 1];

        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..HEADER_SIZE - 1]));
        assert_eq!(ResultCode::Bad, rx.feed(&pkt));

        let len = encode_original(0, 0, 6, &strip, 1, &mut pkt[..MAX_PACKET]).unwrap();
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..len]));

        encode_original(0, 0, 5, &strip, 1, &mut pkt[..MAX_PACKET]).unwrap();
        write_be32((&mut pkt[8..12]).try_into().unwrap(), 2);
        assert_eq!(ResultCode::Bad, rx.feed(&pkt[..len]));
    }

    #[test]
    fn p1_incomplete_strip_is_never_published_on_reset() {
        let mut rx = Receiver::new().unwrap();
        let mut strip = [0u8; 4200];
        fill_pattern(&mut strip, 1);
        let mut pkt = [0u8; MAX_PACKET];
        rx.reset(3);
        let len = encode_original(0, 0, 3, &strip, strip.len() as u32, &mut pkt).unwrap();
        assert_eq!(ResultCode::Wait, rx.feed(&pkt[..len]));
        assert!(rx.strip_out(0).is_none());
        rx.reset(3);
        assert_eq!(ResultCode::Wait, rx.feed(&pkt[..len]));
    }
}
