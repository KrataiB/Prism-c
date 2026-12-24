//! One contiguous NV12 plane with one common row stride for Y and UV.
use super::{V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, VtError};
use linux_raw_sys::ioctl::VIDIOC_S_PARM;
use prism_sdk::VideoFrame;

#[derive(Clone, Copy)]
pub(super) struct Layout {
    width: u16,
    height: u16,
    pitch: usize,
    pub(super) bytes: usize,
}

impl Layout {
    pub(super) fn new(width: u32, height: u32, pitch: u32, size: u32) -> Result<Self, VtError> {
        let invalid = || VtError::Unsupported("invalid V4L2 NV12 layout");
        if width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || pitch < width
        {
            return Err(invalid());
        }
        let width = u16::try_from(width).map_err(|_| invalid())?;
        let height = u16::try_from(height).map_err(|_| invalid())?;
        let pitch = pitch as usize;
        let bytes = pitch
            .checked_mul(usize::from(height) * 3 / 2)
            .filter(|&len| len <= size as usize)
            .ok_or_else(invalid)?;
        Ok(Self {
            width,
            height,
            pitch,
            bytes,
        })
    }

    pub(super) fn upload(self, input: &[u8], output: &mut [u8]) -> Result<(), VtError> {
        let w = usize::from(self.width);
        let h = usize::from(self.height);
        if input.len() != w * h * 3 / 2 || output.len() < self.bytes {
            return Err(VtError::InvalidConfig("V4L2 NV12 buffer length"));
        }
        let out = &mut output[..self.bytes];
        if self.pitch == w {
            out.copy_from_slice(input);
        } else {
            for (dst, row) in out.chunks_exact_mut(self.pitch).zip(input.chunks_exact(w)) {
                dst[..w].copy_from_slice(row);
                dst[w..].fill(0);
            }
        }
        Ok(())
    }

    pub(super) fn decode(self, mapped: &[u8], pts: u32) -> Result<VideoFrame, VtError> {
        let data = mapped
            .get(..self.bytes)
            .ok_or_else(|| VtError::Codec("short V4L2 NV12 picture".into()))?;
        let (y, uv) = data.split_at(self.pitch * usize::from(self.height));
        let mut frame = VideoFrame::blank(self.width, self.height, pts)
            .map_err(|_| VtError::InvalidConfig("V4L2 NV12 geometry"))?;
        crate::nv12::unpack(&mut frame, y, self.pitch, uv, self.pitch);
        Ok(frame)
    }
}

// v4l2_streamparm with the output member of its 200-byte union.
// Only timeperframe is nonzero on input to VIDIOC_S_PARM.
#[repr(C)]
struct StreamParams {
    type_: u32,
    capability: u32,
    outputmode: u32,
    numerator: u32,
    denominator: u32,
    rest: [u32; 46],
}

const _: () =
    assert!(std::mem::size_of::<StreamParams>() == ((VIDIOC_S_PARM >> 16) & 0x3fff) as usize);

impl StreamParams {
    fn new(fps_num: u16, fps_den: u16) -> Self {
        Self {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
            capability: 0,
            outputmode: 0,
            numerator: u32::from(fps_den),
            denominator: u32::from(fps_num),
            rest: [0; 46],
        }
    }
    fn matches(&self, fps_num: u16, fps_den: u16) -> bool {
        self.numerator != 0
            && self.denominator != 0
            && u64::from(self.numerator) * u64::from(fps_num)
                == u64::from(self.denominator) * u64::from(fps_den)
    }
}

#[allow(unsafe_code)]
pub(super) fn set_rate(fd: i32, fps_num: u16, fps_den: u16) -> Result<(), VtError> {
    let mut params = StreamParams::new(fps_num, fps_den);
    // SAFETY: fd is an open V4L2 M2M device. The writable streamparm
    // has the ABI size checked above and is valid throughout the ioctl.
    let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(VIDIOC_S_PARM), &raw mut params) };
    if rc < 0 {
        return Err(VtError::Codec(format!(
            "S_PARM: {}",
            std::io::Error::last_os_error()
        )));
    }
    if !params.matches(fps_num, fps_den) {
        return Err(VtError::Unsupported(
            "V4L2 encoder changed the requested frame interval",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_nv12_copies_visible_rows_and_bounds_the_mapping() {
        let format = Layout::new(4, 2, 6, 18).unwrap();
        let input = [1, 2, 3, 4, 5, 6, 7, 8, 11, 21, 12, 22];
        let mut mapped = [99; 20];
        format.upload(&input, &mut mapped).unwrap();
        assert_eq!(
            &mapped,
            &[
                1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0, 11, 21, 12, 22, 0, 0, 99, 99
            ]
        );
        mapped[4..6].fill(77);
        let frame = format.decode(&mapped, 750).unwrap();
        assert_eq!(frame.y, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.u, [11, 12, 11, 12]);
        assert_eq!(frame.v, [21, 22, 21, 22]);
        assert_eq!(frame.pts_90khz, 750);
        assert!(format.decode(&mapped[..17], 0).is_err());
        mapped.fill(73);
        assert!(format.upload(&input[..11], &mut mapped).is_err());
        assert!(format.upload(&input, &mut mapped[..17]).is_err());
        assert_eq!(mapped, [73; 20]);
        assert!(Layout::new(4, 2, 6, 17).is_err());
        assert!(Layout::new(4, 2, 3, 18).is_err());
        assert!(Layout::new(4, 2, u32::MAX, u32::MAX).is_err());
        assert!(Layout::new(4, 3, 4, 18).is_err());
    }

    #[test]
    fn frame_period_matches_the_requested_rational_rate() {
        let mut period = StreamParams::new(60, 1);
        assert_eq!(period.type_, V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE);
        assert_eq!((period.numerator, period.denominator), (1, 60));
        assert!(period.matches(60, 1));
        assert!(!period.matches(30, 1));
        period.numerator = 1001;
        period.denominator = 60000;
        assert!(period.matches(60_000, 1001));
        assert!(!period.matches(60, 1));
        period.denominator *= 2;
        period.numerator *= 2;
        assert!(period.matches(60_000, 1001));
        period.denominator = 0;
        assert!(!period.matches(60_000, 1001));
    }
}
