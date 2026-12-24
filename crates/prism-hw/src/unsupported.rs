//! Fallback backend for targets without a hardware codec integration.
//!
//! Every operation reports [`VtError::Unsupported`]; nothing here can fail at
//! runtime in any other way.

use prism_sdk::VideoFrame;

use crate::{EncodedUnit, VtEncoderConfig, VtError, VtProfile};

const UNSUPPORTED: &str = "no hardware codec backend for this target";

/// Encoder stub: construction always fails with [`VtError::Unsupported`].
pub struct VtEncoder {
    cfg: VtEncoderConfig,
}

impl VtEncoder {
    pub(crate) fn new_live(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        Self::new(cfg)
    }
    pub(crate) fn encode_buffer(
        &mut self,
        _frame: &prism_sdk::FrameBuffer,
        _force: bool,
    ) -> Result<EncodedUnit, VtError> {
        Err(VtError::Unsupported(UNSUPPORTED))
    }

    /// Reports that live bitrate updates are unavailable on this backend.
    ///
    /// # Errors
    /// Returns [`VtError::Unsupported`].
    pub fn set_bitrate_bps(&mut self, _bps: u32) -> Result<(), VtError> {
        Err(VtError::Unsupported(
            "live bitrate updates require VideoToolbox",
        ))
    }

    /// Always returns [`VtError::Unsupported`] on this target.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] for invalid geometry or frame rate, then
    /// [`VtError::Unsupported`] because no backend exists.
    pub fn new(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        crate::validate_encoder_config(&cfg)?;
        Err(VtError::Unsupported(UNSUPPORTED))
    }

    /// Always returns [`VtError::Unsupported`] on this target.
    ///
    /// # Errors
    /// Always [`VtError::Unsupported`].
    pub fn encode_frame(
        &mut self,
        _frame: &VideoFrame,
        _force_keyframe: bool,
    ) -> Result<EncodedUnit, VtError> {
        Err(VtError::Unsupported(UNSUPPORTED))
    }
}

/// Decoder stub: every decode reports [`VtError::Unsupported`].
pub struct VtDecoder {
    profile: VtProfile,
}

impl VtDecoder {
    /// Creates a decoder stub; nothing is initialized on this target.
    #[must_use]
    pub const fn new(profile: VtProfile) -> Self {
        Self { profile }
    }

    /// The profile this decoder was created for.
    #[must_use]
    pub const fn profile(&self) -> VtProfile {
        self.profile
    }

    /// Always returns [`VtError::Unsupported`] on this target.
    ///
    /// # Errors
    /// Always [`VtError::Unsupported`].
    pub fn decode_annexb(
        &mut self,
        _annexb: &[u8],
        _pts_90khz: u32,
    ) -> Result<Option<VideoFrame>, VtError> {
        Err(VtError::Unsupported(UNSUPPORTED))
    }
}
