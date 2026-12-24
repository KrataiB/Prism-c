//! Video frame containers, strip views, and quality helpers.

use prism::codec::geometry::{self, StripGeom};
use prism::codec::lossless;
use prism::protocol::GeometryId;
use std::ops::Range;

use crate::FrameBuffer;
use crate::error::{Result, SdkError};

pub(crate) fn nv12_strip_ranges(strip_id: u8) -> Result<(Range<usize>, Range<usize>)> {
    let g = geometry::strip_geom(GeometryId::EvenRowBoundaries, strip_id)?;
    let w = usize::from(geometry::WIDTH_1080P);
    let y = usize::from(g.row_start) * w..usize::from(g.row_end) * w;
    let uv = y.start / 2..y.end / 2;
    Ok((y, uv))
}

/// Owned 8-bit planar YCbCr 4:2:2 picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u16,
    pub height: u16,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub pts_90khz: u32,
}

impl VideoFrame {
    /// Creates a tightly packed 8-bit planar 4:2:2 frame after validating plane sizes.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when dimensions are zero/odd or any plane length disagrees.
    pub fn from_planes(
        width: u16,
        height: u16,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        pts_90khz: u32,
    ) -> Result<Self> {
        if width == 0 || height == 0 || (width & 1) != 0 || (height & 1) != 0 {
            return Err(SdkError::InvalidConfig(
                "frame width and height must be nonzero and even",
            ));
        }
        let w = usize::from(width);
        let h = usize::from(height);
        let cw = w / 2;
        if y.len() != w * h || u.len() != cw * h || v.len() != cw * h {
            return Err(SdkError::InvalidConfig(
                "plane byte lengths do not match 4:2:2 geometry",
            ));
        }
        Ok(Self {
            width,
            height,
            y,
            u,
            v,
            pts_90khz,
        })
    }

    /// Creates a frame from tightly packed `Y || U || V` bytes.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when dimensions or buffer length do not match 4:2:2.
    pub fn from_tight_i422(width: u16, height: u16, data: &[u8], pts_90khz: u32) -> Result<Self> {
        let w = usize::from(width);
        let h = usize::from(height);
        let cw = w / 2;
        let y_len = w * h;
        let c_len = cw * h;
        if data.len() != y_len + 2 * c_len {
            return Err(SdkError::InvalidConfig(
                "raw planar 4:2:2 buffer length mismatch",
            ));
        }
        Self::from_planes(
            width,
            height,
            data[..y_len].to_vec(),
            data[y_len..][..c_len].to_vec(),
            data[y_len + c_len..][..c_len].to_vec(),
            pts_90khz,
        )
    }

    /// Serializes the frame as tightly packed `Y || U || V`.
    #[must_use]
    pub fn to_tight_i422(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.y.len() + self.u.len() + self.v.len());
        out.extend_from_slice(&self.y);
        out.extend_from_slice(&self.u);
        out.extend_from_slice(&self.v);
        out
    }

    /// Allocates a zero-initialized frame of the given even dimensions.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when dimensions are zero or odd.
    pub fn blank(width: u16, height: u16, pts_90khz: u32) -> Result<Self> {
        if width == 0 || height == 0 || (width & 1) != 0 || (height & 1) != 0 {
            return Err(SdkError::InvalidConfig(
                "frame width and height must be nonzero and even",
            ));
        }
        let w = usize::from(width);
        let h = usize::from(height);
        let cw = w / 2;
        Ok(Self {
            width,
            height,
            y: vec![0u8; w * h],
            u: vec![0u8; cw * h],
            v: vec![0u8; cw * h],
            pts_90khz,
        })
    }

    /// Generates a deterministic 1080p color-bar test frame with motion controlled by `frame_idx`.
    #[must_use]
    pub fn synthetic_1080p(frame_idx: u32) -> Self {
        let w = usize::from(geometry::WIDTH_1080P);
        let h = usize::from(geometry::HEIGHT_1080P);
        let cw = w / 2;
        // The luma and chroma bars repeat after at most 256 bars. Reduce
        // the shift before adding a column on 32-bit targets.
        let shift = (frame_idx.wrapping_mul(16) % (240 * 256)) as usize;
        let mut y = vec![0u8; w * h];
        let mut u = vec![0u8; cw * h];
        let mut v = vec![0u8; cw * h];
        for r in 0..h {
            for c in 0..w {
                let bar = ((((c + shift) / 240) * 28) & 0xFF) as u8;
                y[r * w + c] = bar.wrapping_add(((c ^ r) & 3) as u8);
            }
            for c in 0..cw {
                u[r * cw + c] = (100 + (((c + shift / 2) / 120) * 16) + (c & 3)) as u8;
                v[r * cw + c] = (128 + (((c + shift / 2) / 120) * 8) + (r & 3)) as u8;
            }
        }
        Self {
            width: geometry::WIDTH_1080P,
            height: geometry::HEIGHT_1080P,
            y,
            u,
            v,
            pts_90khz: frame_idx.wrapping_mul(1500),
        }
    }

    /// Generate the deterministic Studio fidelity scene. It adds a moving
    /// ramp, seeded luma noise and a bright grid to [`Self::synthetic_1080p`].
    /// The time base is 90 kHz at 60 frames per second.
    #[must_use]
    pub fn synthetic_detail_1080p(frame_idx: u32) -> Self {
        let mut picture = Self::synthetic_1080p(frame_idx);
        let mut state = 37_u32;
        let shift = (frame_idx as usize % (41 * 210)) * 11;
        for (i, y) in picture.y.iter_mut().enumerate() {
            let (x, row) = (i % 1920, i / 1920);
            let offset = x + shift;
            if (340..660).contains(&row) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *y = 16 + ((offset + row * 2) % 210) as u8 + (state >> 29) as u8;
            } else if row > 800 && (offset % 41 < 3 || row % 37 < 3) {
                *y = 235;
            }
        }
        picture
    }

    /// Borrows the three planar slices of strip `strip_id`.
    ///
    /// # Errors
    /// Propagates [`geometry::strip_geom`] validation errors.
    pub fn strip_view(
        &self,
        geom_id: GeometryId,
        strip_id: u8,
    ) -> Result<(StripGeom, lossless::Strip<'_>)> {
        let g = geometry::strip_geom(geom_id, strip_id)?;
        let w = usize::from(self.width);
        let cw = w / 2;
        let row = usize::from(g.row_start);
        let h = usize::from(g.height);
        Ok((
            g,
            lossless::Strip {
                width: self.width,
                height: g.height,
                y: &self.y[row * w..][..h * w],
                u: &self.u[row * cw..][..h * cw],
                v: &self.v[row * cw..][..h * cw],
                y_stride: w,
                u_stride: cw,
                v_stride: cw,
            },
        ))
    }

    pub(crate) fn strip_view_mut(
        &mut self,
        geom_id: GeometryId,
        strip_id: u8,
    ) -> Result<(StripGeom, lossless::StripMut<'_>)> {
        let g = geometry::strip_geom(geom_id, strip_id)?;
        let w = usize::from(self.width);
        let cw = w / 2;
        let row = usize::from(g.row_start);
        let h = usize::from(g.height);
        Ok((
            g,
            lossless::StripMut {
                width: self.width,
                height: g.height,
                y: &mut self.y[row * w..][..h * w],
                u: &mut self.u[row * cw..][..h * cw],
                v: &mut self.v[row * cw..][..h * cw],
                y_stride: w,
                u_stride: cw,
                v_stride: cw,
            },
        ))
    }

    /// Copies a decoded strip into this frame at the strip's row boundaries.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when the strip dimensions disagree with this frame.
    pub fn write_strip(
        &mut self,
        geom_id: GeometryId,
        strip_id: u8,
        strip: &DecodedStrip,
    ) -> Result<()> {
        let g = geometry::strip_geom(geom_id, strip_id)?;
        let w = usize::from(self.width);
        let cw = w / 2;
        let row = usize::from(g.row_start);
        let h = usize::from(g.height);
        if strip.width != self.width
            || strip.height != g.height
            || strip.y.len() != h * w
            || strip.u.len() != h * cw
            || strip.v.len() != h * cw
        {
            return Err(SdkError::InvalidConfig("decoded strip geometry mismatch"));
        }
        self.y[row * w..][..h * w].copy_from_slice(&strip.y);
        self.u[row * cw..][..h * cw].copy_from_slice(&strip.u);
        self.v[row * cw..][..h * cw].copy_from_slice(&strip.v);
        Ok(())
    }

    /// Computes `(psnr_y, psnr_u, psnr_v)` in dB and total byte mismatches against `reference`.
    /// Exact matches return `f64::INFINITY` per plane and `0` byte mismatches.
    #[must_use]
    pub fn quality_against(&self, reference: &Self) -> (f64, f64, f64, usize) {
        let (py, ey) = plane_psnr(&self.y, &reference.y);
        let (pu, eu) = plane_psnr(&self.u, &reference.u);
        let (pv, ev) = plane_psnr(&self.v, &reference.v);
        (py, pu, pv, ey + eu + ev)
    }
}

fn plane_psnr(got: &[u8], orig: &[u8]) -> (f64, usize) {
    let mut sq_err = 0.0f64;
    let mut mismatches = 0usize;
    for (&a, &b) in got.iter().zip(orig.iter()) {
        if a != b {
            mismatches += 1;
            let d = f64::from(i32::from(a) - i32::from(b));
            sq_err += d * d;
        }
    }
    if mismatches == 0 {
        (f64::INFINITY, 0)
    } else {
        #[allow(clippy::cast_precision_loss)]
        let mse = sq_err / got.len().max(1) as f64;
        (10.0 * (255.0 * 255.0 / mse).log10(), mismatches)
    }
}

/// One decoded horizontal strip delivered as soon as its datagrams finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStrip {
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub strip_id: u8,
    pub is_idr: bool,
    pub repaired: bool,
    pub last_strip: bool,
    pub width: u16,
    pub height: u16,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub decode_ns: u64,
}

/// Reassembled video frame with its transport timing and strip completeness.
#[derive(Clone, Debug)]
pub struct ReceivedFrame<F = VideoFrame> {
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub frame: F,
    pub completed_mask: u64,
    pub repaired_strips: u8,
    pub completed_strips: u8,
    pub expected_strips: u8,
    /// Decode work in nanoseconds, summed across parallel strip tasks.
    pub total_decode_ns: u64,
    /// Monotonic time when strip 0 completed reassembly (before frame decode when batched).
    pub first_strip_at: Option<std::time::Instant>,
}

/// Reassembled packed frame produced by [`crate::Receiver::recv_frame_buffer`].
pub type ReceivedFrameBuffer = ReceivedFrame<FrameBuffer>;

impl<F> ReceivedFrame<F> {
    /// Returns `true` when every strip of the frame arrived or was repaired by FEC.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.completed_strips == self.expected_strips
    }

    pub(crate) fn map_buffer<T>(
        self,
        map: impl FnOnce(F) -> Result<T>,
    ) -> Result<ReceivedFrame<T>> {
        Ok(ReceivedFrame {
            frame_id: self.frame_id,
            pts_90khz: self.pts_90khz,
            frame: map(self.frame)?,
            completed_mask: self.completed_mask,
            repaired_strips: self.repaired_strips,
            completed_strips: self.completed_strips,
            expected_strips: self.expected_strips,
            total_decode_ns: self.total_decode_ns,
            first_strip_at: self.first_strip_at,
        })
    }
}
