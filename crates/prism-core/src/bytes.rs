//! Byte-order helpers. All multi-byte wire integers are big-endian unless a
//! field says otherwise (specification 3.4).

#[must_use]
pub const fn read_be16(p: &[u8; 2]) -> u16 {
    u16::from_be_bytes(*p)
}

#[must_use]
pub const fn read_be32(p: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*p)
}

#[must_use]
pub const fn read_be64(p: &[u8; 8]) -> u64 {
    u64::from_be_bytes(*p)
}

pub const fn write_be16(p: &mut [u8; 2], v: u16) {
    *p = v.to_be_bytes();
}

pub const fn write_be32(p: &mut [u8; 4], v: u32) {
    *p = v.to_be_bytes();
}

pub const fn write_be64(p: &mut [u8; 8], v: u64) {
    *p = v.to_be_bytes();
}

/// The Noise nonce for ChaCha20-Poly1305 is a little-endian counter.
pub const fn write_le64(p: &mut [u8; 8], v: u64) {
    *p = v.to_le_bytes();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_round_trip() {
        let mut buf = [0u8; 8];
        write_be32(buf.first_chunk_mut::<4>().unwrap(), 0x0102_0304);
        assert_eq!(&buf[0..4], &[1, 2, 3, 4]);
        assert_eq!(0x0102_0304, read_be32(buf.first_chunk::<4>().unwrap()));
        write_be16(buf.first_chunk_mut::<2>().unwrap(), 0xABCD);
        assert_eq!(0xABCD, read_be16(buf.first_chunk::<2>().unwrap()));
        write_be64(&mut buf, 0x0102_0304_0506_0708);
        assert_eq!(0x0102_0304_0506_0708, read_be64(&buf));
    }

    #[test]
    fn little_endian_nonce_counter() {
        let mut buf = [0u8; 8];
        write_le64(&mut buf, 1);
        assert_eq!([1, 0, 0, 0, 0, 0, 0, 0], buf);
    }
}
