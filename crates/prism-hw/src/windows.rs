//! Windows Media Foundation backend.
//!
//! Uses the system video encoder/decoder transforms (`MFTEnumEx`) through the
//! `windows` crate. Hardware transforms are preferred; the software MFT is the
//! fallback, so the same code runs on any Windows install.
//!
//! `MFTEnumEx` returns an array allocated by COM. Release the activation
//! references and free the array with `CoTaskMemFree` after enumeration.

mod events;
use events::{Direction, Events};
use std::sync::OnceLock;

use prism_sdk::VideoFrame;
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_VERSION, MFCreateAlignedMemoryBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ALL,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_TRANSCODE_ONLY, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Result as WinResult};

use crate::{EncodedUnit, VtEncoderConfig, VtError, VtProfile};

const MF_E_TRANSFORM_NEED_MORE_INPUT: u32 = 0xC00D_6D72;
const MF_E_MORE_DATA: u32 = 0x8007_00EA;

/// Process-wide, reference-counted Media Foundation runtime.
struct MfRuntime;

#[allow(unsafe_code)]
impl MfRuntime {
    fn acquire() -> WinResult<()> {
        static STARTED: OnceLock<bool> = OnceLock::new();
        let ok = *STARTED.get_or_init(|| {
            // SAFETY: `MFStartup` initializes Media Foundation once for the
            // lifetime of the process; it must stay alive for active MFTs.
            unsafe { MFStartup(MF_VERSION, 0).is_ok() }
        });
        if ok {
            Ok(())
        } else {
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ))
        }
    }
}

fn codec_guid(profile: VtProfile, encode: bool) -> Option<GUID> {
    match profile {
        VtProfile::H264High => Some(MFVideoFormat_H264),
        VtProfile::HevcMain | VtProfile::HevcMain42210 | VtProfile::HevcMain10 => {
            Some(MFVideoFormat_HEVC)
        }
        VtProfile::ProRes422 => {
            let _ = encode;
            None
        }
    }
}

fn activate_first<T, U>(
    entries: &mut [Option<T>],
    activate: impl FnMut(&T) -> Option<U>,
) -> Option<U> {
    let chosen = entries.iter().flatten().find_map(activate);
    // CoTaskMemFree releases only the array, including when selection stopped early.
    entries.fill_with(|| None);
    chosen
}

#[allow(unsafe_code)]
fn find_transform(
    category: GUID,
    input_subtype: GUID,
    output_subtype: GUID,
    hardware_only: bool,
) -> Result<(IMFTransform, Events), VtError> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input_subtype,
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    for flags in [
        MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_TRANSCODE_ONLY | MFT_ENUM_FLAG_ALL,
        MFT_ENUM_FLAG_ALL,
    ] {
        if hardware_only && flags != MFT_ENUM_FLAG_HARDWARE {
            break;
        }
        let mut activations: *mut Option<windows::Win32::Media::MediaFoundation::IMFActivate> =
            std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `in_info` and `out_info` live on the stack for the call, and
        // the two out-pointers are valid. On success MF allocates the activation
        // array, released below with the COM allocator.
        let res = unsafe {
            MFTEnumEx(
                category,
                flags,
                Some(&raw const in_info),
                Some(&raw const out_info),
                &raw mut activations,
                &raw mut count,
            )
        };
        let mut chosen = None;
        if res.is_ok() && !activations.is_null() {
            // SAFETY: On success MFTEnumEx gives us exclusive ownership of an
            // array of `count` initialized entries until CoTaskMemFree below.
            let entries = unsafe { std::slice::from_raw_parts_mut(activations, count as usize) };
            chosen = activate_first(entries, |activation| {
                // SAFETY: The activation reference stays live for the call.
                let transform = unsafe { activation.ActivateObject::<IMFTransform>() }.ok()?;
                let events = Events::open(&transform).ok()?;
                Some((transform, events))
            });
        }
        // SAFETY: null is accepted, and otherwise the array came from MFTEnumEx.
        unsafe { CoTaskMemFree(Some(activations.cast())) };
        if let Some(mft) = chosen {
            return Ok(mft);
        }
    }
    Err(VtError::Unsupported(
        "no Media Foundation transform for this codec",
    ))
}

fn hresult_code(err: &windows::core::Error) -> u32 {
    err.code().0 as u32
}

fn mf_error(context: &str, err: &windows::core::Error) -> VtError {
    VtError::Codec(format!("{context}: {err}"))
}

#[allow(unsafe_code)]
fn encoder_media_type(
    subtype: GUID,
    cfg: &VtEncoderConfig,
    live: bool,
) -> Result<IMFMediaType, VtError> {
    let frame_size = (u64::from(cfg.width) << 32) | u64::from(cfg.height);
    let frame_rate = (u64::from(cfg.fps_num) << 32) | u64::from(cfg.fps_den);
    // SAFETY: MF creates the media type and copies the supplied attribute values.
    unsafe {
        let media_type = MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| mf_error("major type", &e))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &raw const subtype)
            .map_err(|e| mf_error("subtype", &e))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| mf_error("frame size", &e))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| mf_error("frame rate", &e))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| mf_error("interlace mode", &e))?;
        if live {
            use windows::Win32::Media::MediaFoundation::{
                MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
                MF_MT_YUV_MATRIX, MFNominalRange_16_235, MFVideoPrimaries_BT709,
                MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
            };
            for (key, value) in [
                (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
                (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
                (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
                (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
            ] {
                media_type
                    .SetUINT32(&raw const key, value as u32)
                    .map_err(|e| mf_error("live color description", &e))?;
            }
        }
        Ok(media_type)
    }
}

fn sample_time(ticks: i64) -> Result<i64, VtError> {
    i64::try_from(i128::from(ticks) * 1_000 / 9)
        .map_err(|_| VtError::InvalidConfig("Media Foundation timestamp overflow"))
}

fn wire_time(time: i64) -> Result<u32, VtError> {
    if time < 0 {
        return Err(VtError::Codec(
            "negative Media Foundation timestamp".to_owned(),
        ));
    }
    // Recover the nearest 90 kHz tick and discard only the driver epoch.
    Ok(((i128::from(time) * 9 + 500) / 1_000) as u32)
}

/// Media Foundation encoder.
pub struct VtEncoder {
    events: Events,
    mft: IMFTransform,
    cfg: VtEncoderConfig,
    nv12: Vec<u8>,
    configured: bool,
    timeline: crate::timeline::Timeline,
}

impl VtEncoder {
    /// Creates an encoder from a Media Foundation transform for the profile.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] for invalid geometry, frame rate, or zero bitrate.
    /// [`VtError::Unsupported`] when no transform exists for the profile.
    pub fn new(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        crate::validate_encoder_config(&cfg)?;
        if matches!(
            cfg.profile,
            VtProfile::HevcMain42210 | VtProfile::HevcMain10
        ) {
            return Err(VtError::Unsupported(
                "Media Foundation encoder uses 8-bit NV12 input",
            ));
        }
        let subtype = codec_guid(cfg.profile, true).ok_or(VtError::Unsupported(
            "ProRes encoding is not available here",
        ))?;
        if cfg.bitrate_bps == 0 {
            return Err(VtError::InvalidConfig(
                "Media Foundation requires a positive bitrate",
            ));
        }
        MfRuntime::acquire().map_err(|e| VtError::Codec(e.to_string()))?;
        let (mft, events) = find_transform(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFVideoFormat_NV12,
            subtype,
            cfg.require_hardware,
        )?;
        Ok(Self {
            events,
            mft,
            cfg,
            nv12: Vec::new(),
            configured: false,
            timeline: crate::timeline::Timeline::default(),
        })
    }

    pub(crate) fn new_live(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
            CODECAPI_AVEncMPVGOPSize, eAVEncCommonRateControlMode_CBR,
        };
        let mut encoder = Self::new(cfg)?;
        encoder.control(
            CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
        )?;
        encoder.control(CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
        encoder.control(CODECAPI_AVEncMPVGOPSize, cfg.keyframe_interval)?;
        encoder.configure(true)?;
        Ok(encoder)
    }

    #[allow(unsafe_code)]
    fn control(&self, key: GUID, value: u32) -> Result<(), VtError> {
        use windows::{
            Win32::{Media::MediaFoundation::ICodecAPI, System::Variant::VARIANT},
            core::Interface,
        };
        let api = self
            .mft
            .cast::<ICodecAPI>()
            .map_err(|_| VtError::Unsupported("encoder has no ICodecAPI"))?;
        let setting = VARIANT::from(value);
        // SAFETY: both pointers reference initialized values for the synchronous COM call.
        unsafe { api.SetValue(&raw const key, &raw const setting) }
            .map_err(|e| mf_error("codec property", &e))
    }

    #[allow(unsafe_code)]
    fn configure(&mut self, live: bool) -> Result<(), VtError> {
        let (subtype, profile) = match self.cfg.profile {
            VtProfile::H264High => (MFVideoFormat_H264, eAVEncH264VProfile_High.0 as u32),
            VtProfile::HevcMain => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
            _ => return Err(VtError::Unsupported("unsupported profile")),
        };
        let in_type = encoder_media_type(MFVideoFormat_NV12, &self.cfg, live)?;
        let out_type = encoder_media_type(subtype, &self.cfg, live)?;
        // SAFETY: both media types were created by MF and are valid for the
        // lifetime of these calls. Stream 0 is the selected transform's stream.
        unsafe {
            if let Ok(attrs) = self.mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, self.cfg.bitrate_bps)
                .map_err(|e| mf_error("avg bitrate", &e))?;
            out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                .map_err(|e| mf_error("codec profile", &e))?;
            self.mft
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| mf_error("encoder SetOutputType", &e))?;
            self.mft
                .SetInputType(0, &in_type, 0)
                .map_err(|e| mf_error("encoder SetInputType", &e))?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| mf_error("begin streaming", &e))?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| mf_error("start of stream", &e))?;
        }
        self.configured = true;
        Ok(())
    }

    /// Update the mean bitrate when supported by the transform.
    /// # Errors
    /// Rejects zero or unavailable codec controls.
    pub fn set_bitrate_bps(&mut self, bps: u32) -> Result<(), VtError> {
        if bps == 0 {
            return Err(VtError::InvalidConfig("zero bitrate"));
        }
        self.control(
            windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonMeanBitRate,
            bps,
        )?;
        self.cfg.bitrate_bps = bps;
        Ok(())
    }

    /// Encodes one 8-bit planar YCbCr 4:2:2 frame as an Annex B access unit.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] on geometry mismatch or
    /// [`VtError::Codec`] on Media Foundation failure.
    #[allow(unsafe_code)]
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
        if !self.configured {
            self.configure(false)?;
        }
        let t0 = std::time::Instant::now();
        crate::nv12::from_i422(frame, &mut self.nv12)?;
        let sample = create_sample(&self.nv12)?;
        self.submit(&sample, frame.pts_90khz, force_keyframe, t0)
    }
    pub(crate) fn encode_buffer(
        &mut self,
        frame: &prism_sdk::FrameBuffer,
        force: bool,
    ) -> Result<EncodedUnit, VtError> {
        let t0 = std::time::Instant::now();
        let sample = create_sample(frame.as_bytes())?;
        self.submit(&sample, frame.pts_90khz(), force, t0)
    }
    #[allow(unsafe_code)]
    fn submit(
        &mut self,
        sample: &IMFSample,
        pts_90khz: u32,
        force_keyframe: bool,
        t0: std::time::Instant,
    ) -> Result<EncodedUnit, VtError> {
        let ticks = self.timeline.preview(pts_90khz)?;
        let time = sample_time(ticks)?;
        self.events.wait(Direction::Input)?;
        // SAFETY: `sample` carries the initialized NV12 bytes created above.
        unsafe {
            sample
                .SetSampleTime(time)
                .map_err(|e| mf_error("sample time", &e))?;
            let duration = 10_000_000 * i64::from(self.cfg.fps_den) / i64::from(self.cfg.fps_num);
            sample
                .SetSampleDuration(duration)
                .map_err(|e| mf_error("sample duration", &e))?;
            if force_keyframe
                && self.control(CODECAPI_AVENCVIDEOFORCEKEYFRAME, 1).is_err()
                && let Ok(attrs) = self.mft.GetAttributes()
            {
                let _ = attrs.SetUINT32(&CODECAPI_AVENCVIDEOFORCEKEYFRAME, 1);
            }
            self.mft
                .ProcessInput(0, sample, 0)
                .map_err(|e| mf_error("ProcessInput", &e))?;
        }
        self.timeline.commit(ticks);
        let raw = self.drain_output(time)?;
        let data = to_annexb(raw)?;
        let encode_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let is_idr = crate::annexb::contains_refresh(&data, self.cfg.profile.is_hevc());
        Ok(EncodedUnit {
            data,
            pts_90khz,
            is_idr,
            encode_ns,
        })
    }

    #[allow(unsafe_code)]
    fn drain_output(&mut self, time: i64) -> Result<Vec<u8>, VtError> {
        self.events.wait(Direction::Output)?;
        // SAFETY: stream 0 is the transform's only output stream.
        let info = unsafe { self.mft.GetOutputStreamInfo(0) }
            .map_err(|e| mf_error("GetOutputStreamInfo", &e))?;
        let sample = output_buffer(info.dwFlags, info.cbSize.max(1 << 20), info.cbAlignment)?;
        let sample = match process_output(&self.mft, sample) {
            Ok(Some(sample)) => sample,
            Ok(None) => return Err(VtError::Codec("encoder produced no sample".to_owned())),
            Err(e) if hresult_code(&e) == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                return Err(VtError::Codec("encoder needs more input".to_owned()));
            }
            Err(e) => return Err(mf_error("ProcessOutput", &e)),
        };
        // SAFETY: ProcessOutput returned a live sample owned by this scope.
        let actual =
            unsafe { sample.GetSampleTime() }.map_err(|e| mf_error("encoded sample time", &e))?;
        if actual != time {
            return Err(VtError::Codec(
                "encoder returned an unexpected PTS".to_owned(),
            ));
        }
        sample_bytes(&sample)
    }
}

/// `CODECAPI_AVEncVideoForceKeyFrame` (GUID 398c1b98-8353-475a-9ef2-8f265d260345).
const CODECAPI_AVENCVIDEOFORCEKEYFRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);

#[allow(unsafe_code)]
fn create_sample(data: &[u8]) -> Result<IMFSample, VtError> {
    let len = u32::try_from(data.len())
        .map_err(|_| VtError::InvalidConfig("frame exceeds the MF buffer limit"))?;
    // SAFETY: the buffer/sample are MF-owned; the locked pointer is valid for
    // `len` bytes until `Unlock`.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len).map_err(|e| mf_error("MFCreateMemoryBuffer", &e))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&raw mut ptr, None, None)
            .map_err(|e| mf_error("Lock", &e))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock().map_err(|e| mf_error("Unlock", &e))?;
        buffer
            .SetCurrentLength(len)
            .map_err(|e| mf_error("SetCurrentLength", &e))?;
        let sample = MFCreateSample().map_err(|e| mf_error("MFCreateSample", &e))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| mf_error("AddBuffer", &e))?;
        Ok(sample)
    }
}

#[allow(unsafe_code)]
fn output_buffer(flags: u32, size: u32, alignment: u32) -> Result<Option<IMFSample>, VtError> {
    if flags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
        return Ok(None);
    }
    // SAFETY: MF owns both objects and AddBuffer retains its own reference.
    unsafe {
        let buffer = MFCreateAlignedMemoryBuffer(size, alignment.max(1) - 1)
            .map_err(|e| mf_error("MFCreateAlignedMemoryBuffer", &e))?;
        let sample = MFCreateSample().map_err(|e| mf_error("MFCreateSample", &e))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| mf_error("AddBuffer", &e))?;
        Ok(Some(sample))
    }
}

#[allow(unsafe_code)]
fn process_output(mft: &IMFTransform, sample: Option<IMFSample>) -> WinResult<Option<IMFSample>> {
    let mut output = MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: std::mem::ManuallyDrop::new(sample),
        dwStatus: 0,
        pEvents: std::mem::ManuallyDrop::new(None),
    };
    let mut status = 0;
    let buffers = std::slice::from_mut(&mut output);
    // SAFETY: output supplies one initialized entry for stream 0. Reclaim
    // both interface slots even when the transform returns an error.
    let result = unsafe { mft.ProcessOutput(0, buffers, &raw mut status) };
    let _ = std::mem::ManuallyDrop::into_inner(output.pEvents);
    let sample = std::mem::ManuallyDrop::into_inner(output.pSample);
    result.map(|()| sample)
}

#[allow(unsafe_code)]
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, VtError> {
    // SAFETY: the sample holds an MF-owned buffer. Lock exposes its initialized
    // bytes until Unlock. No pointer to that storage survives this function.
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| mf_error("ConvertToContiguousBuffer", &e))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        buffer
            .Lock(&raw mut ptr, None, Some(&raw mut len))
            .map_err(|e| mf_error("Lock", &e))?;
        let bytes = if len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        };
        buffer.Unlock().map_err(|e| mf_error("Unlock", &e))?;
        Ok(bytes)
    }
}

/// Normalizes MF output (Annex B from encoders, AVCC from some transforms).
fn to_annexb(data: Vec<u8>) -> Result<Vec<u8>, VtError> {
    if data.starts_with(&[0, 0, 1]) || data.starts_with(&crate::annexb::START_CODE) {
        return Ok(data);
    }
    crate::annexb::normalize_sample(&[], data, 4)
}

/// Media Foundation decoder converting Annex B access units into frames.
pub struct VtDecoder {
    profile: VtProfile,
    mft: Option<(IMFTransform, Events)>,
    configured: bool,
    timeline: crate::timeline::Timeline,
}

impl VtDecoder {
    /// Creates a decoder that configures its transform on the first access unit.
    #[must_use]
    pub fn new(profile: VtProfile) -> Self {
        Self {
            profile,
            mft: None,
            configured: false,
            timeline: crate::timeline::Timeline::default(),
        }
    }

    /// Decodes one Annex B access unit. Returns `Ok(None)` until a frame is produced.
    ///
    /// # Errors
    /// [`VtError::Unsupported`] for profiles MF cannot decode, or
    /// [`VtError::Codec`] on transform failure.
    #[allow(unsafe_code)]
    pub fn decode_annexb(
        &mut self,
        annexb: &[u8],
        pts_90khz: u32,
    ) -> Result<Option<VideoFrame>, VtError> {
        if matches!(
            self.profile,
            VtProfile::HevcMain42210 | VtProfile::HevcMain10
        ) {
            return Err(VtError::Unsupported(
                "Media Foundation decoder uses 8-bit NV12 output",
            ));
        }
        if matches!(self.profile, VtProfile::ProRes422) {
            return Err(VtError::Unsupported(
                "ProRes raw decode requires a QuickTime format description",
            ));
        }
        MfRuntime::acquire().map_err(|e| VtError::Codec(e.to_string()))?;
        if annexb.is_empty() {
            return Ok(None);
        }
        if self.mft.is_none() {
            self.mft = Some(find_transform(
                MFT_CATEGORY_VIDEO_DECODER,
                codec_guid(self.profile, false)
                    .ok_or(VtError::Unsupported("no decoder for this profile"))?,
                MFVideoFormat_NV12,
                false,
            )?);
            self.configured = false;
        }
        let Some((mft, events)) = self.mft.as_mut() else {
            return Ok(None);
        };
        if !self.configured {
            configure_decoder(mft, self.profile)?;
            self.configured = true;
        }
        // Media Foundation H.264/HEVC decoders expect full Annex B byte streams
        // including parameter sets (VPS/SPS/PPS).
        let sample = create_sample(annexb)?;
        let ticks = self.timeline.preview(pts_90khz)?;
        let time = sample_time(ticks)?;
        events.wait(Direction::Input)?;
        // SAFETY: `sample` is valid input for stream 0.
        unsafe {
            sample
                .SetSampleTime(time)
                .map_err(|e| mf_error("sample time", &e))?;
            mft.ProcessInput(0, &sample, 0)
                .map_err(|e| mf_error("ProcessInput", &e))?;
        }
        self.timeline.commit(ticks);
        drain_decoded(mft, events)
    }
}

#[allow(unsafe_code)]
fn drain_decoded(mft: &IMFTransform, events: &mut Events) -> Result<Option<VideoFrame>, VtError> {
    let mut remaining_changes = 2;
    loop {
        events.wait(Direction::Output)?;
        // SAFETY: stream 0 is the transform's output stream. Query its
        // requirements again after a format change.
        let info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| mf_error("GetOutputStreamInfo", &e))?;
        let size = info.cbSize.max(1920 * 1080 * 3);
        let sample = output_buffer(info.dwFlags, size, info.cbAlignment)?;
        match process_output(mft, sample) {
            Ok(Some(sample)) => return decoded_frame(mft, &sample).map(Some),
            Ok(None) => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if remaining_changes == 0 {
                    return Err(mf_error("decoder output type did not stabilize", &e));
                }
                set_decoder_output_type(mft, false)?;
                remaining_changes -= 1;
            }
            Err(e)
                if hresult_code(&e) == MF_E_TRANSFORM_NEED_MORE_INPUT
                    || hresult_code(&e) == MF_E_MORE_DATA =>
            {
                return Ok(None);
            }
            Err(e) => return Err(mf_error("ProcessOutput", &e)),
        }
    }
}

#[allow(unsafe_code)]
fn decoded_frame(mft: &IMFTransform, sample: &IMFSample) -> Result<VideoFrame, VtError> {
    // SAFETY: the successful output sample and the transform's output type
    // remain valid until their respective interfaces are released.
    let (size, time) = unsafe {
        let media_type = mft
            .GetOutputCurrentType(0)
            .map_err(|e| mf_error("GetOutputCurrentType", &e))?;
        let size = media_type
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| mf_error("decoded frame size", &e))?;
        let time = sample
            .GetSampleTime()
            .map_err(|e| mf_error("sample time", &e))?;
        (size, time)
    };
    let width = u16::try_from(size >> 32)
        .map_err(|_| VtError::Codec("decoded frame width exceeds SDK limit".to_owned()))?;
    let height = u16::try_from(size as u32)
        .map_err(|_| VtError::Codec("decoded frame height exceeds SDK limit".to_owned()))?;
    let pts = wire_time(time)?;
    let bytes = sample_bytes(sample)?;
    crate::nv12::to_i422(&bytes, width, height, pts)
        .ok_or_else(|| VtError::Codec("invalid decoded NV12 frame".to_owned()))
}

#[allow(unsafe_code)]
fn configure_decoder(mft: &IMFTransform, profile: VtProfile) -> Result<(), VtError> {
    let subtype = codec_guid(profile, false).ok_or(VtError::Unsupported("unsupported profile"))?;
    // SAFETY: the media types are MF-owned and `mft` is a valid transform.
    unsafe {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        let in_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| mf_error("major type", &e))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &raw const subtype)
            .map_err(|e| mf_error("input subtype", &e))?;
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| mf_error("decoder SetInputType", &e))?;
        set_decoder_output_type(mft, true)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| mf_error("begin streaming", &e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| mf_error("start of stream", &e))?;
    }
    Ok(())
}

#[allow(unsafe_code)]
fn set_decoder_output_type(mft: &IMFTransform, initial: bool) -> Result<(), VtError> {
    // SAFETY: the transform owns stream 0. Enumerated and newly created media
    // types are valid COM objects and live through SetOutputType.
    unsafe {
        for index in 0.. {
            let media_type = match mft.GetOutputAvailableType(0, index) {
                Ok(media_type) => media_type,
                Err(e) if e.code() == MF_E_NO_MORE_TYPES || initial && e.code() == E_NOTIMPL => {
                    break;
                }
                Err(e) => return Err(mf_error("GetOutputAvailableType", &e)),
            };
            let subtype = media_type
                .GetGUID(&MF_MT_SUBTYPE)
                .map_err(|e| mf_error("output subtype", &e))?;
            if subtype == MFVideoFormat_NV12 {
                return mft
                    .SetOutputType(0, &media_type, 0)
                    .map_err(|e| mf_error("decoder SetOutputType", &e));
            }
        }
        if initial {
            let media_type = MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
            media_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| mf_error("major type", &e))?;
            media_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| mf_error("output subtype", &e))?;
            return mft
                .SetOutputType(0, &media_type, 0)
                .map_err(|e| mf_error("decoder SetOutputType", &e));
        }
    }
    Err(VtError::Unsupported("decoder does not offer NV12 output"))
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use crate::annexb::split_annexb;

    #[test]
    fn live_media_types_carry_limited_bt709() {
        use windows::Win32::Media::MediaFoundation::{
            MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
            MF_MT_YUV_MATRIX,
        };
        MfRuntime::acquire().unwrap();
        let cfg = crate::LiveEncoderConfig::Avc.encoder();
        for subtype in [MFVideoFormat_NV12, MFVideoFormat_H264, MFVideoFormat_HEVC] {
            let media_type = encoder_media_type(subtype, &cfg, true).unwrap();
            // SAFETY: MF created the live media type and the keys are static GUIDs.
            unsafe {
                assert_eq!(media_type.GetUINT32(&MF_MT_VIDEO_PRIMARIES).unwrap(), 2);
                assert_eq!(media_type.GetUINT32(&MF_MT_YUV_MATRIX).unwrap(), 1);
                assert_eq!(media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap(), 2);
                assert_eq!(media_type.GetUINT32(&MF_MT_TRANSFER_FUNCTION).unwrap(), 5);
            }
        }
    }

    #[test]
    fn driver_time_keeps_the_epoch_and_decoded_pictures_use_wire_time() {
        assert_eq!(sample_time(90_000).unwrap(), 10_000_000);
        for pts in [0, 1, 1_500, (1_i64 << 32) - 1, 1 << 32, (5 << 32) + 3_000] {
            assert_eq!(wire_time(sample_time(pts).unwrap()).unwrap(), pts as u32);
        }
        assert!(sample_time(i64::MAX).is_err());
        assert!(wire_time(-1).is_err());
    }

    #[test]
    fn transform_selection_releases_all_activation_references() {
        use std::rc::Rc;

        for success in [Some(1), Some(2), None] {
            let owner = Rc::new(());
            let mut entries = [
                Some(owner.clone()),
                None,
                Some(owner.clone()),
                Some(owner.clone()),
            ];
            let mut attempts = 0;
            let chosen = activate_first(&mut entries, |_| {
                attempts += 1;
                (Some(attempts) == success).then_some(attempts)
            });
            assert_eq!(chosen, success);
            assert_eq!(attempts, success.unwrap_or(3));
            assert_eq!(Rc::strong_count(&owner), 1);
        }
    }

    #[test]
    fn nv12_conversion_preserves_luma_and_chroma_row_pairs() {
        let frame = VideoFrame::synthetic_1080p(0);
        let mut nv12 = Vec::new();
        crate::nv12::from_i422(&frame, &mut nv12).unwrap();
        assert_eq!(nv12.len(), 1920 * 1080 + 2 * 960 * 540);
        let back = crate::nv12::to_i422(&nv12, 1920, 1080, 0).expect("nv12 conversion");
        assert_eq!(back.y, frame.y);
        assert_eq!(back.u[..960], frame.u[..960]);

        let small = VideoFrame::blank(320, 240, 42).expect("blank");
        crate::nv12::from_i422(&small, &mut nv12).unwrap();
        let small_back = crate::nv12::to_i422(&nv12, 320, 240, 42).expect("320x240 nv12");
        assert_eq!(
            (small_back.width, small_back.height, small_back.pts_90khz),
            (320, 240, 42)
        );
    }

    #[test]
    fn avcc_conversion_prepends_start_codes() {
        let nal = [0x65u8, 0xAA, 0xBB];
        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&nal);
        let annexb = to_annexb(avcc).unwrap();
        assert_eq!(annexb, [0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
        assert_eq!(split_annexb(&annexb), vec![&nal[..]]);
    }

    #[test]
    fn h264_decoder_updates_dimensions_on_a_new_sequence() {
        let mut decoder = VtDecoder::new(VtProfile::H264High);
        for (width, height, first_pts) in [(320, 240, 0), (640, 480, 12_000)] {
            let encoder = VtEncoder::new(VtEncoderConfig {
                width: u32::from(width),
                height: u32::from(height),
                fps_num: 30,
                fps_den: 1,
                profile: VtProfile::H264High,
                bitrate_bps: 1_000_000,
                keyframe_interval: 30,
                require_hardware: false,
            });
            let mut encoder = match encoder {
                Ok(encoder) => encoder,
                Err(VtError::Unsupported(_)) if !crate::tests::windows_ci() => return,
                Err(e) => panic!("H.264 encoder: {e:?}"),
            };
            let mut decoded_sequence = false;
            for index in 0..4 {
                let pts = first_pts + index * 3_000;
                let frame = VideoFrame::blank(width, height, pts).unwrap();
                let unit = encoder.encode_frame(&frame, index == 0).unwrap();
                if let Some(frame) = decoder.decode_annexb(&unit.data, pts).unwrap()
                    && frame.pts_90khz >= first_pts
                {
                    assert_eq!((frame.width, frame.height), (width, height));
                    decoded_sequence = true;
                }
            }
            assert!(decoded_sequence, "expected decoded {width}x{height} output");
        }
    }

    #[test]
    fn invalid_config_is_rejected_before_backend_setup() {
        let mut cfg = VtEncoderConfig::hevc_422_1080p(60, 1_000_000);
        cfg.width = 1919;
        assert!(matches!(
            VtEncoder::new(cfg),
            Err(VtError::InvalidConfig(_))
        ));
    }
}
