//! Self-describing `.pxv` (Prism X Video) v1 container reader and writer.
//!
//! Layout (all multi-byte integers big-endian):
//! - Bytes `0..4`: magic `b"PXV1"`
//! - Bytes `4..6`: format version (`u16`, currently `1`)
//! - Byte `6`: pixel format (`0` = 8-bit planar YCbCr 4:2:2, `2` = NV12)
//! - Byte `7`: flags (`0`; reserved bits must be zero)
//! - Bytes `8..10`: picture width (`u16`, nonzero even)
//! - Bytes `10..12`: picture height (`u16`, nonzero even)
//! - Bytes `12..14`: `fps_num` (`u16`, nonzero)
//! - Bytes `14..16`: `fps_den` (`u16`, nonzero)
//! - Bytes `16..20`: `frame_count` (`u32`)
//! - Bytes `20..24`: `frame_bytes` (`u32`, `width * height * 2` for planar 4:2:2,
//!   `width * height * 3/2` for `nv12`)
//! - Bytes `24..32`: reserved zeros
//! - Followed by `frame_count` records: `pts_90khz: u32 BE` + `[u8; frame_bytes]`.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use prism::bytes::{read_be16, read_be32, write_be16, write_be32};
use prism::protocol::PixelFormat;

use crate::error::{Result, SdkError};
use crate::frame::VideoFrame;
use crate::{FrameBuffer, VideoFormat};

/// 4-byte container magic signature.
pub const PXV_MAGIC: [u8; 4] = *b"PXV1";
/// Current `.pxv` container version.
pub const PXV_VERSION: u16 = 1;
/// Fixed header size in bytes.
pub const PXV_HEADER_SIZE: usize = 32;
/// Per-frame timestamp prefix size (`pts_90khz: u32`).
pub const PXV_FRAME_PREFIX_SIZE: usize = 4;

/// Validated `.pxv` container header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PxvHeader {
    pub version: u16,
    pub pixfmt: PixelFormat,
    pub flags: u8,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub frame_count: u32,
    pub frame_bytes: u32,
}

impl PxvHeader {
    /// Creates a validated v1 header for 8-bit planar YCbCr 4:2:2.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when dimensions are zero/odd or fps is zero.
    pub fn new_i422(
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        frame_count: u32,
    ) -> Result<Self> {
        Self::new(
            width,
            height,
            fps_num,
            fps_den,
            frame_count,
            PixelFormat::I422,
        )
    }

    /// Creates a validated v1 header for 8-bit planar YCbCr 4:2:2 or NV12.
    ///
    /// # Errors
    /// Returns [`SdkError::InvalidConfig`] on unsupported format, invalid geometry
    /// or frame rate, or size overflow.
    pub fn new(
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        frame_count: u32,
        pixfmt: PixelFormat,
    ) -> Result<Self> {
        if !matches!(pixfmt, PixelFormat::Nv12 | PixelFormat::I422) {
            return Err(SdkError::InvalidConfig(
                "unsupported pxv pixel format (expected planar 4:2:2 or nv12)",
            ));
        }
        let format = VideoFormat::from_stream(width, height, fps_num, fps_den, pixfmt);
        let frame_bytes = u32::try_from(format.frame_bytes()?)
            .map_err(|_| SdkError::InvalidConfig("pxv frame byte size overflow"))?;
        Ok(Self {
            version: PXV_VERSION,
            pixfmt,
            flags: 0,
            width,
            height,
            fps_num,
            fps_den,
            frame_count,
            frame_bytes,
        })
    }

    /// Returns the buffer format recorded by the header with local color defaults.
    #[must_use]
    pub const fn video_format(self) -> VideoFormat {
        VideoFormat::from_stream(
            self.width,
            self.height,
            self.fps_num,
            self.fps_den,
            self.pixfmt,
        )
    }

    /// Encodes the 32-byte header.
    #[must_use]
    pub fn encode(&self) -> [u8; PXV_HEADER_SIZE] {
        let mut out = [0u8; PXV_HEADER_SIZE];
        out[0..4].copy_from_slice(&PXV_MAGIC);
        write_be16((&mut out[4..6]).try_into().unwrap(), self.version);
        out[6] = self.pixfmt as u8;
        out[7] = self.flags;
        write_be16((&mut out[8..10]).try_into().unwrap(), self.width);
        write_be16((&mut out[10..12]).try_into().unwrap(), self.height);
        write_be16((&mut out[12..14]).try_into().unwrap(), self.fps_num);
        write_be16((&mut out[14..16]).try_into().unwrap(), self.fps_den);
        write_be32((&mut out[16..20]).try_into().unwrap(), self.frame_count);
        write_be32((&mut out[20..24]).try_into().unwrap(), self.frame_bytes);
        out
    }

    /// Decodes and validates a 32-byte `.pxv` header.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] on wrong magic, version, pixel format, flags,
    /// dimensions, fps, frame byte count, or nonzero reserved bytes.
    pub fn decode(bytes: &[u8; PXV_HEADER_SIZE]) -> Result<Self> {
        if bytes[0..4] != PXV_MAGIC {
            return Err(SdkError::InvalidConfig("invalid pxv magic (expected PXV1)"));
        }
        let version = read_be16(&[bytes[4], bytes[5]]);
        if version != PXV_VERSION {
            return Err(SdkError::InvalidConfig("unsupported pxv version"));
        }
        let pixfmt = PixelFormat::from_u8(bytes[6])
            .ok_or(SdkError::InvalidConfig("unsupported pxv pixel format"))?;
        let flags = bytes[7];
        if flags != 0 {
            return Err(SdkError::InvalidConfig("unsupported pxv flags"));
        }
        if bytes[24..32] != [0u8; 8] {
            return Err(SdkError::InvalidConfig(
                "nonzero reserved bytes in pxv header",
            ));
        }
        let width = read_be16(&[bytes[8], bytes[9]]);
        let height = read_be16(&[bytes[10], bytes[11]]);
        let fps_num = read_be16(&[bytes[12], bytes[13]]);
        let fps_den = read_be16(&[bytes[14], bytes[15]]);
        let frame_count = read_be32(&[bytes[16], bytes[17], bytes[18], bytes[19]]);
        let frame_bytes = read_be32(&[bytes[20], bytes[21], bytes[22], bytes[23]]);
        let header = Self::new(width, height, fps_num, fps_den, frame_count, pixfmt)?;
        if frame_bytes != header.frame_bytes {
            return Err(SdkError::InvalidConfig(
                "pxv frame_bytes disagrees with geometry",
            ));
        }
        Ok(header)
    }

    /// Exact expected total file length in bytes, or `None` on overflow.
    #[must_use]
    pub const fn expected_file_len(&self) -> Option<u64> {
        let rec = (PXV_FRAME_PREFIX_SIZE as u64).checked_add(self.frame_bytes as u64);
        let Some(rec_len) = rec else {
            return None;
        };
        let Some(payload) = rec_len.checked_mul(self.frame_count as u64) else {
            return None;
        };
        (PXV_HEADER_SIZE as u64).checked_add(payload)
    }

    /// Frame rate as floating-point frames per second.
    #[must_use]
    pub fn fps(&self) -> f64 {
        f64::from(self.fps_num) / f64::from(self.fps_den)
    }

    /// Nominal stream duration in seconds.
    #[must_use]
    pub fn duration_secs(&self) -> f64 {
        f64::from(self.frame_count) / self.fps()
    }
}

/// Returns `true` when `path` starts with the 4-byte `PXV1` magic.
#[must_use]
pub fn is_pxv_file(path: impl AsRef<Path>) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == PXV_MAGIC
}

/// Streaming reader for `.pxv` v1 files.
pub struct PxvReader<R: Read> {
    inner: R,
    header: PxvHeader,
    frames_read: u32,
}

impl PxvReader<BufReader<File>> {
    /// Opens a `.pxv` file, validates its header and exact byte length.
    ///
    /// # Errors
    /// Returns [`SdkError`] on I/O failure, malformed header, or truncated/trailing bytes.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path).map_err(|_| SdkError::Protocol(prism::types::Status::Io))?;
        let file_len = file
            .metadata()
            .map_err(|_| SdkError::Protocol(prism::types::Status::Io))?
            .len();
        let reader = Self::from_reader(BufReader::new(file))?;
        let expected = reader
            .header
            .expected_file_len()
            .ok_or(SdkError::InvalidConfig("pxv file size overflow"))?;
        if file_len != expected {
            return Err(SdkError::InvalidConfig(
                "pxv file length does not match header frame_count",
            ));
        }
        Ok(reader)
    }
}

impl<R: Read> PxvReader<R> {
    /// Wraps any reader positioned at byte 0 of a `.pxv` stream.
    ///
    /// # Errors
    /// Returns [`SdkError`] on read error or malformed header.
    pub fn from_reader(mut inner: R) -> Result<Self> {
        let mut raw_hdr = [0u8; PXV_HEADER_SIZE];
        inner
            .read_exact(&mut raw_hdr)
            .map_err(|_| SdkError::InvalidConfig("truncated pxv header"))?;
        let header = PxvHeader::decode(&raw_hdr)?;
        Ok(Self {
            inner,
            header,
            frames_read: 0,
        })
    }

    /// Validated container header.
    #[must_use]
    pub const fn header(&self) -> PxvHeader {
        self.header
    }

    /// Reads the next frame, returning `Ok(None)` after `frame_count` frames.
    ///
    /// # Errors
    /// Returns [`SdkError`] on truncation or malformed payload.
    pub fn read_frame(&mut self) -> Result<Option<VideoFrame>> {
        if self.header.pixfmt != PixelFormat::I422 {
            return Err(SdkError::InvalidConfig(
                "use PxvReader::read_frame_buffer for NV12",
            ));
        }
        self.read_raw_frame()?
            .map(|(pts, data)| {
                VideoFrame::from_tight_i422(self.header.width, self.header.height, &data, pts)
            })
            .transpose()
    }

    /// Reads the next frame with its original PTS and the format from the header.
    ///
    /// # Errors
    /// Returns [`SdkError`] on I/O failure or truncation.
    pub fn read_frame_buffer(&mut self) -> Result<Option<FrameBuffer>> {
        self.read_raw_frame()?
            .map(|(pts, bytes)| FrameBuffer::new(self.header.video_format(), pts, bytes))
            .transpose()
    }

    fn read_raw_frame(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        if self.frames_read >= self.header.frame_count {
            return Ok(None);
        }
        let mut pts_bytes = [0u8; PXV_FRAME_PREFIX_SIZE];
        self.inner
            .read_exact(&mut pts_bytes)
            .map_err(|_| SdkError::InvalidConfig("truncated pxv frame timestamp"))?;
        let size = self.header.frame_bytes as usize;
        let mut data = Vec::with_capacity(size.min(4 * 1024 * 1024));
        self.inner
            .by_ref()
            .take(u64::from(self.header.frame_bytes))
            .read_to_end(&mut data)
            .map_err(io_to_sdk)?;
        if data.len() != size {
            return Err(SdkError::InvalidConfig("truncated pxv frame payload"));
        }
        self.frames_read += 1;
        Ok(Some((read_be32(&pts_bytes), data)))
    }

    /// Reads all remaining frames into memory.
    ///
    /// # Errors
    /// Propagates [`Self::read_frame`] errors.
    pub fn read_all(&mut self) -> Result<Vec<VideoFrame>> {
        let rem = self.header.frame_count.saturating_sub(self.frames_read) as usize;
        let mut frames = Vec::with_capacity(rem);
        while let Some(frame) = self.read_frame()? {
            frames.push(frame);
        }
        Ok(frames)
    }
}

/// Streaming writer for `.pxv` v1 files that patches `frame_count` on [`Self::finish`].
pub struct PxvWriter<W: Write + Seek> {
    inner: W,
    header: PxvHeader,
    frames_written: u32,
}

impl PxvWriter<BufWriter<File>> {
    /// Creates a new `.pxv` file on disk.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid parameters or file creation failure.
    pub fn create(
        path: impl AsRef<Path>,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
    ) -> Result<Self> {
        Self::create_with_pixel_format(path, width, height, fps_num, fps_den, PixelFormat::I422)
    }

    /// Creates a v1 recording in the selected format.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid parameters or file creation failure.
    pub fn create_with_pixel_format(
        path: impl AsRef<Path>,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        pixfmt: PixelFormat,
    ) -> Result<Self> {
        let header = PxvHeader::new(width, height, fps_num, fps_den, 0, pixfmt)?;
        let file = File::create(path).map_err(io_to_sdk)?;
        Self::write_header(BufWriter::new(file), header)
    }
}

impl<W: Write + Seek> PxvWriter<W> {
    /// Wraps a seekable writer positioned at byte 0.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid parameters or write error.
    pub fn from_writer(
        inner: W,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
    ) -> Result<Self> {
        Self::from_writer_with_pixel_format(
            inner,
            width,
            height,
            fps_num,
            fps_den,
            PixelFormat::I422,
        )
    }

    /// Wraps a seekable writer positioned at byte 0 with the selected format.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid parameters or write failure.
    pub fn from_writer_with_pixel_format(
        inner: W,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        pixfmt: PixelFormat,
    ) -> Result<Self> {
        Self::write_header(
            inner,
            PxvHeader::new(width, height, fps_num, fps_den, 0, pixfmt)?,
        )
    }

    fn write_header(mut inner: W, header: PxvHeader) -> Result<Self> {
        inner.write_all(&header.encode()).map_err(io_to_sdk)?;
        Ok(Self {
            inner,
            header,
            frames_written: 0,
        })
    }

    /// Writes one tightly packed frame record in the format declared by the header.
    ///
    /// # Errors
    /// Returns [`SdkError`] on payload size mismatch, frame count overflow, or write error.
    pub fn write_raw_frame(&mut self, pts_90khz: u32, data: &[u8]) -> Result<()> {
        self.write_parts(pts_90khz, &[data])
    }

    /// Writes one [`VideoFrame`] record.
    ///
    /// # Errors
    /// Returns [`SdkError`] on geometry mismatch or write error.
    pub fn write_frame(&mut self, frame: &VideoFrame) -> Result<()> {
        if self.header.pixfmt != PixelFormat::I422
            || frame.width != self.header.width
            || frame.height != self.header.height
        {
            return Err(SdkError::InvalidConfig(
                "frame format or dimensions disagree with pxv header",
            ));
        }
        let luma = self.header.frame_bytes as usize / 2;
        if frame.y.len() != luma || frame.u.len() != luma / 2 || frame.v.len() != luma / 2 {
            return Err(SdkError::InvalidConfig(
                "frame plane lengths disagree with pxv header",
            ));
        }
        self.write_parts(frame.pts_90khz, &[&frame.y, &frame.u, &frame.v])
    }

    /// Writes a [`FrameBuffer`] without changing its samples or PTS.
    ///
    /// # Errors
    /// Returns [`SdkError`] on format or geometry mismatch, count overflow, or write failure.
    pub fn write_frame_buffer(&mut self, frame: &FrameBuffer) -> Result<()> {
        let format = frame.format();
        if format.pixel_format != self.header.pixfmt
            || format.width != self.header.width
            || format.height != self.header.height
        {
            return Err(SdkError::InvalidConfig(
                "frame format or dimensions disagree with pxv header",
            ));
        }
        self.write_raw_frame(frame.pts_90khz(), frame.as_bytes())
    }

    fn write_parts(&mut self, pts_90khz: u32, planes: &[&[u8]]) -> Result<()> {
        if planes.iter().map(|plane| plane.len()).sum::<usize>() != self.header.frame_bytes as usize
        {
            return Err(SdkError::InvalidConfig(
                "frame byte length disagrees with pxv header",
            ));
        }
        let next_count = self
            .frames_written
            .checked_add(1)
            .ok_or(SdkError::InvalidConfig("pxv frame_count overflow"))?;
        let mut pts_bytes = [0u8; PXV_FRAME_PREFIX_SIZE];
        write_be32(&mut pts_bytes, pts_90khz);
        self.inner.write_all(&pts_bytes).map_err(io_to_sdk)?;
        for plane in planes {
            self.inner.write_all(plane).map_err(io_to_sdk)?;
        }
        self.frames_written = next_count;
        Ok(())
    }

    /// Patches the header's `frame_count`, flushes the writer, and returns the final header.
    ///
    /// # Errors
    /// Returns [`SdkError`] on seek or flush failure.
    pub fn finish(mut self) -> Result<PxvHeader> {
        self.header.frame_count = self.frames_written;
        self.inner.seek(SeekFrom::Start(0)).map_err(io_to_sdk)?;
        self.inner
            .write_all(&self.header.encode())
            .map_err(io_to_sdk)?;
        self.inner.flush().map_err(io_to_sdk)?;
        Ok(self.header)
    }
}

fn io_to_sdk(_: io::Error) -> SdkError {
    SdkError::Protocol(prism::types::Status::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn literal_pxv_v1_records_preserve_format_samples_and_pts() {
        const PLANAR: &[u8] = b"PXV1\x00\x01\x00\x00\x00\x02\x00\x02\x00\x3c\x00\x01\x00\x00\x00\x01\x00\x00\x00\x08\0\0\0\0\0\0\0\0\
            \x00\x00\x07\x15\x0a\x0b\x0c\x0d\x22\x23\xc4\xc5";
        const NV12: &[u8] = b"PXV1\x00\x01\x02\x00\x00\x02\x00\x02\x00\x3c\x00\x01\x00\x00\x00\x02\x00\x00\x00\x06\0\0\0\0\0\0\0\0\
            \x00\x00\x07\x15\x0a\x0b\x0c\x0d\x22\xc4\
            \x00\x00\x10\x35\x10\x11\x12\x13\x27\xd1";
        let mut planar = PxvReader::from_reader(PLANAR).unwrap();
        let frame = planar.read_frame().unwrap().unwrap();
        assert_eq!(
            (1813, &[10, 11, 12, 13][..], &[34, 35][..], &[196, 197][..]),
            (
                frame.pts_90khz,
                frame.y.as_slice(),
                frame.u.as_slice(),
                frame.v.as_slice()
            )
        );
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = PxvWriter::from_writer(&mut bytes, 2, 2, 60, 1).unwrap();
        writer.write_frame(&frame).unwrap();
        writer.finish().unwrap();
        assert_eq!(PLANAR, bytes.into_inner());

        let mut nv12 = PxvReader::from_reader(NV12).unwrap();
        assert_eq!(PixelFormat::Nv12, nv12.header().pixfmt);
        assert!(nv12.read_frame().is_err());
        let mut bytes = Cursor::new(Vec::new());
        let mut writer =
            PxvWriter::from_writer_with_pixel_format(&mut bytes, 2, 2, 60, 1, PixelFormat::Nv12)
                .unwrap();
        for (pts, payload) in [
            (1813, [10, 11, 12, 13, 34, 196]),
            (4149, [16, 17, 18, 19, 39, 209]),
        ] {
            let frame = nv12.read_frame_buffer().unwrap().unwrap();
            assert_eq!((pts, &payload[..]), (frame.pts_90khz(), frame.as_bytes()));
            writer.write_frame_buffer(&frame).unwrap();
        }
        assert!(nv12.read_frame_buffer().unwrap().is_none());
        writer.finish().unwrap();
        assert_eq!(NV12, bytes.into_inner());

        let mut bad = NV12.to_vec();
        bad[23] = 8;
        assert!(PxvReader::from_reader(bad.as_slice()).is_err());
        let mut short = PxvReader::from_reader(&NV12[..NV12.len() - 1]).unwrap();
        assert!(short.read_frame_buffer().unwrap().is_some());
        assert!(short.read_frame_buffer().is_err());
    }

    #[test]
    fn pxv_round_trip_preserves_header_pts_and_pixels() {
        let mut buf = Cursor::new(Vec::new());
        let mut writer = PxvWriter::from_writer(&mut buf, 16, 4, 60, 1).unwrap();
        let f0 = VideoFrame::from_tight_i422(16, 4, &[0x11u8; 16 * 4 * 2], 0).unwrap();
        let f1 = VideoFrame::from_tight_i422(16, 4, &[0x7Au8; 16 * 4 * 2], 1500).unwrap();
        writer.write_frame(&f0).unwrap();
        writer.write_frame(&f1).unwrap();
        let hdr = writer.finish().unwrap();

        assert_eq!(2, hdr.frame_count);
        assert_eq!(128, hdr.frame_bytes);
        assert_eq!(Some(32 + 2 * (4 + 128)), hdr.expected_file_len());

        let data = buf.into_inner();
        assert_eq!(&data[0..4], b"PXV1");
        let mut reader = PxvReader::from_reader(Cursor::new(data)).unwrap();
        assert_eq!(hdr, reader.header());
        let got = reader.read_all().unwrap();
        assert_eq!(vec![f0, f1], got);
        assert_eq!(None, reader.read_frame().unwrap());
    }

    #[test]
    fn pxv_decode_rejects_malformed_headers_and_truncation() {
        let good = PxvHeader::new_i422(16, 4, 50, 1, 1).unwrap().encode();
        assert!(PxvHeader::decode(&good).is_ok());

        let mut bad_magic = good;
        bad_magic[0] = b'X';
        assert!(PxvHeader::decode(&bad_magic).is_err());

        let mut bad_ver = good;
        bad_ver[5] = 2;
        assert!(PxvHeader::decode(&bad_ver).is_err());

        let mut bad_fmt = good;
        bad_fmt[6] = 1;
        assert!(PxvHeader::decode(&bad_fmt).is_err());

        let mut bad_flags = good;
        bad_flags[7] = 1;
        assert!(PxvHeader::decode(&bad_flags).is_err());

        let mut bad_reserved = good;
        bad_reserved[31] = 1;
        assert!(PxvHeader::decode(&bad_reserved).is_err());

        let mut odd_w = good;
        odd_w[9] = 15;
        assert!(PxvHeader::decode(&odd_w).is_err());

        let mut zero_fps = good;
        zero_fps[13] = 0;
        assert!(PxvHeader::decode(&zero_fps).is_err());

        let mut bad_len = good;
        bad_len[23] = 99;
        assert!(PxvHeader::decode(&bad_len).is_err());

        let mut truncated = good.to_vec();
        truncated.extend_from_slice(&[0u8; 10]);
        let mut r = PxvReader::from_reader(Cursor::new(truncated)).unwrap();
        assert!(r.read_frame().is_err());
    }
}
