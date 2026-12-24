//! Opt-in AVC and HEVC presets. Probe the host before advertising a rendition.
use crate::{EncodedUnit, VtDecoder, VtEncoder, VtEncoderConfig, VtError, VtProfile, annexb};
use prism_sdk::{
    CodecKind, ColorMatrix, ColorRange, FrameBuffer, GeometryId, PixelFormat, VideoFormat,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveEncoderConfig {
    Avc,
    Hevc,
    Preview,
}

impl LiveEncoderConfig {
    #[must_use]
    pub const fn encoder(self) -> VtEncoderConfig {
        let (width, height, fps_num, profile, bitrate_bps) = match self {
            Self::Avc => (1920, 1080, 60, VtProfile::H264High, 48_000_000),
            Self::Hevc => (1920, 1080, 60, VtProfile::HevcMain, 38_000_000),
            Self::Preview => (640, 360, 30, VtProfile::H264High, 2_000_000),
        };
        VtEncoderConfig {
            width,
            height,
            fps_num,
            fps_den: 1,
            profile,
            bitrate_bps,
            keyframe_interval: 20,
            require_hardware: true,
        }
    }

    #[must_use]
    pub const fn format(self) -> VideoFormat {
        let cfg = self.encoder();
        VideoFormat {
            width: cfg.width as u16,
            height: cfg.height as u16,
            fps_num: cfg.fps_num,
            fps_den: 1,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
        }
    }

    /// Apply the dimensions and rate from [`Self::format`] to both stream configs.
    #[must_use]
    pub const fn codec(self) -> CodecKind {
        CodecKind::External {
            profile: self.encoder().profile.prism_profile(),
            geometry_id: GeometryId::EvenRowBoundaries,
            pixel_format: PixelFormat::Nv12,
            max_unit_bytes: 1_000_000,
        }
    }

    /// Upload one matching packed frame to a new, independently owned
    /// limited-range NV12 surface. For cameras that already provide a
    /// matching surface, pass it directly to [`LiveEncoder::encode_surface`].
    ///
    /// # Errors
    /// Rejects a different format or an allocation or upload failure.
    #[cfg(target_os = "macos")]
    pub fn prepare_surface(
        self,
        frame: &FrameBuffer,
    ) -> Result<apple_cf::iosurface::IOSurface, VtError> {
        if frame.format() != self.format() {
            return Err(VtError::InvalidConfig("live input format"));
        }
        crate::macos::prepare_live_surface(frame)
    }

    /// Open a decoder for the selected geometry.
    /// # Errors
    /// Reports unsupported dimensions.
    pub fn decoder(self) -> Result<VtDecoder, VtError> {
        let profile = self.encoder().profile;
        #[cfg(target_os = "linux")]
        {
            VtDecoder::with_dimensions(profile, self.format().width, self.format().height)
                .map(VtDecoder::require_timestamp_copy)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(VtDecoder::new(profile))
        }
    }

    /// Require synchronous round trips, including a forced refresh, on this host.
    /// This checks output, and does not establish sustained throughput.
    /// # Errors
    /// Reports unavailable controls, codec failures, delay or mismatched output.
    pub fn probe(self) -> Result<(), VtError> {
        let mut encoder = LiveEncoder::new(self)?;
        let mut decoder = self.decoder()?;
        let fmt = self.format();
        let mut sample =
            FrameBuffer::blank(fmt, 0).map_err(|_| VtError::InvalidConfig("probe format"))?;
        let (y, uv) = sample.planes_mut();
        y.fill(16);
        uv.fill(128);
        for id in 1..=3 {
            let pts = id * (90_000 / u32::from(fmt.fps_num));
            sample.set_pts_90khz(pts);
            sample.luma_mut()[0] = id as u8 + 16;
            let unit = encoder.encode(&sample, id == 3)?;
            let picture = decoder
                .decode_annexb(&unit.data, pts)?
                .ok_or(VtError::Unsupported("buffered decode"))?;
            if (picture.width, picture.height, picture.pts_90khz) != (fmt.width, fmt.height, pts) {
                return Err(VtError::Unsupported("unexpected decoder geometry or PTS"));
            }
        }
        Ok(())
    }
}

/// One encoder per rendition, owned by the capture thread. Reuse its output
/// across viewers. Supply the publisher's current IDR request for every picture.
pub struct LiveEncoder {
    preset: LiveEncoderConfig,
    encoder: VtEncoder,
    distance: u32,
}
impl LiveEncoder {
    /// # Errors
    /// Reports unsupported hardware or rejected live controls.
    pub fn new(preset: LiveEncoderConfig) -> Result<Self, VtError> {
        let cfg = preset.encoder();
        let encoder = VtEncoder::new_live(cfg)?;
        Ok(Self {
            preset,
            encoder,
            distance: cfg.keyframe_interval,
        })
    }

    /// Encode an NV12 frame. Failed refreshes are retried on the next picture.
    /// # Errors
    /// Rejects incompatible input, malformed output and ignored IDR requests.
    pub fn encode(
        &mut self,
        frame: &FrameBuffer,
        request_idr: bool,
    ) -> Result<EncodedUnit, VtError> {
        let preset = self.preset;
        self.submit(frame.pts_90khz(), request_idr, |encoder, force| {
            if frame.format() != preset.format() {
                return Err(VtError::InvalidConfig("live input format"));
            }
            encoder.encode_buffer(frame, force)
        })
    }

    /// Encode a borrowed macOS `IOSurface` without a CPU upload. The caller
    /// supplies limited-range NV12 (420v) with BT.709 colorimetry and keeps
    /// the surface stable until this synchronous call returns.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::encode`] and rejects a mismatched
    /// surface size, format or plane layout.
    #[cfg(target_os = "macos")]
    pub fn encode_surface(
        &mut self,
        surface: &apple_cf::iosurface::IOSurface,
        pts_90khz: u32,
        request_idr: bool,
    ) -> Result<EncodedUnit, VtError> {
        self.submit(pts_90khz, request_idr, |encoder, force| {
            encoder.encode_live_surface(surface, pts_90khz, force)
        })
    }

    fn submit(
        &mut self,
        pts_90khz: u32,
        request_idr: bool,
        submit: impl FnOnce(&mut VtEncoder, bool) -> Result<EncodedUnit, VtError>,
    ) -> Result<EncodedUnit, VtError> {
        let interval = self.preset.encoder().keyframe_interval;
        let force = request_idr || self.distance >= interval;
        let distance = self.distance;
        self.distance = interval;
        let mut unit = submit(&mut self.encoder, force)?;
        unit.is_idr = annexb::inspect_live(&unit.data, self.preset.encoder().profile.is_hevc())?;
        if (force && !unit.is_idr) || unit.pts_90khz != pts_90khz || unit.data.len() > 1_000_000 {
            return Err(VtError::Unsupported("live refresh, PTS or size constraint"));
        }
        self.distance = if unit.is_idr { 1 } else { distance + 1 };
        Ok(unit)
    }
}

/// Box filter every other 1080p60 input picture into a reusable 360p30 buffer.
/// The caller chooses the cadence. U and V are averaged independently.
/// # Errors
/// Rejects unexpected input or output formats before touching the destination.
pub fn preview_nv12(src: &FrameBuffer, dst: &mut FrameBuffer) -> Result<(), VtError> {
    if src.format() != LiveEncoderConfig::Avc.format()
        || dst.format() != LiveEncoderConfig::Preview.format()
    {
        return Err(VtError::InvalidConfig("preview requires live NV12 buffers"));
    }
    let (y, uv) = src.planes();
    let (out_y, out_uv) = dst.planes_mut();
    for (src_plane, dst_plane, step) in [(y, out_y, 1usize), (uv, out_uv, 2)] {
        for (rows, row) in src_plane
            .as_chunks::<5760>()
            .0
            .iter()
            .zip(dst_plane.as_chunks_mut::<640>().0)
        {
            for (x, value) in row.iter_mut().enumerate() {
                let start = (x / step) * step * 3 + x % step;
                let mut sum = 0u16;
                for offset in [start, start + 1920, start + 3840] {
                    sum += u16::from(rows[offset])
                        + u16::from(rows[offset + step])
                        + u16::from(rows[offset + 2 * step]);
                }
                *value = ((sum + 4) / 9) as u8;
            }
        }
    }
    dst.set_pts_90khz(src.pts_90khz());
    Ok(())
}
