//! Minimal typed CLI argument parser with zero external crate overhead.

use std::net::SocketAddr;
use std::path::PathBuf;

use prism_sdk::PixelFormat;

/// Camera definition parsed from `name=CAM1,src=path/to/file.mp4[,drop=0.01]`.
///
/// Using named `key=value` fields avoids splitting on `:`, which breaks
/// Windows drive-letter paths such as `C:\videos\cam1.mp4`.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraSpec {
    pub name: String,
    pub input: String,
    pub drop_rate: f64,
}

impl CameraSpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut name: Option<String> = None;
        let mut input: Option<String> = None;
        let mut drop_rate = 0.0f64;

        for part in raw.split(',') {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("invalid --cam entry '{part}' (expected key=value)"))?;
            match k {
                "name" if !v.is_empty() => name = Some(v.to_owned()),
                "src" | "input" if !v.is_empty() => input = Some(v.to_owned()),
                "drop" => {
                    let r: f64 = v.parse().map_err(|_| "invalid camera drop rate")?;
                    if !r.is_finite() || !(0.0..=1.0).contains(&r) {
                        return Err("camera drop rate must be finite in 0.0..=1.0".to_owned());
                    }
                    drop_rate = r;
                }
                _ => {
                    return Err(format!(
                        "invalid --cam field '{k}' (use name=...,src=...,drop=...)"
                    ));
                }
            }
        }

        let name = name.ok_or("--cam requires name=...")?;
        let input = input.ok_or("--cam requires src=...")?;
        Ok(Self {
            name,
            input,
            drop_rate,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecChoice {
    Auto,
    Hevc,
    Hevc422,
    Hevc10,
    H264,
    Lossless,
    Radix10,
    SplitBlocks,
    Raw,
}

impl CodecChoice {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "hevc" => Ok(Self::Hevc),
            "hevc422" => Ok(Self::Hevc422),
            "hevc10" => Ok(Self::Hevc10),
            "h264" => Ok(Self::H264),
            "lossless" => Ok(Self::Lossless),
            "radix10" => Ok(Self::Radix10),
            "split-blocks" => Ok(Self::SplitBlocks),
            "raw" => Ok(Self::Raw),
            _ => Err(format!(
                "unsupported codec '{s}' (choose auto, hevc, hevc422, hevc10, h264, lossless, radix10, split-blocks, raw)"
            )),
        }
    }
}

pub const fn pixel_format_name(format: PixelFormat) -> &'static str {
    match format {
        PixelFormat::I422 => "i422",
        PixelFormat::Nv12 => "nv12",
        PixelFormat::P010Le => "p010",
        PixelFormat::P210Le => "p210",
    }
}

fn parse_pixel_format(name: &str) -> Result<PixelFormat, String> {
    [
        PixelFormat::I422,
        PixelFormat::Nv12,
        PixelFormat::P010Le,
        PixelFormat::P210Le,
    ]
    .into_iter()
    .find(|&format| pixel_format_name(format) == name)
    .ok_or_else(|| format!("unsupported --pix-format '{name}'; use i422, nv12, p010, or p210"))
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub codec: CodecChoice,
    pub mbps: u32,
    pub adaptive: bool,
    pub fps: u16,
    pub fps_explicit: bool,
    pub frames: Option<usize>,
    pub drop_rate: f64,
    pub gop: Option<u32>,
    pub suite: u8,
    pub input: Option<String>,
    pub output: Option<String>,
    pub remux: Option<String>,
    pub peer: Option<SocketAddr>,
    pub bind: Option<SocketAddr>,
    pub key_file: Option<PathBuf>,
    pub peer_pub: Option<String>,
    pub json: bool,
    pub cameras: Vec<CameraSpec>,
    pub program: Option<String>,
    pub multiview: Option<String>,
    pub record_dir: Option<String>,
    pub switch_every: usize,
    /// Peer name to save with `pair --save`.
    pub save: Option<String>,
    /// Six-digit code confirmed by the operator.
    pub confirm: Option<u32>,
    /// `FFmpeg` executable used by the bridge commands.
    pub ffmpeg: Option<String>,
    /// External stream URL for `bridge ingest` or `bridge export`.
    pub url: Option<String>,
    /// SDP file for RTP input or output.
    pub sdp: Option<String>,
    /// SRT latency buffer in milliseconds.
    pub latency_ms: Option<u32>,
    /// Paired peer name to receive from.
    pub from: Option<String>,
    /// Name to advertise over DNS-SD while receiving.
    pub advertise: Option<String>,
    /// Paired peer name to send to.
    pub to: Option<String>,
    /// Explicit pixel format requested by the caller.
    pub pix_format: Option<PixelFormat>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            codec: CodecChoice::Auto,
            mbps: 25,
            adaptive: false,
            fps: 60,
            fps_explicit: false,
            frames: None,
            drop_rate: 0.0,
            gop: None,
            suite: 1,
            input: None,
            output: None,
            remux: None,
            peer: None,
            bind: None,
            key_file: None,
            peer_pub: None,
            json: false,
            cameras: Vec::new(),
            program: None,
            multiview: None,
            record_dir: None,
            switch_every: 20,
            save: None,
            confirm: None,
            ffmpeg: None,
            url: None,
            sdp: None,
            latency_ms: None,
            from: None,
            advertise: None,
            to: None,
            pix_format: None,
        }
    }
}

pub fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        match key {
            "--synthetic" => {
                o.input = None;
                i += 1;
                continue;
            }
            "--adaptive" => {
                o.adaptive = true;
                i += 1;
                continue;
            }
            "--json" => {
                o.json = true;
                i += 1;
                continue;
            }
            "--key" => {
                return Err(
                    "passing raw private keys via --key is disabled for security; use --key-file PATH"
                        .to_owned(),
                );
            }
            _ => {}
        }
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {key}"))?;
        match key {
            "--codec" | "--profile" => o.codec = CodecChoice::parse(val)?,
            "--mbps" => {
                let m: u32 = val.parse().map_err(|_| "invalid --mbps")?;
                if m == 0 {
                    return Err("--mbps must be >= 1".to_owned());
                }
                o.mbps = m;
            }
            "--fps" => {
                let f: u16 = val.parse().map_err(|_| "invalid --fps")?;
                if f == 0 {
                    return Err("--fps must be >= 1".to_owned());
                }
                o.fps = f;
                o.fps_explicit = true;
            }
            "--frames" => {
                let n: usize = val.parse().map_err(|_| "invalid --frames")?;
                if n == 0 {
                    return Err("--frames must be >= 1".to_owned());
                }
                o.frames = Some(n);
            }
            "--drop-rate" => {
                let r: f64 = val.parse().map_err(|_| "invalid --drop-rate")?;
                if !r.is_finite() || !(0.0..=1.0).contains(&r) {
                    return Err("--drop-rate must be finite in 0.0..=1.0".to_owned());
                }
                o.drop_rate = r;
            }
            "--gop" => o.gop = Some(val.parse().map_err(|_| "invalid --gop")?),
            "--suite" => {
                let s: u8 = val.parse().map_err(|_| "invalid --suite")?;
                if !(1..=4).contains(&s) {
                    return Err("--suite must be in 1..=4".to_owned());
                }
                o.suite = s;
            }
            "--input" => o.input = Some(val.clone()),
            "--output" | "--out" => o.output = Some(val.clone()),
            "--remux" => o.remux = Some(val.clone()),
            "--peer" => o.peer = Some(val.parse().map_err(|_| "invalid --peer IP:PORT")?),
            "--bind" => o.bind = Some(val.parse().map_err(|_| "invalid --bind IP:PORT")?),
            "--key-file" => o.key_file = Some(PathBuf::from(val)),
            "--peer-pub" => o.peer_pub = Some(val.clone()),
            "--cam" => o.cameras.push(CameraSpec::parse(val)?),
            "--program" => o.program = Some(val.clone()),
            "--multiview" => o.multiview = Some(val.clone()),
            "--record-dir" => o.record_dir = Some(val.clone()),
            "--ffmpeg" => o.ffmpeg = Some(val.clone()),
            "--url" => o.url = Some(val.clone()),
            "--sdp" => o.sdp = Some(val.clone()),
            "--latency-ms" => {
                let ms: u32 = val.parse().map_err(|_| "invalid --latency-ms")?;
                if ms == 0 {
                    return Err("--latency-ms must be >= 1".to_owned());
                }
                o.latency_ms = Some(ms);
            }
            "--pix-format" => o.pix_format = Some(parse_pixel_format(val)?),
            "--from" => o.from = Some(val.clone()),
            "--to" => o.to = Some(val.clone()),
            "--advertise" => o.advertise = Some(val.clone()),
            "--save" => o.save = Some(val.clone()),
            "--confirm" => {
                let code: u32 = val.parse().map_err(|_| "invalid --confirm code")?;
                if code >= 1_000_000 {
                    return Err("--confirm must be six digits".to_owned());
                }
                o.confirm = Some(code);
            }
            "--switch-every" => {
                let n: usize = val.parse().map_err(|_| "invalid --switch-every")?;
                if n == 0 {
                    return Err("--switch-every must be >= 1".to_owned());
                }
                o.switch_every = n;
            }
            _ => return Err(format!("unknown argument: {key}")),
        }
        i += 2;
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_spec_accepts_windows_drive_letter_paths() {
        let cam = CameraSpec::parse(r"name=CAM1,src=C:\videos\clip.mp4,drop=0.05").unwrap();
        assert_eq!(cam.name, "CAM1");
        assert_eq!(cam.input, r"C:\videos\clip.mp4");
        assert!((cam.drop_rate - 0.05).abs() < f64::EPSILON);
    }

    #[test]
    fn camera_spec_rejects_bad_drop_and_missing_fields() {
        assert!(CameraSpec::parse("name=CAM1").is_err());
        assert!(CameraSpec::parse("src=a.mp4").is_err());
        assert!(CameraSpec::parse("name=CAM1,src=a.mp4,drop=1.5").is_err());
        assert!(CameraSpec::parse("name=CAM1,src=a.mp4,drop=nan").is_err());
    }

    #[test]
    fn cli_accepts_current_codec_and_pixel_format_names() {
        for flag in ["--codec", "--profile"] {
            for name in ["lossless", "split-blocks", "radix10"] {
                let args = [flag.to_owned(), name.to_owned()];
                assert!(parse_opts(&args).is_ok(), "{flag} {name}");
            }
        }
        for (name, format) in [
            ("i422", PixelFormat::I422),
            ("nv12", PixelFormat::Nv12),
            ("p210", PixelFormat::P210Le),
            ("p010", PixelFormat::P010Le),
        ] {
            let args = ["--pix-format".to_owned(), name.to_owned()];
            assert_eq!(parse_opts(&args).unwrap().pix_format, Some(format));
            assert_eq!(pixel_format_name(format), name);
        }
    }

    #[test]
    fn cli_rejects_retired_codec_and_pixel_format_names() {
        for flag in ["--codec", "--profile"] {
            for name in ["t4", "l2", "l3"] {
                let args = [flag.to_owned(), name.to_owned()];
                assert!(parse_opts(&args).is_err(), "{flag} {name}");
            }
        }
        let args = ["--pix-format".to_owned(), "yuv422p".to_owned()];
        assert!(parse_opts(&args).is_err());
    }

    #[test]
    fn cli_rejects_raw_private_key_flag() {
        let args = vec!["--key".to_owned(), "aa".repeat(32)];
        assert!(parse_opts(&args).is_err());
    }
}
