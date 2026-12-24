//! Linux V4L2 memory-to-memory codec backend.
//!
//! Opens a V4L2 M2M device (for example `/dev/video11` on a Raspberry Pi or a
//! `vicodec` device on a workstation), negotiates a coded format on the output
//! side and a raw format on the capture side, streams frames through
//! `VIDIOC_QBUF`/`VIDIOC_DQBUF`, and reports [`VtError::Unsupported`] when no
//! capable device exists.
//!
//! The device path comes from `PRISM_V4L2_ENCODER` / `PRISM_V4L2_DECODER`, or
//! [`VtEncoderConfig`] is searched over `/dev/video0..63` for a matching M2M
//! node.
//!
//! The structs passed to `ioctl` must match the kernel's `videodev2.h` layout
//! on 64-bit Linux. Mapped buffers must remain valid while queued.

mod layout;
use std::ffi::CString;

use prism_sdk::VideoFrame;

use crate::{EncodedUnit, VtEncoderConfig, VtError, VtProfile};

// --- V4L2 ABI (videodev2.h, 64-bit Linux) ---------------------------------

const V4L2_CAP_VIDEO_M2M_MPLANE: u32 = 0x0000_4000;
const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

const V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
const V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;

const V4L2_MEMORY_MMAP: u32 = 1;

const V4L2_PIX_FMT_NV12: u32 = u32::from_le_bytes(*b"NV12");
const V4L2_PIX_FMT_H264: u32 = u32::from_le_bytes(*b"H264");
const V4L2_PIX_FMT_HEVC: u32 = u32::from_le_bytes(*b"HEVC");

const V4L2_FIELD_NONE: u32 = 1;
const V4L2_CID_CODEC_BASE: u32 = 0x0099_0900;
const V4L2_CID_MPEG_VIDEO_BITRATE: u32 = V4L2_CID_CODEC_BASE + 207;
const V4L2_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER: u32 = V4L2_CID_CODEC_BASE + 226;
const V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME: u32 = V4L2_CID_CODEC_BASE + 229;

#[repr(C)]
struct V4l2Control {
    id: u32,
    value: i32,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct V4l2PlanePixFormat {
    sizeimage: u32,
    bytesperline: u32,
    reserved: [u16; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormatMplane {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    colorspace: u32,
    plane_fmt: [V4l2PlanePixFormat; 8],
    num_planes: u8,
    flags: u8,
    ycbcr_enc: u8,
    quantization: u8,
    xfer_func: u8,
    reserved: [u8; 7],
}

// videodev2.h values for an 8-bit limited-range Rec.709 YUV source.
impl V4l2PixFormatMplane {
    fn set_live_color(&mut self) {
        self.colorspace = 3; // V4L2_COLORSPACE_REC709
        self.ycbcr_enc = 2; // V4L2_YCBCR_ENC_709
        self.quantization = 2; // V4L2_QUANTIZATION_LIM_RANGE
        self.xfer_func = 1; // V4L2_XFER_FUNC_709
    }
    fn live_color(&self) -> bool {
        self.colorspace == 3
            && matches!(self.ycbcr_enc, 0 | 2)
            && matches!(self.quantization, 0 | 2)
            && matches!(self.xfer_func, 0 | 1)
    }
}

// v4l2-controls.h profile control IDs and menu indices.
fn live_profile(coded: u32) -> Result<(u32, i32), VtError> {
    match coded {
        V4L2_PIX_FMT_H264 => Ok((V4L2_CID_CODEC_BASE + 363, 4)), // High
        V4L2_PIX_FMT_HEVC => Ok((V4L2_CID_CODEC_BASE + 615, 0)), // Main
        _ => Err(VtError::Unsupported("V4L2 live profile")),
    }
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
union V4l2FormatUnion {
    pix: V4l2PixFormatMplane,
    raw_data: [u8; 200],
}

impl Default for V4l2FormatUnion {
    fn default() -> Self {
        Self { raw_data: [0; 200] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Format {
    type_: u32,
    union: V4l2FormatUnion,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    reserved: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

impl V4l2Timeval {
    fn from_ticks(ticks: i64) -> Self {
        Self {
            tv_sec: ticks.div_euclid(90_000),
            tv_usec: ticks.rem_euclid(90_000) * 100 / 9,
        }
    }

    fn matches(self, flags: u32, actual: Self) -> bool {
        flags & V4L2_TIMESTAMP_MASK == V4L2_TIMESTAMP_COPY
            && self.tv_sec == actual.tv_sec
            && self.tv_usec == actual.tv_usec
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
union V4l2BufferM {
    offset: u32,
    userptr: usize,
    planes: *mut V4l2Plane,
    fd: i32,
}

impl Default for V4l2BufferM {
    fn default() -> Self {
        Self { userptr: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2BufferMplane {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: V4l2Timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m: V4l2BufferM,
    length: u32,
    reserved2: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Plane {
    bytesused: u32,
    length: u32,
    m: u64,
    data_offset: u32,
    reserved: [u32; 11],
}

// Check ABI sizes against the request numbers from the kernel bindings.
const _: () = {
    assert!(std::mem::size_of::<V4l2Format>() == ((VIDIOC_S_FMT >> 16) & 0x3fff) as usize);
    assert!(std::mem::size_of::<V4l2BufferMplane>() == ((VIDIOC_QUERYBUF >> 16) & 0x3fff) as usize);
    assert!(std::mem::size_of::<V4l2Control>() == ((VIDIOC_S_CTRL >> 16) & 0x3fff) as usize);
};

fn bitrate_control_value(bps: u32) -> Result<i32, VtError> {
    i32::try_from(bps)
        .ok()
        .filter(|&rate| rate > 0)
        .ok_or(VtError::InvalidConfig(
            "average bitrate must fit a positive i32",
        ))
}

#[allow(unsafe_code)]
fn set_control(fd: i32, id: u32, value: i32) -> Result<(), VtError> {
    let mut control = V4l2Control { id, value };
    // SAFETY: VIDIOC_S_CTRL expects a writable v4l2_control on an open V4L2 fd.
    let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(VIDIOC_S_CTRL), &raw mut control) };
    if rc < 0 {
        return Err(VtError::Codec(format!(
            "V4L2 control {id:#x}: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

const V4L2_BUFFER_FLAG_ERROR: u32 = 0x40;
const V4L2_TIMESTAMP_MASK: u32 = 0xe000;
const V4L2_TIMESTAMP_COPY: u32 = 0x4000;

#[allow(unsafe_code)]
fn ioctl_fmt(fd: i32, request: u32, fmt: &mut V4l2Format) -> std::io::Result<()> {
    // SAFETY: `fmt` is a valid `V4l2Format` that matches the kernel's
    // `v4l2_format` layout for the simple formats used here, and `fd` is an
    // open V4L2 device owned by the caller.
    let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(request), std::ptr::from_mut(fmt)) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn ioctl_caps(fd: i32, caps: &mut V4l2Capability) -> std::io::Result<()> {
    // SAFETY: `caps` matches the kernel `v4l2_capability` layout and `fd` is
    // an open V4L2 device.
    let rc = unsafe {
        libc::ioctl(
            fd,
            libc::c_ulong::from(VIDIOC_QUERYCAP),
            std::ptr::from_mut(caps),
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn ioctl_reqbufs(fd: i32, rb: &mut V4l2RequestBuffers) -> std::io::Result<()> {
    // SAFETY: `rb` matches the kernel `v4l2_requestbuffers` layout.
    let rc = unsafe {
        libc::ioctl(
            fd,
            libc::c_ulong::from(VIDIOC_REQBUFS),
            std::ptr::from_mut(rb),
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn ioctl_qbuf(
    fd: i32,
    buf: &mut V4l2BufferMplane,
    planes: &mut [V4l2Plane],
) -> std::io::Result<()> {
    buf.length = planes.len() as u32;
    buf.m = V4l2BufferM {
        planes: planes.as_mut_ptr(),
    };
    // SAFETY: `buf` matches the 64-bit Linux `v4l2_buffer` mplane layout and
    // `planes` holds `buf.length` initialized entries alive for the call.
    let rc = unsafe {
        libc::ioctl(
            fd,
            libc::c_ulong::from(VIDIOC_QBUF),
            std::ptr::from_mut(buf),
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn ioctl_dqbuf(
    fd: i32,
    buf: &mut V4l2BufferMplane,
    planes: &mut [V4l2Plane],
) -> std::io::Result<()> {
    buf.length = planes.len() as u32;
    buf.m = V4l2BufferM {
        planes: planes.as_mut_ptr(),
    };
    // SAFETY: same contract as `ioctl_qbuf`.
    let rc = unsafe {
        libc::ioctl(
            fd,
            libc::c_ulong::from(VIDIOC_DQBUF),
            std::ptr::from_mut(buf),
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn ioctl_stream(fd: i32, type_: u32, on: bool) -> std::io::Result<()> {
    let mut t = type_;
    let req = if on {
        VIDIOC_STREAMON
    } else {
        VIDIOC_STREAMOFF
    };
    // SAFETY: `t` is a valid `v4l2_buf_type` value and `fd` is an open device.
    let rc = unsafe { libc::ioctl(fd, libc::c_ulong::from(req), &raw mut t) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn mmap_buffer(fd: i32, offset: u32, length: u32) -> std::io::Result<(*mut u8, usize)> {
    // SAFETY: `fd` is an open V4L2 device; `offset` is the kernel-provided
    // `mem_offset` from `VIDIOC_QUERYBUF`. The returned mapping is released
    // once with `munmap` in `V4l2M2m::drop`.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            libc::off_t::from(offset),
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    if ptr.is_null() {
        // SAFETY: mmap succeeded at address zero. Release that mapping
        // immediately because Rust slices require a non-null pointer.
        unsafe { libc::munmap(ptr, length as usize) };
        return Err(std::io::Error::other("V4L2 returned a null mapping"));
    }
    Ok((ptr.cast(), length as usize))
}

#[allow(unsafe_code)]
fn open_device(path: &str) -> Result<i32, VtError> {
    let cstr = CString::new(path).map_err(|_| VtError::InvalidConfig("device path has NUL"))?;
    // SAFETY: `cstr` is a valid NUL-terminated path alive for the call.
    let fd = unsafe {
        libc::open(
            cstr.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(VtError::Unsupported("V4L2 device could not be opened"));
    }
    Ok(fd)
}

#[allow(unsafe_code)]
fn close_device(fd: i32) {
    // SAFETY: `fd` is owned by this backend and closed exactly once here.
    unsafe { libc::close(fd) };
}

fn is_m2m(fd: i32) -> bool {
    let mut caps = V4l2Capability::default();
    if ioctl_caps(fd, &mut caps).is_err() {
        return false;
    }
    let flags = if caps.capabilities & V4L2_CAP_DEVICE_CAPS != 0 {
        caps.device_caps
    } else {
        caps.capabilities
    };
    flags & V4L2_CAP_VIDEO_M2M_MPLANE != 0 && flags & V4L2_CAP_STREAMING != 0
}

fn discover(env: &str, want_capture_type: u32) -> Option<i32> {
    if let Ok(path) = std::env::var(env) {
        let fd = open_device(&path).ok()?;
        if is_m2m(fd) {
            return Some(fd);
        }
        close_device(fd);
        return None;
    }
    for i in 0..64 {
        let Ok(fd) = open_device(&format!("/dev/video{i}")) else {
            continue;
        };
        if is_m2m(fd) {
            let mut fmt = V4l2Format {
                type_: want_capture_type,
                ..Default::default()
            };
            if ioctl_fmt(fd, VIDIOC_G_FMT, &mut fmt).is_ok() {
                return Some(fd);
            }
        }
        close_device(fd);
    }
    None
}

// --- V4L2 M2M engine ------------------------------------------------------

struct V4l2M2m {
    timeline: crate::timeline::Timeline,
    require_timestamp: bool,
    encoding: bool,
    nv12: Option<layout::Layout>,
    fd: i32,
    output_type: u32,
    capture_type: u32,
    width: u32,
    height: u32,
    out_bufs: Vec<(*mut u8, usize)>,
    cap_bufs: Vec<(*mut u8, usize)>,
    free_out: Vec<u32>,
}

impl Drop for V4l2M2m {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let _ = ioctl_stream(self.fd, self.output_type, false);
        let _ = ioctl_stream(self.fd, self.capture_type, false);
        for &(ptr, len) in self.out_bufs.iter().chain(self.cap_bufs.iter()) {
            // SAFETY: mappings were created by `mmap_buffer` and are unmapped once.
            unsafe { libc::munmap(ptr.cast(), len) };
        }
        close_device(self.fd);
    }
}

impl V4l2M2m {
    fn open(
        fd: i32,
        width: u32,
        height: u32,
        coded_fmt: u32,
        encoder: Option<(VtEncoderConfig, bool)>,
    ) -> Result<Self, VtError> {
        let output_type = V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        let capture_type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        let (coded_type, raw_type) = if encoder.is_some() {
            (capture_type, output_type)
        } else {
            (output_type, capture_type)
        };
        let mut me = Self {
            timeline: crate::timeline::Timeline::default(),
            require_timestamp: encoder.is_some_and(|(_, live)| live),
            encoding: encoder.is_some(),
            nv12: None,
            fd,
            output_type,
            capture_type,
            width,
            height,
            out_bufs: Vec::new(),
            cap_bufs: Vec::new(),
            free_out: Vec::new(),
        };
        me.set_fmt(coded_type, coded_fmt, width, height)?;
        me.set_fmt(raw_type, V4L2_PIX_FMT_NV12, width, height)?;
        if let Some((cfg, live)) = encoder {
            let bps = cfg.bitrate_bps;
            if live {
                layout::set_rate(fd, cfg.fps_num, cfg.fps_den)?;
                let interval = cfg.keyframe_interval;
                let (control, profile) = live_profile(coded_fmt)?;
                set_control(fd, control, profile)?;
                // V4L2 MPEG video controls for B-frames, GOP size and CBR.
                set_control(fd, V4L2_CID_CODEC_BASE + 202, 0)?;
                set_control(
                    fd,
                    V4L2_CID_CODEC_BASE + 203,
                    i32::try_from(interval)
                        .map_err(|_| VtError::InvalidConfig("invalid GOP size"))?,
                )?;
                set_control(fd, V4L2_CID_CODEC_BASE + 206, 1)?;
                set_control(fd, V4L2_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER, 1)?;
            } else {
                let _ = set_control(fd, V4L2_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER, 1);
            }
            if bps > 0 {
                set_control(fd, V4L2_CID_MPEG_VIDEO_BITRATE, bitrate_control_value(bps)?)?;
            }
        }
        let out_count = me.request_buffers(output_type, 4)?;
        let cap_count = me.request_buffers(capture_type, 4)?;
        me.map_buffers(output_type, out_count)?;
        me.map_buffers(capture_type, cap_count)?;
        me.free_out = (0..out_count).collect();
        // Prime capture buffers so the driver has destinations ready before STREAMON.
        for index in 0..cap_count {
            me.queue(capture_type, index, 0, V4l2Timeval::default())?;
        }
        ioctl_stream(me.fd, output_type, true)
            .map_err(|e| VtError::Codec(format!("STREAMON output: {e}")))?;
        ioctl_stream(me.fd, capture_type, true)
            .map_err(|e| VtError::Codec(format!("STREAMON capture: {e}")))?;
        Ok(me)
    }

    #[allow(unsafe_code)]
    fn set_fmt(
        &mut self,
        type_: u32,
        pixelformat: u32,
        width: u32,
        height: u32,
    ) -> Result<(), VtError> {
        let mut fmt = V4l2Format {
            type_,
            ..Default::default()
        };
        fmt.union.pix.width = width;
        fmt.union.pix.height = height;
        fmt.union.pix.pixelformat = pixelformat;
        fmt.union.pix.field = V4L2_FIELD_NONE;
        fmt.union.pix.num_planes = 1;
        let live_input =
            self.require_timestamp && type_ == self.output_type && pixelformat == V4L2_PIX_FMT_NV12;
        if live_input {
            // SAFETY: the union contains a zero-initialized multiplanar format
            // populated above. The mutable borrow ends before S_FMT.
            unsafe { fmt.union.pix.set_live_color() };
        }
        ioctl_fmt(self.fd, VIDIOC_S_FMT, &mut fmt)
            .map_err(|e| VtError::Codec(format!("S_FMT: {e}")))?;
        // SAFETY: A successful multiplanar S_FMT initializes the pix field.
        let pix = unsafe { fmt.union.pix };
        if live_input && !pix.live_color() {
            return Err(VtError::Unsupported(
                "V4L2 device substituted the Live color description",
            ));
        }
        if pix.pixelformat != pixelformat || pix.num_planes != 1 {
            return Err(VtError::Unsupported(
                "V4L2 device substituted its configured format",
            ));
        }
        if pixelformat == V4L2_PIX_FMT_NV12 {
            if pix.width != width || pix.height != height {
                return Err(VtError::Unsupported(
                    "V4L2 changed the visible NV12 dimensions",
                ));
            }
            self.nv12 = Some(layout::Layout::new(
                width,
                height,
                pix.plane_fmt[0].bytesperline,
                pix.plane_fmt[0].sizeimage,
            )?);
        }
        Ok(())
    }

    fn request_buffers(&mut self, type_: u32, count: u32) -> Result<u32, VtError> {
        let mut rb = V4l2RequestBuffers {
            count,
            type_,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        ioctl_reqbufs(self.fd, &mut rb).map_err(|e| VtError::Codec(format!("REQBUFS: {e}")))?;
        if rb.count == 0 {
            return Err(VtError::Codec("device returned zero buffers".to_owned()));
        }
        Ok(rb.count)
    }

    #[allow(unsafe_code)]
    fn map_buffers(&mut self, type_: u32, count: u32) -> Result<(), VtError> {
        let is_mplane = type_ == V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE
            || type_ == V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE;
        for index in 0..count {
            let mut pl = [V4l2Plane::default(); 1];
            let mut buf = V4l2BufferMplane {
                index,
                type_,
                memory: V4L2_MEMORY_MMAP,
                length: u32::from(is_mplane),
                m: if is_mplane {
                    V4l2BufferM {
                        planes: pl.as_mut_ptr(),
                    }
                } else {
                    V4l2BufferM::default()
                },
                ..Default::default()
            };
            // SAFETY: `buf` matches the 64-bit Linux `v4l2_buffer` layout; for
            // mplane queries `pl` holds one valid `V4l2Plane` entry alive.
            let rc =
                unsafe { libc::ioctl(self.fd, libc::c_ulong::from(VIDIOC_QUERYBUF), &raw mut buf) };
            if rc < 0 {
                return Err(VtError::Codec(format!(
                    "QUERYBUF failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let (length, offset) = if is_mplane {
                (pl[0].length, pl[0].m as u32)
            } else {
                // SAFETY: for single-plane MMAP buffers the kernel populates `m.offset`.
                (buf.length, unsafe { buf.m.offset })
            };
            let raw_queue = if self.encoding {
                self.output_type
            } else {
                self.capture_type
            };
            if type_ == raw_queue
                && self
                    .nv12
                    .is_none_or(|layout| layout.bytes > length as usize)
            {
                return Err(VtError::Unsupported(
                    "V4L2 mapping is shorter than the NV12 layout",
                ));
            }
            let (ptr, len) = mmap_buffer(self.fd, offset, length)
                .map_err(|e| VtError::Codec(format!("mmap: {e}")))?;
            if type_ == self.output_type {
                self.out_bufs.push((ptr, len));
            } else {
                self.cap_bufs.push((ptr, len));
            }
        }
        Ok(())
    }

    fn queue(
        &mut self,
        type_: u32,
        index: u32,
        bytesused: u32,
        timestamp: V4l2Timeval,
    ) -> Result<(), VtError> {
        let mut buf = V4l2BufferMplane {
            index,
            type_,
            timestamp,
            bytesused,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        let mappings = if type_ == self.output_type {
            &self.out_bufs
        } else {
            &self.cap_bufs
        };
        let &(_, length) = mappings
            .get(index as usize)
            .ok_or_else(|| VtError::Codec("V4L2 returned an invalid buffer index".to_owned()))?;
        let mut planes = [V4l2Plane {
            bytesused,
            length: length as u32,
            ..Default::default()
        }];
        ioctl_qbuf(self.fd, &mut buf, &mut planes).map_err(|e| VtError::Codec(format!("QBUF: {e}")))
    }

    #[allow(unsafe_code)]
    fn dequeue(&mut self, type_: u32) -> Result<(u32, V4l2Plane, u32, V4l2Timeval), VtError> {
        let mut buf = V4l2BufferMplane {
            type_,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        let mut planes = [V4l2Plane::default(); 1];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match ioctl_dqbuf(self.fd, &mut buf, &mut planes) {
                Ok(()) => return Ok((buf.index, planes[0], buf.flags, buf.timestamp)),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(VtError::Codec(format!("DQBUF: {error}"))),
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(VtError::Codec("V4L2 dequeue timed out".to_owned()));
            }
            let mut descriptor = libc::pollfd {
                fd: self.fd,
                events: if type_ == self.output_type {
                    libc::POLLOUT
                } else {
                    libc::POLLIN
                },
                revents: 0,
            };
            // SAFETY: The single pollfd describes the open V4L2 device and
            // remains writable throughout the bounded poll.
            let status =
                unsafe { libc::poll(&raw mut descriptor, 1, remaining.as_millis().max(1) as i32) };
            if status < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return Err(VtError::Codec(format!(
                    "V4L2 poll: {}",
                    std::io::Error::last_os_error()
                )));
            }
        }
    }

    fn next_out_index(&mut self) -> Result<u32, VtError> {
        if let Some(idx) = self.free_out.pop() {
            Ok(idx)
        } else {
            let (idx, _, _, _) = self.dequeue(self.output_type)?;
            Ok(idx)
        }
    }

    #[allow(unsafe_code)]
    fn process<T>(
        &mut self,
        input: &[u8],
        pts: u32,
        consume: impl FnOnce(&[u8], layout::Layout) -> Result<T, VtError>,
    ) -> Result<T, VtError> {
        let layout = self
            .nv12
            .ok_or(VtError::Unsupported("missing V4L2 NV12 layout"))?;
        let ticks = self.timeline.preview(pts)?;
        let submitted = V4l2Timeval::from_ticks(ticks);
        let out_index = self.next_out_index()?;
        let &(dst, capacity) = self
            .out_bufs
            .get(out_index as usize)
            .ok_or_else(|| VtError::Codec("V4L2 returned an invalid output index".to_owned()))?;
        let used = if self.encoding {
            layout.bytes
        } else {
            input.len()
        };
        if used > capacity {
            self.free_out.push(out_index);
            return Err(VtError::InvalidConfig(
                "input does not fit the V4L2 mapping",
            ));
        }
        // SAFETY: this non-queued MMAP buffer belongs exclusively to the
        // application until QBUF. Its mapped length bounds the writable slice.
        let output = unsafe { std::slice::from_raw_parts_mut(dst, used) };
        if self.encoding {
            if let Err(error) = layout.upload(input, output) {
                self.free_out.push(out_index);
                return Err(error);
            }
        } else {
            output.copy_from_slice(input);
        }
        if let Err(error) = self.queue(self.output_type, out_index, used as u32, submitted) {
            self.free_out.push(out_index);
            return Err(error);
        }
        self.timeline.commit(ticks);

        let (cap_index, plane, flags, captured) = self.dequeue(self.capture_type)?;
        if (self.require_timestamp || flags & V4L2_TIMESTAMP_MASK == V4L2_TIMESTAMP_COPY)
            && !submitted.matches(flags, captured)
        {
            self.queue(self.capture_type, cap_index, 0, V4l2Timeval::default())?;
            return Err(VtError::Codec(
                "missing or unexpected V4L2 capture timestamp".to_owned(),
            ));
        }
        let &(src, mapped) = self
            .cap_bufs
            .get(cap_index as usize)
            .ok_or_else(|| VtError::Codec("V4L2 returned an invalid capture index".to_owned()))?;
        let start = plane.data_offset as usize;
        let end = plane.bytesused as usize;
        if flags & V4L2_BUFFER_FLAG_ERROR != 0 || end <= start || end > mapped {
            let _ = self.queue(self.capture_type, cap_index, 0, V4l2Timeval::default());
            return Err(VtError::Codec(
                "V4L2 returned invalid capture data".to_owned(),
            ));
        }
        // SAFETY: DQBUF transferred this mapping to us and the range
        // is inside its initialized bytes. The consumer returns owned data
        // before QBUF can transfer the storage back to the driver.
        let capture = unsafe { std::slice::from_raw_parts(src.add(start), end - start) };
        let result = consume(capture, layout);
        self.queue(self.capture_type, cap_index, 0, V4l2Timeval::default())?;
        result
    }
}

/// V4L2 encoder.
pub struct VtEncoder {
    engine: V4l2M2m,
    nv12: Vec<u8>,
    profile: VtProfile,
    bitrate_bps: u32,
}

impl VtEncoder {
    /// Opens a V4L2 M2M encoder for the configured profile and geometry.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] for invalid geometry or frame rate,
    /// [`VtError::Unsupported`] when no capable device exists.
    pub fn new(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        Self::create(cfg, false)
    }
    pub(crate) fn new_live(cfg: VtEncoderConfig) -> Result<Self, VtError> {
        Self::create(cfg, true)
    }
    fn create(cfg: VtEncoderConfig, live: bool) -> Result<Self, VtError> {
        crate::validate_encoder_config(&cfg)?;
        let coded = match cfg.profile {
            VtProfile::H264High => V4L2_PIX_FMT_H264,
            VtProfile::HevcMain => V4L2_PIX_FMT_HEVC,
            VtProfile::HevcMain42210 | VtProfile::HevcMain10 => {
                return Err(VtError::Unsupported("V4L2 encoder uses 8-bit NV12 input"));
            }
            VtProfile::ProRes422 => {
                return Err(VtError::Unsupported(
                    "ProRes encoding is not available here",
                ));
            }
        };
        let fd = discover("PRISM_V4L2_ENCODER", V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)
            .ok_or(VtError::Unsupported("no V4L2 M2M codec device found"))?;
        let engine = V4l2M2m::open(fd, cfg.width, cfg.height, coded, Some((cfg, live)))?;
        Ok(Self {
            engine,
            nv12: Vec::new(),
            profile: cfg.profile,
            bitrate_bps: cfg.bitrate_bps,
        })
    }

    /// Sets the device's target bitrate through the V4L2 codec control.
    ///
    /// # Errors
    /// Returns an error for an invalid rate or a device that rejects the control.
    pub fn set_bitrate_bps(&mut self, bps: u32) -> Result<(), VtError> {
        let rate = bitrate_control_value(bps)?;
        if bps != self.bitrate_bps {
            set_control(self.engine.fd, V4L2_CID_MPEG_VIDEO_BITRATE, rate)?;
            self.bitrate_bps = bps;
        }
        Ok(())
    }

    /// Encodes one frame to an Annex B access unit. The returned bitstream
    /// determines whether the device emitted an IDR.
    ///
    /// # Errors
    /// [`VtError::InvalidConfig`] on geometry mismatch or
    /// [`VtError::Codec`] on driver failure.
    pub fn encode_frame(
        &mut self,
        frame: &VideoFrame,
        force_keyframe: bool,
    ) -> Result<EncodedUnit, VtError> {
        if u32::from(frame.width) != self.engine.width
            || u32::from(frame.height) != self.engine.height
        {
            return Err(VtError::InvalidConfig(
                "frame dimensions disagree with VtEncoderConfig",
            ));
        }
        let t0 = std::time::Instant::now();
        crate::nv12::from_i422(frame, &mut self.nv12)?;
        Self::encode_nv12(
            &mut self.engine,
            self.profile,
            &self.nv12,
            frame.pts_90khz,
            force_keyframe,
            t0,
        )
    }
    pub(crate) fn encode_buffer(
        &mut self,
        frame: &prism_sdk::FrameBuffer,
        force: bool,
    ) -> Result<EncodedUnit, VtError> {
        Self::encode_nv12(
            &mut self.engine,
            self.profile,
            frame.as_bytes(),
            frame.pts_90khz(),
            force,
            std::time::Instant::now(),
        )
    }
    fn encode_nv12(
        engine: &mut V4l2M2m,
        profile: VtProfile,
        bytes: &[u8],
        pts_90khz: u32,
        force_keyframe: bool,
        t0: std::time::Instant,
    ) -> Result<EncodedUnit, VtError> {
        if force_keyframe {
            set_control(engine.fd, V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME, 0)?;
        }
        let data = engine.process(bytes, pts_90khz, |capture, _| Ok(capture.to_vec()))?;
        let encode_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let is_idr = crate::annexb::contains_refresh(&data, profile.is_hevc());
        Ok(EncodedUnit {
            data,
            pts_90khz,
            is_idr,
            encode_ns,
        })
    }
}

/// V4L2 decoder.
pub struct VtDecoder {
    require_timestamp: bool,
    dimensions: (u16, u16),
    engine: Option<V4l2M2m>,
    profile: VtProfile,
}

impl VtDecoder {
    /// Creates a decoder that opens its device on the first access unit.
    #[must_use]
    pub fn new(profile: VtProfile) -> Self {
        Self {
            engine: None,
            require_timestamp: false,
            profile,
            dimensions: (1920, 1080),
        }
    }

    /// Creates a decoder for the dimensions negotiated by the caller.
    ///
    /// # Errors
    /// Rejects zero or odd dimensions.
    pub fn with_dimensions(profile: VtProfile, width: u16, height: u16) -> Result<Self, VtError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(VtError::InvalidConfig("invalid decoder dimensions"));
        }
        Ok(Self {
            dimensions: (width, height),
            ..Self::new(profile)
        })
    }

    pub(crate) fn require_timestamp_copy(mut self) -> Self {
        self.require_timestamp = true;
        self
    }

    /// Decodes one access unit into an 8-bit planar YCbCr 4:2:2 frame.
    ///
    /// # Errors
    /// [`VtError::Unsupported`] without a device or for `ProRes`, or
    /// [`VtError::Codec`] on driver failure.
    pub fn decode_annexb(
        &mut self,
        annexb: &[u8],
        pts_90khz: u32,
    ) -> Result<Option<VideoFrame>, VtError> {
        if matches!(self.profile, VtProfile::ProRes422) {
            return Err(VtError::Unsupported(
                "ProRes raw decode requires a QuickTime format description",
            ));
        }
        if matches!(
            self.profile,
            VtProfile::HevcMain42210 | VtProfile::HevcMain10
        ) {
            return Err(VtError::Unsupported("V4L2 decoder uses 8-bit NV12 output"));
        }
        if self.engine.is_none() {
            let coded = if self.profile.is_hevc() {
                V4L2_PIX_FMT_HEVC
            } else {
                V4L2_PIX_FMT_H264
            };
            let fd = discover("PRISM_V4L2_DECODER", V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)
                .ok_or(VtError::Unsupported("no V4L2 M2M codec device found"))?;
            self.engine = Some(V4l2M2m::open(
                fd,
                u32::from(self.dimensions.0),
                u32::from(self.dimensions.1),
                coded,
                None,
            )?);
        }
        let Some(engine) = self.engine.as_mut() else {
            return Ok(None);
        };
        engine.require_timestamp = self.require_timestamp;
        engine.process(annexb, pts_90khz, |capture, layout| {
            layout.decode(capture, pts_90khz).map(Some)
        })
    }
}

// Re-export ioctl numbers from linux-raw-sys so the kernel ABI stays the
// single source of truth.
use linux_raw_sys::ioctl::{
    VIDIOC_DQBUF, VIDIOC_G_FMT, VIDIOC_QBUF, VIDIOC_QUERYBUF, VIDIOC_QUERYCAP, VIDIOC_REQBUFS,
    VIDIOC_S_CTRL, VIDIOC_S_FMT, VIDIOC_STREAMOFF, VIDIOC_STREAMON,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_nv12_requires_limited_rec709_and_the_requested_codec_profile() {
        let mut raw = V4l2PixFormatMplane::default();
        assert!(!raw.live_color());
        raw.set_live_color();
        assert_eq!(
            (
                raw.colorspace,
                raw.ycbcr_enc,
                raw.quantization,
                raw.xfer_func
            ),
            (3, 2, 2, 1)
        );
        assert!(raw.live_color());
        // All three defaults for YUV Rec.709 are equivalent.
        (raw.ycbcr_enc, raw.quantization, raw.xfer_func) = (0, 0, 0);
        assert!(raw.live_color());
        raw.quantization = 1;
        assert!(!raw.live_color());
        raw.quantization = 2;
        raw.ycbcr_enc = 1;
        assert!(!raw.live_color());
        raw.ycbcr_enc = 2;
        raw.xfer_func = 2;
        assert!(!raw.live_color());
        assert_eq!(live_profile(V4L2_PIX_FMT_H264).unwrap(), (0x0099_0a6b, 4));
        assert_eq!(live_profile(V4L2_PIX_FMT_HEVC).unwrap(), (0x0099_0b67, 0));
        assert!(live_profile(V4L2_PIX_FMT_NV12).is_err());
    }

    #[test]
    fn capture_matches_the_copied_input_timestamp_across_wrap() {
        let second = V4l2Timeval::from_ticks(90_000);
        assert_eq!((second.tv_sec, second.tv_usec), (1, 0));
        let wrapped = V4l2Timeval::from_ticks(1_i64 << 32);
        assert_eq!((wrapped.tv_sec, wrapped.tv_usec), (47_721, 858_844));
        assert!(wrapped.matches(0x4000, wrapped));
        assert!(!wrapped.matches(0x4000, second));
        assert!(!wrapped.matches(0x2000, wrapped));
    }

    #[test]
    fn nv12_conversion_preserves_luma() {
        let frame = VideoFrame::synthetic_1080p(0);
        let mut nv12 = Vec::new();
        crate::nv12::from_i422(&frame, &mut nv12).unwrap();
        assert_eq!(nv12.len(), 1920 * 1080 + 2 * 960 * 540);
        let back = crate::nv12::to_i422(&nv12, 1920, 1080, 0).expect("nv12 conversion");
        assert_eq!(back.y, frame.y);

        let small = VideoFrame::blank(320, 240, 15).expect("blank");
        crate::nv12::from_i422(&small, &mut nv12).unwrap();
        let small_back = crate::nv12::to_i422(&nv12, 320, 240, 15).expect("320x240");
        assert_eq!(
            (small_back.width, small_back.height, small_back.pts_90khz),
            (320, 240, 15)
        );
    }

    #[test]
    fn missing_device_reports_unsupported() {
        // Exercise the open path directly without changing process-wide
        // configuration while other codec tests run in parallel.
        assert!(matches!(
            open_device("/dev/null/no-encoder"),
            Err(VtError::Unsupported(_))
        ));
    }
}
