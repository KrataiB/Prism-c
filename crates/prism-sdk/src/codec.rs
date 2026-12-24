//! Codec trait and pure-Rust strip encoders/decoders (`Raw`, `SplitBlocks`, `Radix10`, `Lossless`, and `JpegXs`).

use prism::codec::geometry::{self, LosslessCodec, StripGeom};
use prism::codec::lossless;
use prism::protocol::{CodecProfile, GeometryId, PixelFormat};

use crate::config::CodecKind;
use crate::error::{Result, SdkError};
use crate::frame::VideoFrame;

#[cfg(all(test, feature = "jpegxs"))]
mod studio_reference;

/// Pure-Rust strip encoder/decoder backend used by [`crate::Sender`] and [`crate::Receiver`].
pub trait VideoCodec: Send + Sync {
    /// Wire [`CodecProfile`] identifier.
    fn profile(&self) -> CodecProfile;
    /// Strip row table identifier.
    fn geometry_id(&self) -> GeometryId;
    /// Negotiated pixel format identifier carried in P3 `VIDEO_FORMAT`.
    fn pixel_format(&self) -> PixelFormat {
        PixelFormat::I422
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
        GeometryId::EvenRowBoundaries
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

/// Adapter for Prism's native lossless profiles (`SplitBlocks`, `Radix10`, `Lossless`).
#[derive(Clone, Copy, Debug)]
pub struct LosslessAdapter {
    profile: CodecProfile,
    codec: LosslessCodec,
    pixel_format: PixelFormat,
}

impl LosslessAdapter {
    /// Constructs an adapter for `SplitBlocks`, `Radix10`, or `Lossless`.
    #[must_use]
    pub const fn new(profile: CodecProfile, codec: LosslessCodec) -> Self {
        Self {
            profile,
            codec,
            pixel_format: PixelFormat::I422,
        }
    }
}

impl VideoCodec for LosslessAdapter {
    fn profile(&self) -> CodecProfile {
        self.profile
    }

    fn geometry_id(&self) -> GeometryId {
        match self.pixel_format {
            PixelFormat::Nv12 => GeometryId::EvenRowBoundaries,
            _ => geometry::geometry_for_profile(self.profile),
        }
    }

    fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    fn max_strip_size(&self) -> u32 {
        match self.pixel_format {
            PixelFormat::Nv12 => geometry::LOSSLESS_NV12_MAX_STRIP_BYTES as u32,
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
        GeometryId::EvenRowBoundaries
    }

    fn max_strip_size(&self) -> u32 {
        geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES as u32
    }

    fn encode_strip(
        &self,
        _strip_id: u8,
        strip: lossless::Strip<'_>,
        out: &mut Vec<u8>,
    ) -> Result<usize> {
        let image = Self::prepare(strip)?;
        *out = self.compress(&image, None)?;
        Ok(out.len())
    }

    fn decode_strip(
        &self,
        _strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        use oxideav_jpegxs::{DecodeOptions, JpegXsPixelFormat, decode_with};
        let limits = DecodeOptions::default()
            .with_max_width(Some(u32::from(width)))
            .with_max_height(Some(u32::from(geom.height)))
            .with_max_bytes(Some(u64::from(self.max_strip_size())));
        let img = decode_with(data, &limits).map_err(|e| SdkError::Codec(e.to_string()))?;
        let w = usize::from(width);
        let h = usize::from(geom.height);
        if img.width() != u32::from(width)
            || img.height() != u32::from(geom.height)
            || img.format != JpegXsPixelFormat::Yuv422P
            || img.bit_depth != 8
            || img.planes.len() != 3
        {
            return Err(SdkError::Codec("decoded JPEG XS layout mismatch".into()));
        }
        let mut planes = img.planes.into_iter();
        let mut take = |row: usize| -> Result<Vec<u8>> {
            let plane = planes
                .next()
                .ok_or(SdkError::InvalidConfig("missing JPEG XS plane"))?;
            if plane.stride < row || plane.rows() != h {
                return Err(SdkError::Codec("invalid JPEG XS stride".into()));
            }
            if plane.stride == row && plane.data.len() == h * row {
                return Ok(plane.data);
            }
            let mut data = Vec::with_capacity(h * row);
            for bytes in plane.data.chunks_exact(plane.stride) {
                data.extend_from_slice(&bytes[..row]);
            }
            Ok(data)
        };
        Ok((take(w)?, take(w / 2)?, take(w / 2)?))
    }
}

// Spend the scarce Studio bit budget on edges instead of near-flat noise.
// Only private, tightly packed 8-bit planes from prepare() enter this filter.
#[cfg(feature = "jpegxs")]
fn studio_filter(samples: &mut [u8], width: usize) {
    for rows in samples.chunks_exact_mut(width * 4) {
        for x in (0..width / 4 * 4).step_by(4) {
            let (mut low, mut high, mut sum) = (u8::MAX, u8::MIN, 0_u16);
            for row in rows.chunks_exact(width) {
                for &value in &row[x..x + 4] {
                    low = low.min(value);
                    high = high.max(value);
                    sum += u16::from(value);
                }
            }
            if high - low <= 3 {
                let mean = ((sum + 8) / 16) as u8;
                for row in rows.chunks_exact_mut(width) {
                    row[x..x + 4].fill(mean);
                }
            }
        }
    }
}

#[cfg(feature = "jpegxs")]
impl JpegXsCodec {
    pub(crate) fn prepare(strip: lossless::Strip<'_>) -> Result<oxideav_jpegxs::JpegXsImage> {
        use oxideav_jpegxs::{JpegXsImage, JpegXsPixelFormat, Plane};
        let w = usize::from(strip.width);
        let h = usize::from(strip.height);
        let copy = |samples: &[u8], stride: usize, row: usize| -> Result<Plane> {
            if row == 0
                || h == 0
                || stride < row
                || (h - 1)
                    .checked_mul(stride)
                    .and_then(|n| n.checked_add(row))
                    .is_none_or(|n| n > samples.len())
            {
                return Err(SdkError::InvalidConfig("invalid JPEG XS input plane"));
            }
            if row == stride {
                return Ok(Plane::new(row, samples[..row * h].to_vec()));
            }
            let mut data = Vec::with_capacity(row * h);
            for line in samples.chunks(stride).take(h) {
                data.extend_from_slice(&line[..row]);
            }
            Ok(Plane::new(row, data))
        };
        JpegXsImage::new(
            u32::from(strip.width),
            u32::from(strip.height),
            JpegXsPixelFormat::Yuv422P,
            vec![
                copy(strip.y, strip.y_stride, w)?,
                copy(strip.u, strip.u_stride, w / 2)?,
                copy(strip.v, strip.v_stride, w / 2)?,
            ],
        )
        .map_err(|e| SdkError::Codec(e.to_string()))
    }

    // Reuse the last successful quantizer. The generic encoder accepts
    // Annex H distortion weights, unlike the profile-shaped rate picker.
    // Ask the library to verify each declaration before releasing a strip.
    pub(crate) fn live_strip(
        self,
        img: &mut oxideav_jpegxs::JpegXsImage,
        target: usize,
        hint: &std::sync::atomic::AtomicU8,
    ) -> Result<Vec<u8>> {
        use oxideav_jpegxs::{EncodeOptions, Profile, Quantizer, Weights, signalling};
        use std::sync::atomic::Ordering;
        for plane in &mut img.planes {
            studio_filter(&mut plane.data, plane.stride);
        }
        let profile = Profile::Main422_10;
        let previous = hint.load(Ordering::Relaxed);
        let start = if previous == 0 { 2 } else { previous };
        // A Main 422 slice covers 16 rows, or 8 precinct rows at NLy=1.
        let options = EncodeOptions::default()
            .with_levels(Some(5), Some(1))
            .with_slice_height(Some(8))
            .with_sign_packet(true)
            .with_weights(Weights::AnnexH)
            .with_quantizer(Quantizer::Uniform);
        for q in start..=10 {
            let Ok(mut data) = oxideav_jpegxs::encode(img, &options.clone().with_quantization(q))
            else {
                break;
            };
            let used = data.len();
            if used > target || (1..=5).contains(&(target - used)) {
                continue;
            }
            let level = signalling::pick_level(img.width(), img.height());
            let sub = signalling::pick_sublevel(target, level, profile);
            if target <= self.max_strip_size() as usize
                && signalling::pad_to_size(&mut data, target).is_ok()
                && signalling::declare_profile(&mut data, profile).is_ok()
                && signalling::declare_level_sublevel(&mut data, level, sub).is_ok()
                && signalling::declare_cbr(&mut data).is_ok()
                && data.len() == target
            {
                hint.store(
                    if 4 * used < 3 * target && q == start {
                        q.saturating_sub(1).max(1)
                    } else {
                        q
                    },
                    Ordering::Relaxed,
                );
                return Ok(data);
            }
            break;
        }
        self.compress(img, Some(target))
    }

    pub(crate) fn compress(
        self,
        img: &oxideav_jpegxs::JpegXsImage,
        target: Option<usize>,
    ) -> Result<Vec<u8>> {
        use oxideav_jpegxs::{EncodeOptions, Profile, Quantizer, Weights};
        let opts = if let Some(bytes) = target {
            // Subsampled CBR requires a named profile. Main 422 admits one vertical level.
            EncodeOptions::default()
                .with_profile(Some(Profile::Main422_10))
                .with_levels(Some(5), Some(1))
                .with_target_bytes(Some(bytes))
                .with_quantizer(Quantizer::Uniform)
        } else {
            EncodeOptions::default()
                .with_quantization(self.cfg.quantization)
                .with_levels(Some(self.cfg.levels_x), Some(self.cfg.levels_y))
                .with_weights(Weights::AnnexH)
                .with_quantizer(Quantizer::Uniform)
        };
        let encoded =
            oxideav_jpegxs::encode(img, &opts).map_err(|e| SdkError::Codec(e.to_string()))?;
        if encoded.len() > self.max_strip_size() as usize
            || target.is_some_and(|n| encoded.len() != n)
        {
            return Err(SdkError::Codec("JPEG XS strip outside byte budget".into()));
        }
        Ok(encoded)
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
        CodecKind::SplitBlocks | CodecKind::Radix10 | CodecKind::Lossless => {
            Ok(Box::new(LosslessAdapter::new(
                kind.profile(),
                kind.lossless_codec().expect("native lossless codec"),
            )))
        }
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
    if matches!(
        (kind, requested),
        (CodecKind::Lossless, Some(PixelFormat::Nv12))
    ) {
        return Ok(Box::new(LosslessAdapter {
            profile: CodecProfile::Lossless,
            codec: LosslessCodec::RowRuns,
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

#[cfg(all(test, feature = "jpegxs"))]
#[test]
fn studio_filter_preserves_edges_and_partial_tiles() {
    let mut pixels = [0_u8; 40];
    for line in pixels.as_chunks_mut::<8>().0 {
        line.copy_from_slice(&[252, 253, 254, 255, 0, 1, 2, 4]);
    }
    let original = pixels;
    studio_filter(&mut pixels, 8);
    for line in pixels[..32].as_chunks::<8>().0 {
        assert_eq!(line, &[254, 254, 254, 254, 0, 1, 2, 4]);
    }
    assert_eq!(pixels[32..], original[32..]);
}
