//! P1 strip wire format (specification section 5.1-5.3): 12-byte header,
//! original-fragment encoding and strip-local XOR parity with implicit zero
//! padding.
//!
//! Pure functions only: no sockets, no clocks, no allocation. Buffers are
//! caller-owned and borrowed for the duration of the call.

use prism_core::bytes::read_be32;
use prism_core::protocol;
use prism_core::{Result, Status};

use crate::util::xor_into;

pub const MAGIC_0: u8 = protocol::P1_MAGIC[0];
pub const MAGIC_1: u8 = protocol::P1_MAGIC[1];
pub const HEADER_SIZE: usize = protocol::P1_HEADER_SIZE;
pub const MAX_PAYLOAD: usize = protocol::P1_MAX_PAYLOAD;
pub const MAX_PACKET: usize = protocol::P1_MAX_PACKET;
pub const MAX_STRIPS: u8 = protocol::P1_MAX_STRIPS;
pub const MAX_STRIP_SIZE: u32 = protocol::P1_MAX_STRIP_SIZE;

/// Serialized header fields of one P1 packet (5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub strip_id: u8,
    pub frag_idx: u8,
    pub picture_num: u32,
    pub strip_size: u32,
}

/// Number of original fragments for a coded strip of `strip_size` bytes
/// (5.3): `ceil(S / 1390)`. Returns 0 when the size is invalid (0 or above
/// [`MAX_STRIP_SIZE`]), which callers treat as a rejection.
#[must_use]
pub const fn frag_count(strip_size: u32) -> u8 {
    if strip_size == 0 || strip_size > MAX_STRIP_SIZE {
        return 0;
    }
    ((strip_size as usize).div_ceil(MAX_PAYLOAD)) as u8
}

/// Writes the 12-byte header into `pkt`.
pub const fn write_header(
    pkt: &mut [u8; HEADER_SIZE],
    strip_id: u8,
    frag_idx: u8,
    picture_num: u32,
    strip_size: u32,
) {
    pkt[0] = MAGIC_0;
    pkt[1] = MAGIC_1;
    pkt[2] = strip_id;
    pkt[3] = frag_idx;
    let p = picture_num.to_be_bytes();
    pkt[4] = p[0];
    pkt[5] = p[1];
    pkt[6] = p[2];
    pkt[7] = p[3];
    let s = strip_size.to_be_bytes();
    pkt[8] = s[0];
    pkt[9] = s[1];
    pkt[10] = s[2];
    pkt[11] = s[3];
}

/// Parses a header from a complete packet. Returns `None` when the packet is
/// shorter than the header or the magic does not match; length, bounds and
/// strip-size consistency are the receiver's job (5.4).
#[must_use]
pub const fn parse_header(pkt: &[u8]) -> Option<Header> {
    let Some((hdr, _)) = pkt.split_first_chunk::<HEADER_SIZE>() else {
        return None;
    };
    if hdr[0] != MAGIC_0 || hdr[1] != MAGIC_1 {
        return None;
    }
    Some(Header {
        strip_id: hdr[2],
        frag_idx: hdr[3],
        picture_num: read_be32(&[hdr[4], hdr[5], hdr[6], hdr[7]]),
        strip_size: read_be32(&[hdr[8], hdr[9], hdr[10], hdr[11]]),
    })
}

/// Length of the fragment payload for fragment `frag_idx` (`0..=N`) of a strip
/// of `strip_size` bytes. Originals carry `min(1390, S - 1390*i)`; parity
/// carries `min(S, 1390)`.
///
/// # Panics
/// Panics if `frag_idx` exceeds N.
#[must_use]
pub const fn payload_len(strip_size: u32, frag_idx: u8) -> usize {
    let n = frag_count(strip_size);
    assert!(n != 0 && frag_idx <= n, "fragment index within frag_count");
    let s = strip_size as usize;
    if frag_idx == n {
        return if s < MAX_PAYLOAD { s } else { MAX_PAYLOAD };
    }
    let rem = s - (frag_idx as usize) * MAX_PAYLOAD;
    if rem < MAX_PAYLOAD { rem } else { MAX_PAYLOAD }
}

fn validate_strip_args(strip_id: u8, strip_data: &[u8], strip_size: u32) -> Result<u8> {
    if strip_id >= MAX_STRIPS {
        return Err(Status::Invalid.into());
    }
    let n = frag_count(strip_size);
    if n == 0 || strip_data.len() < strip_size as usize {
        return Err(Status::Invalid.into());
    }
    Ok(n)
}

/// Encodes an original fragment (`0..N-1`) into `out_pkt` and returns the
/// packet length.
///
/// # Errors
/// [`Status::Invalid`] for a `strip_id` outside `0..MAX_STRIPS`, a strip size
/// outside the wire range, or a `frag_idx >= N`; [`Status::BufferTooSmall`]
/// when `out_pkt` cannot hold the packet.
pub fn encode_original(
    strip_id: u8,
    frag_idx: u8,
    picture_num: u32,
    strip_data: &[u8],
    strip_size: u32,
    out_pkt: &mut [u8],
) -> Result<usize> {
    let n = validate_strip_args(strip_id, strip_data, strip_size)?;
    if frag_idx >= n {
        return Err(Status::Invalid.into());
    }
    let offset = usize::from(frag_idx) * MAX_PAYLOAD;
    let pay_len = payload_len(strip_size, frag_idx);
    let total = HEADER_SIZE + pay_len;
    if out_pkt.len() < total {
        return Err(Status::BufferTooSmall.into());
    }
    let (hdr, rest) = out_pkt[..total]
        .split_first_chunk_mut::<HEADER_SIZE>()
        .unwrap();
    write_header(hdr, strip_id, frag_idx, picture_num, strip_size);
    rest.copy_from_slice(&strip_data[offset..offset + pay_len]);
    Ok(total)
}

/// Encodes the parity fragment (index N) into `out_pkt` and returns the packet
/// length. Parity is the XOR of the originals aligned at 1390 bytes with
/// implicit zero padding, truncated to `min(S, 1390)` bytes (5.3).
///
/// # Errors
/// Same statuses as [`encode_original`].
pub fn encode_parity(
    strip_id: u8,
    picture_num: u32,
    strip_data: &[u8],
    strip_size: u32,
    out_pkt: &mut [u8],
) -> Result<usize> {
    let n = validate_strip_args(strip_id, strip_data, strip_size)?;
    let pay_len = (strip_size as usize).min(MAX_PAYLOAD);
    let total = HEADER_SIZE + pay_len;
    if out_pkt.len() < total {
        return Err(Status::BufferTooSmall.into());
    }
    let (hdr, dst) = out_pkt[..total]
        .split_first_chunk_mut::<HEADER_SIZE>()
        .unwrap();
    write_header(hdr, strip_id, n, picture_num, strip_size);
    dst.fill(0);
    for i in 0..n {
        let offset = usize::from(i) * MAX_PAYLOAD;
        let chunk = (strip_size as usize - offset).min(pay_len);
        xor_into(dst, &strip_data[offset..offset + chunk]);
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_pattern(buf: &mut [u8], seed: u8) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i.wrapping_mul(37).wrapping_add(usize::from(seed) * 13)) as u8;
        }
    }

    #[test]
    fn frag_count_bounds_and_ceiling() {
        assert_eq!(0, frag_count(0));
        assert_eq!(0, frag_count(MAX_STRIP_SIZE + 1));
        assert_eq!(255, frag_count(MAX_STRIP_SIZE));
        assert_eq!(1, frag_count(1));
        assert_eq!(1, frag_count(1390));
        assert_eq!(2, frag_count(1391));
        assert_eq!(4, frag_count(4200));
    }

    #[test]
    fn header_layout_is_the_12_byte_big_endian_p1_header() {
        let mut pkt = [0xAAu8; MAX_PACKET];
        write_header(
            pkt.first_chunk_mut::<HEADER_SIZE>().unwrap(),
            3,
            2,
            0x0102_0304,
            0x0000_056E,
        );
        assert_eq!(b'P', pkt[0]);
        assert_eq!(b'1', pkt[1]);
        assert_eq!(3, pkt[2]);
        assert_eq!(2, pkt[3]);
        assert_eq!(&[1, 2, 3, 4], &pkt[4..8]);
        assert_eq!(&[0, 0, 0x05, 0x6E], &pkt[8..12]);
        let h = parse_header(&pkt).unwrap();
        assert_eq!(3, h.strip_id);
        assert_eq!(2, h.frag_idx);
        assert_eq!(0x0102_0304, h.picture_num);
        assert_eq!(0x056E, h.strip_size);
    }

    #[test]
    fn parse_header_rejects_short_packets_and_bad_magic() {
        let mut pkt = [0u8; MAX_PACKET];
        write_header(pkt.first_chunk_mut::<HEADER_SIZE>().unwrap(), 0, 0, 1, 100);
        assert!(parse_header(&pkt[..HEADER_SIZE - 1]).is_none());
        pkt[0] = b'X';
        assert!(parse_header(&pkt).is_none());
        pkt[0] = b'P';
        pkt[1] = b'2';
        assert!(parse_header(&pkt).is_none());
        pkt[1] = b'1';
        assert!(parse_header(&pkt).is_some());
    }

    #[test]
    fn encode_original_rejects_invalid_arguments() {
        let strip = [0x42u8];
        let mut pkt = [0u8; MAX_PACKET];
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_original(MAX_STRIPS, 0, 0, &strip, 1, &mut pkt)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_original(0, 0, 0, &strip, 0, &mut pkt)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_original(0, 1, 0, &strip, 1, &mut pkt)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_original(0, 0, 0, &strip, 2, &mut pkt)
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            encode_original(0, 0, 0, &strip, 1, &mut pkt[..HEADER_SIZE])
        );
        assert_eq!(
            Ok(HEADER_SIZE + 1),
            encode_original(0, 0, 0, &strip, 1, &mut pkt)
        );
    }

    #[test]
    fn encode_parity_rejects_invalid_arguments() {
        let strip = [0x42u8];
        let mut pkt = [0u8; MAX_PACKET];
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_parity(MAX_STRIPS, 0, &strip, 1, &mut pkt)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_parity(0, 0, &strip, 0, &mut pkt)
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            encode_parity(0, 0, &strip, 2, &mut pkt)
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            encode_parity(0, 0, &strip, 1, &mut pkt[..HEADER_SIZE])
        );
        assert_eq!(
            Ok(HEADER_SIZE + 1),
            encode_parity(0, 0, &strip, 1, &mut pkt)
        );
    }

    #[test]
    fn parity_is_the_xor_of_aligned_fragments_with_zero_padding() {
        let mut strip = [0u8; 3000];
        strip[0..1390].fill(0x11);
        strip[1390..2780].fill(0x22);
        strip[2780..3000].fill(0x33);
        let mut pkt = [0u8; MAX_PACKET];
        let len = encode_parity(1, 9, &strip, strip.len() as u32, &mut pkt).unwrap();
        assert_eq!(HEADER_SIZE + 1390, len);
        assert_eq!(3, pkt[3]);
        assert_eq!(0x11 ^ 0x22 ^ 0x33, pkt[HEADER_SIZE]);
        assert_eq!(0x11 ^ 0x22, pkt[HEADER_SIZE + 1000]);
        assert_eq!(0x33, pkt[HEADER_SIZE + 1389]);
    }

    #[test]
    fn encode_originals_round_trip_through_the_header() {
        let mut strip = [0u8; 5560];
        fill_pattern(&mut strip, 3);
        let n = frag_count(strip.len() as u32);
        assert_eq!(4, n);
        let mut pkt = [0u8; MAX_PACKET];
        for i in 0..n {
            let len = encode_original(2, i, 77, &strip, strip.len() as u32, &mut pkt).unwrap();
            let h = parse_header(&pkt[..len]).unwrap();
            assert_eq!(2, h.strip_id);
            assert_eq!(i, h.frag_idx);
            assert_eq!(77, h.picture_num);
            assert_eq!(strip.len() as u32, h.strip_size);
            assert_eq!(payload_len(strip.len() as u32, i), len - HEADER_SIZE);
            let off = usize::from(i) * MAX_PAYLOAD;
            assert_eq!(&strip[off..off + len - HEADER_SIZE], &pkt[HEADER_SIZE..len]);
        }
    }
}
