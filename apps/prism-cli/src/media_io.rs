//! Streaming media I/O helpers (`ffmpeg`/`ffprobe`/`ffplay` pipes and `.pxv`).

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::Path;
use std::process::{ChildStdout, Command, Stdio};

use prism_hw::HwProfile;
use prism_sdk::{
    ColorMatrix, ColorRange, FrameBuffer, PixelFormat, PxvReader, PxvWriter, VideoFormat,
    VideoFrame, is_pxv_file,
};

use crate::args::pixel_format_name;
use crate::ffmpeg::{FfmpegChild, PIPE_TIMEOUT};

pub const fn ffmpeg_pixel_format(format: PixelFormat) -> &'static str {
    match format {
        PixelFormat::I422 => "yuv422p",
        PixelFormat::Nv12 => "nv12",
        PixelFormat::P010Le => "p010le",
        PixelFormat::P210Le => "p210le",
    }
}

pub const fn format_1080p(pixel_format: PixelFormat, fps_num: u16, fps_den: u16) -> VideoFormat {
    VideoFormat {
        width: 1920,
        height: 1080,
        fps_num,
        fps_den,
        pixel_format,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
    }
}

pub fn convert_pxv_frame(
    frame: &FrameBuffer,
    mut format: VideoFormat,
) -> Result<FrameBuffer, String> {
    let source = frame.format();
    format.width = source.width;
    format.height = source.height;
    let (y, chroma) = frame.planes();
    let w = usize::from(source.width);
    let cw = w / 2;
    let mut out = Vec::with_capacity(format.frame_bytes().map_err(|e| e.to_string())?);
    out.extend_from_slice(y);
    match (source.pixel_format, format.pixel_format) {
        (PixelFormat::I422, PixelFormat::Nv12) => {
            let (u, v) = chroma.split_at(chroma.len() / 2);
            for (u, v) in u.chunks_exact(cw).zip(v.chunks_exact(cw)).step_by(2) {
                for (&u, &v) in u.iter().zip(v) {
                    out.extend_from_slice(&[u, v]);
                }
            }
        }
        (PixelFormat::Nv12, PixelFormat::I422) => {
            for channel in 0..2 {
                for row in chroma.chunks_exact(w) {
                    for _ in 0..2 {
                        out.extend(row.iter().skip(channel).step_by(2).copied());
                    }
                }
            }
        }
        _ => out.extend_from_slice(chroma),
    }
    FrameBuffer::new(format, frame.pts_90khz(), out).map_err(|e| e.to_string())
}

#[derive(Clone)]
pub enum InputFrame {
    Planar(VideoFrame),
    Nv12(FrameBuffer),
}

impl InputFrame {
    pub const fn pts_90khz(&self) -> u32 {
        match self {
            Self::Planar(frame) => frame.pts_90khz,
            Self::Nv12(frame) => frame.pts_90khz(),
        }
    }
}

pub fn synthetic_frame(index: usize, format: VideoFormat) -> Result<InputFrame, String> {
    let mut frame = VideoFrame::synthetic_1080p(index as u32);
    frame.pts_90khz = nominal_pts(index, format.fps_num, format.fps_den);
    if format.pixel_format == PixelFormat::I422 {
        return Ok(InputFrame::Planar(frame));
    }
    let mut bytes = frame.y;
    bytes.reserve(bytes.len() / 2);
    for (u, v) in frame
        .u
        .as_chunks::<960>()
        .0
        .iter()
        .zip(frame.v.as_chunks::<960>().0)
        .step_by(2)
    {
        for (&u, &v) in u.iter().zip(v) {
            bytes.extend_from_slice(&[u, v]);
        }
    }
    FrameBuffer::new(format, frame.pts_90khz, bytes)
        .map(InputFrame::Nv12)
        .map_err(|e| e.to_string())
}

#[allow(clippy::cast_precision_loss)]
fn nominal_pts(index: usize, numerator: u16, denominator: u16) -> u32 {
    let fps = f64::from(numerator) / f64::from(denominator);
    ((index as f64) * 90_000.0 / fps).round() as u32
}

pub fn has_ext(path: &str, ext: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

pub fn is_standard_container(path: &str) -> bool {
    has_ext(path, "mp4") || has_ext(path, "mkv") || has_ext(path, "mov") || has_ext(path, "ts")
}

pub fn probe_fps(path: &str) -> Result<(u16, u16), String> {
    let output = probe_stream_field(path, "stream=r_frame_rate")
        .map_err(|e| format!("{e}; specify --fps explicitly"))?;
    let text = output.trim();
    let (n_str, d_str) = text.split_once('/').unwrap_or((text, "1"));
    let num: u32 = n_str.parse().map_err(|_| "invalid ffprobe fps num")?;
    let den: u32 = d_str.parse().map_err(|_| "invalid ffprobe fps den")?;
    if num == 0 || den == 0 {
        return Err("zero frame rate reported by ffprobe".to_owned());
    }
    if let (Ok(n16), Ok(d16)) = (u16::try_from(num), u16::try_from(den)) {
        Ok((n16, d16))
    } else {
        #[allow(clippy::cast_precision_loss)]
        let rounded = (f64::from(num) / f64::from(den)).round().clamp(1.0, 240.0) as u16;
        Ok((rounded, 1))
    }
}

fn probe_stream_field(path: &str, field: &str) -> Result<String, String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            field,
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path,
        ])
        .output()
        .map_err(|e| format!("failed launching ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffprobe failed reading {field}"));
    }
    String::from_utf8(out.stdout).map_err(|_| "non-UTF-8 ffprobe output".to_owned())
}

/// Streaming frame source reading one 1080p picture at a time.
pub enum FrameSource {
    Synthetic {
        idx: usize,
        limit: usize,
        fps_num: u16,
        fps_den: u16,
        pixel_format: PixelFormat,
    },
    Pxv {
        reader: PxvReader<std::io::BufReader<File>>,
        idx: usize,
        limit: usize,
        fps_num: u16,
        fps_den: u16,
    },
    Ffmpeg {
        pipe: FfmpegReader,
        fps_num: u16,
        fps_den: u16,
    },
}

impl FrameSource {
    pub fn open(
        path: Option<&str>,
        fps_default: u16,
        fps_explicit: bool,
        max_frames: Option<usize>,
    ) -> Result<Self, String> {
        Self::open_with_pixel_format(
            path,
            fps_default,
            fps_explicit,
            max_frames,
            PixelFormat::I422,
        )
    }

    pub fn open_with_pixel_format(
        path: Option<&str>,
        fps_default: u16,
        fps_explicit: bool,
        max_frames: Option<usize>,
        pixel_format: PixelFormat,
    ) -> Result<Self, String> {
        let Some(path) = path else {
            return Ok(Self::Synthetic {
                idx: 0,
                limit: max_frames.unwrap_or(60),
                fps_num: fps_default,
                fps_den: 1,
                pixel_format,
            });
        };
        if has_ext(path, "yuv422p") {
            return Err(
                "raw .yuv422p files are unsupported; use .pxv, .mp4, .mkv, .mov, or .y4m"
                    .to_owned(),
            );
        }
        if is_pxv_file(path) || has_ext(path, "pxv") {
            let reader = PxvReader::open(path).map_err(|e| e.to_string())?;
            let hdr = reader.header();
            if hdr.pixfmt != pixel_format {
                return Err(format!(
                    "PXV input uses {} but {} was selected; convert the input with `prism pack --input FILE.pxv --output CONVERTED.pxv --pix-format {}`",
                    pixel_format_name(hdr.pixfmt),
                    pixel_format_name(pixel_format),
                    pixel_format_name(pixel_format),
                ));
            }
            if hdr.width != 1920 || hdr.height != 1080 {
                return Err(format!(
                    "expected 1920x1080 .pxv, got {}x{}",
                    hdr.width, hdr.height
                ));
            }
            let (fps_num, fps_den) = if fps_explicit {
                (fps_default, 1)
            } else {
                (hdr.fps_num, hdr.fps_den)
            };
            let limit = max_frames
                .unwrap_or(hdr.frame_count as usize)
                .min(hdr.frame_count as usize);
            return Ok(Self::Pxv {
                reader,
                idx: 0,
                limit,
                fps_num,
                fps_den,
            });
        }
        let (fps_num, fps_den) = if fps_explicit {
            (fps_default, 1)
        } else {
            probe_fps(path)?
        };
        let pipe = FfmpegReader::spawn(
            path,
            format_1080p(pixel_format, fps_num, fps_den),
            max_frames,
        )?;
        Ok(Self::Ffmpeg {
            pipe,
            fps_num,
            fps_den,
        })
    }

    pub const fn fps(&self) -> (u16, u16) {
        match self {
            Self::Synthetic {
                fps_num, fps_den, ..
            }
            | Self::Pxv {
                fps_num, fps_den, ..
            }
            | Self::Ffmpeg {
                fps_num, fps_den, ..
            } => (*fps_num, *fps_den),
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, String> {
        self.next_input()?
            .map(|frame| match frame {
                InputFrame::Planar(frame) => Ok(frame),
                InputFrame::Nv12(_) => Err("expected a planar 4:2:2 frame".to_owned()),
            })
            .transpose()
    }

    pub fn next_input(&mut self) -> Result<Option<InputFrame>, String> {
        match self {
            Self::Synthetic {
                idx,
                limit,
                fps_num,
                fps_den,
                pixel_format,
            } => {
                if *idx >= *limit {
                    return Ok(None);
                }
                let f = synthetic_frame(*idx, format_1080p(*pixel_format, *fps_num, *fps_den))?;
                *idx += 1;
                Ok(Some(f))
            }
            Self::Pxv {
                reader, idx, limit, ..
            } => {
                if *idx >= *limit {
                    return Ok(None);
                }
                *idx += 1;
                if reader.header().pixfmt == PixelFormat::Nv12 {
                    reader
                        .read_frame_buffer()
                        .map(|f| f.map(InputFrame::Nv12))
                        .map_err(|e| e.to_string())
                } else {
                    reader
                        .read_frame()
                        .map(|f| f.map(InputFrame::Planar))
                        .map_err(|e| e.to_string())
                }
            }
            Self::Ffmpeg { pipe, .. } => pipe.next_frame(),
        }
    }

    pub fn finish(self) -> Result<(), String> {
        match self {
            Self::Ffmpeg { pipe, .. } => pipe.finish(),
            Self::Synthetic { .. } | Self::Pxv { .. } => Ok(()),
        }
    }
}

fn read_frame_planes<const N: usize>(
    input: &mut impl Read,
    mut planes: [&mut [u8]; N],
) -> Result<bool, String> {
    let (first, rest) = planes[0].split_at_mut(1);
    match input.read_exact(first) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(format!("ffmpeg pipe read failed: {e}")),
    }
    input
        .read_exact(rest)
        .map_err(|e| format!("incomplete ffmpeg frame: {e}"))?;
    for plane in &mut planes[1..] {
        input
            .read_exact(plane)
            .map_err(|e| format!("incomplete ffmpeg frame: {e}"))?;
    }
    Ok(true)
}

/// Persistent `ffmpeg` decoder reading 1080p raw frames from stdout.
pub struct FfmpegReader {
    child: FfmpegChild,
    stdout: ChildStdout,
    buf: Vec<u8>,
    frame_bytes: usize,
    format: VideoFormat,
    timestamps: Option<FrameTimestamps>,
    idx: usize,
}

impl FfmpegReader {
    pub fn spawn(
        input: &str,
        format: VideoFormat,
        max_frames: Option<usize>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-i", input]);
        let timestamps = if format.pixel_format == PixelFormat::Nv12 {
            cmd.args(["-map", "0:v:0", "-fps_mode", "passthrough"]);
            Some(FrameTimestamps::open(input)?)
        } else {
            None
        };
        if let Some(limit) = max_frames {
            cmd.args(["-frames:v", &limit.to_string()]);
        }
        cmd.args([
            "-vf",
            "scale=1920:1080",
            "-pix_fmt",
            ffmpeg_pixel_format(format.pixel_format),
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
        let mut child = FfmpegChild::spawn(&mut cmd)?;
        let stdout = child
            .take_stdout()
            .ok_or("failed capturing ffmpeg stdout")?;
        Ok(Self {
            child,
            stdout,
            buf: Vec::new(),
            frame_bytes: format.frame_bytes().map_err(|e| e.to_string())?,
            format,
            timestamps,
            idx: 0,
        })
    }

    pub fn next_raw_frame(&mut self) -> Result<Option<(u32, &[u8])>, String> {
        self.buf.resize(self.frame_bytes, 0);
        if !read_frame_planes(&mut self.stdout, [self.buf.as_mut_slice()])? {
            return Ok(None);
        }
        Ok(Some((self.next_pts()?, &self.buf)))
    }

    fn next_pts(&mut self) -> Result<u32, String> {
        let pts = match &mut self.timestamps {
            Some(timestamps) => timestamps.next_pts()?,
            None => nominal_pts(self.idx, self.format.fps_num, self.format.fps_den),
        };
        self.idx += 1;
        Ok(pts)
    }

    fn next_frame(&mut self) -> Result<Option<InputFrame>, String> {
        let format = self.format;
        if format.pixel_format == PixelFormat::Nv12 {
            let mut bytes = vec![0; self.frame_bytes];
            if !read_frame_planes(&mut self.stdout, [bytes.as_mut_slice()])? {
                return Ok(None);
            }
            FrameBuffer::new(format, self.next_pts()?, bytes)
                .map(|frame| Some(InputFrame::Nv12(frame)))
                .map_err(|e| e.to_string())
        } else {
            let mut frame =
                VideoFrame::blank(format.width, format.height, 0).map_err(|e| e.to_string())?;
            if !read_frame_planes(
                &mut self.stdout,
                [frame.y.as_mut_slice(), &mut frame.u, &mut frame.v],
            )? {
                return Ok(None);
            }
            frame.pts_90khz = self.next_pts()?;
            Ok(Some(InputFrame::Planar(frame)))
        }
    }

    pub fn finish(mut self) -> Result<(), String> {
        drop(self.stdout);
        self.child.finish(|| false, PIPE_TIMEOUT)
    }
}

struct FrameTimestamps {
    stdout: BufReader<ChildStdout>,
    _child: FfmpegChild,
    line: String,
    ticks_numerator: i128,
    ticks_denominator: i128,
}

impl FrameTimestamps {
    fn open(input: &str) -> Result<Self, String> {
        let time_base = probe_stream_field(input, "stream=time_base")?;
        let (num, den) = time_base
            .trim()
            .split_once('/')
            .ok_or("missing video time base")?;
        let num: u32 = num
            .parse()
            .map_err(|_| "invalid video time base numerator")?;
        let den: u32 = den
            .parse()
            .map_err(|_| "invalid video time base denominator")?;
        if num == 0 || den == 0 {
            return Err("video time base must be positive".to_owned());
        }
        let mut command = Command::new("ffprobe");
        command
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_frames",
                "-show_entries",
                "frame=best_effort_timestamp",
                "-of",
                "compact=p=0",
                input,
            ])
            .stdout(Stdio::piped());
        let mut child = FfmpegChild::spawn(&mut command)?;
        let stdout = child
            .take_stdout()
            .ok_or("failed capturing ffprobe timestamps")?;
        Ok(Self {
            stdout: BufReader::new(stdout),
            _child: child,
            line: String::new(),
            ticks_numerator: i128::from(num) * 90_000,
            ticks_denominator: i128::from(den),
        })
    }

    fn next_pts(&mut self) -> Result<u32, String> {
        loop {
            self.line.clear();
            if self
                .stdout
                .read_line(&mut self.line)
                .map_err(|e| format!("reading source PTS: {e}"))?
                == 0
            {
                return Err("missing ffprobe timestamp for decoded frame".to_owned());
            }
            if let Some(value) = self
                .line
                .trim()
                .split('|')
                .find_map(|field| field.strip_prefix("best_effort_timestamp="))
            {
                let timestamp: i64 = value
                    .parse()
                    .map_err(|_| "invalid source video timestamp")?;
                let ticks = i128::from(timestamp) * self.ticks_numerator;
                let rounded = ticks + ticks.signum() * (self.ticks_denominator / 2);
                return Ok((rounded / self.ticks_denominator) as u32);
            }
        }
    }
}

/// Zero-re-encode Annex B remux pipe (`ffmpeg -c copy`).
pub struct RemuxPipe {
    writer: crate::ffmpeg::FfmpegWriter,
}

impl RemuxPipe {
    pub fn spawn(
        path: &str,
        profile: HwProfile,
        fps_num: u16,
        fps_den: u16,
    ) -> Result<Self, String> {
        let fmt = if profile.is_hevc() {
            "hevc"
        } else if profile.is_h264() {
            "h264"
        } else {
            return Err("remux supports hevc422, hevc10, and h264 Annex B streams".to_owned());
        };
        let rate = format!("{fps_num}/{fps_den}");
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-y", "-v", "error", "-fflags", "+genpts", "-r", &rate, "-f", fmt, "-i", "pipe:0",
            "-c", "copy",
        ]);
        if profile.is_hevc() {
            cmd.args(["-tag:v", "hvc1"]);
        }
        cmd.args(["-movflags", "+faststart", path])
            .stderr(Stdio::inherit());
        Ok(Self {
            writer: crate::ffmpeg::FfmpegWriter::spawn(&mut cmd)?,
        })
    }

    pub fn write(
        &mut self,
        data: &[u8],
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        self.writer.write(&[data], cancelled)
    }

    pub fn finish(self, cancelled: &std::sync::atomic::AtomicBool) -> Result<(), String> {
        self.writer.finish(cancelled)
    }
}

/// Output sink supporting `.pxv` and standard video containers (preserving
/// 4:2:2 chroma via `yuv422p` where supported by the container/encoder).
pub enum VideoSink {
    Pxv(PxvWriter<std::io::BufWriter<File>>),
    Ffmpeg(crate::ffmpeg::FfmpegWriter),
}

impl VideoSink {
    pub fn create(
        path: &str,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
    ) -> Result<Self, String> {
        Self::create_with_pixel_format(path, width, height, fps_num, fps_den, PixelFormat::I422)
    }

    pub fn create_with_pixel_format(
        path: &str,
        width: u16,
        height: u16,
        fps_num: u16,
        fps_den: u16,
        pixel_format: PixelFormat,
    ) -> Result<Self, String> {
        if has_ext(path, "pxv") {
            let writer = PxvWriter::create_with_pixel_format(
                path,
                width,
                height,
                fps_num,
                fps_den,
                pixel_format,
            )
            .map_err(|e| e.to_string())?;
            Ok(Self::Pxv(writer))
        } else if is_standard_container(path) {
            let size = format!("{width}x{height}");
            let rate = format!("{fps_num}/{fps_den}");
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-y",
                "-v",
                "error",
                "-f",
                "rawvideo",
                "-pixel_format",
                ffmpeg_pixel_format(pixel_format),
                "-video_size",
                &size,
                "-framerate",
                &rate,
                "-i",
                "pipe:0",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                if pixel_format == PixelFormat::Nv12 {
                    "yuv420p"
                } else {
                    "yuv422p"
                },
            ]);
            if has_ext(path, "mp4") || has_ext(path, "mov") {
                cmd.args(["-movflags", "+faststart"]);
            }
            cmd.arg(path).stderr(Stdio::inherit());
            Ok(Self::Ffmpeg(crate::ffmpeg::FfmpegWriter::spawn(&mut cmd)?))
        } else {
            Err(format!(
                "unsupported output format '{path}'; use .pxv, .mp4, .mkv, .mov, or .ts"
            ))
        }
    }

    pub fn write_frame(&mut self, frame: &VideoFrame) -> Result<(), String> {
        self.write_frame_interruptible(frame, &std::sync::atomic::AtomicBool::new(false))
    }

    pub fn write_frame_interruptible(
        &mut self,
        frame: &VideoFrame,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        match self {
            Self::Pxv(w) => w.write_frame(frame).map_err(|e| e.to_string()),
            Self::Ffmpeg(writer) => writer.write(&[&frame.y, &frame.u, &frame.v], cancelled),
        }
    }

    pub fn write_buffer_interruptible(
        &mut self,
        frame: &FrameBuffer,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        match self {
            Self::Pxv(w) => w.write_frame_buffer(frame).map_err(|e| e.to_string()),
            Self::Ffmpeg(writer) => writer.write(&[frame.as_bytes()], cancelled),
        }
    }

    pub fn finish(self) -> Result<(), String> {
        self.finish_interruptible(&std::sync::atomic::AtomicBool::new(false))
    }

    pub fn finish_interruptible(
        self,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        match self {
            Self::Pxv(w) => {
                w.finish().map_err(|e| e.to_string())?;
                Ok(())
            }
            Self::Ffmpeg(writer) => writer.finish(cancelled),
        }
    }
}

/// Builds a 2x2 broadcast multiview `.mp4` from up to four recorded camera `.mp4` files.
pub fn build_multiview_mp4(
    inputs: &[String],
    out_path: &str,
    fps_num: u16,
    fps_den: u16,
) -> Result<(), String> {
    if inputs.is_empty() || inputs.len() > 4 {
        return Err("multiview requires 1 to 4 camera recordings".to_owned());
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error"]);
    for inp in inputs {
        cmd.args(["-i", inp]);
    }
    let rate = format!("{fps_num}/{fps_den}");
    let filter = match inputs.len() {
        1 => "[0:v]scale=1920:1080[v]".to_owned(),
        2 => "[0:v]scale=960:540[v0];[1:v]scale=960:540[v1];[v0][v1]hstack=inputs=2[v]".to_owned(),
        3 => format!(
            "[0:v]scale=960:540[v0];[1:v]scale=960:540[v1];[2:v]scale=960:540[v2];\
             color=c=black:s=960x540:r={rate}[bg];\
             [v0][v1]hstack=inputs=2[top];[v2][bg]hstack=inputs=2:shortest=1[bot];\
             [top][bot]vstack=inputs=2[v]"
        ),
        _ => "[0:v]scale=960:540[v0];[1:v]scale=960:540[v1];[2:v]scale=960:540[v2];[3:v]scale=960:540[v3];\
              [v0][v1]hstack=inputs=2[top];[v2][v3]hstack=inputs=2[bot];\
              [top][bot]vstack=inputs=2[v]"
            .to_owned(),
    };
    let status = cmd
        .args([
            "-filter_complex",
            &filter,
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv422p",
            "-movflags",
            "+faststart",
            out_path,
        ])
        .status()
        .map_err(|e| format!("failed launching ffmpeg multiview: {e}"))?;
    if !status.success() {
        return Err("ffmpeg multiview generation failed".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::read_frame_planes;

    #[test]
    fn reads_planes_without_crossing_frame_boundaries() {
        let mut input = b"abcdUVefghWX".as_slice();
        let (mut y, mut u, mut v) = ([0; 4], [0], [0]);
        assert!(read_frame_planes(&mut input, [&mut y, &mut u, &mut v]).unwrap());
        assert_eq!((y, u, v), (*b"abcd", *b"U", *b"V"));
        assert!(read_frame_planes(&mut input, [&mut y, &mut u, &mut v]).unwrap());
        assert_eq!((y, u, v), (*b"efgh", *b"W", *b"X"));
        assert!(!read_frame_planes(&mut input, [&mut y, &mut u, &mut v]).unwrap());
    }

    #[test]
    fn reports_truncated_chroma_as_an_incomplete_frame() {
        let mut input = b"abcdU".as_slice();
        let (mut y, mut u, mut v) = ([0; 4], [0], [0]);
        let error = read_frame_planes(&mut input, [&mut y, &mut u, &mut v]).unwrap_err();
        assert!(error.starts_with("incomplete ffmpeg frame:"), "{error}");
    }
}
