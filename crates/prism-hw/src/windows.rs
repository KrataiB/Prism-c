//! Windows Media Foundation backend.
//!
//! Uses the system video encoder/decoder transforms (`MFTEnumEx`) through the
//! `windows` crate. Hardware transforms are preferred; the software MFT is the
//! fallback, so the same code runs on any Windows install.
//!
//! All `unsafe` calls are bounded to the COM/Media Foundation boundaries below,
//! with safety justifications per `rules/project.md`.

use std::sync::OnceLock;

use prism_sdk::VideoFrame;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MF_MT_AVG_BITRATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_TRANSCODE_ONLY,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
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

#[allow(unsafe_code)]
fn find_transform(
    category: GUID,
    input_subtype: GUID,
    output_subtype: GUID,
) -> Result<IMFTransform, VtError> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input_subtype,
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    for flags in [
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ALL,
        MFT_ENUM_FLAG_TRANSCODE_ONLY | MFT_ENUM_FLAG_ALL,
        MFT_ENUM_FLAG_ALL,
    ] {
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
            for i in 0..count as usize {
                // SAFETY: `activations` holds `count` initialized elements.
                let activation = unsafe { (*activations.add(i)).clone() };
                if let Some(a) = activation {
                    // SAFETY: the activation object is a valid COM object.
                    if let Ok(mft) = unsafe { a.ActivateObject::<IMFTransform>() } {
                        chosen = Some(mft);
                        break;
                    }
                }
            }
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

/// Media Foundation encoder.
pub struct VtEncoder {
    mft: IMFTransform,
    cfg: VtEncoderConfig,
    configured: bool,
}

impl VtEncoder {
    /// Creates an encoder from a Media Foundation transform for the profile.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] for invalid geometry or frame rate,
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
        codec_guid(cfg.profile, true).ok_or(VtError::Unsupported(
            "ProRes encoding is not available here",
        ))?;
        MfRuntime::acquire().map_err(|e| VtError::Codec(e.to_string()))?;
        let mft = find_transform(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFVideoFormat_NV12,
            codec_guid(cfg.profile, true).unwrap(),
        )?;
        Ok(Self {
            mft,
            cfg,
            configured: false,
        })
    }

    #[allow(unsafe_code)]
    fn configure(&mut self) -> Result<(), VtError> {
        let (w, h) = (u64::from(self.cfg.width), u64::from(self.cfg.height));
        let subtype = codec_guid(self.cfg.profile, true)
            .ok_or(VtError::Unsupported("unsupported profile"))?;
        // SAFETY: every media type below is created by MF and handed to a valid
        // transform owned by `self`.
        unsafe {
            let in_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| mf_error("major type", &e))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| mf_error("input subtype", &e))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, (w << 32) | h)
                .map_err(|e| mf_error("frame size", &e))?;
            self.mft
                .SetInputType(0, &in_type, 0)
                .map_err(|e| mf_error("encoder SetInputType", &e))?;

            let out_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| mf_error("major type", &e))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &raw const subtype)
                .map_err(|e| mf_error("output subtype", &e))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, (w << 32) | h)
                .map_err(|e| mf_error("frame size", &e))?;
            if self.cfg.bitrate_bps > 0 {
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, self.cfg.bitrate_bps)
                    .map_err(|e| mf_error("avg bitrate", &e))?;
            }
            self.mft
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| mf_error("encoder SetOutputType", &e))?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .map_err(|e| mf_error("flush", &e))?;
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

    /// Reports that live bitrate updates are unavailable on this backend.
    ///
    /// # Errors
    /// Returns [`VtError::Unsupported`].
    pub fn set_bitrate_bps(&mut self, _bps: u32) -> Result<(), VtError> {
        Err(VtError::Unsupported(
            "live bitrate updates require VideoToolbox",
        ))
    }

    /// Encodes one 8-bit `yuv422p` frame as an Annex B access unit.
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
            self.configure()?;
        }
        let t0 = std::time::Instant::now();
        let nv12 = yuv422p_to_nv12(frame);
        let sample = create_sample(&nv12)?;
        // SAFETY: `sample` carries the initialized NV12 bytes created above.
        unsafe {
            sample
                .SetSampleTime(i64::from(frame.pts_90khz) * 1000 / 90)
                .map_err(|e| mf_error("sample time", &e))?;
            if force_keyframe && let Ok(attrs) = self.mft.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AVENCVIDEOFORCEKEYFRAME, 1);
            }
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| mf_error("ProcessInput", &e))?;
        }
        let encode_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let raw = self.drain_output()?;
        let data = to_annexb(&raw);
        let is_idr = crate::annexb::contains_refresh(&data, self.cfg.profile.is_hevc());
        Ok(EncodedUnit {
            data,
            pts_90khz: frame.pts_90khz,
            is_idr,
            encode_ns,
        })
    }

    #[allow(unsafe_code)]
    fn drain_output(&mut self) -> Result<Vec<u8>, VtError> {
        // SAFETY: stream 0 is the transform's only output stream.
        let info = unsafe { self.mft.GetOutputStreamInfo(0) }
            .map_err(|e| mf_error("GetOutputStreamInfo", &e))?;
        let buf_size = info.cbSize.max(1 << 20);
        // SAFETY: buffer and sample are created by MF and kept alive for the call.
        let buffer = unsafe { MFCreateMemoryBuffer(buf_size) }
            .map_err(|e| mf_error("MFCreateMemoryBuffer", &e))?;
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(|e| mf_error("MFCreateSample", &e))?;
        // SAFETY: both COM objects are valid.
        unsafe { sample.AddBuffer(&buffer) }.map_err(|e| mf_error("AddBuffer", &e))?;
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(Some(sample.clone())),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        // SAFETY: `output` is one initialized entry for stream 0.
        let call_res = unsafe {
            self.mft
                .ProcessOutput(0, std::slice::from_mut(&mut output), &raw mut status)
        };
        // Reclaim both ManuallyDrop slots so COM refcounts never leak.
        let _ = std::mem::ManuallyDrop::into_inner(output.pEvents);
        let out_sample = std::mem::ManuallyDrop::into_inner(output.pSample).unwrap_or(sample);
        match call_res {
            Ok(()) => {}
            Err(e) if hresult_code(&e) == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                return Err(VtError::Codec("encoder needs more input".to_owned()));
            }
            Err(e) => return Err(mf_error("ProcessOutput", &e)),
        }
        // SAFETY: ProcessOutput succeeded, so `out_sample` holds the bitstream.
        unsafe {
            let guard = out_sample
                .ConvertToContiguousBuffer()
                .map_err(|e| mf_error("ConvertToContiguousBuffer", &e))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            guard
                .Lock(&raw mut ptr, None, Some(&raw mut len))
                .map_err(|e| mf_error("Lock", &e))?;
            let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            let _ = guard.Unlock();
            Ok(bytes)
        }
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

fn yuv422p_to_nv12(frame: &VideoFrame) -> Vec<u8> {
    let w = usize::from(frame.width);
    let h = usize::from(frame.height);
    let cw = w / 2;
    let ch = h / 2;
    let mut out = vec![0u8; w * h + 2 * cw * ch];
    out[..w * h].copy_from_slice(&frame.y[..w * h]);
    let uv = &mut out[w * h..];
    for r in 0..ch {
        let (r0, r1) = (r * 2, (r * 2) + 1);
        for x in 0..cw {
            let u = (u16::from(frame.u[r0 * cw + x]) + u16::from(frame.u[r1 * cw + x]) + 1) >> 1;
            let v = (u16::from(frame.v[r0 * cw + x]) + u16::from(frame.v[r1 * cw + x]) + 1) >> 1;
            uv[(r * cw + x) * 2] = u as u8;
            uv[(r * cw + x) * 2 + 1] = v as u8;
        }
    }
    out
}

/// Normalizes MF output (Annex B from encoders, AVCC from some transforms).
fn to_annexb(data: &[u8]) -> Vec<u8> {
    if data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len() + 32);
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    if out.is_empty() { data.to_vec() } else { out }
}

/// Media Foundation decoder converting Annex B access units into frames.
pub struct VtDecoder {
    profile: VtProfile,
    mft: Option<IMFTransform>,
    configured: bool,
}

impl VtDecoder {
    /// Creates a decoder that configures its transform on the first access unit.
    #[must_use]
    pub fn new(profile: VtProfile) -> Self {
        Self {
            profile,
            mft: None,
            configured: false,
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
            )?);
            self.configured = false;
        }
        let Some(mft) = self.mft.as_ref() else {
            return Ok(None);
        };
        if !self.configured {
            configure_decoder(mft, self.profile)?;
            self.configured = true;
        }
        // Media Foundation H.264/HEVC decoders expect full Annex B byte streams
        // including parameter sets (VPS/SPS/PPS).
        let sample = create_sample(annexb)?;
        // SAFETY: `sample` is valid input for stream 0.
        unsafe {
            sample
                .SetSampleTime(i64::from(pts_90khz) * 1000 / 90)
                .map_err(|e| mf_error("sample time", &e))?;
            mft.ProcessInput(0, &sample, 0)
                .map_err(|e| mf_error("ProcessInput", &e))?;
        }
        self.drain_decoded(pts_90khz)
    }

    #[allow(unsafe_code)]
    fn drain_decoded(&mut self, pts_90khz: u32) -> Result<Option<VideoFrame>, VtError> {
        let Some(mft) = self.mft.as_ref() else {
            return Ok(None);
        };
        // SAFETY: stream 0 is the transform's only output stream.
        let info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| mf_error("GetOutputStreamInfo", &e))?;
        let buf_size = info.cbSize.max(1920 * 1080 * 3);
        // SAFETY: MF objects are valid for the call.
        unsafe {
            let buffer =
                MFCreateMemoryBuffer(buf_size).map_err(|e| mf_error("MFCreateMemoryBuffer", &e))?;
            let sample = MFCreateSample().map_err(|e| mf_error("MFCreateSample", &e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| mf_error("AddBuffer", &e))?;
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(sample.clone())),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let call_res = mft.ProcessOutput(0, std::slice::from_mut(&mut output), &raw mut status);
            let _ = std::mem::ManuallyDrop::into_inner(output.pEvents);
            let out_sample = std::mem::ManuallyDrop::into_inner(output.pSample).unwrap_or(sample);
            match call_res {
                Ok(()) => {}
                Err(e)
                    if hresult_code(&e) == MF_E_TRANSFORM_NEED_MORE_INPUT
                        || hresult_code(&e) == MF_E_MORE_DATA =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(mf_error("ProcessOutput", &e)),
            }
            let (width, height) = mft
                .GetOutputCurrentType(0)
                .ok()
                .and_then(|mt| mt.GetUINT64(&MF_MT_FRAME_SIZE).ok())
                .map_or((1920, 1080), |packed| {
                    ((packed >> 32) as u16, (packed & 0xFFFF) as u16)
                });
            let guard = out_sample
                .ConvertToContiguousBuffer()
                .map_err(|e| mf_error("ConvertToContiguousBuffer", &e))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            guard
                .Lock(&raw mut ptr, None, Some(&raw mut len))
                .map_err(|e| mf_error("Lock", &e))?;
            let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            let _ = guard.Unlock();
            Ok(nv12_to_yuv422p(&bytes, width, height, pts_90khz))
        }
    }
}

#[allow(unsafe_code)]
fn configure_decoder(mft: &IMFTransform, profile: VtProfile) -> Result<(), VtError> {
    let subtype = codec_guid(profile, false).ok_or(VtError::Unsupported("unsupported profile"))?;
    // SAFETY: the media types are MF-owned and `mft` is a valid transform.
    unsafe {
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
        let out_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| mf_error("MFCreateMediaType", &e))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| mf_error("major type", &e))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| mf_error("output subtype", &e))?;
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| mf_error("decoder SetOutputType", &e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| mf_error("begin streaming", &e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| mf_error("start of stream", &e))?;
    }
    Ok(())
}

fn nv12_to_yuv422p(data: &[u8], width: u16, height: u16, pts_90khz: u32) -> Option<VideoFrame> {
    if width == 0 || height == 0 || (width & 1) != 0 || (height & 1) != 0 {
        return None;
    }
    let w = usize::from(width);
    let h = usize::from(height);
    let cw = w / 2;
    let ch = h / 2;
    if data.len() < w * h + 2 * cw * ch {
        return None;
    }
    let y = data[..w * h].to_vec();
    let uv = &data[w * h..];
    let mut u = vec![0u8; cw * h];
    let mut v = vec![0u8; cw * h];
    for r in 0..ch {
        for x in 0..cw {
            let uu = uv[(r * cw + x) * 2];
            let vv = uv[(r * cw + x) * 2 + 1];
            u[(2 * r) * cw + x] = uu;
            u[((2 * r) + 1) * cw + x] = uu;
            v[(2 * r) * cw + x] = vv;
            v[((2 * r) + 1) * cw + x] = vv;
        }
    }
    VideoFrame::from_planes(width, height, y, u, v, pts_90khz).ok()
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use crate::annexb::split_annexb;

    #[test]
    fn nv12_conversion_preserves_luma_and_chroma_row_pairs() {
        let frame = VideoFrame::synthetic_1080p(0);
        let nv12 = yuv422p_to_nv12(&frame);
        assert_eq!(nv12.len(), 1920 * 1080 + 2 * 960 * 540);
        let back = nv12_to_yuv422p(&nv12, 1920, 1080, 0).expect("nv12 conversion");
        assert_eq!(back.y, frame.y);
        assert_eq!(back.u[..960], frame.u[..960]);

        let small = VideoFrame::blank(320, 240, 42).expect("blank");
        let small_nv12 = yuv422p_to_nv12(&small);
        let small_back = nv12_to_yuv422p(&small_nv12, 320, 240, 42).expect("320x240 nv12");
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
        let annexb = to_annexb(&avcc);
        assert_eq!(annexb, [0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
        assert_eq!(split_annexb(&annexb), vec![&nal[..]]);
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
