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
        *out = self.compress(&image)?;
        Ok(out.len())
    }

    fn decode_strip(
        &self,
        _strip_id: u8,
        geom: StripGeom,
        width: u16,
        data: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        Self::decode_reusing(geom, width, data, [const { Vec::new() }; 3])
    }
}

#[cfg(feature = "jpegxs")]
impl JpegXsCodec {
    pub(crate) fn decode_reusing(
        geom: StripGeom,
        width: u16,
        data: &[u8],
        mut storage: [Vec<u8>; 3],
    ) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        use oxideav_jpegxs::{DecodeOptions, JpegXsPixelFormat, decode_with};
        use std::cell::RefCell;
        thread_local! {
            static DECODER: RefCell<prism::codec::studio::Decoder> = RefCell::default();
        }
        if width == 1920
            && DECODER
                .with_borrow_mut(|decoder| decoder.decode_reusing(data, geom.height, &mut storage))
                .map_err(|_| SdkError::Codec("invalid Studio precinct".into()))?
        {
            let [y, u, v] = storage;
            return Ok((y, u, v));
        }
        let limits = DecodeOptions::default()
            .with_max_width(Some(u32::from(width)))
            .with_max_height(Some(u32::from(geom.height)))
            .with_max_bytes(Some(geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES as u64));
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
    let mut remaining = samples;
    while remaining.len() >= 4 * width {
        let (rows, tail) = remaining.split_at_mut(4 * width);
        // Compare the original samples before replacing any low-contrast tile.
        let span = tail
            .chunks_exact(4 * width)
            .take_while(|block| *block == &*rows)
            .count();
        let (copies, next) = tail.split_at_mut(span * 4 * width);
        remaining = next;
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
        for copy in copies.chunks_exact_mut(4 * width) {
            copy.copy_from_slice(rows);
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

    pub(crate) fn high_strip(
        img: &mut oxideav_jpegxs::JpegXsImage,
        target: usize,
    ) -> Result<Vec<u8>> {
        use std::cell::RefCell;
        thread_local! {
            static ENCODER: RefCell<prism::codec::studio::HighEncoder> = RefCell::default();
        }
        // Give luma one more bitplane and the coarse diagonal band
        // one additional refinement. Preserve the original luma samples
        // through analysis. Only filter the two chroma planes.
        const GAINS: [u8; 30] = [
            4, 3, 3, 3, 2, 2, 3, 2, 2, 2, 1, 1, 2, 1, 1, 2, 1, 1, 2, 0, 0, 1, 0, 0, 1, 0, 0, 1, 0,
            0,
        ];
        for plane in &mut img.planes[1..] {
            studio_filter(&mut plane.data, plane.stride);
        }
        let planes = std::array::from_fn(|i| img.planes[i].data.as_slice());
        Ok(ENCODER.with_borrow_mut(|encoder| {
            encoder.encode_with_gains(planes, img.height() as u16, target, &GAINS)
        })?)
    }

    pub(crate) fn live_strip(
        img: &mut oxideav_jpegxs::JpegXsImage,
        target: usize,
    ) -> Result<Vec<u8>> {
        use std::cell::RefCell;
        // Every strip worker retains its own allocation. No packet or
        // source borrow crosses from one invocation into the next.
        thread_local! {
            static ENCODER: RefCell<prism::codec::studio::Encoder> = RefCell::default();
        }
        for plane in &mut img.planes {
            studio_filter(&mut plane.data, plane.stride);
        }
        let planes = std::array::from_fn(|i| img.planes[i].data.as_slice());
        Ok(ENCODER
            .with_borrow_mut(|encoder| encoder.encode(planes, img.height() as u16, target))?)
    }

    pub(crate) fn compress(self, img: &oxideav_jpegxs::JpegXsImage) -> Result<Vec<u8>> {
        use oxideav_jpegxs::{EncodeOptions, Quantizer, Weights};
        let opts = EncodeOptions::default()
            .with_quantization(self.cfg.quantization)
            .with_levels(Some(self.cfg.levels_x), Some(self.cfg.levels_y))
            .with_weights(Weights::AnnexH)
            .with_quantizer(Quantizer::Uniform);
        let encoded =
            oxideav_jpegxs::encode(img, &opts).map_err(|e| SdkError::Codec(e.to_string()))?;
        if encoded.len() > self.max_strip_size() as usize {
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
fn studio_filter_repeated_tiles_do_not_cross_a_changed_row() {
    let mut plane = Vec::new();
    for i in 0..24 {
        plane.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, if i == 11 { 8 } else { 7 }]);
    }
    let mut expected = plane.clone();
    for tile in expected.as_chunks_mut::<32>().0 {
        studio_filter(tile, 8);
    }
    studio_filter(&mut plane, 8);
    assert_eq!(plane, expected);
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
