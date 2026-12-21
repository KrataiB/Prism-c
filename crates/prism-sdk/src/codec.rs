//! Codec trait and pure-Rust strip encoders/decoders (`Raw`, `L2`, `L3`, `T4`, and `JpegXs`).

use prism::codec::geometry::{self, LosslessCodec, StripGeom};
use prism::codec::lossless;
use prism::protocol::{CodecProfile, GeometryId, PixelFormat};

use crate::config::CodecKind;
use crate::error::{Result, SdkError};
use crate::frame::VideoFrame;

/// Pure-Rust strip encoder/decoder backend used by [`crate::Sender`] and [`crate::Receiver`].
pub trait VideoCodec: Send + Sync {
    /// Wire [`CodecProfile`] identifier.
    fn profile(&self) -> CodecProfile;
    /// Strip row table identifier.
    fn geometry_id(&self) -> GeometryId;
    /// Negotiated pixel format identifier carried in P3 `VIDEO_FORMAT`.
    fn pixel_format(&self) -> PixelFormat {
        PixelFormat::Yuv422p
    }
    /// Number of strips per video frame (`9` for strip codecs, `1` for whole-frame access units).
    fn strip_count(&self) -> u8 {
        geometry::STRIPS_1080P
    }
    /// Whether this codec uses inter-frame prediction and requires `report_decode`.
    fn is_inter_coded(&self) -> bool {
        false
    }
    /// Worst-case encoded byte length of one 1080p strip.
    fn max_strip_size(&self) -> u32;
    /// Encodes one horizontal strip into `out` and returns the coded byte count.
    ///
    /// # Errors
    /// [`SdkError::Codec`] or [`SdkError::Protocol`] when input or output capacity is invalid.
    fn encode_strip(
        &self,
        strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
    ) -> Result<usize>;
    /// Encodes using reusable lossless scratch buffers when the backend supports it.
    ///
    /// # Errors
    /// Propagates the codec's encode errors.
    fn encode_with_scratch(
        &self,
        strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
        _scratch: &mut lossless::Scratch,
    ) -> Result<usize> {
        self.encode_strip(strip_id, strip, out)
    }

    /// Decodes directly into writable 4:2:2 planes when supported.
    ///
    /// # Errors
    /// Returns a codec error on invalid compressed input and a configuration
    /// error for incompatible output planes.
    fn decode_into(
        &self,
        strip_id: u8,
        geom: StripGeom,
        data: &[u8],
        out: lossless::StripMut<'_>,
        _scratch: &mut lossless::Scratch,
    ) -> Result<()> {
        let (y, u, v) = self.decode_strip(strip_id, geom, out.width, data)?;
        let planes = [
            (out.y, out.y_stride, y.as_slice(), usize::from(out.width)),
            (
                out.u,
                out.u_stride,
                u.as_slice(),
                usize::from(out.width / 2),
            ),
            (
                out.v,
                out.v_stride,
                v.as_slice(),
                usize::from(out.width / 2),
            ),
        ];
        copy_strip_planes(out.width, out.height, planes)
    }

    /// Decodes one completed horizontal strip payload into tightly packed 4:2:2 planes.
    ///
    /// # Errors
    /// [`SdkError::Codec`] or [`SdkError::Protocol`] when the bitstream is invalid.
    fn decode_strip(
        &self,
        strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)>;
}

type DestinationPlane<'a, 'b> = (&'a mut [u8], usize, &'b [u8], usize);

fn copy_strip_planes(width: u16, height: u16, planes: [DestinationPlane<'_, '_>; 3]) -> Result<()> {
    let h = usize::from(height);
    if width == 0
        || !width.is_multiple_of(2)
        || h == 0
        || planes.iter().any(|(destination, stride, source, row)| {
            stride < row
                || stride
                    .checked_mul(h)
                    .is_none_or(|len| len > destination.len())
                || row * h != source.len()
        })
    {
        return Err(SdkError::InvalidConfig("invalid destination strip layout"));
    }
    for (destination, stride, source, row) in planes {
        for (dst, src) in destination
            .chunks_exact_mut(stride)
            .zip(source.chunks_exact(row))
        {
            dst[..row].copy_from_slice(src);
        }
    }
    Ok(())
}

/// Uncompressed planar 4:2:2 strip passthrough codec.
#[derive(Clone, Copy, Debug, Default)]
pub struct RawCodec;

impl VideoCodec for RawCodec {
    fn profile(&self) -> CodecProfile {
        CodecProfile::Raw
    }

    fn geometry_id(&self) -> GeometryId {
        GeometryId::Standard
    }

    fn max_strip_size(&self) -> u32 {
        144 * (u32::from(geometry::WIDTH_1080P) + 2 * u32::from(geometry::CHROMA_WIDTH_1080P))
    }

    fn encode_strip(
        &self,
        _strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
    ) -> Result<usize> {
        let w = usize::from(strip.width);
        let cw = w / 2;
        let h = usize::from(strip.height);
        let total = h * (w + 2 * cw);
        out.clear();
        out.reserve(total);
        for r in 0..h {
            out.extend_from_slice(&strip.y[r * strip.y_stride..][..w]);
        }
        for r in 0..h {
            out.extend_from_slice(&strip.u[r * strip.u_stride..][..cw]);
        }
        for r in 0..h {
            out.extend_from_slice(&strip.v[r * strip.v_stride..][..cw]);
        }
        Ok(total)
    }

    fn decode_into(
        &self,
        _strip_id: u8,
        geom: StripGeom,
        data: &[u8],
        out: lossless::StripMut<'_>,
        _scratch: &mut lossless::Scratch,
    ) -> Result<()> {
        let width = usize::from(out.width);
        let height = usize::from(geom.height);
        if width == 0
            || !width.is_multiple_of(2)
            || height == 0
            || geom.height != out.height
            || width
                .checked_mul(height)
                .and_then(|luma| luma.checked_mul(2))
                != Some(data.len())
        {
            return Err(SdkError::InvalidConfig("invalid raw strip layout"));
        }
        let (y, uv) = data.split_at(width * height);
        let (u, v) = uv.split_at(width * height / 2);
        let planes = [
            (out.y, out.y_stride, y, width),
            (out.u, out.u_stride, u, width / 2),
            (out.v, out.v_stride, v, width / 2),
        ];
        copy_strip_planes(out.width, out.height, planes)
    }

    fn decode_strip(
        &self,
        _strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let w = usize::from(width);
        let cw = w / 2;
        let h = usize::from(geom.height);
        let y_sz = h * w;
        let c_sz = h * cw;
        if data.len() != y_sz + 2 * c_sz {
            return Err(SdkError::Codec("raw strip byte length mismatch".to_owned()));
        }
        Ok((
            data[..y_sz].to_vec(),
            data[y_sz..][..c_sz].to_vec(),
            data[y_sz + c_sz..][..c_sz].to_vec(),
        ))
    }
}

/// Adapter for Prism's native lossless strip codecs (`L2`, `L3`, `T4`).
#[derive(Clone, Copy, Debug)]
pub struct LosslessAdapter {
    profile: CodecProfile,
    codec: LosslessCodec,
    pixel_format: PixelFormat,
}

impl LosslessAdapter {
    /// Constructs an adapter for `L2`, `L3`, or `T4`.
    #[must_use]
    pub const fn new(profile: CodecProfile, codec: LosslessCodec) -> Self {
        Self {
            profile,
            codec,
            pixel_format: PixelFormat::Yuv422p,
        }
    }
}

impl VideoCodec for LosslessAdapter {
    fn profile(&self) -> CodecProfile {
        self.profile
    }

    fn geometry_id(&self) -> GeometryId {
        match self.pixel_format {
            PixelFormat::Nv12 => GeometryId::Standard,
            _ => geometry::geometry_for_profile(self.profile),
        }
    }

    fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    fn max_strip_size(&self) -> u32 {
        match self.pixel_format {
            PixelFormat::Nv12 => geometry::T4_NV12_MAX_STRIP_BYTES as u32,
            _ => geometry::lossless_max_bytes(self.codec) as u32,
        }
    }

    fn encode_strip(
        &self,
        strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
    ) -> Result<usize> {
        self.encode_with_scratch(strip_id, strip, out, &mut lossless::Scratch::default())
    }

    fn encode_with_scratch(
        &self,
        strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
        scratch: &mut lossless::Scratch,
    ) -> Result<usize> {
        let cap = geometry::lossless_max_bytes(self.codec);
        out.resize(cap, 0);
        let n = lossless::encode_with_scratch(self.codec, strip_id, strip, out, scratch)?;
        out.truncate(n);
        Ok(n)
    }

    fn decode_into(
        &self,
        strip_id: u8,
        _geom: StripGeom,
        data: &[u8],
        out: lossless::StripMut<'_>,
        scratch: &mut lossless::Scratch,
    ) -> Result<()> {
        lossless::decode_with_scratch(self.codec, strip_id, data, out, scratch)?;
        Ok(())
    }

    fn decode_strip(
        &self,
        strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let w = usize::from(width);
        let cw = w / 2;
        let h = usize::from(geom.height);
        let mut y = vec![0u8; h * w];
        let mut u = vec![0u8; h * cw];
        let mut v = vec![0u8; h * cw];
        lossless::decode(
            self.codec,
            strip_id,
            data,
            lossless::StripMut {
                width,
                height: geom.height,
                y: &mut y,
                u: &mut u,
                v: &mut v,
                y_stride: w,
                u_stride: cw,
                v_stride: cw,
            },
        )?;
        Ok((y, u, v))
    }
}

/// Pure-Rust JPEG XS (ISO/IEC 21122) 4:2:2 intra-frame strip codec.
#[cfg(feature = "jpegxs")]
#[derive(Clone, Copy, Debug)]
pub struct JpegXsCodec {
    cfg: crate::config::JpegXsConfig,
}

#[cfg(feature = "jpegxs")]
impl JpegXsCodec {
    /// Creates a JPEG XS codec backend with validated parameters.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when decomposition levels are out of range.
    pub const fn new(cfg: crate::config::JpegXsConfig) -> Result<Self> {
        if cfg.levels_x > 5 || cfg.levels_y > 2 {
            return Err(SdkError::InvalidConfig(
                "JPEG XS levels must satisfy levels_x <= 5 and levels_y <= 2",
            ));
        }
        Ok(Self { cfg })
    }
}

#[cfg(feature = "jpegxs")]
impl VideoCodec for JpegXsCodec {
    fn profile(&self) -> CodecProfile {
        CodecProfile::JpegXs422
    }

    fn geometry_id(&self) -> GeometryId {
        GeometryId::Standard
    }

    fn max_strip_size(&self) -> u32 {
        geometry::T3_MAX_STRIP_BYTES as u32
    }

    fn encode_strip(
        &self,
        _strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
    ) -> Result<usize> {
        use oxideav_jpegxs::{
            EncodeOptions, JpegXsImage, JpegXsPixelFormat, Plane, Quantizer, Weights,
        };
        let w = usize::from(strip.width);
        let cw = w / 2;
        let h = usize::from(strip.height);
        let mut y = Vec::with_capacity(h * w);
        let mut u = Vec::with_capacity(h * cw);
        let mut v = Vec::with_capacity(h * cw);
        for r in 0..h {
            y.extend_from_slice(&strip.y[r * strip.y_stride..][..w]);
            u.extend_from_slice(&strip.u[r * strip.u_stride..][..cw]);
            v.extend_from_slice(&strip.v[r * strip.v_stride..][..cw]);
        }
        let img = JpegXsImage::new(
            u32::from(strip.width),
            u32::from(strip.height),
            JpegXsPixelFormat::Yuv422P,
            vec![Plane::new(w, y), Plane::new(cw, u), Plane::new(cw, v)],
        )
        .map_err(|e| SdkError::Codec(e.to_string()))?;
        let opts = EncodeOptions::default()
            .with_quantization(self.cfg.quantization)
            .with_levels(Some(self.cfg.levels_x), Some(self.cfg.levels_y))
            .with_weights(Weights::AnnexH)
            .with_quantizer(Quantizer::Uniform);
        let encoded =
            oxideav_jpegxs::encode(&img, &opts).map_err(|e| SdkError::Codec(e.to_string()))?;
        if encoded.len() > self.max_strip_size() as usize {
            return Err(SdkError::Codec(
                "JPEG XS strip exceeds max_strip_size".to_owned(),
            ));
        }
        out.clear();
        out.extend_from_slice(&encoded);
        Ok(out.len())
    }

    fn decode_strip(
        &self,
        _strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let img = oxideav_jpegxs::decode(data).map_err(|e| SdkError::Codec(e.to_string()))?;
        let w = usize::from(width);
        let cw = w / 2;
        let h = usize::from(geom.height);
        if img.width() != u32::from(width)
            || img.height() != u32::from(geom.height)
            || img.planes.len() != 3
        {
            return Err(SdkError::Codec(
                "decoded JPEG XS geometry mismatch".to_owned(),
            ));
        }
        let mut y = Vec::with_capacity(h * w);
        let mut u = Vec::with_capacity(h * cw);
        let mut v = Vec::with_capacity(h * cw);
        for r in 0..h {
            y.extend_from_slice(&img.planes[0].data[r * img.planes[0].stride..][..w]);
            u.extend_from_slice(&img.planes[1].data[r * img.planes[1].stride..][..cw]);
            v.extend_from_slice(&img.planes[2].data[r * img.planes[2].stride..][..cw]);
        }
        Ok((y, u, v))
    }
}

/// Passthrough placeholder for external hardware or third-party codecs driven
/// via [`crate::Sender::send_access_unit`] and [`crate::Receiver::recv_access_unit`].
#[derive(Clone, Copy, Debug)]
pub struct ExternalCodec {
    profile: CodecProfile,
    geometry_id: GeometryId,
    pixel_format: PixelFormat,
    max_unit_bytes: u32,
}

impl VideoCodec for ExternalCodec {
    fn profile(&self) -> CodecProfile {
        self.profile
    }

    fn geometry_id(&self) -> GeometryId {
        self.geometry_id
    }

    fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    fn strip_count(&self) -> u8 {
        1
    }

    fn is_inter_coded(&self) -> bool {
        matches!(self.profile, CodecProfile::Avc422 | CodecProfile::Hevc422)
    }

    fn max_strip_size(&self) -> u32 {
        self.max_unit_bytes
    }

    fn encode_strip(
        &self,
        _strip_id: u8,
        _strip: lossless::Strip<'_>,
        _out: &mut Vec<u8>,
    ) -> Result<usize> {
        Err(SdkError::InvalidConfig(
            "use Sender::send_access_unit with CodecKind::External",
        ))
    }

    fn decode_strip(
        &self,
        _strip_id: u8,
        _geom: StripGeom,
        _width: u16,
        _data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        Err(SdkError::InvalidConfig(
            "use Receiver::recv_access_unit with CodecKind::External",
        ))
    }
}

/// Instantiates the codec backend matching `kind`.
///
/// # Errors
/// [`SdkError::InvalidConfig`] when codec parameters are invalid.
pub fn build_codec(kind: CodecKind) -> Result<Box<dyn VideoCodec>> {
    match kind {
        CodecKind::Raw => Ok(Box::new(RawCodec)),
        CodecKind::L2 => Ok(Box::new(LosslessAdapter::new(
            CodecProfile::L2,
            LosslessCodec::L2,
        ))),
        CodecKind::L3 => Ok(Box::new(LosslessAdapter::new(
            CodecProfile::L3,
            LosslessCodec::L3,
        ))),
        CodecKind::T4 => Ok(Box::new(LosslessAdapter::new(
            CodecProfile::T4,
            LosslessCodec::T4,
        ))),
        #[cfg(feature = "jpegxs")]
        CodecKind::JpegXs(cfg) => Ok(Box::new(JpegXsCodec::new(cfg)?)),
        CodecKind::External {
            profile,
            geometry_id,
            pixel_format,
            max_unit_bytes,
        } => Ok(Box::new(ExternalCodec {
            profile,
            geometry_id,
            pixel_format,
            max_unit_bytes,
        })),
    }
}

pub(crate) fn build_codec_for_format(
    kind: CodecKind,
    requested: Option<PixelFormat>,
) -> Result<Box<dyn VideoCodec>> {
    if matches!((kind, requested), (CodecKind::T4, Some(PixelFormat::Nv12))) {
        return Ok(Box::new(LosslessAdapter {
            profile: CodecProfile::T4,
            codec: LosslessCodec::T4,
            pixel_format: PixelFormat::Nv12,
        }));
    }
    let codec = build_codec(kind)?;
    if requested.is_some_and(|pixel_format| pixel_format != codec.pixel_format()) {
        return Err(SdkError::InvalidConfig(
            "pixel format is unsupported by the selected codec",
        ));
    }
    Ok(codec)
}

/// Convenience helper checking frame dimensions against the codec's strip geometry.
pub(crate) fn validate_frame(frame: &VideoFrame, width: u16, height: u16) -> Result<()> {
    if frame.width != width || frame.height != height {
        return Err(SdkError::InvalidConfig(
            "frame dimensions do not match stream config",
        ));
    }
    let y_len = usize::from(width) * usize::from(height);
    if frame.y.len() != y_len || frame.u.len() != y_len / 2 || frame.v.len() != y_len / 2 {
        return Err(SdkError::InvalidConfig(
            "frame plane lengths do not match stream geometry",
        ));
    }
    Ok(())
}
