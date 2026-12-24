//! Optional hardware codec adapter for Prism.
//!
//! Keeps all core Prism crates pure Rust while enabling hardware-accelerated
//! encoding/decoding on the platforms that provide it:
//!
//! - macOS: `VideoToolbox` (HEVC Main 4:2:2 10-bit, HEVC Main10, H.264 High,
//!   `ProRes` 422) with instant `ForceKeyFrame` recovery driven by Prism
//!   `FEEDBACK`.
//! - Linux: V4L2 memory-to-memory codec devices (H.264/HEVC), when present.
//! - Windows: Media Foundation transforms (H.264/HEVC).
//!
//! Every other target gets a fallback backend whose constructors return
//! [`VtError::Unsupported`], so the crate always compiles.

pub mod annexb;
mod live;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux", test))]
mod timeline;
pub use live::{LiveEncoder, LiveEncoderConfig, preview_nv12};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", test))]
mod nv12;
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{VtDecoder, VtEncoder};
#[cfg(target_os = "macos")]
pub use macos::{VtDecoder, VtEncoder, preview_pixel_buffer, probe_stream};
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub use unsupported::{VtDecoder, VtEncoder};
#[cfg(target_os = "windows")]
pub use windows::{VtDecoder, VtEncoder};

use prism_sdk::{CodecProfile, PixelFormat};

/// Neutral aliases for cross-platform callers (`Vt*` names are retained for compatibility).
pub type HwEncoder = VtEncoder;
pub type HwDecoder = VtDecoder;
pub type HwProfile = VtProfile;
pub type HwEncoderConfig = VtEncoderConfig;
pub type HwError = VtError;

/// Supported hardware encoder profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VtProfile {
    /// HEVC Main 4:2:2 10-bit (`main42210`, matches `CodecProfile::Hevc422` + `PixelFormat::P210Le`).
    HevcMain42210,
    /// HEVC Main 8-bit 4:2:0 (`nv12`).
    HevcMain,
    /// HEVC Main10 4:2:0 (`p010le`).
    HevcMain10,
    /// H.264 High 4:2:0 8-bit (`nv12`).
    H264High,
    /// Apple `ProRes` 422 Standard (10-bit 4:2:2 all-intra).
    ProRes422,
}

impl VtProfile {
    /// Corresponding Prism wire profile when applicable.
    #[must_use]
    pub const fn prism_profile(self) -> CodecProfile {
        match self {
            Self::HevcMain42210 | Self::HevcMain10 | Self::HevcMain => CodecProfile::Hevc422,
            Self::H264High => CodecProfile::Avc422,
            Self::ProRes422 => CodecProfile::ProRes422,
        }
    }

    /// Corresponding Prism negotiated pixel format.
    #[must_use]
    pub const fn prism_pixel_format(self) -> PixelFormat {
        match self {
            Self::HevcMain42210 | Self::ProRes422 => PixelFormat::P210Le,
            Self::HevcMain10 => PixelFormat::P010Le,
            Self::H264High | Self::HevcMain => PixelFormat::Nv12,
        }
    }

    /// Whether this profile emits HEVC NALUs (as opposed to H.264 or `ProRes`).
    #[must_use]
    pub const fn is_hevc(self) -> bool {
        matches!(
            self,
            Self::HevcMain42210 | Self::HevcMain10 | Self::HevcMain
        )
    }

    /// Whether this profile emits H.264 NALUs.
    #[must_use]
    pub const fn is_h264(self) -> bool {
        matches!(self, Self::H264High)
    }
}

/// Configuration for [`VtEncoder`].
#[derive(Clone, Copy, Debug)]
pub struct VtEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps_num: u16,
    pub fps_den: u16,
    pub profile: VtProfile,
    /// Target average bitrate in bits per second (ignored for `ProRes`).
    pub bitrate_bps: u32,
    /// Maximum keyframe interval in frames (`0` leaves `VideoToolbox` default).
    pub keyframe_interval: u32,
    /// Refuse software fallback when `true`.
    pub require_hardware: bool,
}

impl VtEncoderConfig {
    /// Efficient 1080p60 HEVC 4:2:2 preset. Probe the actual encoder and
    /// decoder before offering this profile. The rate excludes transport overhead.
    ///
    /// # Errors
    /// Rejects targets outside 25 to 50 decimal Mbps.
    pub const fn efficient_1080p60(target_mbps: u32) -> Result<Self, VtError> {
        if target_mbps < 25 || target_mbps > 50 {
            return Err(VtError::InvalidConfig("Efficient requires 25 to 50 Mbps"));
        }
        Ok(Self::hevc_422_1080p(60, target_mbps * 1_000_000))
    }

    /// Creates a low-latency 1080p `HEVC Main 4:2:2 10-bit` config matching Prism `0x2 HEVC_422`.
    #[must_use]
    pub const fn hevc_422_1080p(fps_num: u16, bitrate_bps: u32) -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps_num,
            fps_den: 1,
            profile: VtProfile::HevcMain42210,
            bitrate_bps,
            keyframe_interval: fps_num as u32,
            require_hardware: true,
        }
    }
}

/// Encoded whole-frame access unit emitted by [`VtEncoder`].
#[derive(Clone, Debug)]
pub struct EncodedUnit {
    /// Standard Annex B bitstream for H.264/HEVC (with VPS/SPS/PPS on keyframes),
    /// or raw `ProRes` frame bytes.
    pub data: Vec<u8>,
    pub pts_90khz: u32,
    pub is_idr: bool,
    pub encode_ns: u64,
}

/// Errors returned by `prism-hw`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtError {
    Unsupported(&'static str),
    InvalidConfig(&'static str),
    Codec(String),
}

impl core::fmt::Display for VtError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::InvalidConfig(msg) => write!(f, "invalid config: {msg}"),
            Self::Codec(msg) => write!(f, "hardware codec error: {msg}"),
        }
    }
}

impl std::error::Error for VtError {}

/// Checks encoder geometry and frame rate, shared by all backends.
pub(crate) fn validate_encoder_config(cfg: &VtEncoderConfig) -> Result<(), VtError> {
    if cfg.width == 0 || cfg.height == 0 || (cfg.width & 1) != 0 || (cfg.height & 1) != 0 {
        return Err(VtError::InvalidConfig(
            "encoder width and height must be nonzero and even",
        ));
    }
    if cfg.fps_num == 0 || cfg.fps_den == 0 {
        return Err(VtError::InvalidConfig(
            "fps_num and fps_den must be nonzero",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_sdk::VideoFrame;

    const PROFILES: [VtProfile; 5] = [
        VtProfile::H264High,
        VtProfile::HevcMain,
        VtProfile::HevcMain10,
        VtProfile::HevcMain42210,
        VtProfile::ProRes422,
    ];

    fn base_cfg() -> VtEncoderConfig {
        VtEncoderConfig {
            width: 320,
            height: 240,
            fps_num: 30,
            fps_den: 1,
            profile: VtProfile::H264High,
            bitrate_bps: 1_000_000,
            keyframe_interval: 30,
            require_hardware: false,
        }
    }

    #[test]
    fn invalid_encoder_configs_are_rejected_on_every_backend() {
        for (w, h, fps) in [
            (0, 240, 30),
            (320, 0, 30),
            (321, 240, 30),
            (320, 241, 30),
            (320, 240, 0),
        ] {
            let mut cfg = base_cfg();
            cfg.width = w;
            cfg.height = h;
            cfg.fps_num = fps;
            match VtEncoder::new(cfg) {
                Err(VtError::InvalidConfig(_)) => {}
                Err(e) => panic!("({w}x{h} @ {fps}) expected InvalidConfig, got {e:?}"),
                Ok(_) => panic!("({w}x{h} @ {fps}) must be rejected"),
            }
        }
    }

    /// The same body runs on every backend: a profile either works end to end
    /// or is capability-gated with `Unsupported`; it never panics.
    #[test]
    fn encoder_decoder_contract_never_panics() {
        for profile in PROFILES {
            let mut cfg = base_cfg();
            cfg.profile = profile;
            let require_h264 = profile == VtProfile::H264High && windows_ci();
            let mut enc = match VtEncoder::new(cfg) {
                Ok(enc) => enc,
                Err(VtError::Unsupported(_) | VtError::Codec(_)) if !require_h264 => continue,
                Err(e) => panic!("{profile:?}: unexpected constructor error {e:?}"),
            };

            let frame = VideoFrame::blank(320, 240, 1234).expect("blank frame");
            let unit = enc
                .encode_frame(&frame, true)
                .unwrap_or_else(|e| panic!("{profile:?}: first frame must encode: {e:?}"));
            assert!(!unit.data.is_empty(), "{profile:?}: empty access unit");
            assert_eq!(unit.pts_90khz, 1234);
            assert!(unit.is_idr, "{profile:?}: forced keyframe must be IDR");

            let mut dec = VtDecoder::new(profile);
            match dec.decode_annexb(&unit.data, unit.pts_90khz) {
                Ok(Some(decoded)) => {
                    assert_eq!(decoded.width, 320, "{profile:?}");
                    assert_eq!(decoded.height, 240, "{profile:?}");
                }
                // A transform can buffer the first frame. The multi-frame
                // test requires decoded output and exact PTS on Windows CI.
                Ok(None) => {}
                Err(VtError::Unsupported(_)) if !require_h264 => {}
                Err(e) => panic!("{profile:?}: unexpected decode error {e:?}"),
            }
        }
    }

    #[test]
    fn decoder_rejects_garbage_without_panicking() {
        for profile in [VtProfile::H264High, VtProfile::HevcMain10] {
            let mut dec = VtDecoder::new(profile);
            for garbage in [
                [0u8; 64].as_slice(),
                &[0, 0, 0, 1, 0x67, 0xff, 0xff],
                &[0, 0, 1, 0x40, 0x01],
            ] {
                // Any `Result` is acceptable for garbage; a panic is not.
                let _ = dec.decode_annexb(garbage, 0);
            }
        }
    }

    pub(super) fn windows_ci() -> bool {
        cfg!(target_os = "windows") && std::env::var_os("GITHUB_ACTIONS").is_some()
    }

    #[test]
    fn decoder_preserves_distinct_pts_across_frames() {
        let require_h264 = windows_ci();
        let mut cfg = base_cfg();
        cfg.profile = VtProfile::H264High;
        let mut enc = match VtEncoder::new(cfg) {
            Ok(enc) => enc,
            Err(VtError::Unsupported(_) | VtError::Codec(_)) if !require_h264 => return,
            Err(e) => panic!("unexpected encoder error: {e:?}"),
        };
        let mut dec = VtDecoder::new(VtProfile::H264High);
        let pts_seq = [0u32, 3000, 6000, 9000, 12_000];
        let mut seen = Vec::new();
        for (i, &pts) in pts_seq.iter().enumerate() {
            let frame = VideoFrame::blank(320, 240, pts).expect("blank frame");
            let unit = enc.encode_frame(&frame, i == 0).expect("encode");
            match dec.decode_annexb(&unit.data, unit.pts_90khz) {
                Ok(Some(decoded)) => {
                    assert_eq!((decoded.width, decoded.height), (320, 240));
                    seen.push(decoded.pts_90khz);
                }
                Ok(None) => {}
                Err(VtError::Unsupported(_)) if !require_h264 => return,
                Err(e) => panic!("unexpected decode error: {e:?}"),
            }
        }
        if require_h264 {
            assert!(seen.len() >= 2, "Windows H.264 produced {seen:?}");
            assert_eq!(seen, pts_seq[..seen.len()]);
        } else if seen.len() >= 2 {
            assert_eq!(seen.windows(2).filter(|w| w[0] == w[1]).count(), 0);
        }
    }

    #[test]
    fn efficient_limits_bitrate_and_requires_hardware() {
        for target in [24, 51, u32::MAX] {
            assert!(VtEncoderConfig::efficient_1080p60(target).is_err());
        }
        for target in [25, 50] {
            let config = VtEncoderConfig::efficient_1080p60(target).unwrap();
            assert!(config.require_hardware);
            assert_eq!(
                (config.width, config.height, config.fps_num, config.fps_den),
                (1920, 1080, 60, 1)
            );
            assert_eq!(config.bitrate_bps, target * 1_000_000);
            assert_eq!(config.profile, VtProfile::HevcMain42210);
        }
    }

    #[test]
    fn profile_wire_mapping_matches_chroma_layout() {
        assert_eq!(VtProfile::H264High.prism_pixel_format(), PixelFormat::Nv12);
        assert_eq!(VtProfile::HevcMain.prism_pixel_format(), PixelFormat::Nv12);
        assert_eq!(
            VtProfile::HevcMain10.prism_pixel_format(),
            PixelFormat::P010Le
        );
        assert_eq!(
            VtProfile::HevcMain42210.prism_pixel_format(),
            PixelFormat::P210Le
        );
        assert_eq!(
            VtProfile::ProRes422.prism_profile(),
            CodecProfile::ProRes422
        );
    }
}
