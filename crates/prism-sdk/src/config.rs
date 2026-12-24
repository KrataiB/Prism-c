//! SDK configuration, identity helpers, and telemetry snapshots.

mod identity;

pub use identity::{KeyIdentity, parse_psk_hex, parse_public_key_hex};

use core::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use prism::codec::geometry;
use prism::crypto::Zeroizing;
use prism::media::sender::{FecMode, max_strip_bytes};
use prism::negotiation;
use prism::protocol::{
    self, BurstGroupSize, CipherSuite, CodecProfile, GeometryId, PixelFormat, Role,
};

use crate::error::{Result, SdkError};

/// Supported pure-Rust video codecs exposed by `prism-sdk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecKind {
    /// Uncompressed 8-bit 4:2:2 strips (lossless, ~2 Gbps at 1080p60).
    Raw,
    /// Native lossless codec with split-block coding.
    SplitBlocks,
    /// Native lossless codec with radix-10 packing.
    Radix10,
    /// Native lossless coding with radix-10 runs.
    Lossless,
    /// JPEG XS 8-bit 4:2:2 intra strips. Quantization can change samples.
    #[cfg(feature = "jpegxs")]
    JpegXs(JpegXsConfig),
    /// External hardware or third-party full-frame access-unit codec carried over
    /// Prism transport (`strip_count = 1`, `strip_id = 0`, `LAST_STRIP` set).
    External {
        profile: CodecProfile,
        geometry_id: GeometryId,
        pixel_format: PixelFormat,
        max_unit_bytes: u32,
    },
}

impl CodecKind {
    pub(crate) const fn lossless_codec(self) -> Option<geometry::LosslessCodec> {
        match self {
            Self::SplitBlocks => Some(geometry::LosslessCodec::SplitBlocks),
            Self::Radix10 => Some(geometry::LosslessCodec::Radix10),
            Self::Lossless => Some(geometry::LosslessCodec::RowRuns),
            _ => None,
        }
    }

    /// Wire [`CodecProfile`] carried in P2.1 headers and P3 negotiation.
    #[must_use]
    pub const fn profile(self) -> CodecProfile {
        match self {
            Self::Raw => CodecProfile::Raw,
            Self::SplitBlocks => CodecProfile::SplitBlocks,
            Self::Radix10 => CodecProfile::Radix10,
            Self::Lossless => CodecProfile::Lossless,
            #[cfg(feature = "jpegxs")]
            Self::JpegXs(_) => CodecProfile::JpegXs422,
            Self::External { profile, .. } => profile,
        }
    }

    /// Strip row boundary table used by this codec.
    #[must_use]
    pub const fn geometry_id(self) -> GeometryId {
        match self {
            Self::External { geometry_id, .. } => geometry_id,
            _ => geometry::geometry_for_profile(self.profile()),
        }
    }

    /// Whether a persistent pool for strip coding is requested.
    #[must_use]
    pub const fn parallel_strips(self) -> bool {
        match self {
            #[cfg(feature = "jpegxs")]
            Self::JpegXs(cfg) => cfg.parallel_strips,
            _ => false,
        }
    }
}

/// Tuning for general JPEG XS encoding. Studio uses a fixed byte budget,
/// its own decomposition and quantization, and requires parallel strips.
#[cfg(feature = "jpegxs")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JpegXsConfig {
    /// Quantization step with Annex H band weights and uniform rounding
    /// (`2` ≈ 45–51 dB Y / 45–56 dB UV, `3` ≈ 39–48 dB Y / 41–53 dB UV,
    /// `4` ≈ 35–44 dB Y / 38–50 dB UV on 1080p planar 4:2:2 strips).
    pub quantization: u8,
    /// Horizontal DWT decomposition levels (`0..=5`, default `5`).
    pub levels_x: u8,
    /// Vertical DWT decomposition levels (`0..=2`, default `2`).
    pub levels_y: u8,
    /// Encode/decode the nine independent strips concurrently on a bounded worker pool.
    pub parallel_strips: bool,
}

/// Wavelet configuration for a fixed-budget 8-bit 4:2:2 rendition.
/// The profile is identified inside each JPEG XS codestream. Confirm
/// support on every intended receiver before selecting High.
#[cfg(feature = "jpegxs")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioProfile {
    /// Main 422.10 with one vertical level, two rows per precinct.
    #[default]
    Main,
    /// High 444.12 with two vertical levels, four rows per precinct.
    /// The input and output sampling remain 4:2:2.
    High,
}

#[cfg(feature = "jpegxs")]
impl Default for JpegXsConfig {
    fn default() -> Self {
        Self {
            quantization: 3,
            levels_x: 5,
            levels_y: 2,
            parallel_strips: true,
        }
    }
}

/// Common session configuration for both [`crate::Sender`] and [`crate::Receiver`].
pub struct StreamConfig {
    pub bind_addr: SocketAddr,
    pub peer_addr: Option<SocketAddr>,
    pub local_identity: KeyIdentity,
    pub peer_public_key: [u8; 32],
    pub psk: Option<Zeroizing<[u8; 32]>>,
    pub suite: CipherSuite,
    pub codec: CodecKind,
    pub fec: FecMode,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub mtu_width: u16,
    pub pacing_mbps: Option<u32>,
    pub refresh_k: u8,
    pub require_cookie: bool,
    pub use_lpt: bool,
    pub handshake_timeout_ms: u32,
    pub rcvbuf_bytes: usize,
    /// Optional deterministic packet drop simulator on sender (`0.0..=1.0`).
    pub drop_rate: f64,
}

impl fmt::Debug for StreamConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamConfig")
            .field("bind_addr", &self.bind_addr)
            .field("peer_addr", &self.peer_addr)
            .field("local_fingerprint", &self.local_identity.fingerprint())
            .field("has_psk", &self.psk.is_some())
            .field("suite", &self.suite)
            .field("codec", &self.codec)
            .field("fec", &self.fec)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps_num", &self.fps_num)
            .field("fps_den", &self.fps_den)
            .field("mtu_width", &self.mtu_width)
            .field("pacing_mbps", &self.pacing_mbps)
            .field("require_cookie", &self.require_cookie)
            .field("drop_rate", &self.drop_rate)
            .finish_non_exhaustive()
    }
}

impl StreamConfig {
    pub(crate) fn pacing_hint(&self) -> u16 {
        let default = match self.codec.profile() {
            CodecProfile::Avc422 | CodecProfile::Hevc422 => 150,
            _ => 2_500,
        };
        self.pacing_mbps
            .map_or(default, |rate| u16::try_from(rate).unwrap_or(u16::MAX))
    }

    pub(crate) fn negotiation_params(
        &self,
        codec: &dyn crate::VideoCodec,
        role: Role,
    ) -> negotiation::Params {
        let pacing = self.pacing_hint();
        let mut flags = protocol::neg_flag::REQUIRE_AUTH | protocol::neg_flag::ENCRYPT;
        if self.suite.uses_psk() {
            flags |= protocol::neg_flag::PSK_USED;
        }
        let mut capabilities = protocol::capability::FEEDBACK_EXT
            | protocol::capability::COOKIE_SUPPORTED
            | protocol::capability::MTU_PROBE_ACK;
        if matches!(self.fec, FecMode::BurstXor { .. }) {
            capabilities |= protocol::capability::BURST_FEC;
        }
        negotiation::Params {
            version: protocol::P3_VERSION,
            role,
            codec_profiles: 1 << (codec.profile() as u8),
            width: self.width,
            height: self.height,
            fps_num: self.fps_num,
            fps_den: self.fps_den,
            pixfmt: codec.pixel_format(),
            strip_count: codec.strip_count(),
            geometry_id: codec.geometry_id(),
            mtu_width: self.mtu_width,
            pacing_open_mbps: pacing,
            pacing_steady_mbps: pacing,
            flags,
            capabilities,
        }
    }

    /// Creates a sane 1080p60 configuration with Noise IK + AES-128-GCM and interleaved `G8` burst FEC.
    #[must_use]
    pub fn default_1080p60(
        bind_addr: SocketAddr,
        local_identity: KeyIdentity,
        peer_public_key: [u8; 32],
        codec: CodecKind,
    ) -> Self {
        Self {
            bind_addr,
            peer_addr: None,
            local_identity,
            peer_public_key,
            psk: None,
            suite: CipherSuite::IkAesGcm,
            codec,
            fec: FecMode::BurstXor {
                group_size: BurstGroupSize::G8,
                interleaved: true,
            },
            width: geometry::WIDTH_1080P,
            height: geometry::HEIGHT_1080P,
            fps_num: 60,
            fps_den: 1,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            pacing_mbps: None,
            refresh_k: geometry::DEFAULT_REFRESH_K,
            require_cookie: true,
            use_lpt: false,
            handshake_timeout_ms: 8_000,
            rcvbuf_bytes: prism_platform::udp::DEFAULT_RCVBUF_BYTES,
            drop_rate: 0.0,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 || (self.width & 1) != 0 || (self.height & 1) != 0 {
            return Err(SdkError::InvalidConfig(
                "frame width and height must be nonzero and even",
            ));
        }
        if !matches!(self.codec, CodecKind::External { .. })
            && (self.width != geometry::WIDTH_1080P || self.height != geometry::HEIGHT_1080P)
        {
            return Err(SdkError::InvalidConfig(
                "9-strip software codecs currently require 1920x1080 pictures",
            ));
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(SdkError::InvalidConfig(
                "fps_num and fps_den must be nonzero",
            ));
        }
        if !(protocol::P2_MIN_MTU_WIDTH..=protocol::P2_MAX_MTU_WIDTH).contains(&self.mtu_width) {
            return Err(SdkError::InvalidConfig("mtu_width out of P2.1 bounds"));
        }
        if self.suite.uses_psk() && self.psk.is_none() {
            return Err(SdkError::InvalidConfig("PSK suite requires a 32-byte PSK"));
        }
        if !self.drop_rate.is_finite() || !(0.0..=1.0).contains(&self.drop_rate) {
            return Err(SdkError::InvalidConfig(
                "drop_rate must be finite in 0.0..=1.0",
            ));
        }
        if self.pacing_mbps == Some(0) {
            return Err(SdkError::InvalidConfig("pacing_mbps must be positive"));
        }
        if let CodecKind::External { max_unit_bytes, .. } = self.codec {
            let max_allowed = max_strip_bytes(self.mtu_width, FecMode::StripXor) as u32;
            if max_unit_bytes == 0 || max_unit_bytes > max_allowed {
                return Err(SdkError::InvalidConfig(
                    "external codec max_unit_bytes out of P2.1 fragment bounds",
                ));
            }
        }
        Ok(())
    }
}

/// Burst XOR FEC is used only when both peers advertise it (8.7); otherwise
/// the strip-local XOR baseline applies.
pub(crate) fn effective_fec(requested: FecMode, peer_caps: u32) -> FecMode {
    match requested {
        FecMode::BurstXor { .. } if peer_caps & protocol::capability::BURST_FEC != 0 => requested,
        _ => FecMode::StripXor,
    }
}

/// Cumulative sender metrics.
#[derive(Clone, Copy, Debug, Default)]
pub struct SenderStats {
    pub frames_sent: u64,
    pub strips_sent: u64,
    pub coded_bytes: u64,
    pub wire_payload_bytes: u64,
    pub packets_sent: u64,
    pub packets_dropped: u64,
    pub feedback_received: u64,
    pub control_rejected: u64,
    pub last_loss_permille: u16,
    /// Most recent receiver-reported transit jitter estimate, microseconds.
    pub last_jitter_us: u16,
    pub stale_idr_requests: u64,
    pub handshake_duration: Duration,
}

/// Cumulative receiver metrics.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReceiverStats {
    pub datagrams_received: u64,
    pub strips_completed: u64,
    pub strips_repaired: u64,
    pub strips_expired: u64,
    pub feedback_sent: u64,
    pub control_received: u64,
    pub control_rejected: u64,
    pub handshake_duration: Duration,
}

#[cfg(test)]
mod tests {
    use super::{CodecKind, KeyIdentity, SdkError, StreamConfig, effective_fec};
    use prism::media::sender::FecMode;
    use prism::protocol::{BurstGroupSize, CodecProfile, GeometryId, PixelFormat, capability};

    fn valid_config() -> StreamConfig {
        StreamConfig::default_1080p60(
            ([127, 0, 0, 1], 0).into(),
            KeyIdentity::from_secret_bytes([1; 32]),
            KeyIdentity::from_secret_bytes([2; 32]).public_key(),
            CodecKind::Lossless,
        )
    }

    #[test]
    fn stream_config_rejects_invalid_geometry_and_rates() {
        let mut cfg = valid_config();
        cfg.validate().unwrap();
        for (width, height) in [
            (0, 1080),
            (1920, 0),
            (1919, 1080),
            (1920, 1079),
            (3840, 2160),
        ] {
            (cfg.width, cfg.height) = (width, height);
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
        let mut cfg = valid_config();
        for (num, den) in [(0, 1), (60, 0)] {
            (cfg.fps_num, cfg.fps_den) = (num, den);
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
        let mut cfg = valid_config();
        for rate in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01, 1.01] {
            cfg.drop_rate = rate;
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
        for rate in [0.0, 1.0] {
            cfg.drop_rate = rate;
            cfg.validate().unwrap();
        }
        cfg.pacing_mbps = Some(0);
        assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        cfg.pacing_mbps = Some(1);
        cfg.validate().unwrap();
    }

    #[test]
    fn stream_config_enforces_mtu_and_external_capacity() {
        let mut cfg = valid_config();
        for mtu in [255, 8933] {
            cfg.mtu_width = mtu;
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
        for mtu in [256, 8932] {
            cfg.mtu_width = mtu;
            cfg.validate().unwrap();
        }
        cfg.mtu_width = 1390;
        (cfg.width, cfg.height) = (3840, 2160);
        let external = |max_unit_bytes| CodecKind::External {
            profile: CodecProfile::Avc422,
            geometry_id: GeometryId::EvenRowBoundaries,
            pixel_format: PixelFormat::I422,
            max_unit_bytes,
        };
        for size in [1, 2_843_940] {
            cfg.codec = external(size);
            cfg.validate().unwrap();
        }
        for size in [0, 2_843_941] {
            cfg.codec = external(size);
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
        cfg.codec = external(1);
        for (width, height) in [(0, 2160), (3840, 0), (3839, 2160), (3840, 2159)] {
            (cfg.width, cfg.height) = (width, height);
            assert!(matches!(cfg.validate(), Err(SdkError::InvalidConfig(_))));
        }
    }

    #[test]
    fn burst_fec_requires_both_peers() {
        let burst = FecMode::BurstXor {
            group_size: BurstGroupSize::G8,
            interleaved: true,
        };
        assert_eq!(burst, effective_fec(burst, capability::BURST_FEC));
        assert_eq!(FecMode::StripXor, effective_fec(burst, 0));
        assert_eq!(
            FecMode::StripXor,
            effective_fec(FecMode::StripXor, capability::BURST_FEC)
        );
    }
}
