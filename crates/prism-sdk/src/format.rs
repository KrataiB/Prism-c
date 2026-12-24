//! Application video buffer formats. Color metadata is local to the application
//! or codec bitstream and is not carried by the Prism packet header.

use crate::{CodecProfile, PixelFormat, Result, SdkError};

/// Color primaries and YCbCr matrix used by the application or codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt709,
    Bt2020,
}

/// Numeric sample range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRange {
    Limited,
    Full,
}

/// Video format and nominal frame rate. P010 and P210 samples are little-endian
/// 16-bit words with ten significant bits in the high bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub pixel_format: PixelFormat,
    pub color_matrix: ColorMatrix,
    pub color_range: ColorRange,
}

/// Owned, tightly packed YUV buffer in one of the SDK pixel formats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameBuffer {
    format: VideoFormat,
    pts_90khz: u32,
    bytes: Vec<u8>,
    luma_len: usize,
}

impl FrameBuffer {
    /// Validates geometry and takes ownership of the provided sample bytes.
    /// Planar 4:2:2 stores Y, U, V. Bi-planar formats store Y followed by UV.
    ///
    /// # Errors
    /// Returns an invalid configuration error for invalid dimensions,
    /// frame rate, or a buffer length that disagrees with the format.
    pub fn new(format: VideoFormat, pts_90khz: u32, bytes: Vec<u8>) -> Result<Self> {
        let (luma_len, total) = format.buffer_lengths()?;
        if total != bytes.len() {
            return Err(SdkError::InvalidConfig(
                "video buffer length disagrees with format",
            ));
        }
        Ok(Self {
            format,
            pts_90khz,
            bytes,
            luma_len,
        })
    }

    /// Allocates a zero-initialized frame with the given format and PTS.
    ///
    /// # Errors
    /// Returns an invalid configuration error for invalid geometry or frame rate.
    pub fn blank(format: VideoFormat, pts_90khz: u32) -> Result<Self> {
        let (luma_len, total) = format.buffer_lengths()?;
        Ok(Self {
            format,
            pts_90khz,
            bytes: vec![0; total],
            luma_len,
        })
    }

    /// Borrows the tightly packed frame bytes in storage order.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Borrow writable luma and chroma storage without changing the layout.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        self.bytes.split_at_mut(self.luma_len)
    }

    /// Format of the stored samples.
    #[must_use]
    pub const fn format(&self) -> VideoFormat {
        self.format
    }

    /// Presentation time in the stream's 90 kHz clock.
    #[must_use]
    pub const fn pts_90khz(&self) -> u32 {
        self.pts_90khz
    }

    /// Borrows luma and chroma bytes for the lifetime of this buffer.
    #[must_use]
    pub fn planes(&self) -> (&[u8], &[u8]) {
        self.bytes.split_at(self.luma_len)
    }
    /// Updates the presentation timestamp when reusing this frame's allocation.
    pub fn set_pts_90khz(&mut self, pts_90khz: u32) {
        self.pts_90khz = pts_90khz;
    }

    /// Borrows the writable luma samples without changing plane geometry.
    pub fn luma_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.luma_len]
    }
}

impl VideoFormat {
    pub(crate) const fn from_stream(
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        pixel_format: PixelFormat,
    ) -> Self {
        Self {
            width,
            height,
            fps_num,
            fps_den,
            pixel_format,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
        }
    }

    /// Byte length of a tightly packed frame in this format.
    ///
    /// # Errors
    /// Returns an invalid configuration error for invalid geometry, frame rate, or size overflow.
    pub fn frame_bytes(self) -> Result<usize> {
        self.buffer_lengths().map(|(_, total)| total)
    }

    fn buffer_lengths(self) -> Result<(usize, usize)> {
        let format = self;
        let w = usize::from(format.width);
        let h = usize::from(format.height);
        if w == 0
            || h == 0
            || !w.is_multiple_of(2)
            || !h.is_multiple_of(2)
            || format.fps_num == 0
            || format.fps_den == 0
        {
            return Err(SdkError::InvalidConfig(
                "invalid video format geometry or frame rate",
            ));
        }
        let (bytes_per_sample, chroma_height) = match format.pixel_format {
            PixelFormat::I422 => (1, h),
            PixelFormat::Nv12 => (1, h / 2),
            PixelFormat::P010Le => (2, h / 2),
            PixelFormat::P210Le => (2, h),
        };
        let row = w * bytes_per_sample;
        let luma_len = row.checked_mul(h);
        let total = row.checked_mul(h + chroma_height);
        luma_len
            .zip(total)
            .ok_or(SdkError::InvalidConfig("video buffer size overflow"))
    }
}

/// An encode/decode probe result for a specific profile and format.
/// A single successful picture does not verify sustained frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamCapabilities {
    pub profile: CodecProfile,
    pub format: VideoFormat,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_formats_preserve_plane_sizes_and_samples() {
        let mut format = VideoFormat {
            width: 8,
            height: 4,
            fps_num: 60,
            fps_den: 1,
            pixel_format: PixelFormat::P210Le,
            color_matrix: ColorMatrix::Bt2020,
            color_range: ColorRange::Full,
        };
        for (pixel_format, luma, chroma) in [
            (PixelFormat::I422, 32, 32),
            (PixelFormat::Nv12, 32, 16),
            (PixelFormat::P010Le, 64, 32),
            (PixelFormat::P210Le, 64, 64),
        ] {
            format.pixel_format = pixel_format;
            assert!(FrameBuffer::new(format, 0, vec![0; luma + chroma - 1]).is_err());
            let buffer = FrameBuffer::new(format, 1500, vec![0x40; luma + chroma]).unwrap();
            let (y, uv) = buffer.planes();
            assert_eq!((&vec![0x40; luma][..], &vec![0x40; chroma][..]), (y, uv));
            assert_eq!(format, buffer.format());
            assert_eq!(1500, buffer.pts_90khz());
        }
    }
}
