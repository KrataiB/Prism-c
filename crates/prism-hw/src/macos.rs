//! macOS `VideoToolbox` hardware encoder and decoder implementation.
//!
//! Access pixel planes only while the backing surface is locked. Use each
//! plane's actual row stride, which may include padding.

use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use apple_cf::cm::{CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime};
use apple_cf::cv::CVPixelBuffer;
use apple_cf::iosurface::{IOSurface, IOSurfaceLockOptions, PlaneProperties};
use apple_cf::raw;
use prism_sdk::{
    ColorMatrix, ColorRange, FrameBuffer, PixelFormat, StreamCapabilities, VideoFrame,
};
use videotoolbox::compression::{
    CompressionSession, FrameProperties, HardwareAcceleration, ProfileLevel,
};
use videotoolbox::decompression::{DecodedFrame, DecompressionSession};
use videotoolbox::session::Codec;

use crate::annexb::{normalize_sample, write_length_prefixed};
use crate::{EncodedUnit, VtEncoderConfig, VtError, VtProfile};

const FOURCC_X422: u32 = u32::from_be_bytes(*b"x422"); // 10-bit 4:2:2 bi-planar video range
const FOURCC_X420: u32 = u32::from_be_bytes(*b"x420"); // 10-bit 4:2:0 bi-planar video range
const FOURCC_420V: u32 = u32::from_be_bytes(*b"420v"); // 8-bit 4:2:0 bi-planar video range (NV12)

fn surface_format(profile: VtProfile, range: ColorRange) -> u32 {
    match (profile, range) {
        (_, ColorRange::Limited) => surface_fourcc(profile),
        (VtProfile::H264High | VtProfile::HevcMain, ColorRange::Full) => {
            u32::from_be_bytes(*b"420f")
        }
        (VtProfile::HevcMain10, ColorRange::Full) => u32::from_be_bytes(*b"xf20"),
        (VtProfile::HevcMain42210 | VtProfile::ProRes422, ColorRange::Full) => {
            u32::from_be_bytes(*b"xf22")
        }
    }
}

const fn align64(n: usize) -> usize {
    (n + 63) & !63
}

fn surface_fourcc(profile: VtProfile) -> u32 {
    match profile {
        VtProfile::HevcMain42210 | VtProfile::ProRes422 => FOURCC_X422,
        VtProfile::HevcMain10 => FOURCC_X420,
        VtProfile::H264High | VtProfile::HevcMain => FOURCC_420V,
    }
}

fn allocate_surface(
    width: usize,
    height: usize,
    profile: VtProfile,
    range: ColorRange,
) -> Result<IOSurface, VtError> {
    let fourcc = surface_format(profile, range);
    let (planes, bpe, bpr0, alloc_size) = match profile {
        VtProfile::HevcMain42210 | VtProfile::ProRes422 => {
            let bpr0 = align64(width * 2);
            let size0 = bpr0 * height;
            let cw = width / 2;
            let bpr1 = align64(cw * 4);
            let offset1 = align64(size0);
            let size1 = bpr1 * height;
            (
                vec![
                    PlaneProperties {
                        width,
                        height,
                        bytes_per_row: bpr0,
                        bytes_per_element: 2,
                        offset: 0,
                        size: size0,
                    },
                    PlaneProperties {
                        width: cw,
                        height,
                        bytes_per_row: bpr1,
                        bytes_per_element: 4,
                        offset: offset1,
                        size: size1,
                    },
                ],
                2,
                bpr0,
                offset1 + size1,
            )
        }
        VtProfile::HevcMain10 => {
            let bpr0 = align64(width * 2);
            let size0 = bpr0 * height;
            let cw = width / 2;
            let ch = height / 2;
            let bpr1 = align64(cw * 4);
            let offset1 = align64(size0);
            let size1 = bpr1 * ch;
            (
                vec![
                    PlaneProperties {
                        width,
                        height,
                        bytes_per_row: bpr0,
                        bytes_per_element: 2,
                        offset: 0,
                        size: size0,
                    },
                    PlaneProperties {
                        width: cw,
                        height: ch,
                        bytes_per_row: bpr1,
                        bytes_per_element: 4,
                        offset: offset1,
                        size: size1,
                    },
                ],
                2,
                bpr0,
                offset1 + size1,
            )
        }
        VtProfile::H264High | VtProfile::HevcMain => {
            let bpr0 = align64(width);
            let size0 = bpr0 * height;
            let cw = width / 2;
            let ch = height / 2;
            let bpr1 = align64(cw * 2);
            let offset1 = align64(size0);
            let size1 = bpr1 * ch;
            (
                vec![
                    PlaneProperties {
                        width,
                        height,
                        bytes_per_row: bpr0,
                        bytes_per_element: 1,
                        offset: 0,
                        size: size0,
                    },
                    PlaneProperties {
                        width: cw,
                        height: ch,
                        bytes_per_row: bpr1,
                        bytes_per_element: 2,
                        offset: offset1,
                        size: size1,
                    },
                ],
                1,
                bpr0,
                offset1 + size1,
            )
        }
    };
    IOSurface::create_with_properties(width, height, fourcc, bpe, bpr0, alloc_size, Some(&planes))
        .ok_or_else(|| {
            VtError::Codec(format!(
                "failed allocating IOSurface (fourcc 0x{fourcc:08x})"
            ))
        })
}

/// Copies an 8-bit planar YCbCr 4:2:2 [`VideoFrame`] into an owned `IOSurface`.
#[allow(unsafe_code)]
fn upload_frame_to_surface(
    frame: &VideoFrame,
    surface: &IOSurface,
    profile: VtProfile,
) -> Result<(), VtError> {
    let w = usize::from(frame.width);
    let h = usize::from(frame.height);
    let cw = w / 2;
    let mut guard = surface
        .lock(IOSurfaceLockOptions::NONE)
        .map_err(|code| VtError::Codec(format!("IOSurface lock failed: {code}")))?;
    let bpr0 = surface.bytes_per_row_of_plane(0);
    let bpr1 = surface.bytes_per_row_of_plane(1);
    let Some(p0_ptr) = guard.base_address_of_plane_mut(0) else {
        return Err(VtError::Codec("missing IOSurface plane 0".to_owned()));
    };
    let Some(p1_ptr) = guard.base_address_of_plane_mut(1) else {
        return Err(VtError::Codec("missing IOSurface plane 1".to_owned()));
    };
    let p0_len = bpr0 * h;
    let p1_h = if matches!(profile, VtProfile::HevcMain42210 | VtProfile::ProRes422) {
        h
    } else {
        h / 2
    };
    let p1_len = bpr1 * p1_h;

    // SAFETY: `surface` is exclusively owned by this encoder and locked read/write
    // via `guard`, and `bpr0 * h` / `bpr1 * p1_h` match the two disjoint plane
    // allocations passed to `IOSurface::create_with_properties`.
    let (p0, p1) = unsafe {
        (
            std::slice::from_raw_parts_mut(p0_ptr, p0_len),
            std::slice::from_raw_parts_mut(p1_ptr, p1_len),
        )
    };

    match profile {
        VtProfile::HevcMain42210 | VtProfile::ProRes422 => {
            for r in 0..h {
                let y_src = &frame.y[r * w..][..w];
                let y_dst = &mut p0[r * bpr0..][..w * 2];
                for (i, &yv) in y_src.iter().enumerate() {
                    let s = (u16::from(yv) << 8).to_le_bytes();
                    y_dst[i * 2] = s[0];
                    y_dst[i * 2 + 1] = s[1];
                }
                let u_src = &frame.u[r * cw..][..cw];
                let v_src = &frame.v[r * cw..][..cw];
                let c_dst = &mut p1[r * bpr1..][..cw * 4];
                for i in 0..cw {
                    let ub = (u16::from(u_src[i]) << 8).to_le_bytes();
                    let vb = (u16::from(v_src[i]) << 8).to_le_bytes();
                    c_dst[i * 4] = ub[0];
                    c_dst[i * 4 + 1] = ub[1];
                    c_dst[i * 4 + 2] = vb[0];
                    c_dst[i * 4 + 3] = vb[1];
                }
            }
        }
        VtProfile::HevcMain10 => {
            for r in 0..h {
                let y_src = &frame.y[r * w..][..w];
                let y_dst = &mut p0[r * bpr0..][..w * 2];
                for (i, &yv) in y_src.iter().enumerate() {
                    let s = (u16::from(yv) << 8).to_le_bytes();
                    y_dst[i * 2] = s[0];
                    y_dst[i * 2 + 1] = s[1];
                }
            }
            for cr in 0..(h / 2) {
                let r0 = cr * 2;
                let r1 = r0 + 1;
                let c_dst = &mut p1[cr * bpr1..][..cw * 4];
                for i in 0..cw {
                    let u_avg =
                        (u16::from(frame.u[r0 * cw + i]) + u16::from(frame.u[r1 * cw + i]) + 1)
                            >> 1;
                    let v_avg =
                        (u16::from(frame.v[r0 * cw + i]) + u16::from(frame.v[r1 * cw + i]) + 1)
                            >> 1;
                    let ub = (u_avg << 8).to_le_bytes();
                    let vb = (v_avg << 8).to_le_bytes();
                    c_dst[i * 4] = ub[0];
                    c_dst[i * 4 + 1] = ub[1];
                    c_dst[i * 4 + 2] = vb[0];
                    c_dst[i * 4 + 3] = vb[1];
                }
            }
        }
        VtProfile::H264High | VtProfile::HevcMain => {
            for r in 0..h {
                p0[r * bpr0..][..w].copy_from_slice(&frame.y[r * w..][..w]);
            }
            for cr in 0..(h / 2) {
                let r0 = cr * 2;
                let r1 = r0 + 1;
                let c_dst = &mut p1[cr * bpr1..][..cw * 2];
                for i in 0..cw {
                    c_dst[i * 2] =
                        ((u16::from(frame.u[r0 * cw + i]) + u16::from(frame.u[r1 * cw + i]) + 1)
                            >> 1) as u8;
                    c_dst[i * 2 + 1] =
                        ((u16::from(frame.v[r0 * cw + i]) + u16::from(frame.v[r1 * cw + i]) + 1)
                            >> 1) as u8;
                }
            }
        }
    }
    Ok(())
}

#[allow(unsafe_code)]
fn upload_biplanar(
    surface: &IOSurface,
    row_bytes: usize,
    planes: [&[u8]; 2],
) -> Result<(), VtError> {
    let mut lock = surface
        .lock(IOSurfaceLockOptions::NONE)
        .map_err(|code| VtError::Codec(format!("IOSurface lock failed: {code}")))?;
    for (plane, samples) in planes.into_iter().enumerate() {
        let stride = surface.bytes_per_row_of_plane(plane);
        let height = surface.height_of_plane(plane);
        if stride < row_bytes || samples.len() != row_bytes * height {
            return Err(VtError::InvalidConfig(
                "buffer plane geometry disagrees with IOSurface",
            ));
        }
        let ptr = lock
            .base_address_of_plane_mut(plane)
            .ok_or_else(|| VtError::Codec("missing writable IOSurface plane".to_owned()))?;
        // SAFETY: the IOSurface is locked for writing. Its stride and height describe
        // the allocated plane. The mutable slice ends before locking another plane.
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, stride * height) };
        if stride == row_bytes {
            dst.copy_from_slice(samples);
            continue;
        }
        for (dst_row, src_row) in dst
            .chunks_exact_mut(stride)
            .zip(samples.chunks_exact(row_bytes))
        {
            dst_row[..row_bytes].copy_from_slice(src_row);
        }
    }
    Ok(())
}

pub(crate) fn prepare_live_surface(frame: &FrameBuffer) -> Result<IOSurface, VtError> {
    let width = usize::from(frame.format().width);
    let height = usize::from(frame.format().height);
    let surface = allocate_surface(width, height, VtProfile::H264High, ColorRange::Limited)?;
    let (y, uv) = frame.planes();
    upload_biplanar(&surface, width, [y, uv])?;
    Ok(surface)
}

/// Samples a retained native decoder pixel buffer into a planar 8-bit 4:2:2
/// preview, preserving the source aspect ratio. The buffer is only borrowed
/// during this call. Pixel values are sampled without converting color range.
///
/// # Errors
/// Returns an error for unsupported formats, invalid dimensions, or an
/// unavailable pixel buffer.
#[allow(unsafe_code)]
pub fn preview_pixel_buffer(
    pb: &CVPixelBuffer,
    pts_90khz: u32,
    max_width: u16,
) -> Result<VideoFrame, VtError> {
    let fourcc = pb.pixel_format();
    let ten_bit_422 = fourcc == FOURCC_X422
        || fourcc == surface_format(VtProfile::HevcMain42210, ColorRange::Full);
    let ten_bit_420 =
        fourcc == FOURCC_X420 || fourcc == surface_format(VtProfile::HevcMain10, ColorRange::Full);
    let ten_bit = ten_bit_422 || ten_bit_420;
    if !ten_bit
        && fourcc != FOURCC_420V
        && fourcc != surface_format(VtProfile::H264High, ColorRange::Full)
    {
        return Err(VtError::Unsupported(
            "unexpected decoded CVPixelBuffer format",
        ));
    }

    let (w, h) = (pb.width(), pb.height());
    let limit = usize::from(max_width);
    if w == 0
        || h == 0
        || w > usize::from(u16::MAX)
        || h > usize::from(u16::MAX)
        || w % 2 != 0
        || h % 2 != 0
        || limit < 2
    {
        return Err(VtError::InvalidConfig(
            "invalid decoded buffer or preview dimensions",
        ));
    }
    let output_w = w.min(limit) & !1;
    let output_h = (h * output_w / w) & !1;
    let mut frame = VideoFrame::blank(output_w as u16, output_h as u16, pts_90khz)
        .map_err(|e| VtError::Codec(e.to_string()))?;
    let guard = pb
        .lock_read_only()
        .map_err(|code| VtError::Codec(format!("CVPixelBuffer lock failed: {code}")))?;
    let stride_y = guard.bytes_per_row_of_plane(0);
    let stride_uv = guard.bytes_per_row_of_plane(1);
    let y_ptr = guard
        .base_address_of_plane(0)
        .ok_or_else(|| VtError::Codec("missing CVPixelBuffer luma".to_owned()))?;
    let uv_ptr = guard
        .base_address_of_plane(1)
        .ok_or_else(|| VtError::Codec("missing CVPixelBuffer chroma".to_owned()))?;
    let bytes = if ten_bit { 2 } else { 1 };
    let rows_uv = if ten_bit_422 { h } else { h / 2 };
    if stride_y < w * bytes || stride_uv < w * bytes {
        return Err(VtError::Codec(
            "invalid CVPixelBuffer plane stride".to_owned(),
        ));
    }
    // SAFETY: The retained pixel buffer is locked read-only and its validated
    // strides cover every visible row for the expected bi-planar format.
    let (source_y, source_uv) = unsafe {
        (
            std::slice::from_raw_parts(y_ptr, stride_y * h),
            std::slice::from_raw_parts(uv_ptr, stride_uv * rows_uv),
        )
    };
    if !ten_bit && output_w == w {
        crate::nv12::unpack(&mut frame, source_y, stride_y, source_uv, stride_uv);
        return Ok(frame);
    }
    let sample = |line: &[u8], i: usize| match bytes {
        2 => {
            let word = u16::from_le_bytes([line[2 * i], line[2 * i + 1]]);
            ((u32::from(word) + 128) >> 8).min(255) as u8
        }
        _ => line[i],
    };
    let columns: Vec<_> = (0..output_w).map(|x| x * w / output_w).collect();
    for row in 0..output_h {
        let source_row = row * h / output_h;
        let luma = &source_y[source_row * stride_y..];
        let uv_row = if ten_bit_422 {
            source_row
        } else {
            source_row / 2
        };
        let chroma = &source_uv[uv_row * stride_uv..];
        let out = row * output_w;
        for (x, &input) in columns.iter().enumerate() {
            frame.y[out + x] = sample(luma, input);
        }
        for (x, &input) in columns.iter().step_by(2).enumerate() {
            let input = input & !1;
            frame.u[out / 2 + x] = sample(chroma, input);
            frame.v[out / 2 + x] = sample(chroma, input + 1);
        }
    }
    Ok(frame)
}

/// Probes a hardware encoder and a `VideoToolbox` decoder with one native-format picture.
/// The result describes the tested format. Measure sustained throughput
/// separately when selecting a live profile.
///
/// # Errors
/// Returns an error if hardware creation, encode, or decode fails, or if
/// the decoded dimensions or pixel format disagree with the requested profile.
pub fn probe_stream(
    cfg: VtEncoderConfig,
    sample: &FrameBuffer,
) -> Result<StreamCapabilities, VtError> {
    let mut encoder = VtEncoder::new(VtEncoderConfig {
        require_hardware: true,
        ..cfg
    })?;
    let unit = encoder.encode_buffer(sample, true)?;
    let mut decoder = VtDecoder::with_output_range(cfg.profile, sample.format().color_range);
    let pixel_buffer = decoder
        .decode_pixel_buffer(&unit.data, unit.pts_90khz)?
        .ok_or_else(|| VtError::Codec("hardware probe produced no decoded picture".to_owned()))?;
    if pixel_buffer.width() != cfg.width as usize
        || pixel_buffer.height() != cfg.height as usize
        || pixel_buffer.pixel_format() != surface_format(cfg.profile, sample.format().color_range)
    {
        return Err(VtError::Codec(
            "hardware probe produced an unexpected format".to_owned(),
        ));
    }
    Ok(StreamCapabilities {
        profile: cfg.profile.prism_profile(),
        format: sample.format(),
    })
}

/// Low-latency hardware `VideoToolbox` encoder with per-frame `ForceKeyFrame`.
pub struct VtEncoder {
    session: CompressionSession,
    timeline: std::cell::Cell<crate::timeline::Timeline>,
    surface: IOSurface,
    cfg: VtEncoderConfig,
    color_matrix: Option<ColorMatrix>,
    nal_width: std::cell::Cell<usize>,
}

impl VtEncoder {
    /// Creates a real-time, zero-B-frame hardware `VideoToolbox` encoder.
    ///
    /// # Errors
    /// Returns [`VtError`] on invalid dimensions/fps or if the hardware profile is unavailable.
    pub fn new(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        Self::create(cfg, false, true)
    }

    #[allow(unsafe_code)]
    pub(crate) fn new_live(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        // Some hardware encoders reject CBR in conferencing mode. Retry
        // with real-time, no reordering and the same strict hardware CBR.
        let encoder = Self::create(cfg, true, true).or_else(|_| Self::create(cfg, true, false))?;
        // SAFETY: the untyped VideoToolbox property API expects an immutable
        // CFString. Both pointers are system constants with process lifetime.
        unsafe {
            encoder
                .session
                .set_property(
                    videotoolbox::ffi::kVTCompressionPropertyKey_TransferFunction,
                    raw::kCVImageBufferTransferFunction_ITU_R_709_2.cast(),
                )
                .map_err(|e| VtError::Codec(e.to_string()))?;
        }
        Ok(encoder)
    }

    fn create(cfg: VtEncoderConfig, constant: bool, conferencing: bool) -> Result<Self, VtError> {
        crate::validate_encoder_config(&cfg)?;
        let width_i32 =
            i32::try_from(cfg.width).map_err(|_| VtError::InvalidConfig("width exceeds i32"))?;
        let height_i32 =
            i32::try_from(cfg.height).map_err(|_| VtError::InvalidConfig("height exceeds i32"))?;
        let (codec, profile_level) = match cfg.profile {
            VtProfile::HevcMain42210 => (Codec::HEVC, Some(ProfileLevel::HEVCMain42210AutoLevel)),
            VtProfile::HevcMain10 => (Codec::HEVC, Some(ProfileLevel::HEVCMain10AutoLevel)),
            VtProfile::HevcMain => (Codec::HEVC, Some(ProfileLevel::HEVCMainAutoLevel)),
            VtProfile::H264High => (Codec::H264, Some(ProfileLevel::H264HighAutoLevel)),
            VtProfile::ProRes422 => (Codec::ProRes422, None),
        };
        let fps = f64::from(cfg.fps_num) / f64::from(cfg.fps_den);
        let accel = if cfg.require_hardware {
            HardwareAcceleration::Required
        } else {
            HardwareAcceleration::Preferred
        };
        let mut builder = CompressionSession::builder(width_i32, height_i32, codec)
            .with_hardware_acceleration(accel)
            .with_real_time(true)
            .with_expected_frame_rate(fps);
        if let Some(pl) = profile_level {
            builder = builder.with_profile_level(pl);
        }
        if !matches!(cfg.profile, VtProfile::ProRes422) {
            builder = builder.with_allow_frame_reordering(false);
            // VideoToolbox's low-latency rate-control mode silently downgrades
            // HEVC Main 4:2:2 10-bit to Main 4:2:0; keep it for 4:2:0 profiles.
            if conferencing && !matches!(cfg.profile, VtProfile::HevcMain42210) {
                builder = builder.with_low_latency_rate_control(true);
            }
            if cfg.bitrate_bps > 0 && !constant {
                let br = i32::try_from(cfg.bitrate_bps)
                    .map_err(|_| VtError::InvalidConfig("bitrate_bps exceeds i32"))?;
                builder = builder.with_average_bit_rate(br);
            }
            if cfg.keyframe_interval > 0 {
                let kf = i32::try_from(cfg.keyframe_interval)
                    .map_err(|_| VtError::InvalidConfig("keyframe_interval exceeds i32"))?;
                builder = builder.with_max_keyframe_interval(kf);
            }
        }
        let session = builder.build().map_err(|e| VtError::Codec(e.to_string()))?;
        let surface = allocate_surface(
            cfg.width as usize,
            cfg.height as usize,
            cfg.profile,
            ColorRange::Limited,
        )?;
        let mut encoder = Self {
            session,
            timeline: std::cell::Cell::default(),
            surface,
            cfg,
            color_matrix: None,
            nal_width: std::cell::Cell::new(4),
        };
        if constant {
            encoder.set_rate(cfg.bitrate_bps, true)?;
            encoder.request_low_delay();
        }
        Ok(encoder)
    }

    // Only the live presets opt into these hints. Some device encoders
    // reject optional properties. CBR and the no-reorder request remain
    // mandatory and every encoded unit is checked by LiveEncoder.
    #[allow(unsafe_code)]
    fn request_low_delay(&self) {
        use videotoolbox::ffi;
        let delay = apple_cf::cf::CFNumber::from_i64(0);
        // SAFETY: VideoToolbox exposes these settings through its untyped
        // property API. The CFNumber lives across the call. The CFBoolean
        // and the keys are immutable system constants of the required type.
        unsafe {
            let _ = self.session.set_property(
                ffi::kVTCompressionPropertyKey_MaxFrameDelayCount,
                delay.as_ptr().cast(),
            );
            let _ = self.session.set_property(
                ffi::kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                ffi::kCFBooleanTrue.cast(),
            );
        }
    }

    /// Changes the encoder's target average bitrate between pictures.
    ///
    /// # Errors
    /// Reports invalid rates, unsupported profiles, or a driver rejection.
    #[allow(unsafe_code)]
    pub fn set_bitrate_bps(&mut self, bps: u32) -> Result<(), VtError> {
        self.set_rate(bps, false)
    }
    #[allow(unsafe_code)]
    fn set_rate(&mut self, bps: u32, constant: bool) -> Result<(), VtError> {
        use videotoolbox::ffi;
        if matches!(self.cfg.profile, VtProfile::ProRes422) {
            return Err(VtError::Unsupported(
                "ProRes has no average bitrate control",
            ));
        }
        let value =
            i32::try_from(bps)
                .ok()
                .filter(|&rate| rate > 0)
                .ok_or(VtError::InvalidConfig(
                    "average bitrate must fit a positive i32",
                ))?;
        if !constant && self.cfg.bitrate_bps == bps {
            return Ok(());
        }
        // SAFETY: the SDK exposes this property only through the raw setter.
        // The documented property accepts a retained CFNumber containing an i32.
        unsafe {
            let number = ffi::CFNumberCreate(
                ptr::null(),
                ffi::kCFNumberSInt32Type,
                (&raw const value).cast(),
            );
            if number.is_null() {
                return Err(VtError::Codec(
                    "failed allocating average bitrate property".to_owned(),
                ));
            }
            let result = self.session.set_property(
                if constant {
                    ffi::kVTCompressionPropertyKey_ConstantBitRate
                } else {
                    ffi::kVTCompressionPropertyKey_AverageBitRate
                },
                number.cast(),
            );
            ffi::CFRelease(number.cast());
            result.map_err(|e| VtError::Codec(e.to_string()))?;
        }
        self.cfg.bitrate_bps = bps;
        Ok(())
    }

    /// Encodes a borrowed, already formatted hardware surface synchronously.
    /// The caller must keep its pixels stable until this call returns.
    ///
    /// # Errors
    /// Returns an error if the surface geometry or pixel format does not
    /// match the encoder session, or the hardware rejects the frame.
    pub fn encode_surface(
        &mut self,
        surface: &IOSurface,
        pts_90khz: u32,
        force_keyframe: bool,
    ) -> Result<EncodedUnit, VtError> {
        if surface.width() != self.cfg.width as usize
            || surface.height() != self.cfg.height as usize
            || ![ColorRange::Limited, ColorRange::Full]
                .into_iter()
                .any(|range| surface.pixel_format() == surface_format(self.cfg.profile, range))
        {
            return Err(VtError::InvalidConfig(
                "surface format disagrees with encoder configuration",
            ));
        }
        self.encode_surface_inner(surface, pts_90khz, force_keyframe, Instant::now())
    }

    pub(crate) fn encode_live_surface(
        &mut self,
        surface: &IOSurface,
        pts: u32,
        force: bool,
    ) -> Result<EncodedUnit, VtError> {
        let start = Instant::now();
        let (w, h) = (self.cfg.width as usize, self.cfg.height as usize);
        if surface.pixel_format() != FOURCC_420V
            || surface.width() != w
            || surface.height() != h
            || surface.plane_count() != 2
            || (0..2).any(|p| {
                surface.width_of_plane(p) != w >> p
                    || surface.height_of_plane(p) != h >> p
                    || surface.bytes_per_row_of_plane(p) < w
            })
        {
            return Err(VtError::InvalidConfig("live IOSurface format"));
        }
        let changed = self.ensure_input_format(ColorRange::Limited, Some(ColorMatrix::Bt709))?;
        self.encode_surface_inner(surface, pts, force || changed, start)
    }

    /// Encodes a tightly packed frame in the profile's native pixel format.
    /// P010 and P210 are uploaded without reducing their sample precision.
    ///
    /// # Errors
    /// Returns an error when the format disagrees with the encoder configuration
    /// or the device rejects the color metadata or frame.
    pub fn encode_buffer(
        &mut self,
        frame: &FrameBuffer,
        force_keyframe: bool,
    ) -> Result<EncodedUnit, VtError> {
        let format = frame.format();
        if u32::from(format.width) != self.cfg.width
            || u32::from(format.height) != self.cfg.height
            || u32::from(format.fps_num) * u32::from(self.cfg.fps_den)
                != u32::from(self.cfg.fps_num) * u32::from(format.fps_den)
            || format.pixel_format != self.cfg.profile.prism_pixel_format()
        {
            return Err(VtError::InvalidConfig(
                "video buffer format disagrees with encoder configuration",
            ));
        }
        let start = Instant::now();
        let changed = self.ensure_input_format(format.color_range, Some(format.color_matrix))?;
        let row_bytes = usize::from(format.width)
            * if format.pixel_format == PixelFormat::Nv12 {
                1
            } else {
                2
            };
        let (y, chroma) = frame.planes();
        upload_biplanar(&self.surface, row_bytes, [y, chroma])?;
        self.encode_surface_inner(
            &self.surface,
            frame.pts_90khz(),
            force_keyframe || changed,
            start,
        )
    }

    #[allow(unsafe_code)]
    fn ensure_input_format(
        &mut self,
        range: ColorRange,
        matrix: Option<ColorMatrix>,
    ) -> Result<bool, VtError> {
        use videotoolbox::ffi;
        let range_changed = self.surface.pixel_format() != surface_format(self.cfg.profile, range);
        let matrix_changed = matrix.is_some() && self.color_matrix != matrix;
        if range_changed {
            self.surface = allocate_surface(
                self.cfg.width as usize,
                self.cfg.height as usize,
                self.cfg.profile,
                range,
            )?;
        }
        if matrix_changed {
            // SAFETY: VideoToolbox has no safe setter for these properties.
            // The property keys and their CFString values come from the SDK.
            unsafe {
                let (primaries, ycbcr) = if matrix == Some(ColorMatrix::Bt2020) {
                    (
                        raw::kCVImageBufferColorPrimaries_ITU_R_2020,
                        raw::kCVImageBufferYCbCrMatrix_ITU_R_2020,
                    )
                } else {
                    (
                        raw::kCVImageBufferColorPrimaries_ITU_R_709_2,
                        raw::kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                    )
                };
                self.session
                    .set_property(
                        ffi::kVTCompressionPropertyKey_ColorPrimaries,
                        primaries.cast(),
                    )
                    .and_then(|()| {
                        self.session
                            .set_property(ffi::kVTCompressionPropertyKey_YCbCrMatrix, ycbcr.cast())
                    })
                    .map_err(|e| VtError::Codec(e.to_string()))?;
            }
            self.color_matrix = matrix;
        }
        Ok(range_changed || matrix_changed)
    }

    /// Encodes one 8-bit planar YCbCr 4:2:2 frame, optionally forcing an immediate IDR keyframe.
    ///
    /// # Errors
    /// Returns [`VtError`] on geometry mismatch or hardware encode failure.
    pub fn encode_frame(
        &mut self,
        frame: &VideoFrame,
        force_keyframe: bool,
    ) -> Result<EncodedUnit, VtError> {
        if u32::from(frame.width) != self.cfg.width || u32::from(frame.height) != self.cfg.height {
            return Err(VtError::InvalidConfig(
                "frame dimensions disagree with VtEncoderConfig",
            ));
        }
        let t0 = Instant::now();
        let changed = self.ensure_input_format(ColorRange::Limited, None)?;
        upload_frame_to_surface(frame, &self.surface, self.cfg.profile)?;
        self.encode_surface_inner(
            &self.surface,
            frame.pts_90khz,
            force_keyframe || changed,
            t0,
        )
    }

    fn encode_surface_inner(
        &self,
        surface: &IOSurface,
        pts_90khz: u32,
        force_keyframe: bool,
        t0: Instant,
    ) -> Result<EncodedUnit, VtError> {
        let mut timeline = self.timeline.get();
        let ticks = timeline.preview(pts_90khz)?;
        let pts = CMTime::new(ticks, 90_000);
        let encoded = if force_keyframe {
            self.session
                .encode_with_properties(
                    surface,
                    pts,
                    FrameProperties::new().with_force_key_frame(true),
                )
                .map_err(|e| VtError::Codec(e.to_string()))?
        } else {
            self.session
                .encode(surface, pts)
                .map_err(|e| VtError::Codec(e.to_string()))?
        };
        timeline.commit(ticks);
        self.timeline.set(timeline);
        let sb = encoded
            .cm_sample_buffer()
            .ok_or_else(|| VtError::Codec("encoder dropped frame".to_owned()))?;
        if !matches_time(sb.presentation_timestamp(), ticks) {
            return Err(VtError::Codec(
                "encoder returned an unexpected PTS".to_owned(),
            ));
        }
        let encode_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if matches!(self.cfg.profile, VtProfile::ProRes422) {
            return Ok(EncodedUnit {
                data: encoded.data,
                pts_90khz,
                is_idr: true,
                encode_ns,
            });
        }

        let is_idr = sb.is_sync_sample();
        let (param_sets, nal_len_size) = if is_idr {
            let fmt = sb
                .format_description()
                .ok_or_else(|| VtError::Codec("missing CMFormatDescription".to_owned()))?;
            let vps = fmt
                .video_parameter_sets()
                .map_err(|code| VtError::Codec(format!("video_parameter_sets failed: {code}")))?;
            (
                vps.parameter_sets,
                usize::try_from(vps.nal_unit_header_length)
                    .map_err(|_| VtError::InvalidConfig("invalid NAL width"))?,
            )
        } else {
            (Vec::new(), self.nal_width.get())
        };
        let data = normalize_sample(&param_sets, encoded.data, nal_len_size)?;
        self.nal_width.set(nal_len_size);
        let encode_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        Ok(EncodedUnit {
            data,
            pts_90khz,
            is_idr,
            encode_ns,
        })
    }
}

fn matches_time(time: CMTime, ticks: i64) -> bool {
    time.is_numeric()
        && time.epoch == 0
        && time.timescale > 0
        && i128::from(time.value) * 90_000 == i128::from(ticks) * i128::from(time.timescale)
}

fn finish_decode(frame: DecodedFrame, pts: i64) -> Result<Option<CVPixelBuffer>, VtError> {
    if frame.status != 0 {
        return Err(VtError::Codec(format!(
            "decoder callback failed: {}",
            frame.status
        )));
    }
    if !matches_time(frame.presentation_time, pts) {
        return Err(VtError::Codec(
            "decoder returned an unexpected PTS".to_owned(),
        ));
    }
    Ok(frame.image_buffer)
}

/// Hardware `VideoToolbox` decoder converting Annex B H.264/HEVC access units back
/// into 8-bit planar YCbCr 4:2:2 [`VideoFrame`]s.
pub struct VtDecoder {
    profile: VtProfile,
    output_range: ColorRange,
    session: Option<DecompressionSession>,
    format_desc: Option<CMFormatDescription>,
    last_param_sets: Vec<Vec<u8>>,
    sample_bytes: Vec<u8>,
    timeline: crate::timeline::Timeline,
    output_slot: Arc<Mutex<Option<DecodedFrame>>>,
}

impl VtDecoder {
    /// Creates an uninitialized decoder that instantiates its `VideoToolbox`
    /// session automatically on the first keyframe carrying parameter sets.
    #[must_use]
    pub fn new(profile: VtProfile) -> Self {
        Self::with_output_range(profile, ColorRange::Limited)
    }

    /// Selects the numeric range of the decoder's output pixel buffer.
    #[must_use]
    pub fn with_output_range(profile: VtProfile, output_range: ColorRange) -> Self {
        Self {
            profile,
            output_range,
            session: None,
            format_desc: None,
            last_param_sets: Vec::new(),
            sample_bytes: Vec::new(),
            timeline: crate::timeline::Timeline::default(),
            output_slot: Arc::new(Mutex::new(None)),
        }
    }

    /// Decodes one Annex B access unit (waiting synchronously for the frame).
    /// Returns `Ok(None)` when waiting for the initial IDR parameter sets.
    ///
    /// # Errors
    /// Returns [`VtError`] on malformed bitstreams or hardware decode failure.
    pub fn decode_annexb(
        &mut self,
        annexb: &[u8],
        pts_90khz: u32,
    ) -> Result<Option<VideoFrame>, VtError> {
        self.decode_pixel_buffer(annexb, pts_90khz)?
            .as_ref()
            .map(|buffer| preview_pixel_buffer(buffer, pts_90khz, u16::MAX))
            .transpose()
    }

    /// Decodes into a retained native buffer, preserving the decoder's
    /// bit depth and chroma sampling. The call waits for the hardware result.
    ///
    /// # Errors
    /// Returns an error on malformed input or decoder failure.
    #[allow(unsafe_code)]
    pub fn decode_pixel_buffer(
        &mut self,
        annexb: &[u8],
        pts_90khz: u32,
    ) -> Result<Option<CVPixelBuffer>, VtError> {
        if matches!(self.profile, VtProfile::ProRes422) {
            return Err(VtError::Unsupported(
                "ProRes raw decode requires a QuickTime format description",
            ));
        }
        let is_hevc = self.profile.is_hevc();
        let (param_sets, _) = write_length_prefixed(annexb, is_hevc, &mut self.sample_bytes);
        if self.sample_bytes.is_empty() {
            return Ok(None);
        }
        if !param_sets.is_empty() && param_sets != self.last_param_sets {
            let fmt = build_format_description(&param_sets, is_hevc)?;
            let out_slot = Arc::clone(&self.output_slot);
            let want_fourcc = surface_format(self.profile, self.output_range);
            let key = apple_cf::cf::CFString::new("PixelFormatType");
            let val = apple_cf::cf::CFNumber::from_u64(u64::from(want_fourcc));
            let dest_attrs = apple_cf::cf::CFDictionary::from_pairs(&[(&key, &val)]);
            let session = DecompressionSession::new_with_image_buffer_attributes(
                &fmt,
                Some(&dest_attrs),
                move |decoded| {
                    *out_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(decoded);
                },
            )
            .map_err(|e| VtError::Codec(e.to_string()))?;
            // Older decoders may reject the optional scheduling hint.
            let _ = session.set_real_time(true);
            self.session = Some(session);
            self.format_desc = Some(fmt);
            self.last_param_sets = param_sets;
        }
        let (Some(session), Some(fmt)) = (self.session.as_ref(), self.format_desc.as_ref()) else {
            return Ok(None);
        };
        let block = CMBlockBuffer::create(&self.sample_bytes)
            .ok_or_else(|| VtError::Codec("failed creating CMBlockBuffer".to_owned()))?;
        let invalid = raw::CMTime {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        };
        let ticks = self.timeline.preview(pts_90khz)?;
        let timing = raw::CMSampleTimingInfo {
            duration: invalid,
            presentationTimeStamp: raw::CMTime {
                value: ticks,
                timescale: 90_000,
                flags: 1, // kCMTimeFlags_Valid
                epoch: 0,
            },
            decodeTimeStamp: invalid,
        };
        let sample_size = self.sample_bytes.len();
        let mut sb_ptr: raw::CMSampleBufferRef = ptr::null_mut();
        // SAFETY: `block` and `fmt` are valid retained CoreMedia objects for the
        // duration of this call; `timing` and `sample_size` live on stack with
        // counts matching `1`.
        let status = unsafe {
            raw::CMSampleBufferCreateReady(
                ptr::null(),
                block.as_ptr().cast(),
                fmt.as_ptr().cast(),
                1,
                1,
                &raw const timing,
                1,
                &raw const sample_size,
                &raw mut sb_ptr,
            )
        };
        if status != 0 || sb_ptr.is_null() {
            return Err(VtError::Codec(format!(
                "CMSampleBufferCreateReady failed: {status}"
            )));
        }
        // SAFETY: `CMSampleBufferCreateReady` returned status 0 and transferred
        // ownership of a +1 retained `CMSampleBufferRef`.
        let sb = unsafe { CMSampleBuffer::from_raw(sb_ptr.cast()) }
            .ok_or_else(|| VtError::Codec("null CMSampleBuffer".to_owned()))?;
        // decode() passes zero flags. With neither asynchronous nor temporal
        // processing enabled, VideoToolbox finishes the callback before it
        // returns. Always consume the slot, including a failed submission.
        let submitted = session.decode(&sb);
        let frame = self
            .output_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        submitted.map_err(|e| VtError::Codec(e.to_string()))?;
        self.timeline.commit(ticks);
        match frame {
            Some(frame) => finish_decode(frame, ticks),
            None => Ok(None),
        }
    }
}

#[allow(unsafe_code)]
fn build_format_description(
    param_sets: &[Vec<u8>],
    is_hevc: bool,
) -> Result<CMFormatDescription, VtError> {
    let ptrs: Vec<*const u8> = param_sets.iter().map(Vec::as_ptr).collect();
    let sizes: Vec<usize> = param_sets.iter().map(Vec::len).collect();
    let mut fmt_ptr: raw::CMFormatDescriptionRef = ptr::null_mut();
    // SAFETY: `ptrs` and `sizes` have identical lengths matching `param_sets`
    // and point to valid byte slices alive across this call.
    let status = unsafe {
        if is_hevc {
            raw::CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                ptr::null(),
                ptrs.len(),
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                ptr::null(),
                &raw mut fmt_ptr,
            )
        } else {
            raw::CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                ptrs.len(),
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                &raw mut fmt_ptr,
            )
        }
    };
    if status != 0 || fmt_ptr.is_null() {
        return Err(VtError::Codec(format!(
            "CMVideoFormatDescriptionCreate failed: {status}"
        )));
    }
    // SAFETY: status 0 returned a +1 retained `CMFormatDescriptionRef`.
    unsafe { CMFormatDescription::from_raw(fmt_ptr.cast_mut().cast()) }
        .ok_or_else(|| VtError::Codec("null CMFormatDescription".to_owned()))
}

#[cfg(test)]
mod rate_study;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_completion_checks_driver_status_and_the_original_time() {
        let callback = |status, presentation_time| DecodedFrame {
            status,
            presentation_time,
            image_buffer: None,
            duration: CMTime::INVALID,
            info_flags: 0,
        };
        let same = CMTime::new(1, 60);
        assert!(finish_decode(callback(0, same), 1500).unwrap().is_none());
        assert!(finish_decode(callback(-1, same), 1500).is_err());
        assert!(finish_decode(callback(0, same), 3000).is_err());
        assert!(finish_decode(callback(0, CMTime::INVALID), 0).is_err());
        let wrapped = CMTime::new(i64::from(u32::MAX), 90_000);
        assert!(finish_decode(callback(0, wrapped), 0).is_err());
        assert!(finish_decode(callback(0, wrapped), i64::from(u32::MAX)).is_ok());
    }

    #[test]
    fn hevc_422_10bit_hardware_round_trip_and_force_keyframe() {
        let cfg = VtEncoderConfig::hevc_422_1080p(60, 25_000_000);
        let mut enc = VtEncoder::new(cfg).expect("M6 should support HEVC Main 4:2:2 10-bit HW");
        let mut dec = VtDecoder::new(VtProfile::HevcMain42210);

        let f0 = VideoFrame::synthetic_1080p(0);
        let u0 = enc.encode_frame(&f0, false).unwrap();
        assert!(u0.is_idr, "first frame must be IDR");
        let dec0 = dec
            .decode_annexb(&u0.data, u0.pts_90khz)
            .unwrap()
            .expect("decoded frame 0");
        let (py, pu, pv, _) = dec0.quality_against(&f0);
        assert!(
            py > 38.0 && pu > 38.0 && pv > 38.0,
            "low HEVC 4:2:2 PSNR: Y={py:.2}, U={pu:.2}, V={pv:.2}"
        );

        let f1 = VideoFrame::synthetic_1080p(1);
        let u1 = enc.encode_frame(&f1, false).unwrap();
        assert!(!u1.is_idr, "second frame should be predicted P-frame");
        let dec1 = dec
            .decode_annexb(&u1.data, u1.pts_90khz)
            .unwrap()
            .expect("decoded frame 1");
        let (py1, pu1, pv1, _) = dec1.quality_against(&f1);
        assert!(
            py1 > 35.0 && pu1 > 35.0 && pv1 > 35.0,
            "low P-frame PSNR: Y={py1:.2}, U={pu1:.2}, V={pv1:.2}"
        );

        let f2 = VideoFrame::synthetic_1080p(2);
        let u2 = enc.encode_frame(&f2, true).unwrap();
        assert!(u2.is_idr, "force_keyframe must emit IDR");
        let dec2 = dec
            .decode_annexb(&u2.data, u2.pts_90khz)
            .unwrap()
            .expect("decoded frame 2");
        assert_eq!(dec0.pts_90khz, f0.pts_90khz);
        assert_eq!(dec1.pts_90khz, f1.pts_90khz);
        assert_eq!(dec2.pts_90khz, f2.pts_90khz);
    }
}
